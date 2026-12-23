use clap::{Parser, Subcommand};
use openkkm_core::AppConfig;
use openkkm_server::service::run_server;
use std::path::PathBuf;
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(
    name = "openkkm-server",
    version,
    about = "OpenKKM — High-stability Rust Fiscal & Acquiring Bridge (ATOL 5.x, INPAS SmartSale, FFD 1.2)"
)]
struct Cli {
    /// Path to TOML configuration file
    #[arg(short, long, default_value = "openkkm.toml", env = "OPENKKM_CONFIG")]
    config: PathBuf,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Run server in foreground (default)
    Run {
        #[arg(long)]
        bind: Option<String>,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        https_port: Option<u16>,
    },
    /// Generate default configuration file
    InitConfig,
    /// Run as a Windows Service (invoked by Windows SCM)
    Service,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,openkkm=debug")),
        )
        .init();

    let cli = Cli::parse();

    match cli.command.unwrap_or(Commands::Run {
        bind: None,
        port: None,
        https_port: None,
    }) {
        Commands::InitConfig => {
            let cfg = AppConfig::default();
            match cfg.save(&cli.config) {
                Ok(()) => {
                    tracing::info!("Saved default config to {}", cli.config.display());
                }
                Err(e) => {
                    tracing::error!(error = %e, "Failed to write config");
                    std::process::exit(1);
                }
            }
        }
        Commands::Service => {
            #[cfg(windows)]
            {
                if let Err(e) = openkkm_server::service::win_service::dispatch(cli.config) {
                    tracing::error!(error = %e, "Windows service error");
                    std::process::exit(1);
                }
            }
            #[cfg(not(windows))]
            {
                tracing::error!("`service` subcommand is only for Windows SCM; use `run` under systemd on Linux");
                std::process::exit(1);
            }
        }
        Commands::Run {
            bind,
            port,
            https_port,
        } => {
            let mut config = match AppConfig::load_or_default(&cli.config) {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!(error = %e, "Failed to load configuration");
                    std::process::exit(1);
                }
            };
            if let Some(b) = bind {
                config.server.bind_addr = b;
            }
            if let Some(p) = port {
                config.server.port = p;
            }
            if let Some(hp) = https_port {
                config.server.https_port = Some(hp);
            }

            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                tracing::info!("Received Ctrl+C, initiating graceful shutdown...");
                let _ = shutdown_tx.send(true);
            });

            if let Err(e) = run_server(config, Some(cli.config), shutdown_rx).await {
                tracing::error!(error = %e, "OpenKKM server exited with error");
                std::process::exit(1);
            }
        }
    }
}
