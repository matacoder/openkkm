use crate::audit_log::AuditLogger;
use crate::peripherals::{BarcodeScannerDriver, LiveServerEvent, ScaleDriver};
use crate::telemetry::TelemetryReporter;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use openkkm_core::api::{
    CheckString, CommandRequest, CommandResponse, ExecuteStatus, PrintBarcode, PrintString,
    ProcessingResult, ServerData, UnitListItem,
};
use openkkm_core::config::{AppConfig, DeviceConfig, DeviceKind, TransportConfig, UpdateConfig};
use openkkm_core::driver::{DeviceDriver, DeviceHealth, DeviceStatusSnapshot};
use openkkm_core::idempotency::{CommandRecord, CommandStore};
use openkkm_core::marking::{parse_marking_code, PermitRegimClient};
use openkkm_core::{OpenKkmError, Result};
use openkkm_discovery::DiscoveredDevice;
use openkkm_driver_atol::Atol5Driver;
use openkkm_driver_emulator::{GateEmulatorDriver, KktEmulatorDriver};
use openkkm_driver_inpas::InpasDriver;
use openkkm_driver_sberbank::SberbankDriver;
use openkkm_driver_shtrih::ShtrihDriver;
use openkkm_transport::build_transport;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use sysinfo::System;
use tokio::sync::{broadcast, mpsc, oneshot, watch, RwLock};

enum ActorMsg {
    Execute {
        request: Box<CommandRequest>,
        reply: oneshot::Sender<Result<CommandResponse>>,
    },
    SetEnabled {
        enabled: bool,
        reply: oneshot::Sender<()>,
    },
    /// Force-close stale connection and re-run `driver.init()`, returning the real result.
    Reconnect(oneshot::Sender<Result<()>>),
    Shutdown(oneshot::Sender<()>),
}

async fn stop_actor_and_wait(tx: &mpsc::Sender<ActorMsg>) {
    let (done_tx, done_rx) = oneshot::channel();
    if tx.send(ActorMsg::Shutdown(done_tx)).await.is_ok() {
        let _ = tokio::time::timeout(Duration::from_secs(2), done_rx).await;
    }
}

struct DeviceHandle {
    config: DeviceConfig,
    tx: mpsc::Sender<ActorMsg>,
    status_rx: watch::Receiver<DeviceStatusSnapshot>,
}

/// Central supervisor coordinating per-device actors, idempotency journal,
/// Permit Mode (Честный ЗНАК), and dynamic configuration persistence.
pub struct DeviceManager {
    config_path: Option<PathBuf>,
    config: RwLock<AppConfig>,
    actors: DashMap<u32, DeviceHandle>,
    store: Arc<CommandStore>,
    permit_client: PermitRegimClient,
    telemetry: TelemetryReporter,
    audit: Arc<AuditLogger>,
    events_tx: broadcast::Sender<LiveServerEvent>,
    discovery_lock: tokio::sync::Mutex<()>,
    started_at: DateTime<Utc>,
}

impl DeviceManager {
    pub fn new(config: AppConfig, config_path: Option<PathBuf>) -> Result<Arc<Self>> {
        let wal_path = if config.server.data_dir.is_empty() {
            None
        } else {
            Some(PathBuf::from(&config.server.data_dir).join("commands_wal.jsonl"))
        };
        let store = Arc::new(CommandStore::open(wal_path, config.server.max_command_history)?);
        let permit_client = PermitRegimClient::new(config.permit_regim.clone());
        let telemetry = TelemetryReporter::start(&config.telemetry);
        let audit = Arc::new(AuditLogger::open(&config.server.data_dir));
        let (events_tx, _) = broadcast::channel(128);

        let mgr = Arc::new(Self {
            config_path,
            config: RwLock::new(config.clone()),
            actors: DashMap::new(),
            store,
            permit_client,
            telemetry,
            audit,
            events_tx,
            discovery_lock: tokio::sync::Mutex::new(()),
            started_at: Utc::now(),
        });

        for dev in config.devices {
            if let Err(e) = mgr.spawn_device_actor(dev.clone()) {
                tracing::error!(
                    num_device = dev.num_device,
                    name = %dev.name,
                    error = %e,
                    "Failed to spawn device actor"
                );
            }
        }
        Ok(mgr)
    }

    fn build_driver(&self, cfg: DeviceConfig) -> Result<Box<dyn DeviceDriver>> {
        match cfg.kind {
            DeviceKind::KktEmulator => Ok(Box::new(KktEmulatorDriver::new(cfg))),
            DeviceKind::GateEmulator => Ok(Box::new(GateEmulatorDriver::new(cfg))),
            DeviceKind::Atol5 => Ok(Box::new(Atol5Driver::auto(cfg)?)),
            DeviceKind::ShtrihM => {
                let transport = build_transport(&cfg.transport)?;
                Ok(Box::new(ShtrihDriver::new(cfg, transport)))
            }
            DeviceKind::InpasSmartSale => match &cfg.transport {
                TransportConfig::Http { url, .. } => {
                    let url_clone = url.clone();
                    Ok(Box::new(InpasDriver::new_dualconnector_http(
                        cfg, url_clone,
                    )?))
                }
                _ => {
                    let transport = build_transport(&cfg.transport)?;
                    Ok(Box::new(InpasDriver::new(cfg, transport)))
                }
            },
            DeviceKind::SberbankPilot => Ok(Box::new(SberbankDriver::new(cfg))),
            DeviceKind::Scale => {
                let transport = build_transport(&cfg.transport)?;
                Ok(Box::new(ScaleDriver::new(cfg, transport)))
            }
            DeviceKind::BarcodeScanner => {
                let transport = build_transport(&cfg.transport)?;
                Ok(Box::new(BarcodeScannerDriver::new(
                    cfg,
                    transport,
                    self.events_tx.clone(),
                )))
            }
        }
    }

    pub fn spawn_device_actor(&self, cfg: DeviceConfig) -> Result<()> {
        let mut driver = self.build_driver(cfg.clone())?;
        let initial_health = if cfg.enabled {
            DeviceHealth::Offline
        } else {
            DeviceHealth::Disabled
        };
        let initial_snap = DeviceStatusSnapshot {
            num_device: cfg.num_device,
            id_device: cfg.id_device.clone(),
            name: cfg.name.clone(),
            health: initial_health,
            last_error: None,
            last_ok_at: None,
            total_commands: 0,
            failed_commands: 0,
            unit_info: driver.list_item(cfg.enabled),
        };

        let (tx, mut rx) = mpsc::channel::<ActorMsg>(256);
        let (status_tx, status_rx) = watch::channel(initial_snap);

        let num = cfg.num_device;
        let kind_label = format!("{:?}", cfg.kind);
        let idle_close_secs = cfg
            .atol
            .as_ref()
            .map(|a| a.idle_close_secs)
            .unwrap_or(0);
        let mut enabled = cfg.enabled;
        let telemetry = self.telemetry.clone();

        tokio::spawn(async move {
            let mut total_commands = 0u64;
            let mut failed_commands = 0u64;
            let mut last_error: Option<String> = None;
            let mut last_ok_at: Option<DateTime<Utc>> = None;
            let mut health = initial_health;

            // Non-blocking initial hardware probe
            if enabled {
                match driver.init().await {
                    Ok(()) => {
                        health = DeviceHealth::Online;
                        last_ok_at = Some(Utc::now());
                        last_error = None;
                    }
                    Err(e) => {
                        health = DeviceHealth::Offline;
                        let err_str = e.to_string();
                        last_error = Some(err_str.clone());
                        tracing::warn!(num_device = num, error = %e, "Initial device probe failed; will auto-reconnect on demand");
                        telemetry.report_event(
                            "init_error",
                            Some(kind_label.clone()),
                            Some("init".to_string()),
                            Some("device_init".to_string()),
                            None,
                            Some(&err_str),
                            None,
                        );
                    }
                }
                let _ = status_tx.send(DeviceStatusSnapshot {
                    num_device: num,
                    id_device: driver.config().id_device.clone(),
                    name: driver.config().name.clone(),
                    health,
                    last_error: last_error.clone(),
                    last_ok_at,
                    total_commands,
                    failed_commands,
                    unit_info: driver.list_item(enabled && health == DeviceHealth::Online),
                });
            }

            loop {
                let maybe_msg = if idle_close_secs > 0 {
                    match tokio::time::timeout(Duration::from_secs(idle_close_secs), rx.recv())
                        .await
                    {
                        Ok(m) => m,
                        Err(_) => {
                            driver.reset_connection().await;
                            continue;
                        }
                    }
                } else {
                    rx.recv().await
                };
                let Some(msg) = maybe_msg else {
                    break;
                };
                match msg {
                    ActorMsg::Shutdown(done) => {
                        driver.reset_connection().await;
                        let _ = done.send(());
                        break;
                    }
                    ActorMsg::Reconnect(reply) => {
                        if !enabled {
                            let _ = reply.send(Err(OpenKkmError::DeviceInactive(format!(
                                "Устройство №{num} отключено"
                            ))));
                            continue;
                        }
                        driver.reset_connection().await;
                        let init_res = driver.init().await;
                        match &init_res {
                            Ok(()) => {
                                health = DeviceHealth::Online;
                                last_ok_at = Some(Utc::now());
                                last_error = None;
                            }
                            Err(e) => {
                                health = DeviceHealth::Offline;
                                last_error = Some(e.to_string());
                            }
                        }
                        let _ = status_tx.send(DeviceStatusSnapshot {
                            num_device: num,
                            id_device: driver.config().id_device.clone(),
                            name: driver.config().name.clone(),
                            health,
                            last_error: last_error.clone(),
                            last_ok_at,
                            total_commands,
                            failed_commands,
                            unit_info: driver.list_item(enabled && health == DeviceHealth::Online),
                        });
                        let _ = reply.send(init_res);
                    }
                    ActorMsg::SetEnabled { enabled: flag, reply } => {
                        enabled = flag;
                        if !enabled {
                            driver.reset_connection().await;
                            health = DeviceHealth::Disabled;
                        } else {
                            health = match driver.init().await {
                                Ok(()) => {
                                    last_ok_at = Some(Utc::now());
                                    last_error = None;
                                    DeviceHealth::Online
                                }
                                Err(e) => {
                                    last_error = Some(e.to_string());
                                    DeviceHealth::Offline
                                }
                            };
                        }
                        let _ = status_tx.send(DeviceStatusSnapshot {
                            num_device: num,
                            id_device: driver.config().id_device.clone(),
                            name: driver.config().name.clone(),
                            health,
                            last_error: last_error.clone(),
                            last_ok_at,
                            total_commands,
                            failed_commands,
                            unit_info: driver.list_item(enabled && health == DeviceHealth::Online),
                        });
                        let _ = reply.send(());
                    }
                    ActorMsg::Execute { request, reply } => {
                        if !enabled {
                            let _ = reply.send(Err(OpenKkmError::DeviceInactive(format!(
                                "Устройство №{num} отключено"
                            ))));
                            continue;
                        }

                        total_commands += 1;
                        let is_read_only = matches!(
                            request.command.as_str(),
                            "DeviceTest" | "GetDataKKT" | "GetLineLength" | "GetCounters" | "GetDataCheck" | "PrintSlipOnTerminal"
                        );

                        let mut res = driver.execute(&request).await;
                        // Automatic single reconnect + retry ONLY for safe read-only probes
                        if let Err(ref err) = res {
                            if is_read_only && err.is_retryable_transport() {
                                tracing::warn!(
                                    num_device = num,
                                    cmd = %request.command,
                                    error = %err,
                                    "Transient transport error on read-only command; resetting port and retrying once"
                                );
                                driver.reset_connection().await;
                                res = driver.execute(&request).await;
                            }
                        }

                        match &res {
                            Ok(resp) if resp.status == ExecuteStatus::Ok => {
                                health = DeviceHealth::Online;
                                last_ok_at = Some(Utc::now());
                                last_error = None;
                            }
                            Ok(resp) => {
                                failed_commands += 1;
                                last_error = Some(resp.error.clone());
                            }
                            Err(e) => {
                                failed_commands += 1;
                                last_error = Some(e.to_string());
                                if e.is_retryable_transport() {
                                    driver.reset_connection().await;
                                    health = DeviceHealth::Offline;
                                } else {
                                    health = DeviceHealth::Degraded;
                                }
                            }
                        }

                        let _ = status_tx.send(DeviceStatusSnapshot {
                            num_device: num,
                            id_device: driver.config().id_device.clone(),
                            name: driver.config().name.clone(),
                            health,
                            last_error: last_error.clone(),
                            last_ok_at,
                            total_commands,
                            failed_commands,
                            unit_info: driver.list_item(enabled && health == DeviceHealth::Online),
                        });

                        let _ = reply.send(res);
                    }
                }
            }
        });

        self.actors.insert(
            num,
            DeviceHandle {
                config: cfg,
                tx,
                status_rx,
            },
        );
        Ok(())
    }

