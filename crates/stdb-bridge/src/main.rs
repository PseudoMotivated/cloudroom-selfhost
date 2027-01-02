use cloudroom_lxc_driver::LxcSandboxDriver;
use cloudroom_stdb_bridge::config::BridgeConfig;
use cloudroom_stdb_bridge::machine_gate::{bind_machine_gate, spawn_machine_gate};
use cloudroom_stdb_bridge::outbox::spawn_outbox_worker;
use cloudroom_stdb_bridge::reaper::spawn_reaper_worker;
use cloudroom_stdb_bridge::stdb_client::SpacetimeStore;
use cloudroom_stdb_bridge::{AppState, build_router};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let config = BridgeConfig::load_from_env()?;
    let bind_addr = format!("{}:{}", config.listen_host, config.listen_port);
    let config_path = config.config_path();

    let stdb_client = reqwest::Client::builder().build()?;
    let store = Arc::new(SpacetimeStore::new(
        config.spacetimedb_url.clone(),
        config.spacetimedb_db.clone(),
        config.spacetimedb_token.clone(),
        stdb_client,
    ));

    let driver = Arc::new(LxcSandboxDriver::auto()?);
    let state = Arc::new(AppState::new(config.clone(), store, driver));

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let outbox_handle = spawn_outbox_worker(state.clone(), shutdown_rx.clone());
    let reaper_handle = spawn_reaper_worker(state.clone(), shutdown_rx.clone());
    let credentials_handle =
        cloudroom_stdb_bridge::credentials::spawn_worker(state.clone(), shutdown_rx.clone());

    let listener = TcpListener::bind(&bind_addr).await?;
    let gate_listener = bind_machine_gate(&state).await?;
    let gate_handle = gate_listener
        .map(|sock| spawn_machine_gate(sock, state.clone(), shutdown_rx.clone()));
    let spare_handle = cloudroom_stdb_bridge::spare::spawn_worker(state.clone(), shutdown_rx);
    info!(
        listen = %format!("http://{bind_addr}"),
        core_callback = %config.core_callback_url,
        website_url = %config.website_url,
        stdb_url = %config.spacetimedb_url,
        stdb_db = %config.spacetimedb_db,
        data_dir = %config.data_dir.display(),
        account_id = %config.account_id,
        template_state_path = %config.template_state_path.display(),
        config_path = %config_path.display(),
        "cloudroom-stdb-bridge listening"
    );

    let app = build_router(state);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal(shutdown_tx))
        .await?;

    if let Err(err) = outbox_handle.await {
        warn!(error = %err, "outbox worker join error");
    }
    if let Err(err) = reaper_handle.await {
        warn!(error = %err, "reaper worker join error");
    }
    if let Err(err) = credentials_handle.await {
        warn!(error = %err, "credentials worker join error");
    }
    if let Err(err) = spare_handle.await {
        warn!(error = %err, "spare worker join error");
    }
    if let Some(handle) = gate_handle
        && let Err(err) = handle.await
    {
        warn!(error = %err, "machine gate join error");
    }
    Ok(())
}

async fn shutdown_signal(shutdown_tx: watch::Sender<bool>) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut sigterm) = signal(SignalKind::terminate()) {
            sigterm.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => info!("received SIGINT, shutting down"),
        _ = terminate => info!("received SIGTERM, shutting down"),
    }
    let _ = shutdown_tx.send(true);
}
