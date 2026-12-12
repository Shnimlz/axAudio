use super::*;

#[derive(Serialize, Deserialize)]
struct StoredTrack {
    resolved_ms: u64,
    track: TrackMetadata,
}
fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
impl SourceResolver {
    pub(super) async fn cached_track(&self, key: &str) -> Option<TrackMetadata> {
        let (meta, stamp) = self.cache.get(key)?.value().clone();
        if stamp.elapsed() < self.ttl
            && !meta.is_url_expired_or_expiring()
            && Self::validate_stream_url(&self.http_client, &meta.stream_url, &meta.stream_headers)
                .await
        {
            self.metrics.hits.fetch_add(1, Ordering::Relaxed);
            return Some(meta);
        }
        self.cache
            .remove_if(key, |_, (_, current)| *current == stamp);
        None
    }

    pub(super) fn store_track(&self, key: &str, meta: &TrackMetadata) {
        if !meta.stream_headers.iter().any(|(name, _)| {
            name.eq_ignore_ascii_case("cookie") || name.eq_ignore_ascii_case("authorization")
        }) {
            self.bounded_insert(&self.cache, key.to_owned(), meta.clone(), meta.resolved_at);
        }
    }

    pub(super) fn bounded_insert<T>(
        &self,
        map: &DashMap<String, (T, Instant)>,
        key: String,
        value: T,
        stamp: Instant,
    ) {
        if self.capacity == 0 {
            return;
        }
        // Serialize insertions only. Readers never wait for network I/O under a guard.
        let _writer = self.writer.lock().unwrap();
        if map.len() >= self.capacity && !map.contains_key(&key) {
            let oldest = map
                .iter()
                .min_by_key(|entry| entry.value().1)
                .map(|entry| entry.key().clone());
            if let Some(k) = oldest {
                map.remove(&k);
                self.metrics.evictions.fetch_add(1, Ordering::Relaxed);
            }
        }
        map.insert(key, (value, stamp));
    }

    pub fn resolver_metrics(&self) -> String {
        let mut body = String::new();
        for (label, counter) in [
            ("joined", &self.metrics.joined),
            ("timeouts", &self.metrics.timeouts),
            ("hits", &self.metrics.hits),
            ("evictions", &self.metrics.evictions),
        ] {
            body.push_str(&format!("# TYPE axaudio_resolver_{label}_total counter\naxaudio_resolver_{label}_total {}\n",counter.load(Ordering::Relaxed)));
        }
        body
    }
    /// Ruta al archivo persistente opcional de caché de streams en disco
    pub fn get_cache_file_path() -> PathBuf {
        if let Ok(path) = std::env::var("AXAUDIO_CACHE_FILE") {
            PathBuf::from(path)
        } else if let Ok(settings_path) = std::env::var("AXAUDIO_GUILD_SETTINGS_FILE") {
            let p = PathBuf::from(settings_path);
            if let Some(parent) = p.parent() {
                parent.join("resolver_cache.json")
            } else {
                PathBuf::from("settings/resolver_cache.json")
            }
        } else {
            PathBuf::from("settings/resolver_cache.json")
        }
    }

    /// Carga la caché de resolución previamente persistida en disco, descartando URLs expiradas
    pub fn load_cache_from_disk(
        path: &std::path::Path,
        capacity: usize,
    ) -> DashMap<String, (TrackMetadata, Instant)> {
        let map = DashMap::new();
        if path.exists()
            && let Ok(data) = std::fs::read_to_string(path)
            && let Ok(entries) =
                serde_json::from_str::<std::collections::HashMap<String, StoredTrack>>(&data)
        {
            let mut loaded_count = 0;
            let now = unix_ms();
            let mut entries: Vec<_> = entries.into_iter().collect();
            entries.sort_unstable_by_key(|(_, item)| std::cmp::Reverse(item.resolved_ms));
            for (k, item) in entries {
                if loaded_count >= capacity {
                    break;
                }
                let Some(ms) = now.checked_sub(item.resolved_ms) else {
                    continue;
                };
                if ms >= 14_400_000 {
                    continue;
                }
                let Some(stamp) = Instant::now().checked_sub(Duration::from_millis(ms)) else {
                    continue;
                };
                let mut meta = item.track;
                meta.resolved_at = stamp;
                if !meta.is_url_expired_or_expiring() {
                    map.insert(k, (meta, stamp));
                    loaded_count += 1;
                }
            }
            if loaded_count > 0 {
                info!(count = loaded_count, path = ?path, "Caché del resolvedor de fuentes cargada exitosamente desde disco");
            }
        }
        map
    }

    /// Persiste las pistas vigentes en la caché de memoria a disco para acelerar reinicios
    pub fn persist_cache_to_disk(&self, path: &std::path::Path) -> std::io::Result<()> {
        let mut map = std::collections::HashMap::new();
        for item in self.cache.iter() {
            let (meta, cached_at) = item.value();
            if cached_at.elapsed() < self.ttl && !meta.is_url_expired_or_expiring() {
                let resolved_ms =
                    unix_ms().saturating_sub(meta.resolved_at.elapsed().as_millis() as u64);
                map.insert(
                    item.key().clone(),
                    StoredTrack {
                        resolved_ms,
                        track: meta.clone(),
                    },
                );
            }
        }
        crate::persistence::write_json(path, &map)
    }

    /// Limpia entradas expiradas de la caché en memoria según el TTL
    pub fn prune_cache(&self) {
        self.cache.retain(|_, (_, ts)| ts.elapsed() < self.ttl);
        self.related_cache
            .retain(|_, (_, ts)| ts.elapsed() < Duration::from_secs(1200));
    }