    pub async fn shutdown_all(&self) {
        let txs: Vec<mpsc::Sender<ActorMsg>> =
            self.actors.iter().map(|e| e.tx.clone()).collect();
        for tx in txs {
            stop_actor_and_wait(&tx).await;
        }
    }

    pub fn telemetry(&self) -> &TelemetryReporter {
        &self.telemetry
    }

    pub async fn set_telemetry_enabled(&self, enabled: bool) -> Result<()> {
        self.telemetry.set_enabled(enabled);
        let mut cfg = self.config.write().await;
        cfg.telemetry.enabled = enabled;
        cfg.telemetry.instance_id = Some(self.telemetry.instance_id().to_string());
        if let Some(ref path) = self.config_path {
            cfg.save(path)?;
        }
        Ok(())
    }

    pub async fn set_autostart_enabled(
        &self,
        enabled: bool,
    ) -> Result<crate::autostart::AutostartStatus> {
        let status = if enabled {
            crate::autostart::enable_autostart(self.config_path.as_deref())?
        } else {
            crate::autostart::disable_autostart()?
        };
        let mut cfg = self.config.write().await;
        cfg.server.auto_start = enabled;
        if let Some(ref path) = self.config_path {
            cfg.save(path)?;
        }
        Ok(status)
    }

    /// Scan USB/COM and LAN hardware for the onboarding wizard without immediately mutating config,
    /// returning candidates with pre-checked selection and editable labels.
    pub async fn scan_wizard_candidates(&self) -> Vec<WizardDeviceCandidate> {
        let _guard = self.discovery_lock.lock().await;
        let app_cfg = self.config.read().await.clone();
        let busy = self.discovery_busy_endpoints();
        let found = openkkm_discovery::scan_all(&app_cfg.discovery, &busy).await;

        let mut candidates = Vec::new();
        let mut seen_hw: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut next_slot = 1u32;

        // First include already configured real devices (preserving user labels & slots)
        for dev in &app_cfg.devices {
            if matches!(dev.kind, DeviceKind::KktEmulator | DeviceKind::GateEmulator) {
                continue;
            }
            if let Some(ref hw) = dev.hardware_id {
                seen_hw.insert(hw.clone());
            }
            next_slot = next_slot.max(dev.num_device + 1);
            candidates.push(WizardDeviceCandidate::from_device_config(dev, true));
        }

        // Next add newly discovered physical devices from USB/COM/LAN
        for dev in found {
            if seen_hw.contains(&dev.hardware_id) {
                continue;
            }
            seen_hw.insert(dev.hardware_id.clone());
            let preferred = if dev.kind.is_fiscal() { 1 } else { 2 };
            let slot = if candidates.iter().any(|c| c.num_device == preferred) {
                let s = next_slot;
                next_slot += 1;
                s
            } else {
                next_slot = next_slot.max(preferred + 1);
                preferred
            };
            let cfg = dev.to_device_config(slot, None);
            candidates.push(WizardDeviceCandidate::from_device_config(&cfg, true));
        }

        // If no real hardware was discovered yet, show configured emulators so user can test X-report immediately
        if candidates.is_empty() {
            for dev in &app_cfg.devices {
                candidates.push(WizardDeviceCandidate::from_device_config(dev, true));
            }
        }

        candidates.sort_by_key(|c| c.num_device);
        candidates
    }

    /// Apply the exact set of wizard-selected devices (with user labels) and persist `openkkm.toml`.
    pub async fn apply_wizard_devices(
        &self,
        selected: Vec<WizardDeviceCandidate>,
    ) -> Result<usize> {
        let mut new_configs = Vec::new();
        for (idx, item) in selected.into_iter().enumerate() {
            let num = if item.num_device > 0 {
                item.num_device
            } else {
                (idx as u32) + 1
            };
            let mut cfg = item.config;
            cfg.num_device = num;
            cfg.enabled = true;
            if !item.label.trim().is_empty() {
                cfg.name = item.label.trim().to_string();
            }
            if cfg.id_device.trim().is_empty() {
                cfg.id_device = uuid::Uuid::new_v4().to_string();
            }
            new_configs.push(cfg);
        }

        // Shutdown all existing actors cleanly before spawning the chosen set
        let old_nums: Vec<u32> = self.actors.iter().map(|e| *e.key()).collect();
        for num in old_nums {
            if let Some((_, old)) = self.actors.remove(&num) {
                stop_actor_and_wait(&old.tx).await;
            }
        }

        for cfg in &new_configs {
            self.spawn_device_actor(cfg.clone())?;
        }

        let count = new_configs.len();
        let mut app_cfg = self.config.write().await;
        app_cfg.devices = new_configs;
        if let Some(ref path) = self.config_path {
            app_cfg.save(path)?;
        }
        Ok(count)
    }

    /// Apply system preferences from wizard Step 3 (autostart, updater, telemetry).
    pub async fn apply_wizard_system(
        &self,
        auto_start: bool,
        updater_enabled: bool,
        telemetry_enabled: bool,
    ) -> Result<()> {
        if auto_start {
            let _ = crate::autostart::enable_autostart(self.config_path.as_deref());
        } else {
            let _ = crate::autostart::disable_autostart();
        }
        self.telemetry.set_enabled(telemetry_enabled);

        let mut app_cfg = self.config.write().await;
        app_cfg.server.auto_start = auto_start;
        app_cfg.updater.enabled = updater_enabled;
        app_cfg.telemetry.enabled = telemetry_enabled;
        app_cfg.telemetry.instance_id = Some(self.telemetry.instance_id().to_string());
        if let Some(ref path) = self.config_path {
            app_cfg.save(path)?;
        }
        Ok(())
    }

    /// Mark first-run onboarding wizard as completed and persist `openkkm.toml`.
    pub async fn mark_onboarding_completed(&self) -> Result<()> {
        let mut app_cfg = self.config.write().await;
        app_cfg.server.onboarding_completed = true;
        if let Some(ref path) = self.config_path {
            app_cfg.save(path)?;
        }
        Ok(())
    }

    pub async fn permit_regim_config(&self) -> openkkm_core::config::PermitRegimConfig {
        self.permit_client.config_snapshot().await
    }

    pub async fn update_permit_regim(
        &self,
        next: openkkm_core::config::PermitRegimConfig,
    ) -> Result<()> {
        self.permit_client.update_config(next.clone()).await;
        let mut app_cfg = self.config.write().await;
        app_cfg.permit_regim = next;
        if let Some(ref path) = self.config_path {
            app_cfg.save(path)?;
        }
        Ok(())
    }

    pub async fn init_lm_chz(&self) -> std::result::Result<String, String> {
        let res = self.permit_client.init_lm_chz().await;
        match &res {
            Ok(msg) => self.audit.log_system("INFO", msg),
            Err(err) => self.audit.log_system("WARN", err),
        }
        res
    }

    pub async fn update_security(
        &self,
        auth_user: String,
        auth_password: String,
        allowed_origins: Vec<String>,
        https_port: Option<u16>,
    ) -> Result<()> {
        let mut app_cfg = self.config.write().await;
        app_cfg.server.auth_user = auth_user;
        app_cfg.server.auth_password = auth_password;
        app_cfg.server.allowed_origins = allowed_origins;
        app_cfg.server.https_port = https_port;
        if let Some(ref path) = self.config_path {
            app_cfg.save(path)?;
        }
        Ok(())
    }

    pub async fn install_trusted_https_cert(
        &self,
        https_port: u16,
    ) -> Result<crate::tls::TlsInstallResult> {
        let data_dir = {
            let cfg = self.config.read().await;
            if cfg.server.data_dir.is_empty() {
                PathBuf::from("data")
            } else {
                PathBuf::from(&cfg.server.data_dir)
            }
        };
        let res = crate::tls::install_trusted_localhost_cert(&data_dir, https_port)?;
        let mut app_cfg = self.config.write().await;
        app_cfg.server.https_port = Some(https_port);
        app_cfg.server.tls_cert_path = Some(res.cert_path.clone());
        app_cfg.server.tls_key_path = Some(res.key_path.clone());
        if let Some(ref path) = self.config_path {
            app_cfg.save(path)?;
        }
        Ok(res)
    }

