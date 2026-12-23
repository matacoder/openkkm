use crate::autostart;
use crate::browsers;
use crate::http::{build_router, AppState};
use crate::manager::DeviceManager;
use crate::tray;
use crate::updater::AutoUpdater;
use openkkm_core::{AppConfig, OpenKkmError, Result};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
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

    let manager = DeviceManager::new(config.clone(), config_path)?;
    manager.spawn_plug_and_play_watcher(shutdown_rx.clone());
    manager.telemetry().spawn_heartbeat(shutdown_rx.clone());
    let updater = AutoUpdater::new(config.updater.clone());
    updater.spawn_background_checker(shutdown_rx.clone());
    let state = AppState {
        manager: manager.clone(),
        updater,
        auth_user: config.server.auth_user.clone(),
        auth_password: config.server.auth_password.clone(),
        shutdown_tx: tray_shutdown_tx.clone(),
    };
    let router = build_router(state);

    let http_addr: SocketAddr = format!("{}:{}", config.server.bind_addr, config.server.port)
        .parse()
        .map_err(|e| OpenKkmError::InvalidRequest(format!("Некорректный адрес привязки: {e}")))?;

    let listener = tokio::net::TcpListener::bind(http_addr).await.map_err(|e| {
        OpenKkmError::Internal(format!("Не удалось открыть HTTP порт {http_addr}: {e}"))
    })?;
    tracing::info!("OpenKKM HTTP server listening on http://{http_addr}");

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
        let tls_config = load_or_generate_tls_config(
            config.server.tls_cert_path.as_deref(),
            config.server.tls_key_path.as_deref(),
        )
        .await?;
        let https_router = router.clone();
        let handle = axum_server::Handle::new();
        let handle_for_stop = handle.clone();
        let mut sd = shutdown_rx.clone();
        tokio::spawn(async move {
            let _ = sd.wait_for(|v| *v).await;
            handle_for_stop.graceful_shutdown(Some(std::time::Duration::from_secs(5)));
        });
        tracing::info!("OpenKKM HTTPS server listening on https://{https_addr}");
        https_handle = Some(tokio::spawn(async move {
            if let Err(e) = axum_server::bind_rustls(https_addr, tls_config)
                .handle(handle)
                .serve(https_router.into_make_service())
                .await
            {
                tracing::error!(error = %e, "HTTPS server exited with error");
            }
        }));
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
    manager.shutdown_all().await;

    http_res.map_err(|e| OpenKkmError::Internal(format!("HTTP server error: {e}")))
}

async fn load_or_generate_tls_config(
    cert_path: Option<&str>,
    key_path: Option<&str>,
) -> Result<axum_server::tls_rustls::RustlsConfig> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    if let (Some(c), Some(k)) = (cert_path, key_path) {
        if Path::new(c).exists() && Path::new(k).exists() {
            return axum_server::tls_rustls::RustlsConfig::from_pem_file(c, k)
                .await
                .map_err(|e| OpenKkmError::Internal(format!("TLS cert load failed: {e}")));
        }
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
