mod cache;
mod flight;
use flight::{Flights, Metrics};
type BatchFlights = Flights<(String, Option<usize>), ResolvedPlaylistBatch>;
type SearchFlights = Flights<(String, usize, String), (String, Vec<FlatPlaylistItem>)>;
fn shareable(
    extractor: Option<&str>,
    args: Option<&str>,
    cookies: Option<&str>,
    format: Option<&str>,
) -> bool {
    extractor.is_none() && args.is_none() && cookies.is_none() && format.is_none()
}
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tracing::{info, warn};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SkipSegment {
    pub start: f64,
    pub end: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpotifyEntity {
    Track(String),
    Playlist(String),
    Album(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrackMetadata {
    pub title: String,
    pub source_url: String,
    pub stream_url: String,
    pub duration_secs: Option<u64>,
    pub author: Option<String>,
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub skip_segments: Vec<SkipSegment>,
    /// HTTP headers returned por yt-dlp (`http_headers`) que el CDN (googlevideo.com)
    /// exige para validar la firma de la URL. Sin estos (especialmente `User-Agent`),
    /// Google responde 403 Forbidden al consumir el stream.
    #[serde(default)]
    pub stream_headers: Vec<(String, String)>,
    /// `content_length` del format de yt-dlp. Songbird lo usa para construir
    /// `Range: bytes=0-{max}` que GoogleVideo espera.
    #[serde(default)]
    pub stream_content_length: Option<u64>,
    /// Momento local en que se resolvió la pista (omitido en serialización)
    #[serde(skip, default = "Instant::now")]
    pub resolved_at: Instant,
    /// Indica si la fuente es un stream en vivo continuo
    #[serde(default)]
    pub is_live: bool,
    /// Preset DSP sugerido heurísticamente por género o metadatos
    #[serde(default)]
    pub suggested_preset: Option<String>,
}

impl TrackMetadata {
    /// Determina si la URL del stream ha expirado o está a punto de expirar (< 10 minutos).
    /// Las URLs de googlevideo.com / YouTube contienen un parámetro `expire=<unix_timestamp>`.
    /// Si no contienen `expire=`, se evalúa si fue resuelta hace más de 4 horas.
    pub fn is_url_expired_or_expiring(&self) -> bool {
        if let Some(pos) = self.stream_url.find("expire=") {
            let after = &self.stream_url[pos + 7..];
            let num_str: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(expire_ts) = num_str.parse::<u64>() {
                let now_ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                // Si restan menos de 10 minutos (600s) o ya venció, considerarla expirada
                if now_ts + 600 >= expire_ts {
                    return true;
                }
            }
        } else if self.resolved_at.elapsed() >= Duration::from_secs(3600 * 4) {
            return true;
        }

        false
    }

    /// Convierte la metadata interna a la estructura de respuesta de la API REST
    pub fn to_response(&self) -> crate::models::TrackResponse {
        crate::models::TrackResponse {
            title: self.title.clone(),
            source_url: self.source_url.clone(),
            stream_url: self.stream_url.clone(),
            duration_secs: self.duration_secs,
            author: self.author.clone(),
            thumbnail: self.thumbnail.clone(),
            is_live: if self.is_live { Some(true) } else { None },
            suggested_preset: self.suggested_preset.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FlatPlaylistItem {
    pub title: String,
    pub url: String,
    pub duration_secs: Option<u64>,
    pub author: Option<String>,
    pub thumbnail: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FlatPlaylist {
    pub title: String,
    pub entries: Vec<FlatPlaylistItem>,
}

#[derive(Clone, Debug)]
pub struct ResolvedPlaylistBatch {
    pub first_track: TrackMetadata,
    pub is_playlist: bool,
    pub playlist_title: Option<String>,
    pub total_tracks_count: usize,
    pub remaining_entries: Vec<FlatPlaylistItem>,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct ResolvedBatch {
    pub is_playlist: bool,
    pub playlist_title: Option<String>,
    pub tracks: Vec<TrackMetadata>,
}

#[derive(Clone)]
pub struct SourceResolver {
    tracks: Arc<Flights<String, TrackMetadata>>,
    batches: Arc<BatchFlights>,
    searches: Arc<SearchFlights>,
    metrics: Arc<Metrics>,
    budget: Duration,
    capacity: usize,
    writer: Arc<std::sync::Mutex<()>>,
    cache: Arc<DashMap<String, (TrackMetadata, Instant)>>,
    related_cache: Arc<DashMap<String, (Vec<FlatPlaylistItem>, Instant)>>,
    ttl: Duration,
    cookie_rotation_index: Arc<AtomicUsize>,
    process_semaphore: Arc<Semaphore>,
    http_client: reqwest::Client,
}

/// Convierte cadenas de duración ("3:45", "1:15:20" o "45") a segundos totales
pub fn parse_duration_string(s: &str) -> Option<u64> {
    let parts: Vec<&str> = s.split(':').collect();
    match parts.len() {
        1 => parts[0].trim().parse::<u64>().ok(),
        2 => {
            let mins = parts[0].trim().parse::<u64>().ok()?;
            let secs = parts[1].trim().parse::<u64>().ok()?;
            Some(mins * 60 + secs)
        }
        3 => {
            let hours = parts[0].trim().parse::<u64>().ok()?;
            let mins = parts[1].trim().parse::<u64>().ok()?;
            let secs = parts[2].trim().parse::<u64>().ok()?;
            Some(hours * 3600 + mins * 60 + secs)
        }
        _ => None,
    }
}

/// Infiere heurísticamente un preset DSP sugerido basándose en título, artista o género
pub fn detect_suggested_preset(title: &str, author: Option<&str>) -> Option<String> {
    let lower = format!("{} {}", title, author.unwrap_or("")).to_ascii_lowercase();
    if lower.contains("bass boost")
        || lower.contains("hardstyle")
        || lower.contains("trap")
        || lower.contains("phonk")
        || lower.contains("dubstep")
    {
        Some("bass_boost".to_string())
    } else if lower.contains("nightcore") || lower.contains("speed up") || lower.contains("sped up")
    {
        Some("nightcore".to_string())
    } else if lower.contains("lofi")
        || lower.contains("lo-fi")
        || lower.contains("chillhop")
        || lower.contains("sleep")
        || lower.contains("study")
    {
        Some("lofi".to_string())
    } else if lower.contains("8d audio") || lower.contains("8d music") || lower.contains("spatial")
    {
        Some("spatial_8d".to_string())
    } else if lower.contains("vaporwave") || lower.contains("slowed") || lower.contains("reverb") {
        Some("vaporwave".to_string())
    } else if lower.contains("podcast")
        || lower.contains("interview")
        || lower.contains("audiobook")
        || lower.contains("talk")
        || lower.contains("acoustic")
    {
        Some("vocal_clarity".to_string())
    } else if lower.contains("cinema")
        || lower.contains("orchestra")
        || lower.contains("soundtrack")
        || lower.contains("epic")
    {
        Some("cinema_3d".to_string())
    } else {
        None
    }
}

impl SourceResolver {
    pub fn new() -> Self {
        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(6))
            .connect_timeout(Duration::from_secs(3))
            .pool_idle_timeout(Duration::from_secs(90))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        let max_concurrent: usize = std::env::var("AXAUDIO_MAX_CONCURRENT_RESOLVES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2usize)
            .clamp(1, Semaphore::MAX_PERMITS);
        let capacity = std::env::var("AXAUDIO_CACHE_CAPACITY")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1024);
        let budget = Duration::from_secs(
            std::env::var("AXAUDIO_RESOLVE_TIMEOUT_SECS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(15u64)
                .clamp(1, 3600),
        );

        let cache = Arc::new(if cfg!(test) {
            DashMap::new()
        } else {
            Self::load_cache_from_disk(&Self::get_cache_file_path(), capacity)
        });

        Self {
            tracks: Default::default(),
            batches: Default::default(),
            searches: Default::default(),
            metrics: Default::default(),
            writer: Default::default(),
            capacity,
            budget,
            cache,
            related_cache: Arc::new(DashMap::new()),
            ttl: Duration::from_secs(3600 * 4), // 4 horas de TTL para streams de audio
            cookie_rotation_index: Arc::new(AtomicUsize::new(0)),
            process_semaphore: Arc::new(Semaphore::new(max_concurrent)),
            http_client,
        }
    }

    /// Detecta y parsea identificadores y tipos de entidades de Spotify (web o URI spotify:...)
    pub fn parse_spotify_url(url: &str) -> Option<SpotifyEntity> {
        let clean = url.trim();
        if clean.starts_with("spotify:") {
            let parts: Vec<&str> = clean.split(':').collect();
            if parts.len() >= 3 {
                let entity_type = parts[1];
                let id = parts[2].split('?').next().unwrap_or(parts[2]);
                if !id.is_empty() {
                    return match entity_type {
                        "track" => Some(SpotifyEntity::Track(id.to_string())),
                        "playlist" => Some(SpotifyEntity::Playlist(id.to_string())),
                        "album" => Some(SpotifyEntity::Album(id.to_string())),
                        _ => None,
                    };
                }
            }
        }

        if clean.contains("spotify.com/") {
            let path = clean.split('?').next().unwrap_or(clean);
            for (seg, ctor) in [
                (
                    "/track/",
                    SpotifyEntity::Track as fn(String) -> SpotifyEntity,
                ),
                (
                    "/playlist/",
                    SpotifyEntity::Playlist as fn(String) -> SpotifyEntity,
                ),
                (
                    "/album/",
                    SpotifyEntity::Album as fn(String) -> SpotifyEntity,
                ),
            ] {
                if let Some(pos) = path.find(seg) {
                    let rest = &path[pos + seg.len()..];
                    let id: String = rest
                        .chars()
                        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
                        .collect();
                    if !id.is_empty() {
                        return Some(ctor(id));
                    }
                }
            }
        }

        None
    }

    /// Cadena completa de clientes de Convx para resolución de audio en YouTube:
    /// 1. visionos: cliente principal sin autenticación, entrega flujos directos Opus/AAC sin SABR ni PO-token
    /// 2. android_vr: cliente Oculus VR ligero sin requerimiento de login
    /// 3. ios: cliente móvil estable
    /// 4. tv_simply: cliente embebido (PS4) para saltar restricciones de edad sin login
    /// 5. web_music: YouTube Music catálogo web
    /// 6. android: cliente Android estándar
    /// 7. tv: Smart TV (Tizen / Samsung)
    /// 8. web: cliente Web de escritorio con soporte de PO-token
    pub const CONVX_DEFAULT_CLIENTS: &str =
        "visionos,android_vr,ios,tv_simply,web_music,android,tv,web";
    pub const CONVX_PRIMARY_CLIENT: &str = "visionos";
    pub const CONVX_FALLBACK_CLIENTS: &str = "android_vr,ios,tv_simply,web_music,android,tv,web";

    /// Aplica los argumentos de extractor por defecto (PO tokens + player clients + authcheck).
    /// La sintaxis `youtube:pot_bgutil_webpo` es la que yt-dlp (≥2026) reconoce; la antigua
    /// `youtubepot-bgutilhttp` se ignora en silencio y el token GVS nunca se solicita.
    fn apply_extractor_defaults(
        cmd: &mut Command,
        custom_extractor_args: Option<&str>,
        cookie_path: Option<&str>,
    ) {
        if let Some(args) = custom_extractor_args {
            cmd.arg("--extractor-args").arg(args);
        } else if let Ok(env_args) = std::env::var("YTDLP_EXTRACTOR_ARGS") {
            cmd.arg("--extractor-args").arg(env_args);
        } else {
            let pot_provider_url = std::env::var("BGUTIL_POT_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:4416".to_string());
            // Prioridad de clientes inspirada en Convx (visionos -> android_vr -> ios -> tv_simply -> web_music -> android -> tv -> web).
            // visionos entrega flujos directos estables sin requerir PO-token ni ser afectado por experimentos SABR.
            let default_clients = std::env::var("YTDLP_PLAYER_CLIENTS")
                .unwrap_or_else(|_| Self::CONVX_DEFAULT_CLIENTS.to_string());
            cmd.arg("--extractor-args")
                .arg(format!(
                    "youtube:pot_bgutil_webpo:base_url={}",
                    pot_provider_url
                ))
                .arg("--extractor-args")
                .arg(format!("youtube:player_client={}", default_clients));
            // Con cookies presentes, yt-dlp exige saltar el auth-check en playlists.
            if cookie_path.is_some() {
                cmd.arg("--extractor-args").arg("youtubetab:skip=authcheck");
            }
        }
    }

    /// Filtra argumentos de CLI para prevenir inyección de comandos arbitrarios
    fn is_safe_extra_arg(arg: &str) -> bool {
        let lower = arg.to_lowercase();
        !lower.starts_with("--exec")
            && !lower.starts_with("--config-location")
            && !lower.starts_with("--plugin")
            && !lower.starts_with("--compat-options")
            && !lower.starts_with("--alias")
            && !lower.contains(';')
            && !lower.contains('&')
            && !lower.contains('|')
            && !lower.contains('`')
            && !lower.contains('$')
            && !lower.contains('\n')
            && !lower.contains('\r')
    }

    /// Determina si una URL ya apunta a un flujo HTTP/S directo de audio sin requerir extractor
    pub fn is_direct_stream(url: &str) -> bool {
        let clean = url.split('?').next().unwrap_or(url).to_lowercase();
        clean.ends_with(".mp3")
            || clean.ends_with(".ogg")
            || clean.ends_with(".flac")
            || clean.ends_with(".aac")
            || clean.ends_with(".wav")
            || clean.ends_with(".m4a")
            || clean.ends_with(".opus")
            || clean.contains("stream.zeno.fm")
            || clean.contains("icecast")
            || clean.contains("shoutcast")
    }

    /// Detecta si una consulta o URL corresponde a una lista de reproducción, Mix o Radio
    pub fn is_playlist_url(query: &str) -> bool {
        let q = query.trim();
        q.contains("playlist?list=")
            || q.contains("&list=")
            || q.contains("?list=")
            || matches!(
                Self::parse_spotify_url(q),
                Some(SpotifyEntity::Playlist(_)) | Some(SpotifyEntity::Album(_))
            )
    }

    /// Detecta si una URL o consulta es un Mix o Radio dinámica de YouTube (list=RD...)
    pub fn is_youtube_mix_url(query: &str) -> bool {
        let q = query.trim();
        q.contains("list=RD") || q.contains("list=UL")
    }

    /// Extrae la URL del primer video si está presente en el parámetro `v=` o formato youtu.be
    pub fn extract_video_url(url: &str) -> Option<String> {
        if let Some(pos) = url.find("v=") {
            let rest = &url[pos + 2..];
            let id: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if !id.is_empty() {
                return Some(format!("https://www.youtube.com/watch?v={}", id));
            }
        }
        if url.contains("youtu.be/")
            && let Some(pos) = url.find("youtu.be/")
        {
            let rest = &url[pos + 9..];
            let id: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if !id.is_empty() {
                return Some(format!("https://www.youtube.com/watch?v={}", id));
            }
        }
        None
    }

    /// Extrae el tamaño en bytes (`clen`) del flujo si está presente en los parámetros de la URL
    pub fn extract_clen_from_url(url: &str) -> Option<u64> {
        let needle = if let Some(pos) = url.find("clen=") {
            Some(&url[pos + 5..])
        } else {
            url.find("clen%3D").map(|pos| &url[pos + 7..])
        };

        if let Some(after) = needle {
            let num_str: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(val) = num_str.parse::<u64>() {
                return Some(val);
            }
        }
        None
    }

    /// Valida si una URL de audio responde con contenido real (206 Partial Content o 200 OK)
    /// utilizando una petición GET de rango de 1 byte (`Range: bytes=0-0`), idéntico al método `validateStatus` de Convx.
    /// Importante: Nunca envía cabeceras `Cookie` a googlevideo.com / videoplayback porque el CDN
    /// de YouTube rechaza cookies de cuenta con HTTP 403 Forbidden en URLs firmadas.
    pub async fn validate_stream_url(
        client: &reqwest::Client,
        stream_url: &str,
        stream_headers: &[(String, String)],
    ) -> bool {
        if !stream_url.starts_with("http://") && !stream_url.starts_with("https://") {
            return true;
        }

        let is_google_cdn =
            stream_url.contains("googlevideo.com") || stream_url.contains("/videoplayback");
        let mut req = client
            .get(stream_url)
            .header(reqwest::header::RANGE, "bytes=0-0")
            .timeout(Duration::from_millis(2500));

        let mut has_ua = false;
        for (k, v) in stream_headers {
            if k.eq_ignore_ascii_case("Content-Length") || k.eq_ignore_ascii_case("Range") {
                continue;
            }
            if is_google_cdn && k.eq_ignore_ascii_case("Cookie") {
                // Regla Convx: googlevideo.com CDN rechaza cookies de cuenta con 403 Forbidden.
                continue;
            }
            if k.eq_ignore_ascii_case("User-Agent") {
                has_ua = true;
            }
            if let (Ok(name), Ok(val)) = (
                k.parse::<reqwest::header::HeaderName>(),
                v.parse::<reqwest::header::HeaderValue>(),
            ) {
                req = req.header(name, val);
            }
        }

        if !has_ua {
            req = req.header(
                reqwest::header::USER_AGENT,
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:140.0) Gecko/20100101 Firefox/140.0",
            );
        }

        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                let ok = status == reqwest::StatusCode::PARTIAL_CONTENT
                    || status == reqwest::StatusCode::OK;
                if !ok {
                    warn!(status = %status, url = %stream_url, "Stream pre-flight validation (Range: bytes=0-0) fue rechazado por el CDN");
                }
                ok
            }
            Err(err) => {
                warn!(error = ?err, url = %stream_url, "Stream pre-flight validation falló (timeout o error de red)");
                false
            }
        }
    }

    /// Escanea y retorna la lista de archivos de cookies disponibles (Pool multi-cuenta)
    pub async fn get_available_cookie_pool(&self) -> Vec<String> {
        let mut pool = Vec::new();

        // 1. Directorios de cookies (YTDLP_COOKIES_DIR, /app/cookies o ./cookies)
        let dir_candidates = [
            std::env::var("YTDLP_COOKIES_DIR").ok(),
            Some("/app/cookies".to_string()),
            Some("cookies".to_string()),
        ];

        for dir in dir_candidates.into_iter().flatten() {
            let path = PathBuf::from(&dir);
            if path.is_dir()
                && let Ok(mut entries) = tokio::fs::read_dir(&path).await
            {
                while let Ok(Some(entry)) = entries.next_entry().await {
                    let entry_path = entry.path();
                    if entry_path.is_file() {
                        let is_txt = entry_path
                            .extension()
                            .map(|ext| ext == "txt")
                            .unwrap_or(false);
                        let has_content = entry_path
                            .metadata()
                            .map(|m| m.len() > 100)
                            .unwrap_or(false);
                        if is_txt
                            && has_content
                            && let Some(s) = entry_path.to_str()
                        {
                            pool.push(s.to_string());
                        }
                    }
                }
            }
        }

        // 2. Lista separada por comas (YTDLP_COOKIES_POOL)
        if let Ok(env_pool) = std::env::var("YTDLP_COOKIES_POOL") {
            for item in env_pool.split(',') {
                let trimmed = item.trim();
                let path = PathBuf::from(trimmed);
                let has_content = path.metadata().map(|m| m.len() > 100).unwrap_or(false);
                if !trimmed.is_empty() && path.is_file() && has_content {
                    pool.push(trimmed.to_string());
                }
            }
        }

        // 3. Rutas individuales de fallback
        let single_candidates = [
            std::env::var("YTDLP_COOKIES_PATH").ok(),
            std::env::var("YOUTUBE_COOKIES_PATH").ok(),
            Some("/app/cookies.txt".to_string()),
            Some("cookies.txt".to_string()),
        ];

        for candidate in single_candidates.into_iter().flatten() {
            let path = PathBuf::from(&candidate);
            let has_content = path.metadata().map(|m| m.len() > 100).unwrap_or(false);
            if path.is_file() && has_content {
                pool.push(candidate);
            }
        }

        pool.sort();
        pool.dedup();
        pool
    }

    /// Ejecuta extracción de lista plana rápida mediante `--flat-playlist` (~1-4 segundos para 25 canciones)
    async fn run_flat_playlist_cmd(
        &self,
        query: &str,
        custom_extractor_args: Option<&str>,
        custom_extra_args: Option<&str>,
        cookie_path: Option<&str>,
        max_items: Option<usize>,
    ) -> Result<FlatPlaylist, String> {
        let query_trimmed = query.trim();
        let _permit = self.process_semaphore.acquire().await.map_err(|e| {
            format!(
                "Fallo adquiriendo semáforo de proceso para flat-playlist: {}",
                e
            )
        })?;
        let mut cmd = Command::new("yt-dlp");
        cmd.kill_on_drop(true);
        cmd.env("PYTHONOPTIMIZE", "1");
        cmd.env("PYTHONDONTWRITEBYTECODE", "1");
        cmd.arg("--flat-playlist");
        cmd.arg("--dump-single-json");
        cmd.arg("--no-warnings");

        let cache_dir =
            std::env::var("YTDLP_CACHE_DIR").unwrap_or_else(|_| "/tmp/yt-dlp-cache".to_string());
        if !cache_dir.is_empty() && cache_dir != "none" {
            cmd.arg("--cache-dir").arg(cache_dir);
        }

        let configured = if Self::is_youtube_mix_url(query_trimmed) {
            std::env::var("YTDLP_PLAYLIST_MIX_MAX").or_else(|_| std::env::var("YTDLP_PLAYLIST_MAX"))
        } else {
            std::env::var("YTDLP_PLAYLIST_MAX")
        };
        let cap = configured
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(25);
        let playlist_max = max_items.unwrap_or(cap).clamp(1, cap);
        cmd.arg("--playlist-end").arg(playlist_max.to_string());

        let default_search =
            std::env::var("YTDLP_DEFAULT_SEARCH").unwrap_or_else(|_| "ytsearch:".to_string());
        cmd.arg("--default-search").arg(default_search);

        let remote_components =
            std::env::var("YTDLP_REMOTE_COMPONENTS").unwrap_or_else(|_| "ejs:github".to_string());
        if !remote_components.is_empty() && remote_components != "none" {
            cmd.arg("--remote-components").arg(remote_components);
        }

        let js_runtimes =
            std::env::var("YTDLP_JS_RUNTIMES").unwrap_or_else(|_| "deno,quickjs".to_string());
        if !js_runtimes.is_empty() && js_runtimes != "none" {
            for rt in js_runtimes
                .split(',')
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                cmd.arg("--js-runtimes").arg(rt);
            }
        }

        Self::apply_extractor_defaults(&mut cmd, custom_extractor_args, cookie_path);

        if let Some(path) = cookie_path {
            cmd.arg("--cookies").arg(path);
        }

        if let Ok(env_extra) = std::env::var("YTDLP_EXTRA_ARGS") {
            for arg in env_extra.split_whitespace() {
                if !arg.is_empty() && Self::is_safe_extra_arg(arg) {
                    cmd.arg(arg);
                }
            }
        }

        if let Some(extra) = custom_extra_args {
            for arg in extra.split_whitespace() {
                if !arg.is_empty() && Self::is_safe_extra_arg(arg) {
                    cmd.arg(arg);
                } else if !arg.is_empty() {
                    warn!(arg = %arg, "Flag bloqueada en custom_extra_args por seguridad");
                }
            }
        }

        cmd.arg("--").arg(query_trimmed);

        let output = tokio::time::timeout(Duration::from_secs(25), cmd.output())
            .await
            .map_err(|_| "Timeout (25s) esperando respuesta de yt-dlp flat-playlist".to_string())?
            .map_err(|e| format!("Error ejecutando subproceso yt-dlp flat playlist: {:?}", e))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("yt-dlp flat-playlist falló: {}", stderr.trim()));
        }

        let json_str = String::from_utf8_lossy(&output.stdout);
        let val: serde_json::Value = serde_json::from_str(&json_str)
            .map_err(|e| format!("Error parseando JSON de flat-playlist: {:?}", e))?;

        let title = val
            .get("title")
            .and_then(|t| t.as_str())
            .unwrap_or("Playlist de YouTube")
            .to_string();

        let mut entries = Vec::new();
        if let Some(items) = val.get("entries").and_then(|e| e.as_array()) {
            for item in items.iter().take(playlist_max) {
                let item_title = item
                    .get("title")
                    .and_then(|t| t.as_str())
                    .unwrap_or("Pista Desconocida")
                    .to_string();

                let item_url = if let Some(u) = item.get("url").and_then(|u| u.as_str()) {
                    if u.starts_with("http") {
                        u.to_string()
                    } else {
                        format!("https://www.youtube.com/watch?v={}", u)
                    }
                } else if let Some(id) = item.get("id").and_then(|i| i.as_str()) {
                    format!("https://www.youtube.com/watch?v={}", id)
                } else {
                    continue;
                };

                let duration_secs = item.get("duration").and_then(|d| d.as_u64());
                let author = item
                    .get("uploader")
                    .or_else(|| item.get("channel"))
                    .and_then(|u| u.as_str())
                    .map(|s| s.to_string());

                let thumbnail = item
                    .get("thumbnail")
                    .and_then(|t| t.as_str())
                    .or_else(|| {
                        item.get("thumbnails")
                            .and_then(|arr| arr.as_array())
                            .and_then(|arr| arr.last())
                            .and_then(|th| th.get("url"))
                            .and_then(|u| u.as_str())
                    })
                    .map(|s| s.to_string());

                entries.push(FlatPlaylistItem {
                    title: item_title,
                    url: item_url,
                    duration_secs,
                    author,
                    thumbnail,
                });
            }
        }

        Ok(FlatPlaylist { title, entries })
    }

    /// Resuelve el flujo de audio CDN de una única canción
    async fn run_single_track_cmd(
        &self,
        query: &str,
        custom_extractor_args: Option<&str>,
        custom_extra_args: Option<&str>,
        cookie_path: Option<&str>,
        custom_format: Option<&str>,
    ) -> Result<TrackMetadata, String> {
        let query_trimmed = query.trim();
        let _permit = self.process_semaphore.acquire().await.map_err(|e| {
            format!(
                "Fallo adquiriendo semáforo de proceso para pista individual: {}",
                e
            )
        })?;
        let mut cmd = Command::new("yt-dlp");
        cmd.kill_on_drop(true);
        cmd.env("PYTHONOPTIMIZE", "1");
        cmd.env("PYTHONDONTWRITEBYTECODE", "1");
        cmd.arg("--no-playlist");
        cmd.arg("--dump-single-json");
        cmd.arg("--no-warnings");

        let cache_dir =
            std::env::var("YTDLP_CACHE_DIR").unwrap_or_else(|_| "/tmp/yt-dlp-cache".to_string());
        if !cache_dir.is_empty() && cache_dir != "none" {
            cmd.arg("--cache-dir").arg(cache_dir);
        }

        let default_format =
            "ba[format_id=251]/ba[acodec=opus]/ba[ext=webm]/bestaudio[ext=m4a]/bestaudio/best";
        let format = if let Some(fmt) = custom_format {
            fmt.to_string()
        } else {
            std::env::var("YTDLP_FORMAT").unwrap_or_else(|_| default_format.to_string())
        };
        cmd.arg("--format").arg(format);

        let default_search =
            std::env::var("YTDLP_DEFAULT_SEARCH").unwrap_or_else(|_| "ytsearch:".to_string());
        cmd.arg("--default-search").arg(default_search);

        let remote_components =
            std::env::var("YTDLP_REMOTE_COMPONENTS").unwrap_or_else(|_| "ejs:github".to_string());
        if !remote_components.is_empty() && remote_components != "none" {
            cmd.arg("--remote-components").arg(remote_components);
        }

        let js_runtimes =
            std::env::var("YTDLP_JS_RUNTIMES").unwrap_or_else(|_| "deno,quickjs".to_string());
        if !js_runtimes.is_empty() && js_runtimes != "none" {
            for rt in js_runtimes
                .split(',')
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                cmd.arg("--js-runtimes").arg(rt);
            }
        }

        Self::apply_extractor_defaults(&mut cmd, custom_extractor_args, cookie_path);

        if let Some(path) = cookie_path {
            cmd.arg("--cookies").arg(path);
        }

        if let Ok(env_extra) = std::env::var("YTDLP_EXTRA_ARGS") {
            for arg in env_extra.split_whitespace() {
                if !arg.is_empty() && Self::is_safe_extra_arg(arg) {
                    cmd.arg(arg);
                }
            }
        }

        if let Some(extra) = custom_extra_args {
            for arg in extra.split_whitespace() {
                if !arg.is_empty() && Self::is_safe_extra_arg(arg) {
                    cmd.arg(arg);
                } else if !arg.is_empty() {
                    warn!(arg = %arg, "Flag bloqueada en custom_extra_args por seguridad");
                }
            }
        }

        cmd.arg("--").arg(query_trimmed);

        let output = tokio::time::timeout(Duration::from_secs(25), cmd.output())
            .await
            .map_err(|_| "Timeout (25s) esperando respuesta de yt-dlp".to_string())?
            .map_err(|e| format!("Error al ejecutar subproceso yt-dlp: {:?}", e))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            warn!(query = %query_trimmed, stderr = %stderr, "yt-dlp falló al resolver la fuente");
            return Err(format!("Fallo de yt-dlp: {}", stderr.trim()));
        }

        let json_str = String::from_utf8_lossy(&output.stdout);
        let val: serde_json::Value = serde_json::from_str(&json_str)
            .map_err(|e| format!("Error parseando salida JSON de yt-dlp: {:?}", e))?;

        let entries_first = val
            .get("entries")
            .and_then(|arr| arr.as_array())
            .and_then(|arr| arr.first());

        let stream_url = val
            .get("url")
            .and_then(|u| u.as_str())
            .or_else(|| {
                entries_first
                    .and_then(|item| item.get("url"))
                    .and_then(|u| u.as_str())
            })
            .ok_or_else(|| "No se encontró stream_url de audio para la pista".to_string())?;

        let title = val
            .get("title")
            .and_then(|t| t.as_str())
            .filter(|t| !t.starts_with("ytsearch") && !t.starts_with("scsearch"))
            .or_else(|| {
                entries_first
                    .and_then(|e| e.get("title"))
                    .and_then(|t| t.as_str())
            })
            .unwrap_or("Pista Desconocida")
            .to_string();

        let source_url = val
            .get("webpage_url")
            .or_else(|| val.get("original_url"))
            .and_then(|u| u.as_str())
            .or_else(|| {
                entries_first
                    .and_then(|e| e.get("webpage_url").or_else(|| e.get("url")))
                    .and_then(|u| u.as_str())
            })
            .unwrap_or(query_trimmed)
            .to_string();

        let duration_secs = val.get("duration").and_then(|d| d.as_u64()).or_else(|| {
            entries_first
                .and_then(|e| e.get("duration"))
                .and_then(|d| d.as_u64())
        });

        let author = val
            .get("uploader")
            .or_else(|| val.get("channel"))
            .and_then(|u| u.as_str())
            .or_else(|| {
                entries_first
                    .and_then(|e| e.get("uploader").or_else(|| e.get("channel")))
                    .and_then(|u| u.as_str())
            })
            .map(|s| s.to_string());

        let thumbnail = val
            .get("thumbnail")
            .and_then(|t| t.as_str())
            .or_else(|| {
                entries_first
                    .and_then(|e| e.get("thumbnail"))
                    .and_then(|t| t.as_str())
            })
            .or_else(|| {
                val.get("thumbnails")
                    .and_then(|arr| arr.as_array())
                    .and_then(|arr| arr.last())
                    .and_then(|th| th.get("url"))
                    .and_then(|u| u.as_str())
            })
            .map(|s| s.to_string());

        let skip_segments = if let Some(vid) = Self::extract_video_id(&source_url) {
            self.fetch_sponsorblock_segments(&vid).await
        } else {
            Vec::new()
        };

        // Recuperar `http_headers` (User-Agent, Client-Context, etc.) y `content_length`
        // del formato de yt-dlp. GoogleVideo firma la URL contra estos headers; sin ellos
        // el CDN rechaza la descarga con 403.
        // Regla Convx: se descartan cabeceras `Cookie` si el stream apunta a googlevideo.com
        // porque el CDN rechaza cookies de cuenta con 403 Forbidden en URLs firmadas.
        let is_google_stream =
            stream_url.contains("googlevideo.com") || stream_url.contains("/videoplayback");
        let stream_headers: Vec<(String, String)> = val
            .get("http_headers")
            .or_else(|| entries_first.and_then(|e| e.get("http_headers")))
            .or_else(|| {
                val.get("requested_formats")
                    .and_then(|arr| arr.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|fmt| fmt.get("http_headers"))
            })
            .or_else(|| {
                val.get("formats")
                    .and_then(|arr| arr.as_array())
                    .and_then(|arr| arr.last())
                    .and_then(|fmt| fmt.get("http_headers"))
            })
            .or_else(|| {
                entries_first
                    .and_then(|e| e.get("requested_formats"))
                    .and_then(|arr| arr.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|fmt| fmt.get("http_headers"))
            })
            .or_else(|| {
                entries_first
                    .and_then(|e| e.get("formats"))
                    .and_then(|arr| arr.as_array())
                    .and_then(|arr| arr.last())
                    .and_then(|fmt| fmt.get("http_headers"))
            })
            .and_then(|h| h.as_object())
            .map(|obj| {
                obj.iter()
                    .filter(|(k, _)| !(is_google_stream && k.eq_ignore_ascii_case("Cookie")))
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string()))
                    .collect()
            })
            .unwrap_or_default();

        // Never use filesize_approx or an unrelated format as a byte range boundary.
        let exact_size = |item: &serde_json::Value| {
            item.get("filesize")
                .and_then(|v| v.as_u64())
                .or_else(|| item.get("content_length").and_then(|v| v.as_u64()))
                .filter(|n| *n > 0)
        };
        let stream_content_length = Self::extract_clen_from_url(stream_url)
            .filter(|n| *n > 0)
            .or_else(|| exact_size(&val))
            .or_else(|| entries_first.and_then(exact_size))
            .or_else(|| {
                ["requested_formats", "formats"]
                    .into_iter()
                    .filter_map(|key| val.get(key)?.as_array())
                    .flatten()
                    .find(|item| item.get("url").and_then(|v| v.as_str()) == Some(stream_url))
                    .and_then(exact_size)
            });

        let is_live = val
            .get("is_live")
            .or_else(|| entries_first.and_then(|e| e.get("is_live")))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let suggested_preset = detect_suggested_preset(&title, author.as_deref());

        Ok(TrackMetadata {
            title,
            source_url,
            stream_url: stream_url.to_string(),
            duration_secs,
            author,
            thumbnail,
            skip_segments,
            stream_headers,
            stream_content_length,
            resolved_at: Instant::now(),
            is_live,
            suggested_preset,
        })
    }

    /// Resuelve una pista individual con soporte de caché, rotación de cookies y failover automático a SoundCloud
    pub async fn resolve_single(
        &self,
        query: &str,
        custom_extractor_args: Option<&str>,
        custom_extra_args: Option<&str>,
        custom_cookies: Option<&str>,
        custom_format: Option<&str>,
    ) -> Result<TrackMetadata, String> {
        let key = shareable(
            custom_extractor_args,
            custom_extra_args,
            custom_cookies,
            custom_format,
        )
        .then(|| query.trim().to_owned());
        self.tracks
            .run(
                key,
                self.budget,
                &self.metrics,
                self.resolve_single_inner(
                    query,
                    custom_extractor_args,
                    custom_extra_args,
                    custom_cookies,
                    custom_format,
                ),
            )
            .await
    }

    async fn resolve_single_inner(
        &self,
        query: &str,
        custom_extractor_args: Option<&str>,
        custom_extra_args: Option<&str>,
        custom_cookies: Option<&str>,
        custom_format: Option<&str>,
    ) -> Result<TrackMetadata, String> {
        let query_trimmed = query.trim();

        let public = shareable(
            custom_extractor_args,
            custom_extra_args,
            custom_cookies,
            custom_format,
        );
        if public && let Some(meta) = self.cached_track(query_trimmed).await {
            return Ok(meta);
        }

        // 2. Stream directo
        if Self::is_direct_stream(query_trimmed) {
            return Ok(TrackMetadata {
                title: "Direct Stream".to_string(),
                source_url: query_trimmed.to_string(),
                stream_url: query_trimmed.to_string(),
                duration_secs: None,
                author: None,
                thumbnail: None,
                skip_segments: Vec::new(),
                stream_headers: Vec::new(),
                stream_content_length: Self::extract_clen_from_url(query_trimmed),
                resolved_at: Instant::now(),
                is_live: false,
                suggested_preset: None,
            });
        }

        // 2.2. Si es un enlace o URI de Spotify
        if let Some(spotify_entity) = Self::parse_spotify_url(query_trimmed) {
            match spotify_entity {
                SpotifyEntity::Track(ref id) => {
                    return self
                        .resolve_spotify_track(
                            id,
                            custom_extractor_args,
                            custom_extra_args,
                            custom_cookies,
                            custom_format,
                        )
                        .await;
                }
                SpotifyEntity::Playlist(ref id) => {
                    let batch = self
                        .resolve_spotify_batch(
                            "playlist",
                            id,
                            custom_extractor_args,
                            custom_extra_args,
                            custom_cookies,
                            custom_format,
                        )
                        .await?;
                    return Ok(batch.first_track);
                }
                SpotifyEntity::Album(ref id) => {
                    let batch = self
                        .resolve_spotify_batch(
                            "album",
                            id,
                            custom_extractor_args,
                            custom_extra_args,
                            custom_cookies,
                            custom_format,
                        )
                        .await?;
                    return Ok(batch.first_track);
                }
            }
        }

        // 2.5. Si no es URL directa ni prefijo especial (scsearch:, bcsearch:), resolver video con InnerTube nativo (~30ms)
        let is_direct_url =
            query_trimmed.starts_with("http://") || query_trimmed.starts_with("https://");
        let has_special_prefix =
            query_trimmed.starts_with("scsearch:") || query_trimmed.starts_with("bcsearch:");

        let resolved_target = if !is_direct_url && !has_special_prefix {
            let clean_q = query_trimmed
                .strip_prefix("ytsearch:")
                .unwrap_or(query_trimmed);
            match self.search_innertube(clean_q, 1).await {
                Ok(entries) if !entries.is_empty() => {
                    info!(
                        query = %query_trimmed,
                        resolved_url = %entries[0].url,
                        title = %entries[0].title,
                        "Query de texto resuelto nativamente a video directo con InnerTube"
                    );
                    entries[0].url.clone()
                }
                _ => query_trimmed.to_string(),
            }
        } else {
            query_trimmed.to_string()
        };

        if public
            && resolved_target != query_trimmed
            && let Some(meta) = self.cached_track(&resolved_target).await
        {
            self.store_track(query_trimmed, &meta);
            return Ok(meta);
        }

        // 3. Resolución con estrategia jerárquica de clientes (inspirada en Convx):
        // Tier 1 (Main fast client): visionos (sin cookies, entrega flujos directos Opus/AAC sin SABR ni PO-token en ~2s)
        // Tier 2 (Fallback clients): android_vr, ios, tv_simply, web_music, android, tv, web (anónimos)
        // Tier 3 (Pool de cookies): si fallan los clientes anónimos y existen cookies disponibles
        let primary_result = if let Some(c) = custom_cookies {
            self.run_single_track_cmd(
                &resolved_target,
                custom_extractor_args,
                custom_extra_args,
                Some(c),
                custom_format,
            )
            .await
        } else if custom_extractor_args.is_some() || std::env::var("YTDLP_PLAYER_CLIENTS").is_ok() {
            // Si el llamador especificó extractor_args o el operador definió YTDLP_PLAYER_CLIENTS en env, respetarlo directamente
            self.run_single_track_cmd(
                &resolved_target,
                custom_extractor_args,
                custom_extra_args,
                None,
                custom_format,
            )
            .await
        } else {
            // Tier 1: visionos rápido anónimo
            let primary_client_args =
                format!("youtube:player_client={}", Self::CONVX_PRIMARY_CLIENT);
            let mut attempt = self
                .run_single_track_cmd(
                    &resolved_target,
                    Some(&primary_client_args),
                    custom_extra_args,
                    None,
                    custom_format,
                )
                .await;

            if let Ok(ref meta) = attempt
                && !Self::validate_stream_url(
                    &self.http_client,
                    &meta.stream_url,
                    &meta.stream_headers,
                )
                .await
            {
                warn!(title = %meta.title, "Stream visionos no superó validación CDN (403/inactivo); activando fallback jerárquico Convx...");
                attempt = Err("Validación CDN falló para cliente visionos".to_string());
            }

            // Tier 2: Clientes fallback de Convx (android_vr, ios, tv_simply, web_music, android, tv, web)
            if attempt.is_err() {
                warn!(query = %resolved_target, "Tier 1 (visionos) no disponible o bloqueado; intentando clientes fallback Convx...");
                let fallback_client_args =
                    format!("youtube:player_client={}", Self::CONVX_FALLBACK_CLIENTS);
                attempt = self
                    .run_single_track_cmd(
                        &resolved_target,
                        Some(&fallback_client_args),
                        custom_extra_args,
                        None,
                        custom_format,
                    )
                    .await;

                if let Ok(ref meta) = attempt
                    && !Self::validate_stream_url(
                        &self.http_client,
                        &meta.stream_url,
                        &meta.stream_headers,
                    )
                    .await
                {
                    warn!(title = %meta.title, "Stream fallback Convx no superó validación CDN");
                    attempt = Err("Validación CDN falló para clientes fallback Convx".to_string());
                }
            }

            // Tier 3: Si fallaron los clientes anónimos (ej. video privado/restringido con cuenta) y hay cookies en el pool
            if attempt.is_err() {
                let cookie_pool = self.get_available_cookie_pool().await;
                if !cookie_pool.is_empty() {
                    warn!(query = %resolved_target, "Clientes anónimos Convx fallaron; probando pool de cookies multi-cuenta...");
                    let total = cookie_pool.len();
                    let start_idx =
                        self.cookie_rotation_index.fetch_add(1, Ordering::Relaxed) % total;
                    for i in 0..total {
                        let idx = (start_idx + i) % total;
                        let cookie_file = &cookie_pool[idx];
                        match self
                            .run_single_track_cmd(
                                &resolved_target,
                                custom_extractor_args,
                                custom_extra_args,
                                Some(cookie_file),
                                custom_format,
                            )
                            .await
                        {
                            Ok(meta) => {
                                if Self::validate_stream_url(
                                    &self.http_client,
                                    &meta.stream_url,
                                    &meta.stream_headers,
                                )
                                .await
                                {
                                    // Authenticated results must never reach the persistent cache.
                                    return Ok(meta);
                                }
                            }
                            Err(e) => {
                                warn!(cookie_file = %cookie_file, error = %e, "Cookie del pool falló para pista");
                            }
                        }
                    }
                }
            }

            attempt
        };

        match primary_result {
            Ok(meta) => {
                if public {
                    self.store_track(query_trimmed, &meta);
                    if resolved_target != query_trimmed {
                        self.store_track(&resolved_target, &meta);
                    }
                }
                Ok(meta)
            }
            Err(e) => {
                // Cascading failover: Si no es una URL directa (o es búsqueda) y falló en YouTube, intentar SoundCloud
                let is_url =
                    query_trimmed.starts_with("http://") || query_trimmed.starts_with("https://");
                let has_other_prefix = query_trimmed.starts_with("scsearch:")
                    || query_trimmed.starts_with("bcsearch:");

                if !is_url && !has_other_prefix {
                    let clean_query = query_trimmed
                        .strip_prefix("ytsearch:")
                        .unwrap_or(query_trimmed);
                    let sc_query = format!("scsearch:{}", clean_query);
                    warn!(
                        yt_error = %e,
                        sc_query = %sc_query,
                        "YouTube falló o fue bloqueado; ejecutando failover automático a SoundCloud..."
                    );

                    match self
                        .run_single_track_cmd(
                            &sc_query,
                            custom_extractor_args,
                            custom_extra_args,
                            None,
                            custom_format,
                        )
                        .await
                    {
                        Ok(sc_meta) => {
                            info!(title = %sc_meta.title, "Pista resuelta exitosamente mediante failover de SoundCloud");
                            if public {
                                self.store_track(query_trimmed, &sc_meta);
                            }
                            return Ok(sc_meta);
                        }
                        Err(sc_err) => {
                            warn!(sc_error = %sc_err, "Failover a SoundCloud también falló");
                        }
                    }
                }

                Err(e)
            }
        }
    }

    /// Resuelve la lista plana de una playlist / mix con límite opcional y rotación de cookies
    pub async fn resolve_flat_playlist_with_limit(
        &self,
        query: &str,
        custom_extractor_args: Option<&str>,
        custom_extra_args: Option<&str>,
        custom_cookies: Option<&str>,
        max_items: Option<usize>,
    ) -> Result<FlatPlaylist, String> {
        let query_trimmed = query.trim();

        if let Some(c) = custom_cookies {
            return self
                .run_flat_playlist_cmd(
                    query_trimmed,
                    custom_extractor_args,
                    custom_extra_args,
                    Some(c),
                    max_items,
                )
                .await;
        }

        let cookie_pool = self.get_available_cookie_pool().await;
        if cookie_pool.is_empty() {
            return self
                .run_flat_playlist_cmd(
                    query_trimmed,
                    custom_extractor_args,
                    custom_extra_args,
                    None,
                    max_items,
                )
                .await;
        }

        let total = cookie_pool.len();
        let start_idx = self.cookie_rotation_index.fetch_add(1, Ordering::Relaxed) % total;
        let mut last_err = String::new();

        for i in 0..total {
            let idx = (start_idx + i) % total;
            let cookie_file = &cookie_pool[idx];
            match self
                .run_flat_playlist_cmd(
                    query_trimmed,
                    custom_extractor_args,
                    custom_extra_args,
                    Some(cookie_file),
                    max_items,
                )
                .await
            {
                Ok(playlist) => return Ok(playlist),
                Err(e) => {
                    warn!(cookie_file = %cookie_file, error = %e, "Cookie falló para flat-playlist, reintentando...");
                    last_err = e;
                }
            }
        }

        warn!(
            last_err = %last_err,
            "Todas las cookies del pool fallaron para flat-playlist; intentando fallback sin cookies..."
        );
        self.run_flat_playlist_cmd(
            query_trimmed,
            custom_extractor_args,
            custom_extra_args,
            None,
            max_items,
        )
        .await
    }

    /// Resuelve la lista plana de una playlist / mix con rotación de cookies
    #[allow(dead_code)]
    pub async fn resolve_flat_playlist(
        &self,
        query: &str,
        custom_extractor_args: Option<&str>,
        custom_extra_args: Option<&str>,
        custom_cookies: Option<&str>,
    ) -> Result<FlatPlaylist, String> {
        self.resolve_flat_playlist_with_limit(
            query,
            custom_extractor_args,
            custom_extra_args,
            custom_cookies,
            None,
        )
        .await
    }

    /// Consulta los segmentos de intro/outro no musicales (music_offtopic) en la API pública de SponsorBlock
    pub async fn fetch_sponsorblock_segments(&self, video_id: &str) -> Vec<SkipSegment> {
        let disabled = std::env::var("AXAUDIO_SPONSORBLOCK")
            .map(|v| {
                v == "0" || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("disabled")
            })
            .unwrap_or(false);
        if disabled || video_id.is_empty() {
            return Vec::new();
        }

        let url = format!(
            "https://sponsor.ajay.app/api/skipSegments?videoID={}&categories=%5B%22music_offtopic%22%5D",
            video_id
        );

        let resp = match self
            .http_client
            .get(&url)
            .timeout(Duration::from_millis(800))
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => return Vec::new(),
        };

        if !resp.status().is_success() {
            return Vec::new();
        }

        let val: serde_json::Value = match resp.json().await {
            Ok(v) => v,
            Err(_) => return Vec::new(),
        };

        let mut segments = Vec::new();
        if let Some(arr) = val.as_array() {
            for item in arr {
                if let Some(seg_arr) = item.get("segment").and_then(|s| s.as_array())
                    && seg_arr.len() >= 2
                    && let (Some(start), Some(end)) = (seg_arr[0].as_f64(), seg_arr[1].as_f64())
                    && end > start
                {
                    segments.push(SkipSegment { start, end });
                }
            }
        }

        if !segments.is_empty() {
            info!(
                video_id = %video_id,
                segments = segments.len(),
                "SponsorBlock: segmentos no musicales identificados para auto-skip"
            );
        }

        segments
    }

    /// Descarga y parsea el embed SSR público de Spotify (open.spotify.com/embed/{type}/{id})
    /// extrayendo el JSON estructurado de __NEXT_DATA__ sin necesidad de API keys (~40ms)
    async fn fetch_spotify_embed(
        &self,
        entity_type: &str,
        entity_id: &str,
    ) -> Result<serde_json::Value, String> {
        let embed_url = format!(
            "https://open.spotify.com/embed/{}/{}",
            entity_type, entity_id
        );
        let resp = self
            .http_client
            .get(&embed_url)
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0.0.0 Safari/537.36",
            )
            .timeout(Duration::from_secs(6))
            .send()
            .await
            .map_err(|e| format!("Error conectando a Spotify embed: {}", e))?;

        if !resp.status().is_success() {
            return Err(format!(
                "Spotify embed devolvió status HTTP {}",
                resp.status()
            ));
        }

        let html = resp
            .text()
            .await
            .map_err(|e| format!("Error leyendo HTML de Spotify embed: {}", e))?;

        let start_pos = if let Some(p) = html.find("id=\"__NEXT_DATA__\"") {
            let after_id = &html[p..];
            let tag_close = after_id
                .find('>')
                .ok_or_else(|| "Cierre de tag __NEXT_DATA__ no encontrado".to_string())?;
            p + tag_close + 1
        } else {
            return Err("No se encontró etiqueta __NEXT_DATA__ en el embed de Spotify".to_string());
        };

        let end_pos = html[start_pos..]
            .find("</script>")
            .map(|p| start_pos + p)
            .ok_or_else(|| {
                "Cierre de </script> de __NEXT_DATA__ no encontrado en Spotify".to_string()
            })?;

        let json_text = html[start_pos..end_pos].trim();
        let val: serde_json::Value = serde_json::from_str(json_text)
            .map_err(|e| format!("Error decodificando __NEXT_DATA__ de Spotify: {}", e))?;

        Ok(val)
    }

    /// Resuelve una pista individual de Spotify asociándola a YouTube mediante InnerTube nativo
    pub async fn resolve_spotify_track(
        &self,
        track_id: &str,
        custom_extractor_args: Option<&str>,
        custom_extra_args: Option<&str>,
        custom_cookies: Option<&str>,
        custom_format: Option<&str>,
    ) -> Result<TrackMetadata, String> {
        let data = self.fetch_spotify_embed("track", track_id).await?;
        let entity = data
            .pointer("/props/pageProps/state/data/entity")
            .ok_or_else(|| {
                "Estructura de entidad no encontrada en embed de Spotify track".to_string()
            })?;

        let title = entity
            .get("name")
            .or_else(|| entity.get("title"))
            .and_then(|t| t.as_str())
            .unwrap_or("Pista de Spotify")
            .to_string();

        let artists = entity
            .get("artists")
            .and_then(|arr| arr.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| a.get("name").and_then(|n| n.as_str()))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();

        let thumbnail = entity
            .pointer("/visualIdentity/image")
            .and_then(|arr| arr.as_array())
            .and_then(|arr| arr.last())
            .and_then(|img| img.get("url"))
            .and_then(|u| u.as_str())
            .map(|s| s.to_string());

        let search_query = if !artists.is_empty() {
            format!("{} - {}", artists, title)
        } else {
            title.clone()
        };

        info!(
            title = %title,
            artists = %artists,
            search = %search_query,
            "Pista de Spotify extraída de embed; asociando a YouTube mediante InnerTube..."
        );

        let yt_query = match self.search_innertube(&search_query, 1).await {
            Ok(entries) if !entries.is_empty() => entries[0].url.clone(),
            _ => format!("ytsearch:{}", search_query),
        };

        let mut meta = Box::pin(self.resolve_single(
            &yt_query,
            custom_extractor_args,
            custom_extra_args,
            custom_cookies,
            custom_format,
        ))
        .await?;

        if !artists.is_empty() && meta.author.is_none() {
            meta.author = Some(artists);
        }
        if thumbnail.is_some() && meta.thumbnail.is_none() {
            meta.thumbnail = thumbnail;
        }

        Ok(meta)
    }

    /// Resuelve un álbum o playlist de Spotify como batch: pista 1 inmediata (Fast Start) + restantes en cola
    pub async fn resolve_spotify_batch(
        &self,
        entity_type: &str,
        entity_id: &str,
        custom_extractor_args: Option<&str>,
        custom_extra_args: Option<&str>,
        custom_cookies: Option<&str>,
        custom_format: Option<&str>,
    ) -> Result<ResolvedPlaylistBatch, String> {
        let data = self.fetch_spotify_embed(entity_type, entity_id).await?;
        let entity = data
            .pointer("/props/pageProps/state/data/entity")
            .ok_or_else(|| {
                "Estructura de entidad no encontrada en embed de Spotify playlist/album".to_string()
            })?;

        let playlist_title = entity
            .get("name")
            .or_else(|| entity.get("title"))
            .and_then(|t| t.as_str())
            .unwrap_or(if entity_type == "album" {
                "Álbum de Spotify"
            } else {
                "Playlist de Spotify"
            })
            .to_string();

        let track_list = entity
            .get("trackList")
            .and_then(|t| t.as_array())
            .ok_or_else(|| {
                "No se encontró lista de canciones (trackList) en Spotify embed".to_string()
            })?;

        if track_list.is_empty() {
            return Err("La playlist/álbum de Spotify no contiene canciones".to_string());
        }

        let mut entries = Vec::new();
        for item in track_list {
            let item_title = item
                .get("title")
                .and_then(|t| t.as_str())
                .unwrap_or("Pista de Spotify")
                .to_string();

            let artist = item
                .get("subtitle")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();

            let duration_secs = item
                .get("duration")
                .and_then(|d| d.as_u64())
                .map(|ms| ms / 1000);

            let search_term = if !artist.is_empty() {
                format!("{} - {}", artist, item_title)
            } else {
                item_title.clone()
            };

            entries.push(FlatPlaylistItem {
                title: item_title,
                url: format!("ytsearch:{}", search_term),
                duration_secs,
                author: if !artist.is_empty() {
                    Some(artist)
                } else {
                    None
                },
                thumbnail: None,
            });
        }

        let total_tracks_count = entries.len();
        let first_entry = entries.remove(0);

        info!(
            playlist = %playlist_title,
            total = total_tracks_count,
            first = %first_entry.title,
            "Playlist/álbum de Spotify extraído de embed; resolviendo primera pista con Fast Start..."
        );

        let first_track = Box::pin(self.resolve_single(
            &first_entry.url,
            custom_extractor_args,
            custom_extra_args,
            custom_cookies,
            custom_format,
        ))
        .await?;

        Ok(ResolvedPlaylistBatch {
            first_track,
            is_playlist: true,
            playlist_title: Some(playlist_title),
            total_tracks_count,
            remaining_entries: entries,
        })
    }

    /// Búsqueda nativa ultrarrápida (~30-50ms) usando la API directa de YouTube InnerTube sin Python/yt-dlp
    pub async fn search_innertube(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<FlatPlaylistItem>, String> {
        let endpoint = "https://www.youtube.com/youtubei/v1/search?prettyPrint=false";
        let body = serde_json::json!({
            "context": {
                "client": {
                    "clientName": "WEB",
                    "clientVersion": "2.20240101.00.00",
                    "hl": "es",
                    "gl": "US",
                    "utcOffsetMinutes": 0
                }
            },
            "query": query
        });

        let body_str = serde_json::to_string(&body).unwrap_or_default();
        let response = self
            .http_client
            .post(endpoint)
            .header("Content-Type", "application/json")
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
            )
            .header("X-YouTube-Client-Name", "1")
            .header("X-YouTube-Client-Version", "2.20240101.00.00")
            .body(body_str)
            .send()
            .await
            .map_err(|e| format!("Error de conexión con InnerTube: {}", e))?;

        if !response.status().is_success() {
            return Err(format!(
                "InnerTube devolvió status HTTP {}",
                response.status()
            ));
        }

        let resp_text = response
            .text()
            .await
            .map_err(|e| format!("Error leyendo texto de respuesta de InnerTube: {}", e))?;

        let json_data: serde_json::Value = serde_json::from_str(&resp_text)
            .map_err(|e| format!("Error decodificando respuesta JSON de InnerTube: {}", e))?;

        let mut results = Vec::new();
        let target_limit = limit.clamp(1, 50);

        // contents -> twoColumnSearchResultsRenderer -> primaryContents -> sectionListRenderer -> contents
        let section_list = json_data
            .pointer("/contents/twoColumnSearchResultsRenderer/primaryContents/sectionListRenderer/contents")
            .and_then(|c| c.as_array());

        if let Some(sections) = section_list {
            for section in sections {
                let items = section
                    .pointer("/itemSectionRenderer/contents")
                    .and_then(|c| c.as_array());

                if let Some(items) = items {
                    for item in items {
                        if let Some(video) = item.get("videoRenderer") {
                            let video_id = video.get("videoId").and_then(|v| v.as_str());
                            if let Some(id) = video_id {
                                let title = video
                                    .pointer("/title/runs/0/text")
                                    .or_else(|| video.pointer("/title/simpleText"))
                                    .and_then(|t| t.as_str())
                                    .unwrap_or("Pista Desconocida")
                                    .to_string();

                                let duration_secs = video
                                    .pointer("/lengthText/simpleText")
                                    .or_else(|| video.pointer("/lengthText/runs/0/text"))
                                    .and_then(|s| s.as_str())
                                    .and_then(parse_duration_string);

                                let author = video
                                    .pointer("/ownerText/runs/0/text")
                                    .or_else(|| video.pointer("/shortBylineText/runs/0/text"))
                                    .and_then(|a| a.as_str())
                                    .map(|s| s.to_string());

                                let thumbnail = video
                                    .pointer("/thumbnail/thumbnails")
                                    .and_then(|t| t.as_array())
                                    .and_then(|arr| arr.last())
                                    .and_then(|t| t.get("url"))
                                    .and_then(|u| u.as_str())
                                    .map(|s| s.to_string());

                                results.push(FlatPlaylistItem {
                                    title,
                                    url: format!("https://www.youtube.com/watch?v={}", id),
                                    duration_secs,
                                    author,
                                    thumbnail,
                                });

                                if results.len() >= target_limit {
                                    return Ok(results);
                                }
                            }
                        }
                    }
                }
            }
        }

        Ok(results)
    }

    /// Extrae de forma limpia el ID de un video de YouTube a partir de una URL o cadena cruda
    pub fn extract_video_id(input: &str) -> Option<String> {
        let trimmed = input.trim();
        if trimmed.len() == 11
            && trimmed
                .chars()
                .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
        {
            return Some(trimmed.to_string());
        }

        if let Some(pos) = trimmed.find("watch?v=") {
            let after = &trimmed[pos + 8..];
            let id = after.split('&').next().unwrap_or(after);
            if id.len() == 11 {
                return Some(id.to_string());
            }
        }

        if let Some(pos) = trimmed.find("youtu.be/") {
            let after = &trimmed[pos + 9..];
            let id = after
                .split('?')
                .next()
                .and_then(|s| s.split('&').next())
                .unwrap_or(after);
            if id.len() == 11 {
                return Some(id.to_string());
            }
        }

        None
    }

    /// Obtiene recomendaciones afines tipo radio de YouTube Music mediante InnerTube (~35ms)
    /// con fallback automático al cliente WEB si YouTube Music no retorna recomendaciones.
    pub async fn related_innertube(
        &self,
        video_or_url: &str,
        limit: usize,
    ) -> Result<Vec<FlatPlaylistItem>, String> {
        let clean_id =
            Self::extract_video_id(video_or_url).unwrap_or_else(|| video_or_url.trim().to_string());

        if clean_id.is_empty() {
            return Err("Identificador de video inválido para related_innertube".to_string());
        }

        // 1. Comprobar caché en memoria (TTL de 20 minutos)
        if let Some(entry) = self.related_cache.get(&clean_id) {
            let (ref items, ts) = *entry;
            if ts.elapsed() < Duration::from_secs(1200) && !items.is_empty() {
                return Ok(items.iter().take(limit).cloned().collect());
            }
        }

        let target_limit = limit.clamp(1, 50);

        // 2. Intentar primero con el cliente de YouTube Music (WEB_REMIX + RDAMVM)
        match self.fetch_related_music(&clean_id, target_limit).await {
            Ok(items) if !items.is_empty() => {
                self.bounded_insert(&self.related_cache, clean_id, items.clone(), Instant::now());
                return Ok(items);
            }
            Ok(_) => {
                // Si WEB_REMIX retornó 0 items, continuar al fallback WEB
            }
            Err(e) => {
                warn!(video_id = %clean_id, error = %e, "Fallo en YouTube Music InnerTube, intentando fallback WEB");
            }
        }

        // 3. Fallback al cliente estándar de YouTube (WEB)
        let fallback_items = self.fetch_related_web(&clean_id, target_limit).await?;
        if !fallback_items.is_empty() {
            self.bounded_insert(
                &self.related_cache,
                clean_id,
                fallback_items.clone(),
                Instant::now(),
            );
        }

        Ok(fallback_items)
    }

    /// Petición directa a YouTube Music InnerTube (/youtubei/v1/next con cliente WEB_REMIX y playlistId RDAMVM)
    async fn fetch_related_music(
        &self,
        clean_id: &str,
        target_limit: usize,
    ) -> Result<Vec<FlatPlaylistItem>, String> {
        let endpoint = "https://music.youtube.com/youtubei/v1/next?prettyPrint=false";
        let body = serde_json::json!({
            "context": {
                "client": {
                    "clientName": "WEB_REMIX",
                    "clientVersion": "1.20240101.01.00",
                    "hl": "es",
                    "gl": "US",
                    "utcOffsetMinutes": 0
                }
            },
            "videoId": clean_id,
            "playlistId": format!("RDAMVM{}", clean_id)
        });

        let body_str = serde_json::to_string(&body).unwrap_or_default();
        let response = self
            .http_client
            .post(endpoint)
            .header("Content-Type", "application/json")
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
            )
            .header("X-YouTube-Client-Name", "67")
            .header("X-YouTube-Client-Version", "1.20240101.01.00")
            .header("Referer", "https://music.youtube.com/")
            .body(body_str)
            .send()
            .await
            .map_err(|e| format!("Error conectando a YouTube Music InnerTube: {}", e))?;

        if !response.status().is_success() {
            return Err(format!(
                "InnerTube Radio devolvió status HTTP {}",
                response.status()
            ));
        }

        let resp_text = response
            .text()
            .await
            .map_err(|e| format!("Error leyendo respuesta de YouTube Music InnerTube: {}", e))?;

        let json_data: serde_json::Value = serde_json::from_str(&resp_text)
            .map_err(|e| format!("Error decodificando JSON de YouTube Music InnerTube: {}", e))?;

        let mut results = Vec::new();

        let panel_contents = json_data
            .pointer("/contents/singleColumnMusicWatchNextResultsRenderer/tabbedRenderer/watchNextTabbedResultsRenderer/tabs/0/tabRenderer/content/musicQueueRenderer/content/playlistPanelRenderer/contents")
            .and_then(|c| c.as_array());

        if let Some(items) = panel_contents {
            for item in items {
                if let Some(video) = item.get("playlistPanelVideoRenderer") {
                    let next_id = video.get("videoId").and_then(|v| v.as_str());

                    if let Some(id) = next_id {
                        if id == clean_id {
                            continue;
                        }

                        let title = video
                            .pointer("/title/runs/0/text")
                            .or_else(|| video.pointer("/title/simpleText"))
                            .and_then(|t| t.as_str())
                            .unwrap_or("Pista Desconocida")
                            .to_string();

                        let duration_secs = video
                            .pointer("/lengthText/runs/0/text")
                            .or_else(|| video.pointer("/lengthText/simpleText"))
                            .and_then(|s| s.as_str())
                            .and_then(parse_duration_string);

                        if let Some(dur) = duration_secs
                            && (!(45..=1200).contains(&dur))
                        {
                            continue;
                        }

                        let author = video
                            .pointer("/longBylineText/runs/0/text")
                            .or_else(|| video.pointer("/shortBylineText/runs/0/text"))
                            .and_then(|a| a.as_str())
                            .map(|s| s.to_string());

                        let thumbnail = video
                            .pointer("/thumbnail/thumbnails")
                            .and_then(|t| t.as_array())
                            .and_then(|arr| arr.last())
                            .and_then(|t| t.get("url"))
                            .and_then(|u| u.as_str())
                            .map(|s| s.to_string());

                        results.push(FlatPlaylistItem {
                            title,
                            url: format!("https://www.youtube.com/watch?v={}", id),
                            duration_secs,
                            author,
                            thumbnail,
                        });

                        if results.len() >= target_limit {
                            break;
                        }
                    }
                }
            }
        }

        Ok(results)
    }

    /// Fallback a YouTube WEB tradicional (/youtubei/v1/next con cliente WEB)
    async fn fetch_related_web(
        &self,
        clean_id: &str,
        target_limit: usize,
    ) -> Result<Vec<FlatPlaylistItem>, String> {
        let endpoint = "https://www.youtube.com/youtubei/v1/next?prettyPrint=false";
        let body = serde_json::json!({
            "context": {
                "client": {
                    "clientName": "WEB",
                    "clientVersion": "2.20240101.00.00",
                    "hl": "es",
                    "gl": "US",
                    "utcOffsetMinutes": 0
                }
            },
            "videoId": clean_id
        });

        let body_str = serde_json::to_string(&body).unwrap_or_default();
        let response = self
            .http_client
            .post(endpoint)
            .header("Content-Type", "application/json")
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
            )
            .body(body_str)
            .send()
            .await
            .map_err(|e| format!("Error conectando a YouTube WEB InnerTube: {}", e))?;

        if !response.status().is_success() {
            return Err(format!(
                "InnerTube WEB devolvió status HTTP {}",
                response.status()
            ));
        }

        let resp_text = response
            .text()
            .await
            .map_err(|e| format!("Error leyendo respuesta de YouTube WEB InnerTube: {}", e))?;

        let json_data: serde_json::Value = serde_json::from_str(&resp_text)
            .map_err(|e| format!("Error decodificando JSON de YouTube WEB InnerTube: {}", e))?;

        let mut results = Vec::new();

        let items_opt = json_data
            .pointer(
                "/contents/twoColumnWatchNextResults/secondaryResults/secondaryResults/results",
            )
            .and_then(|c| c.as_array());

        if let Some(items) = items_opt {
            for item in items {
                if let Some(video) = item.get("compactVideoRenderer") {
                    let next_id = video.get("videoId").and_then(|v| v.as_str());

                    if let Some(id) = next_id {
                        if id == clean_id {
                            continue;
                        }

                        let title = video
                            .pointer("/title/runs/0/text")
                            .or_else(|| video.pointer("/title/simpleText"))
                            .and_then(|t| t.as_str())
                            .unwrap_or("Pista Desconocida")
                            .to_string();

                        let duration_secs = video
                            .pointer("/lengthText/simpleText")
                            .or_else(|| video.pointer("/lengthText/runs/0/text"))
                            .and_then(|s| s.as_str())
                            .and_then(parse_duration_string);

                        if let Some(dur) = duration_secs
                            && (!(45..=1200).contains(&dur))
                        {
                            continue;
                        }

                        let author = video
                            .pointer("/shortBylineText/runs/0/text")
                            .or_else(|| video.pointer("/longBylineText/runs/0/text"))
                            .and_then(|a| a.as_str())
                            .map(|s| s.to_string());

                        let thumbnail = video
                            .pointer("/thumbnail/thumbnails")
                            .and_then(|t| t.as_array())
                            .and_then(|arr| arr.last())
                            .and_then(|t| t.get("url"))
                            .and_then(|u| u.as_str())
                            .map(|s| s.to_string());

                        results.push(FlatPlaylistItem {
                            title,
                            url: format!("https://www.youtube.com/watch?v={}", id),
                            duration_secs,
                            author,
                            thumbnail,
                        });

                        if results.len() >= target_limit {
                            break;
                        }
                    }
                }
            }
        }

        Ok(results)
    }

    /// Búsqueda multi-fuente ultrarrápida (~30-50ms con InnerTube) con soporte de failover YouTube -> SoundCloud
    pub async fn search(
        &self,
        query: &str,
        limit: usize,
        source: &str,
        custom_extractor_args: Option<&str>,
        custom_extra_args: Option<&str>,
        custom_cookies: Option<&str>,
    ) -> Result<(String, Vec<FlatPlaylistItem>), String> {
        let key = shareable(
            custom_extractor_args,
            custom_extra_args,
            custom_cookies,
            None,
        )
        .then(|| (query.trim().to_owned(), limit, source.to_owned()));
        self.searches
            .run(
                key,
                self.budget,
                &self.metrics,
                self.search_inner(
                    query,
                    limit,
                    source,
                    custom_extractor_args,
                    custom_extra_args,
                    custom_cookies,
                ),
            )
            .await
    }

    async fn search_inner(
        &self,
        query: &str,
        limit: usize,
        source: &str,
        custom_extractor_args: Option<&str>,
        custom_extra_args: Option<&str>,
        custom_cookies: Option<&str>,
    ) -> Result<(String, Vec<FlatPlaylistItem>), String> {
        let query_trimmed = query.trim();
        let clean_query = query_trimmed
            .strip_prefix("ytsearch:")
            .or_else(|| query_trimmed.strip_prefix("scsearch:"))
            .unwrap_or(query_trimmed);

        let capped_limit = limit.clamp(1, 25);

        match source {
            "soundcloud" => {
                let sc_query = format!("scsearch{}:{}", capped_limit, clean_query);
                let flat = self
                    .run_flat_playlist_cmd(
                        &sc_query,
                        custom_extractor_args,
                        custom_extra_args,
                        None,
                        Some(capped_limit),
                    )
                    .await?;
                Ok(("soundcloud".to_string(), flat.entries))
            }
            "youtube" => {
                // 1. Intento nativo InnerTube (cero uso de CPU, ~30-50ms)
                if custom_cookies.is_none()
                    && custom_extractor_args.is_none()
                    && custom_extra_args.is_none()
                {
                    match self.search_innertube(clean_query, capped_limit).await {
                        Ok(entries) if !entries.is_empty() => {
                            info!(query = %clean_query, count = entries.len(), "Búsqueda en YouTube completada vía InnerTube nativo");
                            return Ok(("youtube".to_string(), entries));
                        }
                        Ok(_) | Err(_) => {
                            warn!(query = %clean_query, "InnerTube no devolvió resultados o falló; recurriendo a yt-dlp...");
                        }
                    }
                }

                // 2. Fallback a yt-dlp flat-playlist si InnerTube falló o se especificaron parámetros personalizados
                let yt_query = format!("ytsearch{}:{}", capped_limit, clean_query);
                let flat = self
                    .resolve_flat_playlist_with_limit(
                        &yt_query,
                        custom_extractor_args,
                        custom_extra_args,
                        custom_cookies,
                        Some(capped_limit),
                    )
                    .await?;
                Ok(("youtube".to_string(), flat.entries))
            }
            _ => {
                // "auto": Intentar InnerTube nativo -> yt-dlp YouTube -> SoundCloud
                if custom_cookies.is_none()
                    && custom_extractor_args.is_none()
                    && custom_extra_args.is_none()
                    && let Ok(entries) = self.search_innertube(clean_query, capped_limit).await
                    && !entries.is_empty()
                {
                    info!(query = %clean_query, count = entries.len(), "Búsqueda automática resuelta con InnerTube nativo");
                    return Ok(("youtube".to_string(), entries));
                }

                // Fallback 1: yt-dlp YouTube
                let yt_query = format!("ytsearch{}:{}", capped_limit, clean_query);
                match self
                    .resolve_flat_playlist_with_limit(
                        &yt_query,
                        custom_extractor_args,
                        custom_extra_args,
                        custom_cookies,
                        Some(capped_limit),
                    )
                    .await
                {
                    Ok(flat) if !flat.entries.is_empty() => {
                        Ok(("youtube".to_string(), flat.entries))
                    }
                    Ok(_) | Err(_) => {
                        warn!(
                            query = %clean_query,
                            "Búsqueda en YouTube (InnerTube y yt-dlp) falló o devolvió 0 resultados; ejecutando failover a SoundCloud..."
                        );
                        // Fallback 2: SoundCloud
                        let sc_query = format!("scsearch{}:{}", capped_limit, clean_query);
                        let flat = self
                            .run_flat_playlist_cmd(
                                &sc_query,
                                custom_extractor_args,
                                custom_extra_args,
                                None,
                                Some(capped_limit),
                            )
                            .await?;
                        Ok(("soundcloud".to_string(), flat.entries))
                    }
                }
            }
        }
    }

    /// Resuelve de forma ultrarrápida (Fast Start): pista 1 inmediata + lista de pendientes
    pub async fn resolve_playlist_batch(
        &self,
        query: &str,
        custom_extractor_args: Option<&str>,
        custom_extra_args: Option<&str>,
        custom_cookies: Option<&str>,
        custom_format: Option<&str>,
        limit: Option<usize>,
    ) -> Result<ResolvedPlaylistBatch, String> {
        let key = shareable(
            custom_extractor_args,
            custom_extra_args,
            custom_cookies,
            custom_format,
        )
        .then(|| (query.trim().to_owned(), limit));
        self.batches
            .run(
                key,
                self.budget,
                &self.metrics,
                self.resolve_playlist_batch_inner(
                    query,
                    custom_extractor_args,
                    custom_extra_args,
                    custom_cookies,
                    custom_format,
                    limit,
                ),
            )
            .await
    }

    async fn resolve_playlist_batch_inner(
        &self,
        query: &str,
        custom_extractor_args: Option<&str>,
        custom_extra_args: Option<&str>,
        custom_cookies: Option<&str>,
        custom_format: Option<&str>,
        limit: Option<usize>,
    ) -> Result<ResolvedPlaylistBatch, String> {
        let query_trimmed = query.trim();

        // 1. Stream directo
        if Self::is_direct_stream(query_trimmed) {
            let meta = TrackMetadata {
                title: "Direct Stream".to_string(),
                source_url: query_trimmed.to_string(),
                stream_url: query_trimmed.to_string(),
                duration_secs: None,
                author: None,
                thumbnail: None,
                skip_segments: Vec::new(),
                stream_headers: Vec::new(),
                stream_content_length: Self::extract_clen_from_url(query_trimmed),
                resolved_at: Instant::now(),
                is_live: false,
                suggested_preset: None,
            };
            return Ok(ResolvedPlaylistBatch {
                first_track: meta,
                is_playlist: false,
                playlist_title: None,
                total_tracks_count: 1,
                remaining_entries: vec![],
            });
        }

        // 1.5. Si es un enlace o URI de Spotify
        if let Some(spotify_entity) = Self::parse_spotify_url(query_trimmed) {
            match spotify_entity {
                SpotifyEntity::Track(ref id) => {
                    let first_track = self
                        .resolve_spotify_track(
                            id,
                            custom_extractor_args,
                            custom_extra_args,
                            custom_cookies,
                            custom_format,
                        )
                        .await?;
                    return Ok(ResolvedPlaylistBatch {
                        first_track,
                        is_playlist: false,
                        playlist_title: None,
                        total_tracks_count: 1,
                        remaining_entries: vec![],
                    });
                }
                SpotifyEntity::Playlist(ref id) => {
                    return self
                        .resolve_spotify_batch(
                            "playlist",
                            id,
                            custom_extractor_args,
                            custom_extra_args,
                            custom_cookies,
                            custom_format,
                        )
                        .await;
                }
                SpotifyEntity::Album(ref id) => {
                    return self
                        .resolve_spotify_batch(
                            "album",
                            id,
                            custom_extractor_args,
                            custom_extra_args,
                            custom_cookies,
                            custom_format,
                        )
                        .await;
                }
            }
        }

        let is_playlist = Self::is_playlist_url(query_trimmed);

        if !is_playlist {
            let first_track = self
                .resolve_single(
                    query_trimmed,
                    custom_extractor_args,
                    custom_extra_args,
                    custom_cookies,
                    custom_format,
                )
                .await?;
            return Ok(ResolvedPlaylistBatch {
                first_track,
                is_playlist: false,
                playlist_title: None,
                total_tracks_count: 1,
                remaining_entries: vec![],
            });
        }

        // 2. Es un enlace de Mix o Playlist:
        // Si el enlace ya contiene un video ID específico (ej. watch?v=XYZ&list=RDXYZ),
        // ambas operaciones comparten el presupuesto de la petición.
        if let Some(first_video_url) = Self::extract_video_url(query_trimmed) {
            info!(v_url = %first_video_url, "Extrayendo primera pista y lista plana de forma secuencial y controlada...");
            let first_track = self
                .resolve_single(
                    &first_video_url,
                    custom_extractor_args,
                    custom_extra_args,
                    custom_cookies,
                    custom_format,
                )
                .await?;
            let flat_playlist = self
                .resolve_flat_playlist_with_limit(
                    query_trimmed,
                    custom_extractor_args,
                    custom_extra_args,
                    custom_cookies,
                    limit,
                )
                .await?;

            let mut remaining = flat_playlist.entries;
            // Remover la primera canción de los pendientes para no duplicar
            remaining.retain(|e| {
                e.url != first_track.source_url && !first_track.source_url.contains(&e.url)
            });

            let total_count = remaining.len() + 1;
            info!(
                first = %first_track.title,
                playlist = %flat_playlist.title,
                total = total_count,
                "Extracción de playlist completada"
            );

            return Ok(ResolvedPlaylistBatch {
                first_track,
                is_playlist: true,
                playlist_title: Some(flat_playlist.title),
                total_tracks_count: total_count,
                remaining_entries: remaining,
            });
        }

        // 3. Playlist pura sin video específico (ej. playlist?list=PL...)
        info!(query = %query_trimmed, "Extrayendo flat-playlist de lista pura...");
        let mut flat_playlist = self
            .resolve_flat_playlist_with_limit(
                query_trimmed,
                custom_extractor_args,
                custom_extra_args,
                custom_cookies,
                limit,
            )
            .await?;

        if flat_playlist.entries.is_empty() {
            return Err("La playlist no contiene pistas reproducibles".to_string());
        }

        let first_entry = flat_playlist.entries.remove(0);
        let first_track = self
            .resolve_single(
                &first_entry.url,
                custom_extractor_args,
                custom_extra_args,
                custom_cookies,
                custom_format,
            )
            .await?;

        let total_count = flat_playlist.entries.len() + 1;
        Ok(ResolvedPlaylistBatch {
            first_track,
            is_playlist: true,
            playlist_title: Some(flat_playlist.title),
            total_tracks_count: total_count,
            remaining_entries: flat_playlist.entries,
        })
    }

    /// Resuelve una única pista (compatible con /v1/tracks/resolve)
    pub async fn resolve(
        &self,
        query: &str,
        custom_extractor_args: Option<&str>,
        custom_extra_args: Option<&str>,
        custom_cookies: Option<&str>,
        custom_format: Option<&str>,
    ) -> Result<TrackMetadata, String> {
        self.resolve_single(
            query,
            custom_extractor_args,
            custom_extra_args,
            custom_cookies,
            custom_format,
        )
        .await
    }
}

