//! Runs the web server until Ctrl-C or SIGTERM, then lets requests in
//! flight finish.

use std::net::SocketAddr;

use crate::config::Config;

/// Starts Puffin with `config` and serves until it is told to stop.
pub async fn run(config: Config) -> Result<(), crate::StartError> {
    let puffin = crate::start(&config.data_dir, config.public_url.as_deref()).await?;
    // Notifications and other work outside a request use the site language.
    vole_kit::i18n::site_language(&puffin.core).await;
    // Zones, forgotten timers and the nightly clean-up run on the app clock.
    // The ticker never returns; if it panics, say so (`/healthz/ticker`
    // then turns 503 once its last full tick is too old).
    let ticker = crate::zones::ticker::spawn(puffin.clone());
    tokio::spawn(async move {
        if let Err(err) = ticker.await {
            tracing::error!(%err, "the zone ticker stopped");
        }
    });

    let addr = config.bind_addr();
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("can't listen on {addr}: {e}"))?;
    tracing::info!(
        version = crate::VERSION,
        data_dir = %config.data_dir.display(),
        "Punctual Puffin listening on http://{addr}"
    );
    // Connect info lets the rate limiters key on the peer address.
    axum::serve(
        listener,
        crate::router(puffin).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    tracing::info!("stopped");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::warn!(%err, "can't listen for Ctrl-C");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(err) => {
                tracing::warn!(%err, "can't listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("shutting down");
}