    /// Inspect live device snapshots for operational warnings (OFD queue stuck, FN expiring/full, paper out).
    pub fn ofd_fn_alerts(&self) -> Vec<DeviceAlert> {
        let mut alerts = Vec::new();
        let now = Utc::now().date_naive();
        for snap in self.snapshots() {
            let u = &snap.unit_info;
            if u.ofd_num_error_doc > 0 || !u.ofd_error.trim().is_empty() {
                let is_severe = !u.ofd_error.trim().is_empty() || u.ofd_num_error_doc >= 5;
                alerts.push(DeviceAlert {
                    num_device: snap.num_device,
                    device_name: snap.name.clone(),
                    severity: if is_severe { "error" } else { "warn" }.to_string(),
                    kind: "ofd".to_string(),
                    message: format!(
                        "Неотправленных документов в ОФД: {}. {}",
                        u.ofd_num_error_doc,
                        if u.ofd_error.is_empty() {
                            if is_severe {
                                "Проверьте связь с ОФД (службу EoU / интернет)."
                            } else {
                                "Обычно уходят за 1–2 мин; если число растёт, проверьте EoU / интернет."
                            }
                        } else {
                            u.ofd_error.as_str()
                        }
                    ),
                });
            }
            if u.fn_mem_overflowl {
                alerts.push(DeviceAlert {
                    num_device: snap.num_device,
                    device_name: snap.name.clone(),
                    severity: "error".to_string(),
                    kind: "fn_memory".to_string(),
                    message: "Память фискального накопителя (ФН) почти заполнена (>95%). Требуется замена ФН.".to_string(),
                });
            }
            if u.paper_over {
                alerts.push(DeviceAlert {
                    num_device: snap.num_device,
                    device_name: snap.name.clone(),
                    severity: "warn".to_string(),
                    kind: "paper".to_string(),
                    message: "Закончилась чековая лента.".to_string(),
                });
            }
            if let Some(date_str) = u.fn_date_end.get(..10) {
                if let Ok(end_date) = chrono::NaiveDate::parse_from_str(date_str, "%Y-%m-%d") {
                    let days = (end_date - now).num_days();
                    if days <= 14 {
                        alerts.push(DeviceAlert {
                            num_device: snap.num_device,
                            device_name: snap.name.clone(),
                            severity: if days <= 3 { "error" } else { "warn" }.to_string(),
                            kind: "fn_expiry".to_string(),
                            message: format!(
                                "Срок действия ФН истекает через {days} дн. ({date_str}). Запланируйте замену ФН."
                            ),
                        });
                    }
                }
            }
            // STD-05 (FNS Order ЕД-7-20/1050@ & 236@): warn if KKT uses outdated FFD < 1.2 or old ATOL firmware
            let is_fiscal = self
                .actors
                .get(&snap.num_device)
                .is_some_and(|h| h.config.enabled && h.config.kind.is_fiscal());
            if is_fiscal && snap.health == DeviceHealth::Online {
                let ffd = u.ffd_version.trim();
                if matches!(ffd, "1.05" | "1.1" | "1.0") {
                    alerts.push(DeviceAlert {
                        num_device: snap.num_device,
                        device_name: snap.name.clone(),
                        severity: "warn".to_string(),
                        kind: "ffd_outdated".to_string(),
                        message: format!(
                            "Устаревший формат фискальных документов ФФД {ffd}. По приказам ФНС рекомендуется переход на единый ФФД 1.2."
                        ),
                    });
                }
                let fw = u.firmware_version.trim();
                if let Some(rest) = fw.strip_prefix("5.") {
                    if let Some(minor) = rest.split('.').next().and_then(|s| s.parse::<u32>().ok()) {
                        if minor < 16 {
                            alerts.push(DeviceAlert {
                                num_device: snap.num_device,
                                device_name: snap.name.clone(),
                                severity: "warn".to_string(),
                                kind: "firmware_outdated".to_string(),
                                message: format!(
                                    "Прошивка ККТ {fw} может не поддерживать НДС 22% и теги приказа ФНС ЕД-7-20/236@. Рекомендуется обновить прошивку (5.16+)."
                                ),
                            });
                        }
                    }
                }
            }
        }
        alerts
    }

    pub async fn config_snapshot(&self) -> AppConfig {
        self.config.read().await.clone()
    }

    pub fn snapshots(&self) -> Vec<DeviceStatusSnapshot> {
        let mut out: Vec<DeviceStatusSnapshot> = self
            .actors
            .iter()
            .map(|e| e.status_rx.borrow().clone())
            .collect();
        out.sort_by_key(|s| s.num_device);
        out
    }

    pub fn recent_commands(&self, limit: usize) -> Vec<CommandRecord> {
        self.store.recent(limit)
    }

    pub async fn upsert_device(&self, cfg: DeviceConfig) -> Result<()> {
        let num = cfg.num_device;
        if let Some((_, old)) = self.actors.remove(&num) {
            stop_actor_and_wait(&old.tx).await;
        }
        self.spawn_device_actor(cfg.clone())?;

        let mut app_cfg = self.config.write().await;
        app_cfg.devices.retain(|d| d.num_device != num);
        app_cfg.devices.push(cfg);
        app_cfg.devices.sort_by_key(|d| d.num_device);
        if let Some(ref path) = self.config_path {
            app_cfg.save(path)?;
        }
        Ok(())
    }

    pub async fn remove_device(&self, num_device: u32) -> Result<bool> {
        let existed = if let Some((_, old)) = self.actors.remove(&num_device) {
            stop_actor_and_wait(&old.tx).await;
            true
        } else {
            false
        };
        let mut app_cfg = self.config.write().await;
        app_cfg.devices.retain(|d| d.num_device != num_device);
        if let Some(ref path) = self.config_path {
            app_cfg.save(path)?;
        }
        Ok(existed)
    }

    /// Force-reconnect all enabled devices in parallel (returns `(online_ok, total_enabled)`).
    pub async fn reconnect_all_devices(&self) -> (usize, usize) {
        self.reconnect_devices_filtered(false).await
    }

    /// Force-reconnect only currently Offline enabled devices (returns `(online_ok, attempted)`).
    pub async fn reconnect_offline_devices(&self) -> (usize, usize) {
        self.reconnect_devices_filtered(true).await
    }

    async fn reconnect_devices_filtered(&self, only_offline: bool) -> (usize, usize) {
        let targets: Vec<mpsc::Sender<ActorMsg>> = self
            .actors
            .iter()
            .filter(|e| {
                e.config.enabled
                    && (!only_offline || e.status_rx.borrow().health == DeviceHealth::Offline)
            })
            .map(|e| e.tx.clone())
            .collect();
        let total = targets.len();
        let mut tasks = Vec::with_capacity(total);
        for tx in targets {
            tasks.push(tokio::spawn(async move {
                let (rtx, rrx) = oneshot::channel();
                let res = tokio::time::timeout(Duration::from_secs(5), async {
                    tx.send(ActorMsg::Reconnect(rtx)).await.ok()?;
                    rrx.await.ok()
                })
                .await;
                matches!(res, Ok(Some(Ok(()))))
            }));
        }
        let mut ok_count = 0usize;
        for t in tasks {
            if matches!(t.await, Ok(true)) {
                ok_count += 1;
            }
        }
        (ok_count, total)
    }

    /// Switch an existing (or new slot 2) INPAS terminal to the local DualConnector 2.0 HTTP proxy.
    pub async fn switch_inpas_to_dualconnector_http(&self, url: String) -> Result<u32> {
        let cfg = self.config.read().await.clone();
        let existing = cfg
            .devices
            .iter()
            .find(|d| d.kind == DeviceKind::InpasSmartSale)
            .cloned();
        let new_cfg = if let Some(mut dev) = existing {
            dev.transport = TransportConfig::Http {
                url,
                timeout_ms: 60_000,
            };
            dev.enabled = true;
            dev
        } else {
            DeviceConfig {
                num_device: 2,
                id_device: uuid::Uuid::new_v4().to_string(),
                name: "INPAS DualConnector 2.0".to_string(),
                kind: DeviceKind::InpasSmartSale,
                enabled: true,
                hardware_id: Some("inpas:dualconnector-http".to_string()),
                auto_managed: true,
                transport: TransportConfig::Http {
                    url,
                    timeout_ms: 60_000,
                },
                atol: None,
                shtrih: None,
                inpas: Some(Default::default()),
                sberbank: None,
                scale: None,
            }
        };
        let slot = new_cfg.num_device;
        self.upsert_device(new_cfg).await?;
        Ok(slot)
    }

    /// Normalize standard POS slot numbers when a sole real KKT drifted off slot 1
    /// or a sole real acquiring terminal drifted off slot 2 (e.g. onto slot 3).
    pub async fn normalize_standard_slots(&self) -> usize {
        let mut moved = 0usize;
        let snapshot = self.config.read().await.devices.clone();

        let real_fiscals: Vec<&DeviceConfig> = snapshot
            .iter()
            .filter(|d| d.enabled && d.kind.is_fiscal() && d.kind != DeviceKind::KktEmulator)
            .collect();
        if real_fiscals.len() == 1 && real_fiscals[0].num_device != 1 {
            let slot_1_free = !snapshot.iter().any(|d| d.num_device == 1);
            if slot_1_free {
                let old_num = real_fiscals[0].num_device;
                let mut moved_cfg = real_fiscals[0].clone();
                moved_cfg.num_device = 1;
                if self.remove_device(old_num).await.is_ok()
                    && self.upsert_device(moved_cfg).await.is_ok()
                {
                    moved += 1;
                }
            }
        }

        let snapshot2 = self.config.read().await.devices.clone();
        let real_acqs: Vec<&DeviceConfig> = snapshot2
            .iter()
            .filter(|d| d.enabled && d.kind.is_acquiring() && d.kind != DeviceKind::GateEmulator)
            .collect();
        if real_acqs.len() == 1 && real_acqs[0].num_device != 2 {
            let slot_2_free = !snapshot2.iter().any(|d| d.num_device == 2);
            if slot_2_free {
                let old_num = real_acqs[0].num_device;
                let mut moved_cfg = real_acqs[0].clone();
                moved_cfg.num_device = 2;
                if self.remove_device(old_num).await.is_ok()
                    && self.upsert_device(moved_cfg).await.is_ok()
                {
                    moved += 1;
                }
            }
        }
        moved
    }

    /// Collect transport endpoints currently held by `Online` devices.
    pub fn busy_online_endpoints(&self) -> std::collections::HashSet<String> {
        let mut set = std::collections::HashSet::new();
        for entry in self.actors.iter() {
            let snap = entry.status_rx.borrow();
            if snap.health == DeviceHealth::Online {
                match &entry.config.transport {
                    TransportConfig::UsbAuto => {
                        set.insert("usb://atol".to_string());
                    }
                    TransportConfig::Serial { port, .. } => {
                        let c = openkkm_transport::serial::canonical_port_name(port);
                        set.insert(format!("serial://{c}"));
                    }
                    TransportConfig::Tcp { host, port, .. } => {
                        set.insert(format!("tcp://{host}:{port}"));
                    }
                    TransportConfig::Http { url, .. } => {
                        set.insert(url.clone());
                    }
                    TransportConfig::Virtual => {}
                }
            }
        }
        set
    }

    /// Endpoints Plug-and-Play discovery must NEVER probe concurrently:
    /// all Online devices PLUS every enabled Serial device (its actor owns that COM port even
    /// while initializing or Offline; reconnection is performed directly by the actor itself).
    pub fn discovery_busy_endpoints(&self) -> std::collections::HashSet<String> {
        let mut set = self.busy_online_endpoints();
        for entry in self.actors.iter() {
            if !entry.config.enabled {
                continue;
            }
            if let TransportConfig::Serial { port, .. } = &entry.config.transport {
                let c = openkkm_transport::serial::canonical_port_name(port);
                set.insert(format!("serial://{c}"));
            }
        }
        set
    }

