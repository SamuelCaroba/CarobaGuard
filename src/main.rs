use std::{sync::Arc, time::Duration};

use anyhow::Context;
use carobaguard::{
    AppState, api, backups, config::Config, db, docker::DockerService, logs::LogService,
    opencode::OpenCodeManager, services::SystemdService, telemetry::TelemetryService,
    terminal::TerminalService,
};
use tracing::info;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("carobaguard=info,tower_http=info")),
        )
        .compact()
        .init();

    let config = Arc::new(Config::from_env()?);
    #[cfg(unix)]
    let _runtime_lock = db::lock_runtime(&config)?;
    let db = db::connect(&config).await?;
    db::bootstrap_admin(&db).await?;

    let telemetry = TelemetryService::start(db.clone()).await?;
    let opencode = OpenCodeManager::new(db.clone());
    opencode.recover().await?;
    let shutdown_manager = opencode.clone();
    let terminal = TerminalService::new(config.terminal_max_sessions);
    let logs = LogService::new(config.log_max_streams);
    let state = AppState {
        config: config.clone(),
        db,
        telemetry,
        docker: DockerService::default(),
        systemd: SystemdService::default(),
        opencode,
        terminal,
        logs,
    };

    let maintenance_state = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(3600));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            backups::run_maintenance_cycle(&maintenance_state).await;
        }
    });

    let app = api::router(state);
    let listener = tokio::net::TcpListener::bind(config.bind)
        .await
        .with_context(|| format!("cannot bind CarobaGuard to {}", config.bind))?;

    info!(address = %config.bind, data_dir = %config.data_dir.display(), "CarobaGuard ready");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        shutdown_manager.shutdown().await;
    })
    .await?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