impl Default for SourceResolver {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_url_expiration_detection() {
        let now_ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        // 1. URL que expira en 6 horas (21600s) -> no expirada
        let fresh_meta = TrackMetadata {
            title: "Test".to_string(),
            source_url: "https://youtube.com/watch?v=123".to_string(),
            stream_url: format!(
                "https://rr1.googlevideo.com/videoplayback?expire={}&id=123",
                now_ts + 21600
            ),
            duration_secs: Some(180),
            author: None,
            thumbnail: None,
            skip_segments: vec![],
            stream_headers: vec![],
            stream_content_length: None,
            resolved_at: Instant::now(),
            is_live: false,
            suggested_preset: None,
        };
        assert!(!fresh_meta.is_url_expired_or_expiring());

        // 2. URL que ya expiró (hace 100 segundos) -> expirada
        let expired_meta = TrackMetadata {
            title: "Test Expired".to_string(),
            source_url: "https://youtube.com/watch?v=123".to_string(),
            stream_url: format!(
                "https://rr1.googlevideo.com/videoplayback?expire={}&id=123",
                now_ts - 100
            ),
            duration_secs: Some(180),
            author: None,
            thumbnail: None,
            skip_segments: vec![],
            stream_headers: vec![],
            stream_content_length: None,
            resolved_at: Instant::now(),
            is_live: false,
            suggested_preset: None,
        };
        assert!(expired_meta.is_url_expired_or_expiring());

