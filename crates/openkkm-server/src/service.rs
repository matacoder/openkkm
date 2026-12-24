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

    let http_addr = server_addr(&config.server.bind_addr, config.server.port)?;
    let local_addr = desktop_addr(http_addr);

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
        tray::spawn_tray(local_addr, manager.clone(), stx, shutdown_rx.clone());
        if !silent && config.server.open_ui_on_start {
            let url = if config.server.onboarding_completed {
                format!("http://{local_addr}/")
            } else {
                format!("http://{local_addr}/setup")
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
        let https_addr = SocketAddr::new(http_addr.ip(), https_port);
        match load_or_generate_tls_config(
            config.server.tls_cert_path.as_deref(),
            config.server.tls_key_path.as_deref(),
            &config.server.data_dir,
        )
        .await
        {
            Ok(tls_config) => {
                let https_router = router.clone();
                let handle = axum_server::Handle::new();
                let handle_for_stop = handle.clone();
                let mut sd = shutdown_rx.clone();
                tokio::spawn(async move {
                    let _ = sd.wait_for(|v| *v).await;
                    handle_for_stop.graceful_shutdown(Some(std::time::Duration::from_secs(5)));
                });
                let mgr_https = manager.clone();
                https_handle = Some(tokio::spawn(async move {
                    let mut attempts = 0;
                    let socket = loop {
                        match tokio::net::TcpListener::bind(https_addr)
                            .await
                            .and_then(|l| l.into_std())
                        {
                            Ok(l) => break l,
                            Err(e)
                                if e.kind() == std::io::ErrorKind::AddrInUse && attempts < 10 =>
                            {
                                attempts += 1;
                                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                            }
                            Err(e) => {
                                let msg = format!("Не удалось открыть HTTPS на {https_addr}: {e}");
                                tracing::error!("{msg}");
                                mgr_https.audit().log_system("ERROR", &msg);
                                mgr_https.telemetry().report_error(
                                    None,
                                    "HttpsServer",
                                    "tls_bind",
                                    &msg,
                                    0,
                                );
                                return;
                            }
                        }
                    };
                    let msg = format!("HTTPS сервер запущен на https://{https_addr}");
                    tracing::info!("{msg}");
                    mgr_https.audit().log_system("INFO", &msg);
                    if let Err(e) = axum_server::from_tcp_rustls(socket, tls_config)
                        .handle(handle)
                        .serve(https_router.into_make_service())
                        .await
                    {
                        let msg = format!("HTTPS сервер ({https_addr}) остановлен с ошибкой: {e}");
                        tracing::error!(error = %e, "HTTPS server exited with error");
                        mgr_https.audit().log_system("ERROR", &msg);
                        mgr_https.telemetry().report_error(
                            None,
                            "HttpsServer",
                            "tls_bind",
                            &msg,
                            0,
                        );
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
    manager
        .audit()
        .log_system("INFO", "OpenKKM завершает работу");
    manager.shutdown_all().await;

    http_res.map_err(|e| OpenKkmError::Internal(format!("HTTP server error: {e}")))
}

pub(crate) fn server_addr(bind: &str, port: u16) -> Result<SocketAddr> {
    bind.trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .map(|ip| SocketAddr::new(ip, port))
        .map_err(|e| OpenKkmError::InvalidRequest(format!("Некорректный адрес привязки: {e}")))
}

fn desktop_addr(mut addr: SocketAddr) -> SocketAddr {
    if addr.ip().is_unspecified() {
        addr.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
    }
    addr
}

pub(crate) async fn graceful_bind(
    addr: SocketAddr,
) -> std::io::Result<(tokio::net::TcpListener, bool)> {
    use std::time::Duration;
    use tokio::net::TcpListener;
    match TcpListener::bind(addr).await {
        Ok(listener) => return Ok((listener, false)),
        Err(e) if e.kind() != std::io::ErrorKind::AddrInUse => return Err(e),
        Err(_) => {}
    }
    let endpoint = if addr.ip() == std::net::Ipv6Addr::UNSPECIFIED {
        SocketAddr::new(std::net::Ipv6Addr::LOCALHOST.into(), addr.port())
    } else {
        desktop_addr(addr)
    };
    if let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(1200))
        .build()
    {
        let _ = client
            .post(format!("http://{endpoint}/api/shutdown"))
            .header("X-OpenKKM-Takeover", "1")
            .send()
            .await;
    }
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        match TcpListener::bind(addr).await {
            Ok(l) => return Ok((l, true)),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {}
            Err(e) => return Err(e),
        }
    }
    TcpListener::bind(addr).await.map(|l| (l, true))
}

async fn bind_or_replace_previous_instance(
    addr: SocketAddr,
) -> Result<(tokio::net::TcpListener, bool)> {
    let result = graceful_bind(addr).await;
    #[cfg(windows)]
    if result
        .as_ref()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::AddrInUse)
        && tokio::task::spawn_blocking(move || terminate_port_owner(addr))
            .await
            .unwrap_or(false)
    {
        return graceful_bind(addr)
            .await
            .map(|(l, _)| (l, true))
            .map_err(|e| OpenKkmError::Internal(format!("Порт {addr} не освобождён: {e}")));
    }
    result.map_err(|e| OpenKkmError::Internal(format!("Не удалось открыть HTTP-порт {addr}: {e}")))
}

#[cfg(windows)]
fn terminate_port_owner(addr: SocketAddr) -> bool {
    use std::os::windows::process::CommandExt;
    // Повторно проверяем владельца после открытия дескриптора процесса.
    let script = r#"
$ErrorActionPreference = 'Stop'
function Get-ListenerOwner {
    Get-NetTCPConnection -State Listen -LocalPort $env:OPENKKM_PORT |
        Where-Object { $_.LocalAddress -eq $env:OPENKKM_IP -or
            ($env:OPENKKM_IP -eq '127.0.0.1' -and $_.LocalAddress -eq '0.0.0.0') } |
        Select-Object -ExpandProperty OwningProcess -Unique
}
$owners = @(Get-ListenerOwner)
if ($owners.Count -ne 1 -or $owners[0] -eq [int]$env:OPENKKM_SELF) { exit 1 }
$p = Get-Process -Id $owners[0]
$null = $p.Handle
$name = [IO.Path]::GetFileName($p.Path)
if ($name -notlike 'openkkm*.exe' -or $name -like '*addin*') { exit 1 }
if ($p.Id -notin @(Get-ListenerOwner) -or $p.HasExited) { exit 1 }
$p.Kill()
if (-not $p.WaitForExit(3000)) { exit 1 }
exit 0
"#;
    let ok = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("OPENKKM_PORT", addr.port().to_string())
        .env("OPENKKM_IP", addr.ip().to_string())
        .env("OPENKKM_SELF", std::process::id().to_string())
        .creation_flags(0x0800_0000)
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        tracing::warn!(%addr,"Не удалось подтвердить или завершить процесс OpenKKM на занятом порту");
    }
    ok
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

    let cert =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .map_err(|e| {
                OpenKkmError::Internal(format!("Failed to generate self-signed TLS cert: {e}"))
            })?;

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
            openkkm_core::OpenKkmError::Internal(format!("Windows Service dispatcher error: {e}"))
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
            service_control_handler::register(
                SERVICE_NAME,
                move |control_event| match control_event {
                    ServiceControl::Stop | ServiceControl::Shutdown => {
                        let _ = shutdown_tx.send(true);
                        ServiceControlHandlerResult::NoError
                    }
                    ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                    _ => ServiceControlHandlerResult::NotImplemented,
                },
            )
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
        if !config.server.data_dir.is_empty() {
            if let Some(dir) = cfg_path.parent() {
                config.server.data_dir = dir.join(&config.server.data_dir).display().to_string();
            }
        }
        // Already managed by Windows Service Control Manager, skip per-user HKCU Run.
        config.server.auto_start = false;

        let rt = tokio::runtime::Runtime::new().map_err(|e| {
            openkkm_core::OpenKkmError::Internal(format!("Tokio runtime error: {e}"))
        })?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn graceful_takeover_targets_only_the_bound_socket(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (previous, replaced) = graceful_bind("127.0.0.1:0".parse()?).await?;
        assert!(!replaced);
        let addr = previous.local_addr()?;
        let neighbour = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let server = tokio::spawn(async move {
            let (socket, _) = previous.accept().await?;
            let mut reader = BufReader::new(socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                if reader.read_line(&mut headers).await? == 0 {
                    break;
                }
            }
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await?;
            Ok::<_, std::io::Error>(headers)
        });
        let (listener, replaced) = graceful_bind(addr).await?;
        let headers = server.await??.to_ascii_lowercase();
        assert!(headers.starts_with("post /api/shutdown "));
        assert!(headers.contains("\r\nx-openkkm-takeover: 1\r\n"));
        assert!(replaced);
        assert_eq!(listener.local_addr()?, addr);
        assert_ne!(neighbour.local_addr()?, addr);
        Ok(())
    }
}
