use crate::autostart;
use crate::browsers;
use crate::http::{build_router, AppState};
use crate::manager::DeviceManager;
use crate::tray;
use crate::updater::AutoUpdater;
use openkkm_core::{AppConfig, OpenKkmError, Result};
use std::net::SocketAddr;
use std::path::PathBuf;
use tokio::sync::watch;

/// Run the OpenKKM HTTP (+ optional HTTPS) server in headless/service mode until `shutdown_rx` signals `true`.
pub async fn run_server(
    config: AppConfig,
    config_path: Option<PathBuf>,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<()> {
    run_server_with_desktop(config, config_path, true, None, shutdown_rx).await
}

/// Run the OpenKKM server with optional native OS system tray and automatic Settings/Wizard window launch.
pub async fn run_server_with_desktop(
    config: AppConfig,
    config_path: Option<PathBuf>,
    silent: bool,
    tray_shutdown_tx: Option<watch::Sender<bool>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<()> {
    crate::updater::cleanup_old_update_artifacts();

    // Automatically register in current-user autostart (works without admin rights!)
    if config.server.auto_start {
        if let Err(e) = autostart::enable_autostart(config_path.as_deref()) {
            tracing::warn!(error = %e, "Could not register automatic user autostart");
        }
    }
    // Ensure Desktop & Start Menu shortcuts exist and point to the active OpenKKM executable
    if let Err(e) = autostart::ensure_desktop_shortcuts() {
        tracing::warn!(error = %e, "Could not create/update Desktop shortcut");
    }

    let http_addr: SocketAddr = format!("{}:{}", config.server.bind_addr, config.server.port)
        .parse()
        .map_err(|e| OpenKkmError::InvalidRequest(format!("Некорректный адрес привязки: {e}")))?;

    // Take over HTTP port and stop any previous OpenKKM instance BEFORE initializing hardware actors,
    // so the new instance never races with the outgoing process over ATOL USB or INPAS COM handles!
    let (listener, replaced_prev) = bind_or_replace_previous_instance(http_addr).await?;
    if replaced_prev {
        // Brief grace window so Windows finishes releasing USB/COM handles from the terminated instance
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    }

    let manager = DeviceManager::new(config.clone(), config_path)?;
    manager.spawn_plug_and_play_watcher(shutdown_rx.clone());
    manager.telemetry().spawn_heartbeat(shutdown_rx.clone());
    let updater = AutoUpdater::new(config.updater.clone());
    let mgr_for_upd = manager.clone();
    updater.spawn_background_checker(
        shutdown_rx.clone(),
        std::sync::Arc::new(move || mgr_for_upd.is_any_shift_open()),
        tray_shutdown_tx.clone(),
    );
    let state = AppState {
        manager: manager.clone(),
        updater,
        auth_user: config.server.auth_user.clone(),
        auth_password: config.server.auth_password.clone(),
        shutdown_tx: tray_shutdown_tx.clone(),
    };
    let router = build_router(state);

    tracing::info!("OpenKKM HTTP server listening on http://{http_addr}");
    manager.audit().log_system(
        "INFO",
        &format!(
            "OpenKKM v{} запущен (http://{http_addr})",
            env!("CARGO_PKG_VERSION")
        ),
    );

    // Spawn native OS tray icon (Windows taskbar) and optionally open the Settings/Wizard window
    if let Some(stx) = tray_shutdown_tx {
        tray::spawn_tray(config.server.port, manager.clone(), stx, shutdown_rx.clone());
        if !silent && config.server.open_ui_on_start {
            let port = config.server.port;
            let url = if config.server.onboarding_completed {
                format!("http://127.0.0.1:{port}/")
            } else {
                format!("http://127.0.0.1:{port}/setup")
            };
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(350)).await;
                browsers::open_settings_window(&url);
            });
        }
    }

    // Optional HTTPS server with rustls (uses configured cert/key or auto-generated self-signed localhost cert)
    let mut https_handle = None;
    if let Some(https_port) = config.server.https_port {
        let https_addr: SocketAddr = format!("{}:{}", config.server.bind_addr, https_port)
            .parse()
            .map_err(|e| {
                OpenKkmError::InvalidRequest(format!("Некорректный HTTPS адрес: {e}"))
            })?;
        match load_or_generate_tls_config(
            config.server.tls_cert_path.as_deref(),
            config.server.tls_key_path.as_deref(),
            &config.server.data_dir,
        )
        .await
        {
            Ok(tls_config) => {
                // Brief wait if previous instance is still releasing the HTTPS port
                for _ in 0..10 {
                    if tokio::net::TcpListener::bind(https_addr).await.is_ok() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
                let https_router = router.clone();
                let handle = axum_server::Handle::new();
                let handle_for_stop = handle.clone();
                let mut sd = shutdown_rx.clone();
                tokio::spawn(async move {
                    let _ = sd.wait_for(|v| *v).await;
                    handle_for_stop.graceful_shutdown(Some(std::time::Duration::from_secs(5)));
                });
                let mgr_https = manager.clone();
                tracing::info!("OpenKKM HTTPS server listening on https://{https_addr}");
                manager
                    .audit()
                    .log_system("INFO", &format!("HTTPS сервер запущен на https://{https_addr}"));
                https_handle = Some(tokio::spawn(async move {
                    if let Err(e) = axum_server::bind_rustls(https_addr, tls_config)
                        .handle(handle)
                        .serve(https_router.into_make_service())
                        .await
                    {
                        let msg = format!("HTTPS сервер ({https_addr}) остановлен с ошибкой: {e}");
                        tracing::error!(error = %e, "HTTPS server exited with error");
                        mgr_https.audit().log_system("ERROR", &msg);
                        mgr_https
                            .telemetry()
                            .report_error(None, "HttpsServer", "tls_bind", &msg, 0);
                    }
                }));
            }
            Err(e) => {
                let msg = format!("Не удалось инициализировать TLS для порта {https_port}: {e}");
                tracing::error!(error = %e, "Failed to initialize HTTPS TLS; continuing with HTTP only");
                manager.audit().log_system("ERROR", &msg);
                manager
                    .telemetry()
                    .report_error(None, "HttpsServer", "tls_init", &msg, 0);
            }
        }
    }

    let http_res = axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.wait_for(|v| *v).await;
        })
        .await;

    if let Some(h) = https_handle {
        let _ = h.await;
    }

    tracing::info!("Shutting down device actors and releasing COM/TCP ports...");
    manager.audit().log_system("INFO", "OpenKKM завершает работу");
    manager.shutdown_all().await;

    http_res.map_err(|e| OpenKkmError::Internal(format!("HTTP server error: {e}")))
}