        // 3. URL a punto de expirar (en 300 segundos, < 10 mins) -> expirando
        let expiring_meta = TrackMetadata {
            title: "Test Expiring Soon".to_string(),
            source_url: "https://youtube.com/watch?v=123".to_string(),
            stream_url: format!(
                "https://rr1.googlevideo.com/videoplayback?expire={}&id=123",
                now_ts + 300
            ),
            duration_secs: Some(180),
            author: None,
            thumbnail: None,
            skip_segments: vec![],
            stream_headers: vec![],
            stream_content_length: None,
            resolved_at: Instant::now(),
            is_live: false,
            suggested_preset: None,
        };
        assert!(expiring_meta.is_url_expired_or_expiring());
    }

    #[test]
    fn test_detect_suggested_preset() {
        assert_eq!(
            detect_suggested_preset("Phonk Mega Bass Boost 2024", None),
            Some("bass_boost".to_string())
        );
        assert_eq!(
            detect_suggested_preset("Rockefeller Street", Some("Nightcore")),
            Some("nightcore".to_string())
        );
        assert_eq!(
            detect_suggested_preset("Coffee Shop Chill Lofi Beats to Sleep", None),
            Some("lofi".to_string())
        );
        assert_eq!(
            detect_suggested_preset("Interstellar Theme Orchestral Soundtrack", None),
            Some("cinema_3d".to_string())
        );
        assert_eq!(
            detect_suggested_preset("Tech Talk Weekly Podcast Episode 10", None),
            Some("vocal_clarity".to_string())
        );
        assert_eq!(
            detect_suggested_preset("Normal Song Title", Some("Normal Artist")),
            None
        );
    }

