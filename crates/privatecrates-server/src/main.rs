use std::sync::Arc;

use privatecrates_server::{AppState, config::Config, router, spawn_refresh};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Held until the server stops: dropping it flushes the last logs and spans.
    let _telemetry = privatecrates_server::telemetry::start()?;
    #[cfg(unix)]
    log_file_limit(privatecrates_server::file_limit::raise());
    let config = Config::from_env()?;
    let bind = config.bind;
    let state = Arc::new(AppState::new(config)?);
    state.terms.records().migrate().await?;
    state.billing.load().await?;
    spawn_refresh(state.clone());
    let listener = tokio::net::TcpListener::bind(bind).await?;
    log::info!(bind:% = bind; "listening");
    axum::serve(listener, router(state)).await?;
    Ok(())
}

#[cfg(unix)]
fn log_file_limit(limit: privatecrates_server::file_limit::FileLimit) {
    let privatecrates_server::file_limit::FileLimit {
        soft_before,
        soft_after,
        hard,
        error,
    } = limit;
    match error {
        None => log::info!(soft_before:?, soft_after:?, hard:?; "open files limit"),
        Some(error) => log::warn!(soft_before:?, soft_after:?, hard:?, error:%; "open files limit"),
    }
}
