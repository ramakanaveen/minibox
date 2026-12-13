//! boxd api | worker | all

use anyhow::Result;
use boxd::settings::Settings;
use std::sync::Arc;
use tokio::sync::watch;

const USAGE: &str = "usage: boxd <api|worker|all>\n\n  api     serve the HTTP API\n  worker  run sandboxed jobs from the queue\n  all     both in one process (development)\n\nConfiguration is read from environment variables; see README.md.";

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let mode = std::env::args().nth(1).unwrap_or_default();
    if !matches!(mode.as_str(), "api" | "worker" | "all") {
        eprintln!("{USAGE}");
        std::process::exit(2);
    }
    let settings = Arc::new(Settings::from_env()?);

    // SIGTERM/SIGINT: stop taking work, finish what's running, exit.
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("signal handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
        tracing::info!("shutting down");
        let _ = tx.send(true);
    });

    let mut tasks = tokio::task::JoinSet::new();
    if mode == "worker" || mode == "all" {
        let w = Arc::new(boxd::worker::Worker::new(settings.clone()).await?);
        w.preflight().await?;
        let rx = rx.clone();
        tasks.spawn(async move { w.run(rx).await });
    }
    if mode == "api" || mode == "all" {
        let s = settings.clone();
        let rx = rx.clone();
        tasks.spawn(async move { boxd::api::serve(s, rx).await });
    }
    while let Some(r) = tasks.join_next().await {
        r??;
    }
    Ok(())
}
