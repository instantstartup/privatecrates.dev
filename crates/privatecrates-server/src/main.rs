use std::sync::Arc;

use privatecrates_server::{AppState, config::Config, router, serve, spawn_refresh};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Held until the server stops: dropping it flushes the last logs and spans.
    let _telemetry = privatecrates_server::telemetry::start()?;
    #[cfg(unix)]
    privatecrates_server::file_limit::raise().log();
    let config = Config::from_env()?;
    let bind = config.bind;
    let state = Arc::new(AppState::new(config).await?);
    state.terms.records().migrate().await?;
    state.billing.load().await?;
    spawn_refresh(state.clone());
    let listener = tokio::net::TcpListener::bind(bind).await?;
    log::info!(bind:% = bind; "listening");
    match serve::serve(listener, router(state), serve::Limits::DEFAULT).await {}
}
