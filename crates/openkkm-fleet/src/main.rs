//! `openkkm-fleet-server` — сервер мониторинга парка касс, размещаемый самой сетью.

use clap::{Parser, Subcommand};
use std::io::BufRead;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use openkkm_fleet::auth::{generate_token, sha256_hex, MIN_TOKEN_LEN};
use openkkm_fleet::config::FleetServerConfig;
use openkkm_fleet::notify::{
    run_evaluator, spawn_senders, Channels, DebounceSettings, Debouncer, SenderSettings,
};
use openkkm_fleet::server::{router, stop_and_persist, FleetState};

#[derive(Parser)]
#[command(
    name = "openkkm-fleet-server",
    version,
    about = "Сервер мониторинга парка касс OpenKKM (размещается самой сетью)"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,
    /// Файл конфигурации сервера парка (или переменная окружения OPENKKM_FLEET_CONFIG).
    #[arg(
        long,
        short,
        env = "OPENKKM_FLEET_CONFIG",
        default_value = "fleet-server.toml",
        global = true
    )]
    config: PathBuf,
}

#[derive(Subcommand)]
enum Cmd {
    /// Запустить сервер (по умолчанию).
    Serve,
    /// Создать новый токен и вывести его вместе с SHA-256 для конфигурации.
    GenToken,
    /// Прочитать токен из стандартного ввода и вывести его SHA-256.
    HashToken,
    /// Отправить проверочное уведомление во все каналы из раздела [notify].
    TestNotify,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let cli = Cli::parse();
    let code = match cli.command.unwrap_or(Cmd::Serve) {
        Cmd::GenToken => match generate_token() {
            Ok(t) => {
                println!("токен (в [fleet] token на кассе): {t}");
                println!(
                    "token_sha256 (в конфигурацию сервера парка): {}",
                    sha256_hex(&t)
                );
                0
            }
            Err(e) => {
                eprintln!("Ошибка: {e}");
                1
            }
        },
        Cmd::HashToken => {
            let mut line = String::new();
            let read = std::io::stdin().lock().read_line(&mut line);
            let token = line.trim();
            if read.is_err() || token.chars().count() < MIN_TOKEN_LEN {
                eprintln!("Ошибка: передайте в стандартный ввод токен длиной не менее {MIN_TOKEN_LEN} символов");
                1
            } else {
                println!("{}", sha256_hex(token));
                0
            }
        }
        Cmd::TestNotify => match test_notify(&cli.config).await {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("Ошибка: {e}");
                1
            }
        },
        Cmd::Serve => match serve(&cli.config).await {
            Ok(()) => 0,
            Err(e) => {
                tracing::error!("{e}");
                1
            }
        },
    };
    std::process::exit(code);
}

/// Ctrl+C или SIGTERM (так останавливают systemd и `docker stop`): после него состояние
/// точек сохраняется в `state_file`.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(e) => {
                tracing::warn!("не удалось подписаться на SIGTERM: {e}");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn load_config(config_path: &std::path::Path) -> Result<FleetServerConfig, String> {
    let text = std::fs::read_to_string(config_path)
        .map_err(|e| format!("не удалось прочитать {}: {e}", config_path.display()))?;
    FleetServerConfig::from_toml(&text)
}

async fn test_notify(config_path: &std::path::Path) -> Result<(), String> {
    let cfg = load_config(config_path)?;
    let Some(n) = &cfg.notify else {
        return Err("в конфигурации нет раздела [notify]".into());
    };
    let channels = Channels::from_config(n)?;
    let mut failed = false;
    for (name, r) in channels.send_test().await {
        match r {
            Ok(()) => println!("{name}: проверочное сообщение отправлено"),
            Err(e) => {
                failed = true;
                println!("{name}: ошибка — {e}");
            }
        }
    }
    if failed {
        Err("не все каналы уведомлений работают".into())
    } else {
        Ok(())
    }
}

async fn serve(config_path: &std::path::Path) -> Result<(), String> {
    let cfg = load_config(config_path)?;
    let state_file = cfg.state_file.clone();
    let bind = cfg.bind.clone();
    let interval = Duration::from_secs(cfg.history.evaluate_interval_secs);
    let notify = match &cfg.notify {
        None => None,
        Some(n) => Some((
            Arc::new(Channels::from_config(n)?),
            Debouncer::new(DebounceSettings::from_config(n)),
            SenderSettings::from_config(n),
        )),
    };
    let notify_on = notify.is_some();
    let st = FleetState::new(cfg);
    let loaded = st.load(&state_file)?;
    tracing::info!(
        points = st.config().points.len(),
        restored = loaded,
        notify = notify_on,
        "Конфигурация сервера парка загружена"
    );
    let mut tasks = Vec::new();
    let debouncer = notify.map(|(channels, debouncer, senders)| {
        // Очереди каналов восстановлены из файла состояния: недоставленное уйдёт сразу.
        tasks.extend(spawn_senders(Arc::clone(&st), channels, senders));
        debouncer
    });
    tasks.push(tokio::spawn(run_evaluator(
        Arc::clone(&st),
        interval,
        debouncer,
    )));
    let saver = Arc::clone(&st);
    let saver_file = state_file.clone();
    tasks.push(tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            if let Err(e) = saver.persist_if_dirty(&saver_file) {
                tracing::warn!("{e}");
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind(&bind)
        .await
        .map_err(|e| format!("не удалось занять адрес {bind}: {e}"))?;
    tracing::info!("Сервер парка OpenKKM слушает http://{bind}");
    let app = router(Arc::clone(&st));
    let served = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|e| format!("ошибка HTTP-сервера: {e}"));
    // Сначала остановить фоновые задачи, затем — последнее сохранение.
    stop_and_persist(&st, tasks, &state_file).await?;
    served
}
