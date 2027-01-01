#![forbid(unsafe_code)]

//! `smartmoney-sets run | report | verify | markets`. Read only, never
//! places orders.

use clap::{Parser, Subcommand};
use smartmoney_collector::PolymarketClient;
use smartmoney_core::config::CollectorConfig;
use smartmoney_sets::db::Db;
use smartmoney_sets::scan::{Scanner, AFTER, AHEAD};
use smartmoney_sets::{market, report, verify};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(about = "Find outcome sets of one sports match that always pay (read only)")]
struct Args {
    /// Database file of the scanner.
    #[arg(long, default_value = "sets.db")]
    db: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Watch and trade on paper for the registered 14 days (resumes after a
    /// restart).
    Run {
        /// Stop after this many minutes, for a trial.
        #[arg(long)]
        minutes: Option<u64>,
    },
    /// Print the results so far.
    Report,
    /// Check the model against matches settled in the last days.
    Verify {
        #[arg(long, default_value_t = 2.0)]
        days: f64,
        /// End of that period, in days before now.
        #[arg(long, default_value_t = 0.0)]
        ago: f64,
    },
    /// Count what would be watched right now.
    Markets,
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

async fn finished(task: JoinHandle<anyhow::Result<()>>) -> anyhow::Result<()> {
    task.await?
}

async fn run(
    db: PathBuf,
    client: PolymarketClient,
    gamma_url: String,
    minutes: Option<u64>,
) -> anyhow::Result<()> {
    let scanner = Arc::new(Scanner {
        db: Db::open(&db).await?,
        // Requests per 10 s; the exchange allows 500 each for prices and books.
        near: client.clone().with_rate(400),
        far: client.clone().with_rate(100),
        books: client.clone().with_rate(200),
        info: client,
        gamma_url,
    });
    let (stop_tx, stop) = watch::channel(false);
    tokio::spawn(async move {
        let limit = Duration::from_secs(60 * minutes.unwrap_or(u64::MAX / 60));
        let _ = tokio::time::timeout(limit, stop_signal()).await;
        let _ = stop_tx.send(true);
    });
    let (games_tx, games) = watch::channel(Arc::default());
    // On tasks of their own, so that parsing large pages never delays a look.
    let (s, r) = (scanner.clone(), stop.clone());
    let discovery = tokio::spawn(async move { s.discover(games_tx, r).await });
    let (s, r) = (scanner.clone(), stop.clone());
    let settlement = tokio::spawn(async move { s.settle(r).await });
    tokio::try_join!(
        scanner.watch(games, stop),
        finished(discovery),
        finished(settlement)
    )?;
    Ok(())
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
    let client = PolymarketClient::new(&cfg)?;
    let now = || chrono::Utc::now().timestamp();
    let print_report = || async {
        print!(
            "{}",
            report::render(&Db::open(&args.db).await?, now()).await?
        );
        anyhow::Ok(())
    };
    match args.command {
        Command::Run { minutes } => {
            run(args.db.clone(), client, cfg.gamma_api_url, minutes).await?;
            print_report().await?;
        }
        Command::Report => print_report().await?,
        Command::Verify { days, ago } => {
            let day = |d: f64| now() - (d * 86_400.0) as i64;
            let span = (day(ago + days), day(ago));
            let events = market::events(&client, &cfg.gamma_api_url, span, true).await?;
            let games = market::Library::default().games(events, |m| m.payout.is_some());
            print!("{}", verify::render(&games)?);
        }
        Command::Markets => {
            let span = (now() - AFTER, now() + AHEAD);
            let events = market::events(&client, &cfg.gamma_api_url, span, false).await?;
            let mut games = market::Library::default().games(events, |m| m.accepting);
            games.retain(|g| !g.sets.is_empty());
            println!(
                "matches {}, markets {}, sets {}",
                games.len(),
                games.iter().map(|g| g.markets.len()).sum::<usize>(),
                games.iter().map(|g| g.sets.len()).sum::<usize>()
            );
            // A match takes up to three hours.
            for hour in 0..48 {
                let t = now() + hour * 3600;
                let on = games
                    .iter()
                    .filter(|g| (t - 3 * 3600..t + 1800).contains(&g.start));
                println!(
                    "in {hour:>2} h: {:>3} matches, {:>5} markets",
                    on.clone().count(),
                    on.map(|g| g.markets.len()).sum::<usize>()
                );
            }
        }
    }
    Ok(())
}
