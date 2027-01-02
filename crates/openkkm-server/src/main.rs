#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use clap::{Parser, Subcommand};
use openkkm_core::AppConfig;
use openkkm_server::autostart::AutostartProblem;
use openkkm_server::service::run_server_with_desktop;
use std::path::PathBuf;
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;

#[cfg(windows)]
#[allow(unsafe_code)]
fn attach_parent_console_if_present() {
    // Release builds use the Windows GUI subsystem so double-clicking openkkm-server.exe
    // never flashes a black console / Windows Terminal window. When launched from an
    // existing PowerShell or CMD session, attach silently to that parent console so
    // CLI subcommands (--help, autostart, init-config) print normally.
    unsafe {
        use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

/// Автозапуск Windows не задаёт рабочую папку. Относительные пути из настроек (например, к
/// сертификатам) отсчитываются от папки программы — так их задавал и прежний сценарий.
#[cfg(windows)]
fn use_exe_dir_as_current() {
    let moved = std::env::current_exe().and_then(|exe| match exe.parent() {
        Some(dir) => std::env::set_current_dir(dir),
        None => Ok(()),
    });
    if let Err(e) = moved {
        tracing::warn!(error = %e, "Не удалось перейти в папку программы");
    }
}

#[derive(Parser)]
#[command(
    name = "openkkm-server",
    version,
    about = "OpenKKM — High-stability Rust Fiscal & Acquiring Bridge (ATOL 5.x, INPAS SmartSale, FFD 1.2)"
)]
struct Cli {
    /// Path to TOML configuration file
    #[arg(short, long, env = "OPENKKM_CONFIG")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Run server with native tray icon & settings window (default)
    Run {
        #[arg(long)]
        bind: Option<String>,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        https_port: Option<u16>,
        /// Start silently in the system tray without opening the settings window
        #[arg(long, default_value_t = false)]
        silent: bool,
    },
    /// Generate default configuration file
    InitConfig,
    /// Проверить файл конфигурации: существует, не пуст и разбирается (код 0 — в порядке)
    CheckConfig,
    /// Manage user-level autostart (works without administrator rights): on | off | status
    Autostart {
        #[arg(default_value = "status")]
        action: String,
    },
    /// Run as a Windows Service (invoked by Windows SCM)
    Service,
    /// Помощник автообновления Windows (запускается сервером, не для ручного вызова)
    #[cfg(windows)]
    #[command(hide = true)]
    UpdateHelper {
        #[arg(long)]
        pid: u32,
        #[arg(long)]
        target: PathBuf,
        #[arg(long)]
        new: PathBuf,
        #[arg(long)]
        log_dir: Option<PathBuf>,
        #[arg(last = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Собрать диагностический архив (ZIP) для поддержки: с работающего сервера, а если он
    /// не запущен — из конфигурации и файлов каталога данных
    Diag {
        /// Файл или каталог для архива (по умолчанию — текущий каталог)
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Не обращаться к работающему серверу
        #[arg(long, default_value_t = false)]
        offline: bool,
    },
}

fn main() {
    // До запуска runtime (один поток): запрет захвата порта запоминается и убирается из
    // окружения, чтобы его не унаследовали перезапуски после обновления.
    openkkm_server::service::capture_no_takeover_env();
    // Завершение runtime ограничено по времени: зависший блокирующий вызов драйвера
    // не держит процесс после остановки сервера.
    if let Err(e) = openkkm_server::service::block_on_with_bounded_shutdown(async_main()) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

async fn async_main() {
    #[cfg(windows)]
    attach_parent_console_if_present();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,openkkm=debug")),
        )
        .init();

    let cli = Cli::parse();

    let explicit_config = cli.config.is_some();
    let path_env = openkkm_core::config::DefaultPathEnv::detect();
    let config_path = cli
        .config
        .unwrap_or_else(|| openkkm_core::config::choose_default_config_path(&path_env));
    let config_path = std::path::absolute(&config_path).unwrap_or(config_path);
    #[cfg(windows)]
    if matches!(&cli.command, Some(Commands::Run { silent: true, .. })) {
        use_exe_dir_as_current();
    }

    match cli.command.unwrap_or(Commands::Run {
        bind: None,
        port: None,
        https_port: None,
        silent: false,
    }) {
        Commands::InitConfig => {
            let cfg = AppConfig::default();
            match cfg.save(&config_path) {
                Ok(()) => {
                    tracing::info!("Saved default config to {}", config_path.display());
                }
                Err(e) => {
                    tracing::error!(error = %e, "Failed to write config");
                    std::process::exit(1);
                }
            }
        }
        Commands::CheckConfig => {
            if !config_path.is_file() {
                eprintln!("Файл конфигурации {} не найден", config_path.display());
                std::process::exit(1);
            }
            match AppConfig::load_or_default(&config_path) {
                Ok(_) => println!("Конфигурация {} в порядке", config_path.display()),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
        Commands::Diag { output, offline } => {
            let cfg = match AppConfig::load_or_default(&config_path) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            };
            let data_dir = openkkm_core::config::resolve_data_dir(
                &config_path,
                &cfg.server.data_dir,
                &path_env,
            )
            .map(|r| r.path)
            .or_else(|| {
                let d = cfg.server.data_dir.trim();
                (!d.is_empty()).then(|| PathBuf::from(d))
            });
            match openkkm_server::diag_archive::run_cli(&cfg, data_dir, output.as_deref(), offline)
                .await
            {
                Ok((path, source)) => {
                    println!(
                        "Диагностический архив: {} (источник: {source})",
                        path.display()
                    )
                }
                Err(e) => {
                    eprintln!("Не удалось собрать диагностический архив: {e}");
                    std::process::exit(1);
                }
            }
        }
        Commands::Autostart { action } => match action.to_ascii_lowercase().as_str() {
            // Тот же порядок, что у веб-интерфейса: конфигурация и исходная запись читаются
            // до изменения, ошибка сохранения возвращает прежний автозапуск; любая ошибка —
            // ненулевой код завершения.
            "on" | "enable" | "install" => {
                match openkkm_server::autostart::set_autostart_and_save(&config_path, true) {
                    Ok(st) if st.problem == Some(AutostartProblem::DisabledByWindows) => println!(
                        "Запись автозапуска создана, но OpenKKM отключён в Windows. Включите его: \
                         Диспетчер задач → «Автозагрузка»"
                    ),
                    Ok(st) => println!("Автозапуск включён ({}): {}", st.method, st.target),
                    Err(e) => {
                        eprintln!("Ошибка включения автозапуска: {e}");
                        std::process::exit(1);
                    }
                }
            }
            "off" | "disable" | "remove" => {
                match openkkm_server::autostart::set_autostart_and_save(&config_path, false) {
                    Ok(st) => println!("Автозапуск отключён ({})", st.method),
                    Err(e) => {
                        eprintln!("Ошибка отключения автозапуска: {e}");
                        std::process::exit(1);
                    }
                }
            }
            _ => {
                let st = match openkkm_server::autostart::check_autostart() {
                    Ok(st) => st,
                    Err(e) => {
                        eprintln!("Автозапуск: состояние неизвестно — {e}");
                        std::process::exit(1);
                    }
                };
                println!(
                    "Автозапуск: {} ({}) {}",
                    if st.enabled {
                        "ВКЛЮЧЁН"
                    } else {
                        "ОТКЛЮЧЁН"
                    },
                    st.method,
                    st.target
                );
            }
        },
        #[cfg(windows)]
        Commands::UpdateHelper {
            pid,
            target,
            new,
            log_dir,
            args,
        } => {
            let code = tokio::task::spawn_blocking(move || {
                openkkm_server::updater::run_update_helper(pid, &target, &new, log_dir, &args)
            })
            .await
            .unwrap_or(1);
            std::process::exit(code);
        }
        Commands::Service => {
            #[cfg(windows)]
            {
                if let Err(e) =
                    openkkm_server::service::win_service::dispatch(config_path, explicit_config)
                {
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
            silent,
        } => {
            // If double-clicked in Windows Explorer, hide the attached console window cleanly
            openkkm_server::tray::hide_console_if_standalone();

            // Отсутствующий файл — настройки по умолчанию только для чистой установки:
            // явный путь или найденный журнал команд дают ошибку запуска.
            let mut config = match openkkm_core::config::load_config_for_run(
                &config_path,
                explicit_config,
                &path_env,
            ) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("{e}");
                    tracing::error!(error = %e, "Failed to load configuration");
                    std::process::exit(1);
                }
            };
            let effective_port = port.unwrap_or(config.server.port);

            // If the exact same OpenKKM version is already running and installed (or user launched
            // via Desktop shortcut), simply open the Settings UI without restarting the active
            // fiscal/acquiring server or interrupting an open shift!
            let can_fast_focus = !explicit_config
                && bind.is_none()
                && port.is_none()
                && https_port.is_none()
                && (!openkkm_server::autostart::current_exe_needs_relocation()
                    || openkkm_server::autostart::installed_exe_exists());
            if !silent
                && can_fast_focus
                && openkkm_server::autostart::try_focus_running_same_version(effective_port).await
            {
                if !openkkm_server::autostart::current_exe_is_trial_build() {
                    let _ = openkkm_server::autostart::ensure_desktop_shortcuts();
                }
                std::process::exit(0);
            }

            // Скачанный EXE на Windows (Загрузки, Рабочий стол, Temp). Первая установка —
            // перенос в `%LOCALAPPDATA%\OpenKKM` и запуск оттуда. Если OpenKKM уже
            // установлен, скачанная копия не останавливает его и не работает сама: открывает
            // веб-панель работающего экземпляра или запускает установленный файл и
            // завершается (`Ok(true)`), а при любой ошибке завершается с кодом 1.
            // `Ok(false)` возможен только когда установленного экземпляра нет.
            if !explicit_config {
                let forward_args: Vec<String> = std::env::args().skip(1).collect();
                match openkkm_server::autostart::maybe_relocate_to_install_dir(
                    &config_path,
                    bind.as_deref().unwrap_or(&config.server.bind_addr),
                    effective_port,
                    &forward_args,
                )
                .await
                {
                    Ok(true) => std::process::exit(0),
                    Ok(false) => {}
                    Err(reason) => {
                        tracing::error!(error = %reason, "OpenKKM не запущен из исходного каталога");
                        std::process::exit(1);
                    }
                }
            }

            // Чистая установка (файла нет, load_config_for_run разрешил настройки по
            // умолчанию): файл создаётся до регистрации автозапуска и открытия журнала
            // команд — автозапуск запускает сервер с явным `--config`, и без файла следующий
            // вход завершился бы ошибкой «файл конфигурации не найден».
            if let Err(e) = AppConfig::create_default_if_missing(&config_path) {
                eprintln!("{e}");
                tracing::error!(error = %e, "Не удалось создать файл конфигурации");
                std::process::exit(1);
            }

            // Каталог данных не переносится автоматически: прежний каталог с данными (WAL)
            // используется как есть, новое расположение — только для чистых установок.
            if let Some(resolved) = openkkm_core::config::resolve_data_dir(
                &config_path,
                &config.server.data_dir,
                &path_env,
            ) {
                use openkkm_core::config::DataDirChoice;
                match &resolved.choice {
                    DataDirChoice::Current => {}
                    DataDirChoice::Legacy { reason } => tracing::info!(
                        path = %resolved.path.display(),
                        reason = %reason,
                        "Используется прежнее расположение каталога данных; перенос вручную \
                         описан в docs/LINUX.md («Перенос каталога данных»)"
                    ),
                    DataDirChoice::Ambiguous { other, reason } => tracing::error!(
                        path = %resolved.path.display(),
                        other = %other.display(),
                        reason = %reason,
                        "ВНИМАНИЕ: данные найдены в двух каталогах. Используется каталог с более \
                         новым журналом команд; второй каталог проверьте и удалите вручную"
                    ),
                }
                config.server.data_dir = resolved.path.display().to_string();
            }
            if let Some(b) = bind {
                config.server.bind_addr = b;
            }
            if let Some(p) = port {
                config.server.port = p;
            }
            if let Some(hp) = https_port {
                config.server.https_port = Some(hp);
            }

            // Копия, запущенная установщиком, не открывает журнал команд и не принимает
            // команды, пока установка не зафиксирована (до этого установщик может её откатить).
            if let Err(reason) = openkkm_server::autostart::await_install_commit().await {
                tracing::error!(error = %reason, "Установка не подтверждена");
                std::process::exit(1);
            }

            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let signal_tx = shutdown_tx.clone();
            match openkkm_server::service::ShutdownSignals::register() {
                Ok(signals) => {
                    tokio::spawn(async move {
                        let name = signals.wait().await;
                        tracing::info!(
                            signal = name,
                            "Получен сигнал остановки, корректно завершаем работу…"
                        );
                        let _ = signal_tx.send(true);
                    });
                }
                Err(e) => {
                    tracing::error!(error = %e, "Не удалось подписаться на сигналы остановки, остаётся только Ctrl+C");
                    tokio::spawn(async move {
                        let _ = tokio::signal::ctrl_c().await;
                        let _ = signal_tx.send(true);
                    });
                }
            }

            if let Err(e) = run_server_with_desktop(
                config,
                Some(config_path),
                silent,
                Some(shutdown_tx),
                shutdown_rx,
            )
            .await
            {
                tracing::error!(error = %e, "OpenKKM server exited with error");
                std::process::exit(1);
            }
            // Самообновление на Linux: бинарник уже заменён, порт и устройства освобождены.
            if let Some(exe) = openkkm_server::updater::take_restart_request() {
                openkkm_server::updater::restart_after_update(&exe);
            }
        }
    }
}