    #[test]
    fn test_extract_clen_from_url() {
        let url_plain = "https://rr1---sn-0opoxu-gxml.googlevideo.com/videoplayback?expire=1793253790&clen=66504297&dur=3695.701";
        assert_eq!(
            SourceResolver::extract_clen_from_url(url_plain),
            Some(66504297)
        );

        let url_encoded = "https://rr1---sn.googlevideo.com/videoplayback?expire=1793253790&clen%3D260101051&dur=120";
        assert_eq!(
            SourceResolver::extract_clen_from_url(url_encoded),
            Some(260101051)
        );

        let url_no_clen = "https://example.com/audio.mp3";
        assert_eq!(SourceResolver::extract_clen_from_url(url_no_clen), None);
    }

    #[tokio::test]
    async fn rejected_cached_stream_falls_back_to_direct_source() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/audio.mp3", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let router = axum::Router::new().route(
                "/audio.mp3",
                axum::routing::get(|| async { axum::http::StatusCode::FORBIDDEN }),
            );
            axum::serve(listener, router).await.unwrap();
        });
        let resolver = SourceResolver::new();
        let mut meta = resolver
            .resolve_single(&url, None, None, None, None)
            .await
            .unwrap();
        meta.title = "stale".into();
        resolver.cache.insert(url.clone(), (meta, Instant::now()));
        let fresh = resolver
            .resolve_single(&url, None, None, None, None)
            .await
            .unwrap();
        assert_eq!(fresh.title, "Direct Stream");
        assert!(!resolver.cache.contains_key(&url));
        server.abort();
    }

    #[test]
    fn test_resolver_disk_cache_roundtrip() {
        let temp_dir = std::env::temp_dir();
        let cache_file = temp_dir.join(format!("axaudio_test_cache_{}.json", std::process::id()));

        let resolver = SourceResolver::new();
        let test_meta = TrackMetadata {
            title: "Test Cached Song".to_string(),
            source_url: "https://youtube.com/watch?v=cached123".to_string(),
            stream_url: "https://example.com/stream.mp3".to_string(),
            duration_secs: Some(240),
            author: Some("Artist".to_string()),
            thumbnail: None,
            skip_segments: vec![],
            stream_headers: vec![],
            stream_content_length: Some(1234567),
            resolved_at: Instant::now(),
            is_live: false,
            suggested_preset: None,
        };

        resolver.cache.insert(
            "https://youtube.com/watch?v=cached123".to_string(),
            (test_meta.clone(), Instant::now()),
        );
        resolver.persist_cache_to_disk(&cache_file).unwrap();

        assert!(cache_file.exists());

        let loaded = SourceResolver::load_cache_from_disk(&cache_file, resolver.capacity);
        assert_eq!(loaded.len(), 1);
        let entry = loaded.get("https://youtube.com/watch?v=cached123").unwrap();
        assert_eq!(entry.0.title, "Test Cached Song");
        assert_eq!(entry.0.stream_content_length, Some(1234567));

        let _ = std::fs::remove_file(cache_file);
    }

    #[tokio::test]
    async fn test_convx_clients_and_non_http_validation() {
        assert!(SourceResolver::CONVX_DEFAULT_CLIENTS.contains("visionos"));
        assert!(SourceResolver::CONVX_DEFAULT_CLIENTS.contains("android_vr"));
        assert!(SourceResolver::CONVX_DEFAULT_CLIENTS.contains("tv_simply"));
        assert_eq!(SourceResolver::CONVX_PRIMARY_CLIENT, "visionos");

        let client = reqwest::Client::new();
        // URLs no HTTP (como archivos locales o streams virtuales) deben ser aprobadas directamente
        let is_valid =
            SourceResolver::validate_stream_url(&client, "file:///tmp/audio.opus", &[]).await;
        assert!(is_valid);
    }
}