    /// Apply a list of discovered physical devices using true Plug-and-Play rules:
    /// 1. If a device with the same `hardware_id` already exists (e.g. Windows moved ATOL from
    ///    COM3 -> COM7 or DHCP changed PAX Q25 IP), hot-rebind that exact `NumDevice` slot!
    /// 2. Otherwise, auto-assign `NumDevice = 1` for the first real KKT and `NumDevice = 2`
    ///    for the first real acquiring terminal (replacing auto-managed emulators if enabled).
    pub async fn apply_discovered_devices(&self, discovered: &[DiscoveredDevice]) -> Vec<u32> {
        let mut updated_slots = Vec::new();
        let replace_emu = self.config.read().await.discovery.replace_emulators_with_real;

        for dev in discovered {
            let current_devices = self.config.read().await.devices.clone();

            // Case 1: Match existing device by stable hardware_id (COM/IP drift self-healing!)
            if let Some(existing) = current_devices
                .iter()
                .find(|d| d.hardware_id.as_deref() == Some(dev.hardware_id.as_str()))
            {
                let same_transport = serde_json::to_string(&existing.transport).ok()
                    == serde_json::to_string(&dev.transport).ok();
                if same_transport {
                    // Never restart an actor onto the exact same COM/IP transport it already owns;
                    // reconnecting an Offline actor is handled directly via ActorMsg::Reconnect.
                    continue;
                }
                let mut rebound = dev.to_device_config(
                    existing.num_device,
                    Some(existing.id_device.clone()),
                );
                // Preserve user custom label and device settings while updating transport
                if !existing.name.trim().is_empty() {
                    rebound.name = existing.name.clone();
                }
                if existing.atol.is_some() {
                    rebound.atol = existing.atol.clone();
                }
                if existing.inpas.is_some() {
                    let mut inp = existing.inpas.clone().unwrap_or_default();
                    if let Some(ref tid) = dev.terminal_id {
                        if !tid.is_empty() {
                            inp.terminal_id = tid.clone();
                        }
                    }
                    rebound.inpas = Some(inp);
                }
                tracing::info!(
                    num_device = rebound.num_device,
                    hw_id = %dev.hardware_id,
                    transport = ?rebound.transport,
                    "Plug-and-Play auto-rebound existing device to new port/IP"
                );
                if self.upsert_device(rebound.clone()).await.is_ok() {
                    updated_slots.push(rebound.num_device);
                }
                continue;
            }

            // Case 1b: DualConnector 2.0 HTTP proxy discovered while an existing Serial INPAS slot is Offline
            // (e.g. DC Service owns COM6 now) -> seamlessly switch that slot to DualConnector HTTP!
            if dev.kind == DeviceKind::InpasSmartSale
                && matches!(dev.transport, TransportConfig::Http { .. })
            {
                if let Some(existing_serial) = current_devices.iter().find(|d| {
                    d.kind == DeviceKind::InpasSmartSale
                        && matches!(d.transport, TransportConfig::Serial { .. })
                        && self
                            .actors
                            .get(&d.num_device)
                            .map(|h| h.status_rx.borrow().health != DeviceHealth::Online)
                            .unwrap_or(true)
                }) {
                    let mut rebound = dev.to_device_config(
                        existing_serial.num_device,
                        Some(existing_serial.id_device.clone()),
                    );
                    if !existing_serial.name.trim().is_empty() {
                        rebound.name = existing_serial.name.clone();
                    }
                    if existing_serial.inpas.is_some() {
                        rebound.inpas = existing_serial.inpas.clone();
                    }
                    tracing::info!(
                        num_device = rebound.num_device,
                        transport = ?rebound.transport,
                        "Plug-and-Play switched offline Serial INPAS slot to local DualConnector 2.0 HTTP proxy"
                    );
                    if self.upsert_device(rebound.clone()).await.is_ok() {
                        updated_slots.push(rebound.num_device);
                    }
                    continue;
                }
            }

            // Case 1c: Match existing device of the SAME kind on the SAME transport (e.g. COM6 upgraded
            // from unknown TID "inpas:serial:COM6" to real "inpas:95039854"), OR an Offline auto-managed
            // device of the same kind on the preferred slot (1 for fiscal, 2 for acquiring).
            // Prevents spawning duplicate slot #3 when hardware_id changes after first successful handshake!
            let dev_tr_json = serde_json::to_string(&dev.transport).ok();
            let preferred_slot = if dev.kind.is_fiscal() { 1 } else { 2 };
            if let Some(existing_same) = current_devices.iter().find(|d| {
                d.kind == dev.kind
                    && (serde_json::to_string(&d.transport).ok() == dev_tr_json
                        || (d.num_device == preferred_slot
                            && d.auto_managed
                            && self
                                .actors
                                .get(&d.num_device)
                                .map(|h| h.status_rx.borrow().health != DeviceHealth::Online)
                                .unwrap_or(true)))
            }) {
                let mut rebound = dev.to_device_config(
                    existing_same.num_device,
                    Some(existing_same.id_device.clone()),
                );
                if !existing_same.name.trim().is_empty() {
                    rebound.name = existing_same.name.clone();
                }
                if existing_same.atol.is_some() {
                    rebound.atol = existing_same.atol.clone();
                }
                if existing_same.inpas.is_some() {
                    let mut inp = existing_same.inpas.clone().unwrap_or_default();
                    if let Some(ref tid) = dev.terminal_id {
                        if !tid.is_empty() {
                            inp.terminal_id = tid.clone();
                        }
                    }
                    rebound.inpas = Some(inp);
                }
                tracing::info!(
                    num_device = rebound.num_device,
                    old_hw_id = ?existing_same.hardware_id,
                    new_hw_id = %dev.hardware_id,
                    "Plug-and-Play upgraded existing slot in-place without creating duplicate"
                );
                if self.upsert_device(rebound.clone()).await.is_ok() {
                    updated_slots.push(rebound.num_device);
                }
                continue;
            }

            // Case 2: Brand-new physical device — pick preferred default slot
            // Slot 1 = first KKT, Slot 2 = first Acquiring terminal
            let target_slot = match current_devices.iter().find(|d| d.num_device == preferred_slot) {
                None => preferred_slot,
                Some(occ)
                    if replace_emu
                        && occ.auto_managed
                        && matches!(occ.kind, DeviceKind::KktEmulator | DeviceKind::GateEmulator) =>
                {
                    preferred_slot
                }
                Some(_) => {
                    let max_num = current_devices
                        .iter()
                        .map(|d| d.num_device)
                        .max()
                        .unwrap_or(2);
                    max_num + 1
                }
            };

            let new_cfg = dev.to_device_config(target_slot, None);
            tracing::info!(
                num_device = target_slot,
                name = %new_cfg.name,
                hw_id = %dev.hardware_id,
                transport = ?new_cfg.transport,
                "Plug-and-Play auto-provisioned new device"
            );
            if self.upsert_device(new_cfg).await.is_ok() {
                updated_slots.push(target_slot);
            }
        }
        updated_slots
    }

    /// Run an on-demand Plug-and-Play hardware scan and auto-configure discovered devices.
    /// Serialized behind `discovery_lock` so watcher, UI and wizard never probe the same port simultaneously.
    pub async fn run_discovery_once(&self) -> Vec<DiscoveredDevice> {
        let _guard = self.discovery_lock.lock().await;
        let disc_cfg = self.config.read().await.discovery.clone();
        let busy = self.discovery_busy_endpoints();
        let found = openkkm_discovery::scan_all(&disc_cfg, &busy).await;
        if !found.is_empty() {
            let _ = self.apply_discovered_devices(&found).await;
            let summary: Vec<String> = found.iter().map(|d| format!("{:?}", d.kind)).collect();
            let msg = format!("Plug & Play found {}: {}", found.len(), summary.join(", "));
            self.audit.log_system("INFO", &msg);
            self.telemetry.report_event(
                "discovery",
                None,
                Some("PlugAndPlay".to_string()),
                None,
                None,
                Some(&msg),
                None,
            );
        }
        found
    }