/// Bind `http_addr`; if another OpenKKM instance is already running on the same port,
/// ask it to shut down gracefully (and on Windows, stop older `openkkm-server*.exe` instances
/// cleanly without flashing any console window) so launching a newly downloaded `.exe` seamlessly
/// replaces the previous version.
async fn bind_or_replace_previous_instance(
    http_addr: SocketAddr,
) -> Result<(tokio::net::TcpListener, bool)> {
    let mut replaced_any = false;
    match tokio::net::TcpListener::bind(http_addr).await {
        Ok(l) => {
            // Even when port 5893 is free, an older zombie OpenKKM instance (e.g. v0.2) may
            // still be alive holding COM6 / ATOL USB. Clean it up before opening hardware!
            #[cfg(windows)]
            {
                if terminate_other_openkkm_instances_windows() > 0 {
                    replaced_any = true;
                }
            }
            return Ok((l, replaced_any));
        }
        Err(e) if e.kind() != std::io::ErrorKind::AddrInUse => {
            return Err(OpenKkmError::Internal(format!(
                "Не удалось открыть HTTP порт {http_addr}: {e}"
            )));
        }
        Err(_) => {}
    }

    tracing::info!(
        addr = %http_addr,
        "Port already in use — asking previous OpenKKM instance to shut down"
    );

    // 1. Polite HTTP takeover request (works for v0.3.2+)
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(1200))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let _ = client
        .post(format!("http://127.0.0.1:{}/api/shutdown", http_addr.port()))
        .header("X-OpenKKM-Takeover", "1")
        .send()
        .await;

    for _ in 0..8 {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        if let Ok(l) = tokio::net::TcpListener::bind(http_addr).await {
            #[cfg(windows)]
            {
                let _ = terminate_other_openkkm_instances_windows();
            }
            return Ok((l, true));
        }
    }

    // 2. On Windows, cleanly terminate any older openkkm*.exe (e.g. v0.2.0 / v0.3.0 / v0.3.1)
    //    with CREATE_NO_WINDOW so upgrading by double-clicking a new .exe works in 1 click.
    #[cfg(windows)]
    {
        let _ = terminate_other_openkkm_instances_windows();
        for _ in 0..10 {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            if let Ok(l) = tokio::net::TcpListener::bind(http_addr).await {
                return Ok((l, true));
            }
        }
    }

    let _ = replaced_any;
    tokio::net::TcpListener::bind(http_addr)
        .await
        .map(|l| (l, true))
        .map_err(|e| {
            OpenKkmError::Internal(format!(
                "Порт {http_addr} занят другой программой: {e}"
            ))
        })
}

#[cfg(windows)]
pub(crate) fn terminate_other_openkkm_instances_windows() -> usize {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let my_pid = std::process::id();
    let Ok(out) = std::process::Command::new("tasklist")
        .args(["/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return 0;
    };

    let mut killed = 0usize;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let mut cols = line.split("\",\"");
        let Some(img_raw) = cols.next() else { continue };
        let Some(pid_raw) = cols.next() else { continue };
        let img = img_raw.trim_matches('"').to_ascii_lowercase();
        let Ok(pid) = pid_raw.trim_matches('"').parse::<u32>() else {
            continue;
        };
        if pid != my_pid
            && img.starts_with("openkkm")
            && !img.contains("addin")
            && img.ends_with(".exe")
        {
            tracing::info!(pid, image = %img, "Stopping previous OpenKKM instance for takeover");
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/F"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
            killed += 1;
        }
    }
    killed
}

