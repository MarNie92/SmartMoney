#![forbid(unsafe_code)]

//! `smartmoney-arb run | pairs | report`. Read only, never places orders.

use clap::{Parser, Subcommand};
use smartmoney_arb::db::Db;
use smartmoney_arb::kalshi::{KalshiClient, BASE_URL};
use smartmoney_arb::report;
use smartmoney_arb::scan::{background, discover, Background, Scanner};
use smartmoney_collector::PolymarketClient;
use smartmoney_core::config::CollectorConfig;
use std::path::PathBuf;
use tokio::sync::{mpsc, watch};
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(about = "Compare sports matches on Polymarket and Kalshi (read only)")]
struct Args {
    /// Database file of the scanner.
    #[arg(long, default_value = "arb.db")]
    db: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Scan for the registered seven days (resumes after a restart).
    Run,
    /// List the pairs found right now and what was left out.
    Pairs,
    /// Print the results so far.
    Report,
}

async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let args = Args::parse();
    let cfg = CollectorConfig::default();
    let gamma_url = cfg.gamma_api_url.clone();
    let bg = Background {
        poly: PolymarketClient::new(&cfg)?,
        kalshi: KalshiClient::new(BASE_URL, 20)?,
        gamma_url: gamma_url.clone(),
    };
    match args.command {
        Command::Pairs => {
            let m = discover(&bg.poly, &bg.kalshi, &gamma_url).await?;
            for p in &m.pairs {
                let legs: Vec<String> = p
                    .props
                    .iter()
                    .map(|x| format!("{} = {}", x.poly.label, x.kalshi.label))
                    .collect();
                println!("{} | {} | {}", p.slug, p.event, legs.join(" ; "));
            }
            println!("ambiguous: {}", m.ambiguous.join(" "));
            println!("unmatched: {}", m.unmatched.join(" "));
            println!("throttled: {}", bg.kalshi.throttled());
        }
        Command::Report => print!("{}", report::render(&Db::open(&args.db).await?).await?),
        Command::Run => {
            let db = Db::open(&args.db).await?;
            let scanner = Scanner {
                db: Db::open(&args.db).await?,
                poly: PolymarketClient::new(&cfg)?.with_rate(200),
                kalshi: KalshiClient::new(BASE_URL, 80)?,
            };
            let (pairs_tx, pairs_rx) = mpsc::channel(2);
            let (stop_tx, stop_rx) = watch::channel(false);
            tokio::spawn(async move {
                stop_signal().await;
                let _ = stop_tx.send(true);
            });
            tokio::try_join!(
                scanner.run(pairs_rx, stop_rx.clone()),
                background(&db, &bg, pairs_tx, stop_rx)
            )?;
            print!("{}", report::render(&db).await?);
        }
    }
    Ok(())
}