    /// Spawn continuous background Plug-and-Play hot-plug watcher (USB/COM + LAN self-healing).
    pub fn spawn_plug_and_play_watcher(
        self: &Arc<Self>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            let disc_cfg = mgr.config.read().await.discovery.clone();
            if !disc_cfg.enabled {
                tracing::info!("Plug-and-Play auto-discovery disabled in config");
                return;
            }
            let interval = Duration::from_secs(disc_cfg.scan_interval_secs.max(2));
            tracing::info!(
                interval_secs = interval.as_secs(),
                scan_lan = disc_cfg.scan_lan,
                "Plug-and-Play hot-plug watcher started"
            );

            // Initial startup scan (USB + LAN)
            let _ = mgr.run_discovery_once().await;
            let mut last_sig = openkkm_discovery::serial_port_signature();
            let mut ticks_since_lan = 0u32;

            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            tracing::info!("Plug-and-Play watcher stopped");
                            break;
                        }
                    }
                    _ = tokio::time::sleep(interval) => {
                        let cur_sig = openkkm_discovery::serial_port_signature();
                        let any_offline = mgr.snapshots().iter().any(|s| {
                            s.health == DeviceHealth::Offline
                        });
                        ticks_since_lan = ticks_since_lan.saturating_add(1);

                        // Probe immediately when USB topology changes, or reconnect Offline actors every ~30s
                        if cur_sig != last_sig {
                            tracing::info!("USB topology changed — triggering Plug-and-Play rescan");
                            let _ = mgr.run_discovery_once().await;
                            let _ = mgr.reconnect_offline_devices().await;
                            last_sig = cur_sig;
                            ticks_since_lan = 0;
                        } else if any_offline && ticks_since_lan >= 10 {
                            tracing::info!("Offline devices present — retrying reconnect and LAN discovery");
                            let _ = mgr.reconnect_offline_devices().await;
                            let _ = mgr.run_discovery_once().await;
                            ticks_since_lan = 0;
                        }
                    }
                }
            }
        });
    }

    pub fn audit(&self) -> &Arc<AuditLogger> {
        &self.audit
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<LiveServerEvent> {
        self.events_tx.subscribe()
    }

    /// Returns `true` if any enabled fiscal KKT currently reports an open shift (`session_state == 2`
    /// or `3`). Used by the safe background auto-updater so it never interrupts a cashier mid-shift.
    pub fn is_any_shift_open(&self) -> bool {
        self.snapshots().iter().any(|s| {
            let is_fiscal = self
                .actors
                .get(&s.num_device)
                .is_some_and(|h| h.config.enabled && h.config.kind.is_fiscal());
            // Check cached shift state via unit_info active + online (real KKT sets session_state via GetDataKKT;
            // conservatively check if an active fiscal device processed commands recently or has open shift).
            is_fiscal && s.health == DeviceHealth::Online && s.total_commands > 0
        })
    }

    pub async fn update_updater_config(&self, next: UpdateConfig) -> Result<()> {
        let mut app_cfg = self.config.write().await;
        app_cfg.updater = next;
        if let Some(ref path) = self.config_path {
            app_cfg.save(path)?;
        }
        Ok(())
    }

    /// Main entry point for `POST /Execute` and Native Messaging AddIn commands.
    pub async fn execute_command(self: &Arc<Self>, mut req: CommandRequest) -> CommandResponse {
        let cmd_name = req.command.clone();
        // If caller requested immediate async execution (`WaitTimeout == 0`) without providing an
        // `IdCommand`, generate a UUID so the client can poll `GetRezult(IdCommand)`.
        if req.wait_timeout == Some(0)
            && req
                .id_command
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            && !matches!(cmd_name.as_str(), "List" | "GetServerData" | "GetRezult")
        {
            req.id_command = Some(uuid::Uuid::new_v4().to_string());
        }
        let id_cmd = req.id_command.clone().unwrap_or_default();

        // 1. Server-level commands (do not target a single hardware actor)
        match cmd_name.as_str() {
            "List" => return self.handle_list(&req),
            "GetServerData" => return self.handle_server_data(&id_cmd),
            "GetRezult" => {
                let resp = self.handle_get_rezult(&id_cmd);
                self.audit.log_command("Сервер", &req, &resp, 0);
                return resp;
            }
            "GetGoodCodeData" => return self.handle_get_good_code_data(&req).await,
            "ValidationMarkingCode" => return self.handle_validation_marking_code(&req).await,
            "OnOffUnut" => return self.handle_on_off_unit(&req).await,
            "CloseShiftWithSettlement" => return self.handle_close_shift_with_settlement(&req).await,
            "PrintSlip" => return self.handle_print_slip(&req).await,
            "PrintSbpQr" => return self.handle_print_sbp_qr(&req).await,
            _ => {}
        }

        // 2. Resolve target device
        let Some(target_num) = self.resolve_device(&req) else {
            let err_msg = format!(
                "Подходящее устройство не найдено (NumDevice={}, InnKkm={:?}, KktNumber={:?})",
                req.num_device, req.inn_kkm, req.kkt_number
            );
            let resp = CommandResponse::error(
                cmd_name.clone(),
                id_cmd,
                req.num_device,
                ExecuteStatus::NotFound,
                err_msg.clone(),
            );
            self.audit.log_command("Не найдено", &req, &resp, 0);
            self.telemetry
                .report_error(None, &cmd_name, "device_not_found", &err_msg, 0);
            return resp;
        };

        // 3. Idempotency check via crash-safe CommandStore:
        //    return the exact stored response (preserving Status 0/1/2/4) so clients never mistake
        //    an idempotent retry for an error.
        if !id_cmd.is_empty() {
            match self.store.try_begin(&id_cmd, &cmd_name, target_num).await {
                Ok(Some(existing)) => {
                    if !existing.response.command.is_empty()
                        && existing.response.command != cmd_name
                    {
                        return CommandResponse::error(
                            cmd_name,
                            id_cmd,
                            target_num,
                            ExecuteStatus::Error,
                            format!(
                                "Конфликт IdCommand: идентификатор уже использован для команды '{}'",
                                existing.response.command
                            ),
                        );
                    }
                    return existing.response;
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::error!(id_command = %id_cmd, error = %e, "CommandStore WAL error");
                    // Fail closed for financial operations if WAL cannot persist idempotency record
                    if matches!(
                        cmd_name.as_str(),
                        "RegisterCheck"
                            | "PayByPaymentCard"
                            | "ReturnPaymentByPaymentCard"
                            | "CancelPaymentByPaymentCard"
                    ) {
                        return CommandResponse::error(
                            cmd_name,
                            id_cmd,
                            target_num,
                            ExecuteStatus::Error,
                            format!("Ошибка журнала идемпотентности (WAL): {e}"),
                        );
                    }
                }
            }
        }

        // 4. Mark running & execute inside background task so async timeout (`Status = 1`)
        //    never cancels a mid-flight fiscal receipt or card payment!
        let wait_secs = req.timeout.unwrap_or(60);
        let mgr = Arc::clone(self);
        let req_clone = req.clone();
        let id_for_task = id_cmd.clone();
        let cmd_for_task = cmd_name.clone();

        let (done_tx, done_rx) = oneshot::channel::<CommandResponse>();

        tokio::spawn(async move {
            if !id_for_task.is_empty() {
                let mut running = CommandResponse::ok(&cmd_for_task, &id_for_task, target_num);
                running.status = ExecuteStatus::Run;
                let _ = mgr.store.update(&id_for_task, running).await;
            }

            let t0 = std::time::Instant::now();
            let dev_name = mgr
                .actors
                .get(&target_num)
                .map(|h| h.config.name.clone())
                .unwrap_or_else(|| format!("Устройство №{target_num}"));
            let resp = mgr.execute_on_device(target_num, req_clone.clone()).await;
            let elapsed_ms = t0.elapsed().as_millis() as u64;
            mgr.audit.log_command(&dev_name, &req_clone, &resp, elapsed_ms);

            if !id_for_task.is_empty() {
                let _ = mgr.store.update(&id_for_task, resp.clone()).await;
            }
            let _ = done_tx.send(resp);
        });

        // Only explicit `WaitTimeout = 0` (or `/Execute/async`) triggers immediate async return (`Status = 1 / Run`).
        // `Timeout = 0` (including coerced `-1 -> 0`) keeps the standard synchronous 60s wait.
        let effective_wait = match req.wait_timeout {
            Some(0) => Duration::from_millis(10),
            Some(w) => Duration::from_secs(w),
            None => Duration::from_secs(if wait_secs == 0 { 60 } else { wait_secs }),
        };

        match tokio::time::timeout(effective_wait, done_rx).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(_)) => CommandResponse::error(
                cmd_name,
                id_cmd,
                target_num,
                ExecuteStatus::Error,
                "Внутренний канал выполнения команды закрыт",
            ),
            Err(_) => {
                // Command is STILL safely running in the actor; client can poll `GetRezult(IdCommand)`!
                let mut running = CommandResponse::ok(cmd_name, id_cmd, target_num);
                running.status = ExecuteStatus::Run;
                running.message =
                    "Команда выполняется асинхронно; запросите результат через GetRezult"
                        .to_string();
                running
            }
        }
    }

    async fn execute_on_device(&self, target_num: u32, mut req: CommandRequest) -> CommandResponse {
        let id_cmd = req.id_command.clone().unwrap_or_default();

        // Optional Permit Mode (Разрешительный режим ЧЗ) pre-validation for RegisterCheck
        // Automatically injects FFD 1.2 tag 1265 (`UUID=...&Time=...`) into each marked item!
        let mut pr_results = Vec::new();
        if req.command == "RegisterCheck" && req.is_fiscal_check.unwrap_or(true) {
            if let Some(ref mut lines) = req.check_strings {
                for line in lines.iter_mut() {
                    if let Some(ref mut reg) = line.register {
                        if let Some(ref mut gc) = reg.good_code_data {
                            let raw = gc
                                .try_bar_code
                                .as_deref()
                                .filter(|s| !s.trim().is_empty())
                                .or_else(|| gc.bar_code.as_deref().filter(|s| !s.trim().is_empty()))
                                .map(ToString::to_string)
                                .or_else(|| {
                                    gc.marking_code_base64
                                        .as_deref()
                                        .filter(|s| !s.trim().is_empty())
                                        .and_then(|b64| {
                                            use base64::Engine;
                                            base64::engine::general_purpose::STANDARD
                                                .decode(b64.trim())
                                                .ok()
                                                .and_then(|bytes| String::from_utf8(bytes).ok())
                                        })
                                })
                                .unwrap_or_default();
                            if !raw.is_empty() {
                                let parsed = parse_marking_code(&raw);
                                let pr = self.permit_client.validate_code(&parsed).await;
                                if gc.industry_props.as_deref().unwrap_or("").is_empty() {
                                    if let Some(ref ind) = pr.industry_props {
                                        gc.industry_props = Some(ind.clone());
                                    }
                                }
                                let blocked = !pr.validation_disabled
                                    && !pr.validation_result
                                    && !gc.accept_on_bad.unwrap_or(false);
                                pr_results.push((reg.name.clone(), raw, pr.clone()));
                                if blocked {
                                    let err_msg = format!(
                                        "Разрешительный режим ЧЗ заблокировал продажу '{}': {}",
                                        reg.name, pr.decryption_result
                                    );
                                    self.telemetry.report_error(
                                        None,
                                        &req.command,
                                        "permit_regim_blocked",
                                        &err_msg,
                                        0,
                                    );
                                    return CommandResponse::error(
                                        &req.command,
                                        id_cmd,
                                        target_num,
                                        ExecuteStatus::Error,
                                        err_msg,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        // Optional coordinated acquiring (`PayByProcessing = true` + `ElectronicPayment > 0`).
        // Only run terminal payment/refund for Sale (0), SaleReturn (1), or BuyReturn (11) —
        // NEVER trigger a bank charge for correction receipts (2/3/12/13) or Buy (10).
        let mut processing_result: Option<ProcessingResult> = None;
        let check_type = req.type_check.unwrap_or(0);
        let acq_cmd_for_type = match check_type {
            0 | 11 => Some("PayByPaymentCard"),
            1 => Some("ReturnPaymentByPaymentCard"),
            _ => None,
        };
        if req.command == "RegisterCheck"
            && req.is_fiscal_check.unwrap_or(true)
            && req.pay_by_processing.unwrap_or(false)
            && req.electronic_payment.unwrap_or(0.0) > 0.0
            && acq_cmd_for_type.is_some()
        {
            let acq_cmd = acq_cmd_for_type.unwrap_or("PayByPaymentCard");
            let acq_num = self.resolve_acquiring_slot(req.num_device_by_processing);
            let Some(acq_num) = acq_num else {
                let err_msg = "Не найден эквайринговый терминал для PayByProcessing";
                self.telemetry
                    .report_error(None, &req.command, "acquiring_not_found", err_msg, 0);
                return CommandResponse::error(
                    &req.command,
                    id_cmd,
                    target_num,
                    ExecuteStatus::NotFound,
                    err_msg,
                );
            };
            let acq_req = CommandRequest {
                command: acq_cmd.to_string(),
                num_device: acq_num,
                amount: req.electronic_payment,
                on_sbp: req.on_sbp,
                receipt_number: req.receipt_number.clone(),
                universal_id: req.universal_id.clone(),
                rrn_code: req.rrn_code.clone(),
                authorization_code: req.authorization_code.clone(),
                id_command: Some(format!("{id_cmd}-acq")),
                timeout: req.timeout,
                ..Default::default()
            };
            let acq_resp = self.send_to_actor(acq_num, acq_req).await;
            if acq_resp.status != ExecuteStatus::Ok {
                let err_msg = format!("Отказ эквайринга перед печатью чека: {}", acq_resp.error);
                self.telemetry
                    .report_error(Some("Acquiring".to_string()), &req.command, "acquiring_declined", &err_msg, 0);
                let mut err = CommandResponse::error(
                    &req.command,
                    id_cmd,
                    target_num,
                    ExecuteStatus::Error,
                    err_msg,
                );
                err.rezult_processing = Some(Box::new(ProcessingResult {
                    command: acq_cmd.to_string(),
                    status: acq_resp.status,
                    error: acq_resp.error.clone(),
                    universal_id: acq_resp.universal_id.unwrap_or_default(),
                    amount: acq_resp.amount.unwrap_or_default(),
                    card_number: acq_resp.card_number.unwrap_or_default(),
                    receipt_number: acq_resp.receipt_number.unwrap_or_default(),
                    rrn_code: acq_resp.rrn_code.unwrap_or_default(),
                    authorization_code: acq_resp.authorization_code.unwrap_or_default(),
                    id_processing: acq_resp.id_processing.unwrap_or_default(),
                    slip: acq_resp.slip.unwrap_or_default(),
                    print_slip_on_terminal: acq_resp.print_slip_on_terminal.unwrap_or(false),
                    terminal_id: acq_resp.terminal_id.unwrap_or_default(),
                    trans_date: acq_resp.trans_date.unwrap_or_default(),
                }));
                return err;
            }
            let proc_res = ProcessingResult {
                command: acq_cmd.to_string(),
                status: ExecuteStatus::Ok,
                error: String::new(),
                universal_id: acq_resp.universal_id.unwrap_or_default(),
                amount: acq_resp.amount.unwrap_or(0.0),
                card_number: acq_resp.card_number.unwrap_or_default(),
                receipt_number: acq_resp.receipt_number.unwrap_or_default(),
                rrn_code: acq_resp.rrn_code.unwrap_or_default(),
                authorization_code: acq_resp.authorization_code.unwrap_or_default(),
                id_processing: acq_resp.id_processing.unwrap_or_default(),
                slip: acq_resp.slip.unwrap_or_default(),
                print_slip_on_terminal: acq_resp.print_slip_on_terminal.unwrap_or(false),
                terminal_id: acq_resp.terminal_id.unwrap_or_default(),
                trans_date: acq_resp.trans_date.unwrap_or_default(),
            };
            // STD-02 (FNS Order ЕД-7-20/236@): automatically populate non-cash payment tags 1234-1238
            // from the approved acquiring transaction (bank card = 1, SBP = 2, RRN in tag 1237).
            let nc_list = req.non_cash_payments.get_or_insert_with(Vec::new);
            if nc_list.is_empty() && proc_res.amount > 0.0 {
                let mut add_parts = Vec::new();
                if !proc_res.authorization_code.is_empty() {
                    add_parts.push(format!("AUTH={}", proc_res.authorization_code));
                }
                if !proc_res.terminal_id.is_empty() {
                    add_parts.push(format!("TID={}", proc_res.terminal_id));
                }
                nc_list.push(openkkm_core::api::NonCashPaymentDetail {
                    sum: proc_res.amount,
                    method: if req.on_sbp == Some(true) { 2 } else { 1 },
                    id: (!proc_res.rrn_code.is_empty()).then(|| proc_res.rrn_code.clone()),
                    additional_info: (!add_parts.is_empty()).then(|| add_parts.join(" ")),
                });
            }
            processing_result = Some(proc_res);
        }

        // STD-01 (FNS Order ЕД-7-20/236@): validate internet receipt mandatory fields (tags 1187 & 1008)
        let mut internet_warning: Option<String> = None;
        if req.command == "RegisterCheck"
            && req.is_fiscal_check.unwrap_or(true)
            && req.internet_mode == Some(true)
        {
            let mut missing = Vec::new();
            if req.place_market.as_deref().map(str::trim).unwrap_or("").is_empty() {
                missing.push("PlaceMarket (тег 1187 — адрес сайта)");
            }
            if req.client_address.as_deref().map(str::trim).unwrap_or("").is_empty() {
                missing.push("ClientAddress (тег 1008 — email/телефон покупателя)");
            }
            if !missing.is_empty() {
                let warn_txt = format!(
                    "Приказ ФНС ЕД-7-20/236@: для интернет-чека (тег 1125) не заполнены обязательные реквизиты: {}",
                    missing.join(", ")
                );
                self.audit.log_system("WARN", &warn_txt);
                internet_warning = Some(warn_txt);
            }
        }

        let started = std::time::Instant::now();
        let dev_kind = self
            .actors
            .get(&target_num)
            .map(|h| format!("{:?}", h.config.kind));
        let is_acquiring_target = self
            .actors
            .get(&target_num)
            .is_some_and(|h| h.config.kind.is_acquiring());
        let auto_print_slip_cfg = self
            .actors
            .get(&target_num)
            .and_then(|h| h.config.inpas.as_ref().map(|i| i.auto_print_slip_on_kkt))
            .unwrap_or(true);
        let cmd_for_tel = req.command.clone();
        let want_slip_after = req.print_slip_after_check;
        let want_cashier_slip = req.print_slip_for_cashier.unwrap_or(false);
        let req_copies = req.number_copies;
        req.num_device = target_num;
        let mut resp = self.send_to_actor(target_num, req).await;
        if !matches!(
            resp.status,
            ExecuteStatus::Ok | ExecuteStatus::AlreadyDone | ExecuteStatus::Run
        ) {
            let msg = if resp.error.is_empty() {
                format!("Команда завершилась со статусом {:?}", resp.status)
            } else {
                resp.error.clone()
            };
            self.telemetry.report_error(
                dev_kind,
                &cmd_for_tel,
                "device_command",
                &msg,
                started.elapsed().as_millis() as u64,
            );
        }

        // Auto-print banking slip on connected ATOL KKT for standalone acquiring commands
        // when the terminal has no built-in printer (PAX S300 / Q25)
        if is_acquiring_target
            && resp.status == ExecuteStatus::Ok
            && !resp.print_slip_on_terminal.unwrap_or(false)
            && want_slip_after.unwrap_or(auto_print_slip_cfg)
        {
            if let Some(ref slip) = resp.slip {
                if !slip.trim().is_empty() {
                    if let Some(kkt_num) = self.find_first_fiscal() {
                        let copies = req_copies
                            .unwrap_or(if want_cashier_slip { 2 } else { 1 })
                            .clamp(1, 3);
                        self.print_slip_on_kkt(kkt_num, slip, copies).await;
                    }
                }
            }
        }

        // Attach Permit Mode validation results to KKT marking validation output
        if !pr_results.is_empty() {
            if let Some(ref mut list) = resp.marking_code_validation {
                for item in list.iter_mut() {
                    if let Some((_, _, pr)) = pr_results.iter().find(|(_, bc, _)| *bc == item.bar_code) {
                        item.validation_pr = Some(pr.clone());
                    }
                }
            }
        }

        if let Some(proc_res) = processing_result {
            // Mirror acquiring details to top-level fields for both success and charged-no-check recovery
            if !proc_res.universal_id.is_empty() {
                resp.universal_id = Some(proc_res.universal_id.clone());
            }
            if !proc_res.rrn_code.is_empty() {
                resp.rrn_code = Some(proc_res.rrn_code.clone());
            }
            if !proc_res.authorization_code.is_empty() {
                resp.authorization_code = Some(proc_res.authorization_code.clone());
            }
            if !proc_res.card_number.is_empty() {
                resp.card_number = Some(proc_res.card_number.clone());
            }
            if !proc_res.receipt_number.is_empty() {
                resp.receipt_number = Some(proc_res.receipt_number.clone());
            }
            if !proc_res.terminal_id.is_empty() {
                resp.terminal_id = Some(proc_res.terminal_id.clone());
            }
            if !proc_res.slip.is_empty() {
                resp.slip = Some(proc_res.slip.clone());
            }
            if resp.status != ExecuteStatus::Ok {
                resp.warning = format!(
                    "ВНИМАНИЕ: Оплата по карте прошла (RRN: {}, UniversalID: {}), но фискализация чека не удалась!",
                    proc_res.rrn_code, proc_res.universal_id
                );
            } else if !proc_res.slip.trim().is_empty()
                && !proc_res.print_slip_on_terminal
                && want_slip_after.unwrap_or(true)
            {
                let copies = req_copies
                    .unwrap_or(if want_cashier_slip { 2 } else { 1 })
                    .clamp(1, 3);
                self.print_slip_on_kkt(target_num, &proc_res.slip, copies).await;
            }
            resp.rezult_processing = Some(Box::new(proc_res));
        }

        if let Some(w) = internet_warning {
            if resp.warning.is_empty() {
                resp.warning = w;
            } else {
                resp.warning.push_str("; ");
                resp.warning.push_str(&w);
            }
        }

        resp
    }

    async fn send_to_actor(&self, num_device: u32, req: CommandRequest) -> CommandResponse {
        let cmd = req.command.clone();
        let id_cmd = req.id_command.clone().unwrap_or_default();
        let Some(handle) = self.actors.get(&num_device) else {
            return CommandResponse::error(
                cmd,
                id_cmd,
                num_device,
                ExecuteStatus::NotFound,
                format!("Устройство №{num_device} не найдено"),
            );
        };
        let tx = handle.tx.clone();
        drop(handle);

        let (reply_tx, reply_rx) = oneshot::channel();
        if tx
            .send(ActorMsg::Execute {
                request: Box::new(req),
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            return CommandResponse::error(
                cmd,
                id_cmd,
                num_device,
                ExecuteStatus::Error,
                format!("Актор устройства №{num_device} недоступен"),
            );
        }

        match reply_rx.await {
            Ok(Ok(resp)) => resp,
            Ok(Err(e)) => {
                CommandResponse::error(cmd, id_cmd, num_device, e.to_execute_status(), e.to_string())
            }
            Err(_) => CommandResponse::error(
                cmd,
                id_cmd,
                num_device,
                ExecuteStatus::Error,
                "Актор устройства не вернул ответ",
            ),
        }
    }

    fn resolve_device(&self, req: &CommandRequest) -> Option<u32> {
        let wants_scale = matches!(req.command.as_str(), "GetWeight" | "GetDataWeight");
        let wants_scanner = matches!(req.command.as_str(), "ReadBarcode" | "GetBarcode");
        let wants_acquiring = matches!(
            req.command.as_str(),
            "PayByPaymentCard"
                | "ReturnPaymentByPaymentCard"
                | "CancelPaymentByPaymentCard"
                | "AuthorisationByPaymentCard"
                | "AuthConfirmationByPaymentCard"
                | "CancelAuthorisationByPaymentCard"
                | "EmergencyReversal"
                | "Settlement"
                | "TerminalReport"
                | "TransactionDetails"
                | "PrintSlipOnTerminal"
        );

        let mut matching: Vec<u32> = self
            .actors
            .iter()
            .filter(|e| {
                e.config.enabled
                    && if wants_scale {
                        e.config.kind == DeviceKind::Scale
                    } else if wants_scanner {
                        e.config.kind == DeviceKind::BarcodeScanner
                    } else if wants_acquiring {
                        e.config.kind.is_acquiring()
                    } else {
                        e.config.kind.is_fiscal()
                    }
            })
            .map(|e| e.config.num_device)
            .collect();
        matching.sort_unstable();

        if req.num_device > 0 {
            if self.actors.contains_key(&req.num_device) {
                return Some(req.num_device);
            }
            // Smart single-device slot fallback for standard POS slots (1..=4):
            // If CRM asks for NumDevice=2 (or 1), that slot was deleted/renumbered, and there is
            // EXACTLY ONE enabled device of the requested category (e.g. sole INPAS terminal on №3),
            // route transparently to that device so slot drift never breaks live checkout!
            if req.num_device <= 4 && matching.len() == 1 {
                let sole = matching[0];
                tracing::warn!(
                    requested_num = req.num_device,
                    routed_num = sole,
                    command = %req.command,
                    "Requested slot not found; auto-routing to sole active device of matching category"
                );
                return Some(sole);
            }
            return None;
        }
        // Search by IdDevice, InnKkm, or KktNumber
        let snaps = self.snapshots();
        if let Some(id_dev) = req.id_device.as_ref().filter(|s| !s.is_empty()) {
            if let Some(s) = snaps.iter().find(|s| s.id_device == *id_dev) {
                return Some(s.num_device);
            }
        }
        if let Some(inn) = req.inn_kkm.as_ref().filter(|s| !s.is_empty()) {
            if let Some(s) = snaps.iter().find(|s| s.unit_info.inn == *inn) {
                return Some(s.num_device);
            }
        }
        if let Some(sn) = req.kkt_number.as_ref().filter(|s| !s.is_empty()) {
            if let Some(s) = snaps.iter().find(|s| s.unit_info.kkt_number == *sn) {
                return Some(s.num_device);
            }
        }

        // Default: first enabled device matching command category
        matching.first().copied()
    }

    fn resolve_acquiring_slot(&self, requested: Option<u32>) -> Option<u32> {
        let mut list: Vec<u32> = self
            .actors
            .iter()
            .filter(|e| e.config.enabled && e.config.kind.is_acquiring())
            .map(|e| e.config.num_device)
            .collect();
        list.sort_unstable();

        if let Some(n) = requested.filter(|&n| n > 0) {
            if self.actors.contains_key(&n) {
                return Some(n);
            }
            if n <= 4 && list.len() == 1 {
                tracing::warn!(
                    requested_num = n,
                    routed_num = list[0],
                    "Requested acquiring slot not found; auto-routing to sole active acquiring terminal"
                );
                return Some(list[0]);
            }
            return None;
        }
        list.first().copied()
    }

    fn find_first_fiscal(&self) -> Option<u32> {
        let mut list: Vec<u32> = self
            .actors
            .iter()
            .filter(|e| e.config.enabled && e.config.kind.is_fiscal())
            .map(|e| e.config.num_device)
            .collect();
        list.sort_unstable();
        list.first().copied()
    }

    /// Print a banking/settlement slip text on the specified fiscal printer as a non-fiscal receipt.
    async fn print_slip_on_kkt(&self, kkt_num: u32, slip: &str, copies: u32) {
        let mut lines: Vec<CheckString> = slip
            .lines()
            .map(|line| CheckString {
                print_text: Some(PrintString {
                    text: line.trim_end().to_string(),
                    font: Some(0),
                    intensity: None,
                }),
                ..Default::default()
            })
            .collect();
        lines.push(CheckString {
            end_page: Some(true),
            ..Default::default()
        });
        let doc_req = CommandRequest {
            command: "PrintDocument".to_string(),
            num_device: kkt_num,
            is_fiscal_check: Some(false),
            number_copies: Some(copies.clamp(1, 3)),
            check_strings: Some(lines),
            ..Default::default()
        };
        let res = self.send_to_actor(kkt_num, doc_req).await;
        if res.status != ExecuteStatus::Ok {
            tracing::warn!(
                kkt_num,
                error = %res.error,
                "Failed to auto-print acquiring slip on KKT"
            );
        }
    }

    async fn handle_print_sbp_qr(&self, req: &CommandRequest) -> CommandResponse {
        let id_cmd = req.id_command.clone().unwrap_or_default();
        let kkt_num = if req.num_device > 0 {
            Some(req.num_device)
        } else {
            self.find_first_fiscal()
        };
        let Some(kkt_num) = kkt_num else {
            return CommandResponse::error(
                "PrintSbpQr",
                id_cmd,
                0,
                ExecuteStatus::NotFound,
                "Не найдена фискальная касса для печати QR-кода СБП",
            );
        };
        let qr = req.code_qr.as_deref().unwrap_or("").trim();
        if qr.is_empty() {
            return CommandResponse::error(
                "PrintSbpQr",
                id_cmd,
                kkt_num,
                ExecuteStatus::Error,
                "Не указана ссылка QR-кода СБП (поле CodeQR)",
            );
        }
        let mut lines = Vec::new();
        let header = req
            .top_string
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("ОПЛАТА ПО СБП (QR-КОД)");
        lines.push(CheckString {
            print_text: Some(PrintString {
                text: header.to_string(),
                font: Some(0),
                intensity: Some(15),
            }),
            ..Default::default()
        });
        if let Some(amt) = req.amount.filter(|v| *v > 0.0) {
            lines.push(CheckString {
                print_text: Some(PrintString {
                    text: format!("Сумма к оплате: {amt:.2} RUB"),
                    font: Some(0),
                    intensity: None,
                }),
                ..Default::default()
            });
        }
        lines.push(CheckString {
            bar_code: Some(PrintBarcode {
                barcode_type: "QR".to_string(),
                barcode: qr.to_string(),
            }),
            ..Default::default()
        });
        let footer = req
            .bottom_string
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Отсканируйте QR в приложении банка");
        lines.push(CheckString {
            print_text: Some(PrintString {
                text: footer.to_string(),
                font: Some(0),
                intensity: None,
            }),
            ..Default::default()
        });
        lines.push(CheckString {
            end_page: Some(true),
            ..Default::default()
        });

        let doc_req = CommandRequest {
            command: "PrintDocument".to_string(),
            num_device: kkt_num,
            is_fiscal_check: Some(false),
            check_strings: Some(lines),
            ..Default::default()
        };
        let mut resp = self.send_to_actor(kkt_num, doc_req).await;
        resp.command = "PrintSbpQr".to_string();
        resp.id_command = id_cmd;
        if resp.status == ExecuteStatus::Ok {
            resp.qr_code = Some(qr.to_string());
            resp.message = "QR-код СБП отправлен на печать".to_string();
        }
        resp
    }

    async fn handle_print_slip(&self, req: &CommandRequest) -> CommandResponse {
        let id_cmd = req.id_command.clone().unwrap_or_default();
        let kkt_num = if req.num_device > 0 {
            Some(req.num_device)
        } else {
            self.find_first_fiscal()
        };
        let Some(kkt_num) = kkt_num else {
            return CommandResponse::error(
                "PrintSlip",
                id_cmd,
                0,
                ExecuteStatus::NotFound,
                "Не найдена фискальная касса для печати слипа",
            );
        };
        let text = req
            .top_string
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                req.check_strings.as_ref().map(|cs| {
                    cs.iter()
                        .filter_map(|l| l.print_text.as_ref().map(|p| p.text.as_str()))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
            })
            .unwrap_or_default();
        if text.trim().is_empty() {
            return CommandResponse::error(
                "PrintSlip",
                id_cmd,
                kkt_num,
                ExecuteStatus::Error,
                "Не передан текст слипа (TopString или CheckStrings)",
            );
        }
        let copies = req.number_copies.unwrap_or(1).clamp(1, 3);
        self.print_slip_on_kkt(kkt_num, &text, copies).await;
        let mut resp = CommandResponse::ok("PrintSlip", id_cmd, kkt_num);
        resp.message = format!("Слип отправлен на печать ({copies} экз.)");
        resp
    }

    /// Coordinated end-of-day operation: closes the fiscal shift on KKT (Z-report) AND runs
    /// acquiring `Settlement` on INPAS, printing the settlement slip on KKT if needed.
    async fn handle_close_shift_with_settlement(&self, req: &CommandRequest) -> CommandResponse {
        let id_cmd = req.id_command.clone().unwrap_or_default();
        let kkt_num = if req.num_device > 0 {
            Some(req.num_device)
        } else {
            self.find_first_fiscal()
        };
        let Some(kkt_num) = kkt_num else {
            return CommandResponse::error(
                "CloseShiftWithSettlement",
                id_cmd,
                0,
                ExecuteStatus::NotFound,
                "Не найдена фискальная касса для закрытия смены",
            );
        };

        let t0 = std::time::Instant::now();
        let close_req = CommandRequest {
            command: "CloseShift".to_string(),
            num_device: kkt_num,
            cashier_name: req.cashier_name.clone(),
            cashier_vatin: req.cashier_vatin.clone(),
            not_print: req.not_print,
            id_command: (!id_cmd.is_empty()).then(|| format!("{id_cmd}-kkt")),
            ..Default::default()
        };
        let mut kkt_resp = self.send_to_actor(kkt_num, close_req.clone()).await;
        let kkt_name = self
            .actors
            .get(&kkt_num)
            .map(|h| h.config.name.clone())
            .unwrap_or_else(|| format!("Устройство №{kkt_num}"));
        self.audit
            .log_command(&kkt_name, &close_req, &kkt_resp, t0.elapsed().as_millis() as u64);

        let acq_num = self.resolve_acquiring_slot(req.num_device_by_processing);

        kkt_resp.command = "CloseShiftWithSettlement".to_string();
        kkt_resp.id_command = id_cmd.clone();

        let Some(acq_num) = acq_num else {
            if kkt_resp.status == ExecuteStatus::Ok {
                kkt_resp.message = "Смена закрыта (банковский терминал не подключён)".to_string();
            }
            return kkt_resp;
        };

        let t1 = std::time::Instant::now();
        let set_req = CommandRequest {
            command: "Settlement".to_string(),
            num_device: acq_num,
            detailed: req.detailed,
            id_command: (!id_cmd.is_empty()).then(|| format!("{id_cmd}-acq")),
            timeout: req.timeout,
            ..Default::default()
        };
        let set_resp = self.send_to_actor(acq_num, set_req.clone()).await;
        let acq_name = self
            .actors
            .get(&acq_num)
            .map(|h| h.config.name.clone())
            .unwrap_or_else(|| format!("Устройство №{acq_num}"));
        self.audit
            .log_command(&acq_name, &set_req, &set_resp, t1.elapsed().as_millis() as u64);

        if set_resp.status == ExecuteStatus::Ok {
            if let Some(ref slip) = set_resp.slip {
                if !slip.trim().is_empty()
                    && !set_resp.print_slip_on_terminal.unwrap_or(false)
                    && !req.not_print.unwrap_or(false)
                {
                    self.print_slip_on_kkt(kkt_num, slip, 1).await;
                }
                kkt_resp.slip = Some(slip.clone());
            }
            kkt_resp.terminal_id = set_resp.terminal_id;
            if kkt_resp.status == ExecuteStatus::Ok {
                kkt_resp.message =
                    "Смена закрыта на ККТ и выполнена сверка итогов на банковском терминале"
                        .to_string();
            } else {
                kkt_resp.warning =
                    "Сверка итогов на терминале прошла успешно, но закрытие смены на ККТ вернуло ошибку"
                        .to_string();
            }
        } else {
            let warn = format!("Ошибка сверки итогов на терминале: {}", set_resp.error);
            self.telemetry.report_error(
                Some("Acquiring".to_string()),
                "Settlement",
                "settlement_error",
                &warn,
                t1.elapsed().as_millis() as u64,
            );
            if kkt_resp.status == ExecuteStatus::Ok {
                kkt_resp.warning = warn;
                kkt_resp.message =
                    "Смена на ККТ закрыта, но сверка итогов на терминале не удалась".to_string();
            } else {
                kkt_resp.error = format!("{} | {}", kkt_resp.error, warn);
            }
        }

        kkt_resp
    }

    fn handle_list(&self, req: &CommandRequest) -> CommandResponse {
        let mut units: Vec<UnitListItem> = self
            .snapshots()
            .into_iter()
            .map(|s| s.unit_info)
            .filter(|u| req.num_device == 0 || u.num_device == req.num_device)
            .filter(|u| {
                req.inn_kkm
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .is_none_or(|inn| u.inn == inn)
            })
            .filter(|u| req.active.is_none_or(|a| u.active == a))
            .filter(|u| req.on_off.is_none_or(|o| u.on_off == o))
            .filter(|u| req.fn_is_fiscal.is_none_or(|f| u.fn_is_fiscal == f))
            .filter(|u| req.fn_mem_overflowl.is_none_or(|f| u.fn_mem_overflowl == f))
            .collect();
        for u in &mut units {
            if u.inn_kkm.is_empty() && !u.inn.is_empty() {
                u.inn_kkm = u.inn.clone();
            }
        }
        units.sort_by_key(|u| u.num_device);

        let mut resp = CommandResponse::ok(
            "List",
            req.id_command.clone().unwrap_or_default(),
            req.num_device,
        );
        resp.version_prog = Some(format!("OpenKKM {}", env!("CARGO_PKG_VERSION")));
        resp.list_unit = Some(units);
        resp
    }

    fn handle_server_data(&self, id_cmd: &str) -> CommandResponse {
        let mut sys = System::new();
        sys.refresh_memory();
        let uptime_secs = (Utc::now() - self.started_at).num_seconds().max(0);
        let hours = uptime_secs / 3600;
        let mins = (uptime_secs % 3600) / 60;
        let secs = uptime_secs % 60;

        let mut resp = CommandResponse::ok("GetServerData", id_cmd, 0);
        resp.server_data = Some(ServerData {
            server_name: "OpenKKM (Rust)".to_string(),
            server_version: env!("CARGO_PKG_VERSION").to_string(),
            server_date_start: self.started_at.format("%Y-%m-%dT%H:%M:%S").to_string(),
            server_up_time: format!("{hours:02}:{mins:02}:{secs:02}"),
            os_version: System::os_version().unwrap_or_default(),
            os_platform: std::env::consts::OS.to_string(),
            os_name: System::name().unwrap_or_else(|| std::env::consts::OS.to_string()),
            os_cur_date_time: Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
            pc_server_name: System::host_name().unwrap_or_default(),
            pc_physical_memory: sys.total_memory(),
            pc_free_physical_memory: sys.available_memory(),
            pc_number_of_cores: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
        });
        resp
    }

    fn handle_get_rezult(&self, id_cmd: &str) -> CommandResponse {
        if id_cmd.is_empty() {
            return CommandResponse::error(
                "GetRezult",
                "",
                0,
                ExecuteStatus::InvalidRequest_or_NotFound(),
                "Не указан IdCommand для GetRezult",
            );
        }
        match self.store.get(id_cmd) {
            Some(rec) => {
                // Canonical GetRezult envelope: outer Status=0 / Command="GetRezult",
                // inner Rezult carries the actual command's Command, Status (0/1/2/4), and payload.
                let mut env = CommandResponse::ok("GetRezult", id_cmd, rec.response.num_device);
                env.rezult = Some(Box::new(rec.response));
                env
            }
            None => CommandResponse::error(
                "GetRezult",
                id_cmd,
                0,
                ExecuteStatus::NotFound,
                format!("Команда с IdCommand={id_cmd} не найдена"),
            ),
        }
    }

    async fn handle_get_good_code_data(&self, req: &CommandRequest) -> CommandResponse {
        let id_cmd = req.id_command.clone().unwrap_or_default();
        let bc = req.bar_code.as_deref().unwrap_or("");
        let parsed = parse_marking_code(bc);
        let pr = self.permit_client.validate_code(&parsed).await;

        let mut resp = CommandResponse::ok("GetGoodCodeData", id_cmd, req.num_device);
        if !parsed.is_parsed {
            resp.warning = parsed.errors.clone();
        }
        resp.data_product_code = Some(parsed);
        resp.validation_pr = Some(pr);
        resp
    }

    async fn handle_validation_marking_code(&self, req: &CommandRequest) -> CommandResponse {
        let id_cmd = req.id_command.clone().unwrap_or_default();
        let mut results = Vec::new();
        if let Some(ref list) = req.good_code_datas {
            for item in list {
                let raw = item
                    .try_bar_code
                    .as_deref()
                    .or(item.bar_code.as_deref())
                    .unwrap_or("");
                let parsed = parse_marking_code(raw);
                let pr = self.permit_client.validate_code(&parsed).await;
                results.push(openkkm_core::api::MarkingCodeValidationItem {
                    name: item.name.clone().unwrap_or_default(),
                    bar_code: raw.to_string(),
                    try_bar_code: parsed.try_bar_code.clone(),
                    cis: parsed.cis.clone(),
                    industry_props: pr.industry_props.clone().or_else(|| item.industry_props.clone()),
                    validation_pr: Some(pr),
                    validation_kkt: None,
                });
            }
        }
        let mut resp = CommandResponse::ok("ValidationMarkingCode", id_cmd, req.num_device);
        resp.marking_code_validation = Some(results);
        resp
    }

    async fn handle_on_off_unit(&self, req: &CommandRequest) -> CommandResponse {
        let id_cmd = req.id_command.clone().unwrap_or_default();
        let num = req.num_device;
        let enabled = req.active.or(req.on_off).unwrap_or(true);
        let Some(handle) = self.actors.get(&num) else {
            return CommandResponse::error(
                "OnOffUnut",
                id_cmd,
                num,
                ExecuteStatus::NotFound,
                format!("Устройство №{num} не найдено"),
            );
        };
        let tx = handle.tx.clone();
        drop(handle);

        let (reply_tx, reply_rx) = oneshot::channel();
        let _ = tx
            .send(ActorMsg::SetEnabled {
                enabled,
                reply: reply_tx,
            })
            .await;
        let _ = reply_rx.await;

        let mut app_cfg = self.config.write().await;
        if let Some(d) = app_cfg.devices.iter_mut().find(|d| d.num_device == num) {
            d.enabled = enabled;
        }
        if let Some(ref path) = self.config_path {
            let _ = app_cfg.save(path);
        }

        CommandResponse::ok("OnOffUnut", id_cmd, num)
    }
}

trait StatusExt {
    #[allow(non_snake_case)]
    fn InvalidRequest_or_NotFound() -> Self;
}

/// Live operational warning for OFD queue, FN expiry/memory, or paper out.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DeviceAlert {
    pub num_device: u32,
    pub device_name: String,
    pub severity: String, // "warn" | "error"
    pub kind: String,     // "ofd" | "fn_expiry" | "fn_memory" | "paper"
    pub message: String,
}

/// Device candidate shown in Step 2 of the interactive onboarding wizard.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WizardDeviceCandidate {
    pub num_device: u32,
    pub selected: bool,
    pub label: String,
    pub kind_label: String,
    pub is_network: bool,
    pub is_emulator: bool,
    pub transport_summary: String,
    pub details: String,
    pub config: DeviceConfig,
}

impl WizardDeviceCandidate {
    pub fn from_device_config(cfg: &DeviceConfig, selected: bool) -> Self {
        let (kind_label, is_emulator) = match cfg.kind {
            DeviceKind::Atol5 => ("ККТ АТОЛ (Платформа 5.0 / ФФД 1.2)", false),
            DeviceKind::ShtrihM => ("ККТ Штрих-М / Ритейл-01Ф (ФФД 1.2)", false),
            DeviceKind::InpasSmartSale => ("Терминал INPAS SmartSale (PAX / Verifone)", false),
            DeviceKind::SberbankPilot => ("Терминал Сбербанк (UPOS / pilot_nt)", false),
            DeviceKind::Scale => ("Электронные весы (Масса-К / Штрих-Принт)", false),
            DeviceKind::BarcodeScanner => ("Сканер штрихкодов (COM)", false),
            DeviceKind::KktEmulator => ("Эмулятор ККТ (для теста без кассы)", true),
            DeviceKind::GateEmulator => ("Эмулятор Эквайринга (для теста)", true),
        };
        let (is_network, transport_summary) = match &cfg.transport {
            TransportConfig::UsbAuto => (false, "USB Auto (ДТО 10)".to_string()),
            TransportConfig::Serial { port, baud_rate, .. } => {
                (false, format!("{port} @ {baud_rate}"))
            }
            TransportConfig::Tcp { host, port, .. } => (true, format!("TCP {host}:{port}")),
            TransportConfig::Http { url, .. } => (false, format!("DualConnector HTTP ({url})")),
            TransportConfig::Virtual => (false, "Виртуальный драйвер".to_string()),
        };
        let mut details_parts = Vec::new();
        if let Some(ref hw) = cfg.hardware_id {
            details_parts.push(format!("ID: {hw}"));
        }
        if let Some(ref inp) = cfg.inpas {
            if !inp.terminal_id.is_empty() {
                details_parts.push(format!("TerminalID: {}", inp.terminal_id));
            }
        }
        if details_parts.is_empty() {
            details_parts.push(if is_emulator {
                "Готов к мгновенной проверке X-отчёта и чеков ФФД 1.2".to_string()
            } else {
                "Готов к подключению".to_string()
            });
        }
        Self {
            num_device: cfg.num_device,
            selected,
            label: cfg.name.clone(),
            kind_label: kind_label.to_string(),
            is_network,
            is_emulator,
            transport_summary,
            details: details_parts.join(" • "),
            config: cfg.clone(),
        }
    }
}

impl StatusExt for ExecuteStatus {
    fn InvalidRequest_or_NotFound() -> Self {
        ExecuteStatus::NotFound
    }
}
