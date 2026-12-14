mod dsp;
mod handlers;
mod icy;
mod models;
mod musica;
mod persistence;
mod rate_limiter;
mod sources;
mod state;
mod web;

use axum::{
    Router,
    routing::{get, post},
};
use state::AppState;
use std::net::SocketAddr;
use tracing::{info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("musica")) {
        return musica::run();
    }
    // Sintonización de CPU para entornos VPS con 2 vCPUs:
    // Limitar worker_threads a 2 y max_blocking_threads a 4 para prevenir contención de cores
    let worker_threads = std::env::var("TOKIO_WORKER_THREADS")
        .ok()
        .and_then(|t| t.parse().ok())
        .unwrap_or(2);

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .max_blocking_threads(4)
        .enable_all()
        .build()?;

    runtime.block_on(async_main())
}

async fn async_main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "axAudio=info,tower_http=info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    println!(
        r#"
 ▄▄▄      ▒██   ██▒    ███▄ ▄███▓ █    ██   ██████  ██▓ ▄████▄  
▒████▄    ▒▒ █ █ ▒░   ▓██▒▀█▀ ██▒ ██  ▓██▒▒██    ▒ ▓██▒▒██▀ ▀█  
▒██  ▀█▄  ░░  █   ░   ▓██    ▓██░▓██  ▒██░░ ▓██▄   ▒██▒▒▓█    ▄ 
░██▄▄▄▄██  ░ █ █ ▒    ▒██    ▒██ ▓▓█  ░██░  ▒   ██▒░██░▒▓▓▄ ▄██▒
 ▓█   ▓██▒▒██▒ ▒██▒   ▒██▒   ░██▒▒▒█████▓ ▒██████▒▒░██░▒ ▓███▀ ░
 ▒▒   ▓▒█░▒▒ ░ ░▓ ░   ░ ▒░   ░  ░░▒▓▒ ▒ ▒ ▒ ▒▓▒ ▒ ░░▓  ░ ░▒ ▒  ░
  ▒   ▒▒ ░░░   ░▒ ░   ░  ░      ░░░▒░ ░ ░ ░ ░▒  ░ ░ ▒ ░  ░  ▒   
  ░   ▒    ░    ░     ░      ░    ░░░ ░ ░ ░  ░  ░   ▒ ░░        
      ░  ░ ░    ░            ░      ░           ░   ░  ░ ░      
                                                       ░        
"#
    );

    info!("Iniciando axAudio Native Audio Engine (Reemplazo nativo de Lavalink)...");

    let state = AppState::new();

    if let Some(ref pw) = state.auth_token {
        if pw.as_str() == "youshallnotpass" {
            warn!(
                "axAudio ejecutándose con la contraseña POR DEFECTO 'youshallnotpass'. ¡Configure la variable AXAUDIO_PASSWORD para producción!"
            );
        } else {
            info!("Autenticación de axAudio activada mediante AXAUDIO_PASSWORD");
        }
    } else {
        warn!("axAudio ejecutándose SIN autenticación (AXAUDIO_PASSWORD está vacía o 'none')");
    }

    // Tarea en segundo plano para purgar entradas de caché expiradas cada 10 minutos
    let resolver_for_cleanup = state.resolver.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(600));
        loop {
            interval.tick().await;
            resolver_for_cleanup.prune_cache();
        }
    });

    // Motor de prefetch anticipado (gapless): Monitorea la posición de reproducción
    // cada segundo y pre-resuelve y encola la siguiente pista 10-15s antes del final.
    let prefetch_state = state.clone();
    tokio::spawn(async move {
        handlers::run_prefetch_monitor(prefetch_state).await;
    });

    let protected_routes = Router::new()
        .route("/v1/stats", get(handlers::get_stats))
        .route("/v1/tracks/resolve", post(handlers::resolve_track))
        .route("/v1/tracks/search", post(handlers::search_tracks))
        .route("/v1/voice/join", post(handlers::voice_join))
        .route("/v1/voice/leave", post(handlers::voice_leave))
        .route("/v1/player/play", post(handlers::player_play))
        .route("/v1/player/live", post(handlers::player_live))
        .route("/v1/player/control", post(handlers::player_control))
        .route("/v1/player/seek", post(handlers::player_seek))
        .route("/v1/player/shuffle", post(handlers::player_shuffle))
        .route("/v1/player/loop", post(handlers::player_loop))
        .route("/v1/player/autoplay", post(handlers::player_autoplay))
        .route("/v1/player/247", post(handlers::player_247))
        .route("/v1/player/queue", post(handlers::player_queue))
        .route("/v1/player/eq", post(handlers::player_eq))
        .route("/v1/player/dsp", post(handlers::player_dsp))
        .route("/v1/player/dsp/reverb", post(handlers::player_dsp_reverb))
        .route("/v1/player/dsp/spatial", post(handlers::player_dsp_spatial))
        .route(
            "/v1/player/dsp/timescale",
            post(handlers::player_dsp_timescale),
        )
        .route(
            "/v1/player/dsp/loudness",
            post(handlers::player_dsp_loudness),
        )
        .route(
            "/v1/player/dsp/modulation",
            post(handlers::player_dsp_modulation),
        )
        .route("/v1/player/dsp/reset", post(handlers::player_dsp_reset))
        .route("/v1/presets", post(handlers::preset_save))
        .route("/v1/presets/list", get(handlers::preset_list))
        .route("/v1/presets/delete", post(handlers::preset_delete))
        .route("/v1/presets/apply", post(handlers::preset_apply))
        .route("/v1/metrics", get(handlers::get_metrics))
        .route("/v1/events", get(handlers::ws_events))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            handlers::auth_middleware,
        ));

    let app = Router::new()
        .route("/health", get(handlers::health))
        .route("/metrics", get(handlers::get_metrics))
        .merge(protected_routes)
        .merge(web::routes())
        .with_state(state.clone());

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(2333);

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    info!("Servidor axAudio escuchando en http://{}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    let writer = tokio::spawn(persistence::run(state, Default::default(), shutdown));
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await;
    let _ = stop.send(());
    writer.await??;
    result?;

    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut stream) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            stream.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    info!("Señal de apagado seguro recibida, finalizando axAudio de forma ordenada...");
}
