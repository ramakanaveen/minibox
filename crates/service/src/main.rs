//! boxd api | worker | all | run

use anyhow::Result;
use boxd::settings::Settings;
use std::sync::Arc;
use tokio::sync::watch;

const USAGE: &str = "usage: boxd <api|worker|all|run>\n\n  api     serve the HTTP API\n  worker  run sandboxed jobs from the queue\n  all     both in one process (a standalone deployment)\n  run     run one script locally with a profile (no server; `boxd run --help`)\n  check-env  check a built profile environment imports in the sandbox\n\nConfiguration is read from environment variables; see README.md.";

#[tokio::main]
async fn main() -> Result<()> {
    let mode = std::env::args().nth(1).unwrap_or_default();
    if mode == "run" || mode == "check-env" {
        // stdout carries the JSON report only; logs (warnings) go to stderr.
        tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| "warn".into()),
            )
            .with_writer(std::io::stderr)
            .init();
        let args: Vec<String> = std::env::args().skip(2).collect();
        if args.iter().any(|a| a == "-h" || a == "--help") {
            if mode == "run" {
                println!("{}", boxd::cli_run::USAGE);
            } else {
                println!("{}", boxd::cli_run::CHECK_ENV_USAGE);
            }
            return Ok(());
        }
        if mode == "check-env" {
            std::process::exit(boxd::cli_run::check_env(&args).await);
        }
        std::process::exit(boxd::cli_run::main(&args).await);
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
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
