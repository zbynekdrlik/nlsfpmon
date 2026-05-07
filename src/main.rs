use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(name = "nlsfpmon", about = "MikroTik SFP FCS error monitor")]
struct Args {
    /// Path to YAML config
    #[arg(long, default_value = "/etc/nlsfpmon/config.yaml")]
    config: PathBuf,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    tracing_subscriber::fmt()
        .json()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cfg = nlsfpmon::config::Config::load(&args.config)?;
    tracing::info!(path = %args.config.display(), "config loaded");

    tokio::select! {
        res = nlsfpmon::monitor::run(cfg) => {
            res?;
        }
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("ctrl-c received, shutting down");
        }
    }

    Ok(())
}
