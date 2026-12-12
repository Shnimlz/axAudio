use crate::{sources::SourceResolver, state::AppState};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio::sync::oneshot;

pub const SETTINGS: u8 = 1;
pub const PRESETS: u8 = 2;
const CACHE: u8 = 4;

pub fn write_json(path: &Path, value: &impl serde::Serialize) -> io::Result<()> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let data = serde_json::to_vec_pretty(value)?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_file_name(format!(
        ".axaudio-{}-{}.tmp",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    let result = (|| {
        file.write_all(&data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

pub struct Paths {
    settings: PathBuf,
    presets: PathBuf,
    cache: PathBuf,
}

impl Default for Paths {
    fn default() -> Self {
        Self {
            settings: AppState::get_guild_settings_file_path(),
            presets: AppState::get_presets_file_path(),
            cache: SourceResolver::get_cache_file_path(),
        }
    }
}

// Un solo escritor. Los cambios posteriores al swap quedan para el siguiente ciclo.
fn flush(state: &AppState, paths: &Paths, cache: bool) -> io::Result<()> {
    let dirty = state.dirty.swap(0, Ordering::AcqRel) | if cache { CACHE } else { 0 };
    let mut result = Ok(());
    for (flag, path) in [
        (SETTINGS, &paths.settings),
        (PRESETS, &paths.presets),
        (CACHE, &paths.cache),
    ] {
        if dirty & flag == 0 {
            continue;
        }
        let write = match flag {
            SETTINGS => state.persist_guild_settings_to_path(path),
            PRESETS => state.persist_presets_to_path(path),
            _ => state.resolver.persist_cache_to_disk(path),
        };
        if let Err(err) = write {
            tracing::error!(path=%path.display(),error=%err,"Error de persistencia");
            state.dirty.fetch_or(flag, Ordering::Release);
            result = Err(err);
        }
    }
    result
}

pub async fn run(state: AppState, paths: Paths, mut stop: oneshot::Receiver<()>) -> io::Result<()> {
    let mut last_cache = tokio::time::Instant::now();
    let mut delay = Duration::from_millis(100);
    let paths = std::sync::Arc::new(paths);
    loop {
        let closing = tokio::select! {
            _=&mut stop=>true,
            _=tokio::time::sleep(delay)=>false,
        };
        let cache = closing || last_cache.elapsed() >= Duration::from_secs(600);
        if cache {
            last_cache = tokio::time::Instant::now();
        }
        if !cache && state.dirty.load(Ordering::Acquire) == 0 {
            continue;
        }
        let snapshot = state.clone();
        let files = paths.clone();
        let result = tokio::task::spawn_blocking(move || flush(&snapshot, &files, cache)).await?;
        if closing {
            return result;
        }
        delay = if result.is_err() {
            Duration::from_secs(5)
        } else {
            Duration::from_millis(100)
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::PlayerKey;

    #[tokio::test]
    async fn shutdown_flushes_latest_settings_and_presets() {
        let dir = std::env::temp_dir().join(format!("ax-flush-{}", std::process::id()));
        let paths = Paths {
            settings: dir.join("settings"),
            presets: dir.join("presets"),
            cache: dir.join("cache"),
        };
        let state = AppState::new();
        let key = PlayerKey::new(42, 1);
        state.set_volume(key, 0.2);
        state.set_volume(key, 0.7);
        state.save_custom_preset("test".into(), Default::default());
        let (tx, rx) = oneshot::channel();
        tx.send(()).unwrap();
        run(state, paths, rx).await.unwrap();
        assert_eq!(
            AppState::load_guild_settings_from_path(&dir.join("settings"))["42:1"].volume,
            Some(0.7)
        );
        assert!(
            fs::read_to_string(dir.join("presets"))
                .unwrap()
                .contains("test")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_write_remains_pending() {
        let state = AppState::new();
        state.set_volume(PlayerKey::new(1, 1), 0.5);
        let paths = Paths {
            settings: PathBuf::from("Cargo.toml/invalid"),
            ..Default::default()
        };
        assert!(flush(&state, &paths, false).is_err());
        assert_eq!(state.dirty.load(Ordering::Acquire), SETTINGS);
    }
}