fn resolve_existing_tls_pair(
    cert_path: Option<&str>,
    key_path: Option<&str>,
    data_dir: &str,
) -> Option<(PathBuf, PathBuf)> {
    if let (Some(c), Some(k)) = (cert_path, key_path) {
        let cp = PathBuf::from(c);
        let kp = PathBuf::from(k);
        if cp.exists() && kp.exists() {
            return Some((cp, kp));
        }
        // Fallback: resolve legacy relative paths next to the executable
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let cp2 = dir.join(c);
                let kp2 = dir.join(k);
                if cp2.exists() && kp2.exists() {
                    return Some((cp2, kp2));
                }
            }
        }
    }
    if !data_dir.is_empty() {
        let tls_dir = PathBuf::from(data_dir).join("tls");
        let cp = tls_dir.join("openkkm-localhost.crt");
        let kp = tls_dir.join("openkkm-localhost.key");
        if cp.exists() && kp.exists() {
            return Some((cp, kp));
        }
    }
    None
}

async fn load_or_generate_tls_config(
    cert_path: Option<&str>,
    key_path: Option<&str>,
    data_dir: &str,
) -> Result<axum_server::tls_rustls::RustlsConfig> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    if let Some((c, k)) = resolve_existing_tls_pair(cert_path, key_path, data_dir) {
        return axum_server::tls_rustls::RustlsConfig::from_pem_file(&c, &k)
            .await
            .map_err(|e| OpenKkmError::Internal(format!("TLS cert load failed: {e}")));
    }

    let cert = rcgen::generate_simple_self_signed(vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
    ])
    .map_err(|e| OpenKkmError::Internal(format!("Failed to generate self-signed TLS cert: {e}")))?;

    let cert_pem = cert.cert.pem().into_bytes();
    let key_pem = cert.key_pair.serialize_pem().into_bytes();
    axum_server::tls_rustls::RustlsConfig::from_pem(cert_pem, key_pem)
        .await
        .map_err(|e| OpenKkmError::Internal(format!("Failed to build RustlsConfig: {e}")))
}

#[cfg(windows)]
pub mod win_service {
    use super::run_server;
    use openkkm_core::AppConfig;
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::OnceLock;
    use std::time::Duration;
    use tokio::sync::watch;
    use windows_service::service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    };
    use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
    use windows_service::{define_windows_service, service_dispatcher};

    pub const SERVICE_NAME: &str = "OpenKKM";
    static SERVICE_CFG_PATH: OnceLock<PathBuf> = OnceLock::new();

    define_windows_service!(ffi_service_main, service_main);

    pub fn dispatch(config_path: PathBuf) -> openkkm_core::Result<()> {
        let _ = SERVICE_CFG_PATH.set(config_path);
        service_dispatcher::start(SERVICE_NAME, ffi_service_main).map_err(|e| {
            openkkm_core::OpenKkmError::Internal(format!(
                "Windows Service dispatcher error: {e}"
            ))
        })
    }

    fn service_main(_args: Vec<OsString>) {
        if let Err(e) = run_windows_service() {
            tracing::error!(error = %e, "OpenKKM Windows service failed");
        }
    }

    fn run_windows_service() -> openkkm_core::Result<()> {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let status_handle =
            service_control_handler::register(SERVICE_NAME, move |control_event| match control_event
            {
                ServiceControl::Stop | ServiceControl::Shutdown => {
                    let _ = shutdown_tx.send(true);
                    ServiceControlHandlerResult::NoError
                }
                ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            })
            .map_err(|e| {
                openkkm_core::OpenKkmError::Internal(format!("SCM handler register failed: {e}"))
            })?;

        let _ = status_handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Running,
            controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        });

        let cfg_path = SERVICE_CFG_PATH
            .get()
            .cloned()
            .unwrap_or_else(|| PathBuf::from("openkkm.toml"));
        let mut config = AppConfig::load_or_default(&cfg_path)?;
        // Already managed by Windows Service Control Manager, skip per-user HKCU Run.
        config.server.auto_start = false;

        let rt = tokio::runtime::Runtime::new()
            .map_err(|e| openkkm_core::OpenKkmError::Internal(format!("Tokio runtime error: {e}")))?;
        let res = rt.block_on(run_server(config, Some(cfg_path), shutdown_rx));

        let _ = status_handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Stopped,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code: if res.is_ok() {
                ServiceExitCode::Win32(0)
            } else {
                ServiceExitCode::ServiceSpecific(1)
            },
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        });
        res
    }
}