    /// Invalida las entradas de la caché que coincidan o contengan la URL/query indicada
    pub fn invalidate_cache(&self, query_or_url: &str) {
        let q = query_or_url.trim();
        if q.is_empty() {
            return;
        }
        self.cache
            .retain(|k, _| k != q && !k.starts_with(q) && !k.contains(q));
    }

    /// Descarta solo las entradas que aún apuntan al stream rechazado.
    pub(crate) fn invalidate_stream(&self, stream: &str) {
        self.cache.retain(|_, (meta, _)| meta.stream_url != stream);
    }

    pub fn cache_size(&self) -> usize {
        self.cache.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::StatusCode, routing::get};

    async fn track(resolver: &SourceResolver) -> TrackMetadata {
        resolver
            .resolve_single("https://example.invalid/song.mp3", None, None, None, None)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn capacity_is_enforced_under_concurrent_inserts() {
        let mut resolver = SourceResolver::new();
        resolver.capacity = 8;
        let meta = track(&resolver).await;
        std::thread::scope(|scope| {
            for worker in 0..8 {
                let resolver = &resolver;
                let meta = &meta;
                scope.spawn(move || {
                    for i in 0..32 {
                        resolver.store_track(&format!("{worker}/{i}"), meta);
                    }
                });
            }
        });
        assert_eq!(resolver.cache_size(), 8);
        assert_eq!(resolver.metrics.evictions.load(Ordering::Relaxed), 248);
        resolver.capacity = 0;
        resolver.store_track("disabled", &meta);
        assert!(!resolver.cache.contains_key("disabled"));
    }

    #[tokio::test]
    async fn private_options_and_headers_do_not_share() {
        let resolver = SourceResolver::new();
        let mut meta = track(&resolver).await;
        let key = meta.source_url.clone();
        meta.stream_url = "file:///cached".into();
        meta.title = "cached".into();
        resolver.store_track(&key, &meta);
        for (a, b, c, d) in [
            (Some("x"), None, None, None),
            (None, Some("x"), None, None),
            (None, None, Some("x"), None),
            (None, None, None, Some("x")),
        ] {
            assert!(!shareable(a, b, c, d));
            let result = resolver.resolve_single(&key, a, b, c, d).await.unwrap();
            assert_eq!(result.title, "Direct Stream");
        }
        assert_eq!(
            resolver
                .resolve_single(&key, None, None, None, None)
                .await
                .unwrap()
                .title,
            "cached"
        );
        for name in ["COOKIE", "authorization"] {
            meta.stream_headers = vec![(name.to_owned(), "secret".into())];
            resolver.store_track("private", &meta);
            assert!(!resolver.cache.contains_key("private"));
        }
    }

    #[tokio::test]
    async fn persistence_preserves_age_and_rejects_untrusted_dates() {
        let path = std::env::temp_dir().join(format!("ax-cache-age-{}.json", std::process::id()));
        let resolver = SourceResolver::new();
        let mut meta = track(&resolver).await;
        meta.resolved_at = Instant::now() - Duration::from_secs(3600);
        resolver.store_track("song", &meta);
        resolver.persist_cache_to_disk(&path).unwrap();
        let loaded = SourceResolver::load_cache_from_disk(&path, 1);
        let age = loaded.get("song").unwrap().1.elapsed().as_secs();
        assert!((3599..3610).contains(&age));
        assert!(SourceResolver::load_cache_from_disk(&path, 0).is_empty());
        for stamp in [0, u64::MAX] {
            crate::persistence::write_json(
                &path,
                &serde_json::json!({"song":{"resolved_ms":stamp,"track":meta}}),
            )
            .unwrap();
            assert!(SourceResolver::load_cache_from_disk(&path, 10).is_empty());
        }
        crate::persistence::write_json(&path, &serde_json::json!({"song":meta})).unwrap();
        assert!(SourceResolver::load_cache_from_disk(&path, 10).is_empty());
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn hundred_callers_share_one_http_check() {
        let resolver = SourceResolver::new();
        let mut meta = track(&resolver).await;
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        meta.stream_url = format!("http://{}/stream", listener.local_addr().unwrap());
        let router = Router::new().route(
            "/stream",
            get(move || async move {
                counter.fetch_add(1, Ordering::Relaxed);
                StatusCode::PARTIAL_CONTENT
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        resolver.store_track("song", &meta);
        let responses = futures_util::future::join_all(
            (0..100).map(|_| resolver.resolve_single("song", None, None, None, None)),
        )
        .await;
        assert!(responses.iter().all(|r| {
            r.as_ref()
                .is_ok_and(|result| result.stream_url == meta.stream_url)
        }));
        assert_eq!(requests.load(Ordering::Relaxed), 1);
        assert_eq!(resolver.metrics.joined.load(Ordering::Relaxed), 99);
        server.abort();
    }

    #[tokio::test]
    async fn rejects_rate_limit_and_provider_outage() {
        let resolver = SourceResolver::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = Router::new()
            .route("/429", get(|| async { StatusCode::TOO_MANY_REQUESTS }))
            .route("/503", get(|| async { StatusCode::SERVICE_UNAVAILABLE }));
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        for status in [429, 503] {
            let mut meta = track(&resolver).await;
            meta.stream_url = format!("http://{addr}/{status}");
            resolver.store_track("song", &meta);
            assert!(resolver.cached_track("song").await.is_none());
            assert_eq!(resolver.cache_size(), 0);
        }
        server.abort();
    }
}
