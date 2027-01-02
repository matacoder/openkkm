use crate::autostart;
use crate::browsers;
use crate::http::{build_router, AppState};
use crate::manager::{DeviceManager, SHUTDOWN_DRAIN_LIMIT};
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
    shutdown_rx: watch::Receiver<bool>,
) -> Result<()> {
    run_server_inner(
        config,
        config_path,
        silent,
        tray_shutdown_tx,
        shutdown_rx,
        &SystemDesktopIntegration,
    )
    .await
}

/// Регистрация в системе (автозапуск, ярлыки), выполняемая после успешного старта.
pub(crate) trait DesktopIntegration: Send + Sync {
    fn register(&self, config: &AppConfig, config_path: Option<&std::path::Path>);

    /// Можно ли спросить пользователя (окно на рабочем столе), остановить ли чужую
    /// программу, занявшую порт. Службе Windows и тестам — нельзя.
    fn may_ask_about_port_conflict(&self) -> bool {
        false
    }
}

/// Автозапуск текущего пользователя и ярлыки рабочего стола.
struct SystemDesktopIntegration;

impl DesktopIntegration for SystemDesktopIntegration {
    fn register(&self, config: &AppConfig, config_path: Option<&std::path::Path>) {
        // Копия из временного каталога (Загрузки, Рабочий стол, Temp), которую не удалось
        // перенести в каталог установки, автозапуск не перенастраивает: запись HKCU Run
        // указывала бы на временный EXE и его конфигурацию.
        if autostart::current_exe_needs_relocation() {
            tracing::info!("Запуск из временного каталога: автозапуск и ярлыки не изменяются");
            return;
        }
        register_copy(
            &autostart::SystemAutostart,
            autostart::current_exe_is_trial_build(),
            config.server.auto_start,
            config_path,
            || autostart::ensure_desktop_shortcuts().map(|_| ()),
        );
    }

    fn may_ask_about_port_conflict(&self) -> bool {
        #[cfg(windows)]
        {
            !win_service::is_running_as_service()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
}

/// Настроить автозапуск и ярлыки на работающую копию. Пробная сборка (`trial_build`) ничего
/// не меняет: её папку очистят, и автозапуск установленной программы указывал бы в пустоту.
fn register_copy(
    ops: &dyn autostart::AutostartOps,
    trial_build: bool,
    auto_start: bool,
    config_path: Option<&std::path::Path>,
    ensure_shortcuts: impl FnOnce() -> Result<()>,
) {
    if trial_build {
        tracing::info!("Запуск пробной сборки: автозапуск и ярлыки не изменяются");
        return;
    }
    if let Err(e) = autostart::refresh_autostart_on_start(ops, auto_start, config_path) {
        tracing::warn!(error = %e, "Не удалось обновить автозапуск");
    }
    if let Err(e) = ensure_shortcuts() {
        tracing::warn!(error = %e, "Не удалось создать или обновить ярлыки OpenKKM");
    }
}

/// Запуск сервера. Автозапуск и ярлыки (`integration`) меняются только после того, как
/// получены порт и журнал команд: экземпляр, который не смог стартовать (порт занят
/// установленной копией, WAL удерживается), систему не перенастраивает.
pub(crate) async fn run_server_inner(
    config: AppConfig,
    config_path: Option<PathBuf>,
    silent: bool,
    tray_shutdown_tx: Option<watch::Sender<bool>>,
    shutdown_rx: watch::Receiver<bool>,
    integration: &dyn DesktopIntegration,
) -> Result<()> {
    crate::updater::cleanup_old_update_artifacts();

    let http_addr = server_addr(&config.server.bind_addr, config.server.port)?;
    let local_addr = desktop_addr(http_addr);

    // Take over HTTP port and stop any previous OpenKKM instance BEFORE initializing hardware actors,
    // so the new instance never races with the outgoing process over ATOL USB or INPAS COM handles!
    // Работающий экземпляр останавливается только по его токену захвата из каталога данных.
    let takeover_token = TakeoverToken::read(&config.server.data_dir);
    let first_bind = bind_at_startup(http_addr, &takeover_token, takeover_forbidden()).await;
    let bound = match first_bind {
        // Порт занят чужой программой: с подтверждения пользователя она останавливается,
        // и порт занимается ещё раз. Другой экземпляр OpenKKM так не останавливается.
        Err(e)
            if integration.may_ask_about_port_conflict()
                && ask_to_free_port(http_addr.port(), config_path.as_deref(), &config).await =>
        {
            tracing::info!(error = %e, "Программа, занимавшая порт, остановлена — повторяю запуск");
            bind_at_startup(http_addr, &takeover_token, takeover_forbidden()).await?
        }
        other => other?,
    };
    let (listener, replaced_prev) = match bound {
        StartupBind::Bound(listener, replaced) => (listener, replaced),
        StartupBind::AlreadyRunning => {
            // Установленная копия, запущенная скачанной: OpenKKM уже работает на порту —
            // не останавливаем его, а только открываем его веб-панель.
            tracing::info!(
                %http_addr,
                "Порт занят уже работающим OpenKKM, захват запрещён — открывается его веб-панель"
            );
            if !silent {
                browsers::open_settings_window(&format!("http://{local_addr}/"));
            }
            return Ok(());
        }
    };
    if replaced_prev {
        // Brief grace window so Windows finishes releasing USB/COM handles from the terminated instance
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    }
    // Прежний экземпляр может ещё останавливать устройства и держать WAL: обслуживание
    // начинается только после получения журнала команд (порт уже занят, запросы ждут).
    wait_for_data_dir_lock(&config.server.data_dir, DATA_DIR_LOCK_WAIT).await?;

    let manager = DeviceManager::new(config.clone(), config_path.clone())?;
    // Порт и журнал команд получены — сервер стартовал из этого каталога.
    integration.register(&config, config_path.as_deref());
    // Свой токен захвата публикуется только после получения журнала команд: прежний
    // экземпляр к этому моменту уже остановился.
    let own_token = TakeoverToken::generate();
    match own_token.publish(&config.server.data_dir) {
        Ok(true) => manager.set_takeover_token(own_token),
        Ok(false) => {
            tracing::info!("Каталог данных не задан: захват порта новым экземпляром недоступен")
        }
        Err(e) => tracing::warn!(error = %e, "Захват порта новым экземпляром будет недоступен"),
    }
    manager.spawn_plug_and_play_watcher(shutdown_rx.clone());
    manager.telemetry().spawn_heartbeat(shutdown_rx.clone());
    let updater = AutoUpdater::new(config.updater.clone());
    manager.attach_updater(updater.clone());
    let safety: std::sync::Arc<dyn crate::updater::UpdateSafety> = manager.clone();
    updater.spawn_background_checker(shutdown_rx.clone(), safety, tray_shutdown_tx.clone());
    // Мониторинг парка (FLT-01): выключен по умолчанию; отдельная задача, кассовые
    // операции от неё не зависят. При соблюдении окна автоустановка ждёт первого ответа
    // сервера парка; настройки меняются из веб-интерфейса без перезапуска.
    manager.start_fleet(shutdown_rx.clone()).await;
    let state = AppState {
        manager: manager.clone(),
        updater: updater.clone(),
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
        tray::spawn_tray(
            local_addr,
            manager.clone(),
            updater.clone(),
            stx,
            shutdown_rx.clone(),
        );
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

    // HTTP(S) останавливается не по сигналу остановки, а после того, как завершились все
    // принятые команды (см. [`stop_gracefully`]): до этого клиенты получают отказ
    // «сервер останавливается» и могут узнать результат через GetRezult.
    let (http_stop_tx, http_stop_rx) = watch::channel(false);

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
                let mut sd = http_stop_rx.clone();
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
                        .serve(https_router.into_make_service_with_connect_info::<SocketAddr>())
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

    // Единая процедура остановки для всех путей: сигнал SIGTERM/Ctrl+C, остановка службы
    // Windows, /api/shutdown, «Выход» в трее, установка обновления — все они приходят сюда
    // через `shutdown_rx`. Если HTTP-сервер завершился сам, устройства останавливаются так же.
    let (died_tx, mut died_rx) = watch::channel(false);
    let stopper = {
        let manager = manager.clone();
        let gate = updater.gate().clone();
        let mut stop_rx = shutdown_rx.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = stop_rx.wait_for(|v| *v) => {}
                _ = died_rx.wait_for(|v| *v) => {}
            }
            stop_gracefully(&manager, &gate, SHUTDOWN_DRAIN_LIMIT, &http_stop_tx).await;
        })
    };
    let mut http_stop = http_stop_rx.clone();
    let http_res = serve_with_bounded_shutdown(
        listener,
        router,
        async move {
            let _ = http_stop.wait_for(|v| *v).await;
        },
        GRACEFUL_SHUTDOWN_LIMIT,
    )
    .await;
    died_tx.send_replace(true);

    if let Some(h) = https_handle {
        // HTTPS останавливается с graceful-ожиданием 5 с; зависшее соединение не должно
        // задерживать освобождение устройств.
        if tokio::time::timeout(GRACEFUL_SHUTDOWN_LIMIT, h)
            .await
            .is_err()
        {
            tracing::warn!("HTTPS-сервер не остановился в срок — остановка продолжается");
        }
    }

    if let Err(e) = stopper.await {
        tracing::error!(error = %e, "Задача остановки устройств завершилась сбоем");
    }

    http_res.map_err(|e| OpenKkmError::Internal(format!("HTTP server error: {e}")))
}

/// Штатная остановка сервера (общая для всех путей остановки):
/// 1. закрыть приём новых команд — они получают отказ `DeviceBusy` «сервер останавливается»;
/// 2. дождаться завершения всех принятых команд, включая асинхронные (`Status=1`) и фоновые
///    операции на устройствах, не дольше `limit` (ход ожидания — в журнале каждые 10 с);
/// 3. остановить HTTP(S) (`http_stop`) и акторы устройств.
///
/// Актор ККТ не получает `Shutdown`, пока выполняется команда, которая будет его
/// использовать: чек с оплатой картой, ждущий одобрения на терминале, будет пробит.
pub async fn stop_gracefully(
    manager: &DeviceManager,
    gate: &crate::updater::InstallGate,
    limit: std::time::Duration,
    http_stop: &watch::Sender<bool>,
) {
    manager.begin_shutdown();
    tracing::info!(
        limit_secs = limit.as_secs(),
        "Остановка OpenKKM: приём новых команд закрыт, ожидание завершения принятых"
    );
    manager.audit().log_system(
        "INFO",
        "Остановка OpenKKM: приём новых команд закрыт, ожидание завершения принятых",
    );
    manager
        .drain_for_shutdown(gate, limit, crate::manager::SHUTDOWN_DRAIN_LOG_EVERY)
        .await;
    http_stop.send_replace(true);
    tracing::info!("Shutting down device actors and releasing COM/TCP ports...");
    manager
        .audit()
        .log_system("INFO", "OpenKKM завершает работу");
    manager.shutdown_all().await;
}

/// Сколько новый экземпляр ждёт, пока прежний освободит каталог данных: штатная остановка
/// устройств (завершение текущей фискальной или банковской операции) длится до минуты.
pub const DATA_DIR_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Дождаться освобождения блокировки WAL в `data_dir` (пустой `data_dir` — журнал в памяти).
async fn wait_for_data_dir_lock(data_dir: &str, limit: std::time::Duration) -> Result<()> {
    if data_dir.is_empty() {
        return Ok(());
    }
    let wal = PathBuf::from(data_dir).join(openkkm_core::idempotency::WAL_FILE_NAME);
    let waited = tokio::task::spawn_blocking(move || {
        openkkm_core::idempotency::wait_for_process_lock(
            &wal,
            limit,
            std::time::Duration::from_millis(250),
        )
    })
    .await
    .map_err(|e| OpenKkmError::Internal(format!("Ожидание каталога данных прервано: {e}")))??;
    if waited >= std::time::Duration::from_millis(250) {
        tracing::info!(
            waited_ms = u64::try_from(waited.as_millis()).unwrap_or(u64::MAX),
            "Каталог данных освобождён прежним экземпляром — продолжаем запуск"
        );
    }
    Ok(())
}

/// Сколько завершение runtime ждёт незавершённые блокирующие задачи (например, зависший
/// вызов библиотеки терминала): по истечении процесс завершается без них.
pub const RUNTIME_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Выполняет `fut` на новом многопоточном runtime и завершает runtime с ограничением
/// ожидания блокирующих задач (`Runtime::shutdown_timeout`), а не бессрочным `drop`.
pub fn block_on_with_bounded_shutdown<F: std::future::Future>(fut: F) -> Result<F::Output> {
    block_on_bounded_within(fut, RUNTIME_SHUTDOWN_TIMEOUT)
}

fn block_on_bounded_within<F: std::future::Future>(
    fut: F,
    limit: std::time::Duration,
) -> Result<F::Output> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| OpenKkmError::Internal(format!("Tokio runtime error: {e}")))?;
    let out = rt.block_on(fut);
    rt.shutdown_timeout(limit);
    Ok(out)
}

/// Сколько graceful shutdown ждёт закрытия HTTP-соединений после сигнала остановки:
/// по истечении сервер останавливается, а устройства — освобождаются.
const GRACEFUL_SHUTDOWN_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// HTTP-сервер с graceful shutdown, ограниченным по времени: незакрытое соединение
/// (например, поток событий старой версии Web UI) не блокирует остановку сервера.
async fn serve_with_bounded_shutdown(
    listener: tokio::net::TcpListener,
    router: axum::Router,
    signal: impl std::future::Future<Output = ()> + Send + 'static,
    limit: std::time::Duration,
) -> std::io::Result<()> {
    use std::future::IntoFuture;
    let (fired_tx, mut fired_rx) = watch::channel(false);
    // Адрес клиента нужен для проверки, что захват порта запрошен с этой же машины.
    let serve = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        signal.await;
        fired_tx.send_replace(true);
    })
    .into_future();
    tokio::pin!(serve);
    tokio::select! {
        res = &mut serve => res,
        _ = async {
            if fired_rx.wait_for(|v| *v).await.is_err() {
                std::future::pending::<()>().await;
            }
            tokio::time::sleep(limit).await;
        } => {
            tracing::warn!(
                "HTTP-соединения не закрылись за {} с после сигнала остановки — сервер останавливается принудительно",
                limit.as_secs()
            );
            Ok(())
        }
    }
}

/// Адрес привязки без пробелов и без одной пары квадратных скобок: `server.bind_addr`
/// допускает IPv6 и как `::1`, и как `[::1]`. Скобки добавляются только при сборке URL
/// (через `SocketAddr`), поэтому двойных скобок не бывает; непарные скобки не снимаются.
pub(crate) fn normalize_bind_host(bind: &str) -> &str {
    let b = bind.trim();
    b.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(b)
}

pub(crate) fn server_addr(bind: &str, port: u16) -> Result<SocketAddr> {
    normalize_bind_host(bind)
        .parse()
        .map(|ip| SocketAddr::new(ip, port))
        .map_err(|e| {
            OpenKkmError::InvalidRequest(format!("Некорректный адрес привязки «{bind}»: {e}"))
        })
}

fn desktop_addr(mut addr: SocketAddr) -> SocketAddr {
    if addr.ip().is_unspecified() {
        addr.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
    }
    addr
}

/// Заголовок запроса `POST /api/shutdown`, которым новый экземпляр просит работающий
/// освободить порт; значение — токен захвата из каталога данных.
pub const TAKEOVER_HEADER: &str = "X-OpenKKM-Takeover";
/// Файл токена захвата порта в каталоге данных (`0600`, владелец — пользователь службы).
pub const TAKEOVER_TOKEN_FILE: &str = "takeover.token";

/// Токен захвата порта. Работающий экземпляр при запуске записывает новый случайный токен
/// в каталог данных; новый экземпляр читает его (если у него есть доступ к файлу) и
/// предъявляет в [`TAKEOVER_HEADER`]. Пароль Basic Auth при захвате порта не отправляется
/// никогда: владелец порта может оказаться чужой программой.
#[derive(Clone, PartialEq, Eq)]
pub struct TakeoverToken(String);

impl std::fmt::Debug for TakeoverToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TakeoverToken(…)")
    }
}

/// Токен захвата для нового экземпляра или причина, по которой его нет.
pub type TakeoverCredential = std::result::Result<TakeoverToken, String>;

impl TakeoverToken {
    /// Новый случайный токен (256 бит).
    pub fn generate() -> Self {
        Self(format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Совпадает ли предъявленный токен (сравнение за постоянное время).
    pub fn matches(&self, presented: &str) -> bool {
        crate::http::constant_time_eq(presented.trim().as_bytes(), self.0.as_bytes())
    }

    fn path(data_dir: &str) -> Option<PathBuf> {
        (!data_dir.is_empty()).then(|| PathBuf::from(data_dir).join(TAKEOVER_TOKEN_FILE))
    }

    /// Записать токен работающего экземпляра в каталог данных с правами `0600`.
    /// `Ok(false)` — каталог данных не задан (журнал в памяти), захват порта невозможен.
    pub fn publish(&self, data_dir: &str) -> Result<bool> {
        let Some(path) = Self::path(data_dir) else {
            return Ok(false);
        };
        let storage = |e: std::io::Error| {
            OpenKkmError::Storage(format!(
                "Не удалось записать токен захвата порта {}: {e}",
                path.display()
            ))
        };
        let tmp = path.with_extension("token.tmp");
        // Прежний файл мог принадлежать другому пользователю: новый создаётся заново.
        match std::fs::remove_file(&tmp) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(storage(e)),
        }
        openkkm_core::config::write_private_file(&tmp, self.0.as_bytes()).map_err(storage)?;
        std::fs::rename(&tmp, &path).map_err(storage)?;
        Ok(true)
    }

    /// Токен работающего экземпляра для файла конфигурации `config_path` (каталог данных
    /// определяется так же, как при запуске сервера).
    pub fn read_for_config(config_path: &std::path::Path) -> TakeoverCredential {
        let cfg = AppConfig::load_or_default(config_path).map_err(|e| e.to_string())?;
        let data_dir = openkkm_core::config::resolve_data_dir(
            config_path,
            &cfg.server.data_dir,
            &openkkm_core::config::DefaultPathEnv::detect(),
        )
        .map_or(cfg.server.data_dir, |r| r.path.display().to_string());
        Self::read(&data_dir)
    }

    /// Прочитать токен работающего экземпляра; ошибка — понятная причина для оператора.
    pub fn read(data_dir: &str) -> TakeoverCredential {
        let Some(path) = Self::path(data_dir) else {
            return Err(
                "каталог данных (server.data_dir) не задан — токен захвата не хранится".into(),
            );
        };
        let raw = std::fs::read_to_string(&path).map_err(|e| {
            format!(
                "нет доступа к токену захвата порта {} ({e}) — экземпляр запущен другим \
                 пользователем, с другим каталогом данных или это прежняя версия OpenKKM",
                path.display()
            )
        })?;
        let token = raw.trim();
        if token.len() < 32
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(format!("файл токена захвата {} повреждён", path.display()));
        }
        Ok(Self(token.to_owned()))
    }
}

/// Сколько ждать освобождения порта после того, как предыдущий экземпляр принял команду
/// остановки: он дожидается завершения текущих запросов (фискальная или банковская
/// операция может идти долго) и только потом закрывает устройства.
const TAKEOVER_ACCEPTED_WAIT: std::time::Duration = std::time::Duration::from_secs(90);
/// Сколько ждать, если предыдущий экземпляр не ответил на команду остановки.
const TAKEOVER_UNANSWERED_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Начало текста ошибки, когда порт занят не OpenKKM.
const FOREIGN_PORT_OWNER: &str = "порт занят другой программой — это не OpenKKM";

/// Кто занимает порт — по публичному `GET /health` без учётных данных.
#[derive(Debug, PartialEq, Eq)]
enum PortOwner {
    /// Ответ OpenKKM (`"server": "OpenKKM"`).
    OpenKkm,
    /// Отвечает, но не OpenKKM: учётные данные ему не отправляются.
    Foreign(String),
    /// Не ответил по HTTP (завис или не HTTP-сервер).
    Silent,
}

async fn identify_port_owner(client: &reqwest::Client, endpoint: SocketAddr) -> PortOwner {
    let resp = match client.get(format!("http://{endpoint}/health")).send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!(error = %e, "Владелец порта не ответил на /health");
            return PortOwner::Silent;
        }
    };
    let status = resp.status();
    if !status.is_success() {
        return PortOwner::Foreign(format!("/health ответил HTTP {status}"));
    }
    match resp.json::<serde_json::Value>().await {
        Ok(v) if v.get("server").and_then(|s| s.as_str()) == Some("OpenKKM") => PortOwner::OpenKkm,
        Ok(_) => PortOwner::Foreign("ответ /health не от OpenKKM".into()),
        Err(_) => PortOwner::Foreign("ответ /health не JSON OpenKKM".into()),
    }
}

/// Привязаться к порту; если он занят предыдущим экземпляром OpenKKM — штатно попросить его
/// остановиться (`POST /api/shutdown` с токеном захвата в [`TAKEOVER_HEADER`]) и дождаться
/// освобождения. Токен отправляется только после того, как публичный `/health` подтвердил,
/// что порт занят OpenKKM; пароль Basic Auth не отправляется никогда. Без токена (нет доступа
/// к файлу) захват не выполняется. Процесс-владелец порта никогда не завершается принудительно.
pub(crate) async fn graceful_bind(
    addr: SocketAddr,
    token: &TakeoverCredential,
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
    let mut wait = TAKEOVER_UNANSWERED_WAIT;
    if let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(1200))
        .build()
    {
        match identify_port_owner(&client, endpoint).await {
            PortOwner::OpenKkm => {}
            PortOwner::Foreign(detail) => {
                tracing::warn!(%addr, detail = %detail, "Порт занят другой программой");
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    format!("{FOREIGN_PORT_OWNER} ({detail})"),
                ));
            }
            // Не отвечает: токен не отправляем, ждём освобождения как раньше.
            PortOwner::Silent => return wait_for_port(addr, TAKEOVER_UNANSWERED_WAIT).await,
        }
        let token = match token {
            Ok(t) => t,
            Err(reason) => {
                tracing::warn!(%addr, reason = %reason, "Захват порта невозможен: нет токена захвата");
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    format!("захват порта не выполнялся: {reason}"),
                ));
            }
        };
        let req = client
            .post(format!("http://{endpoint}/api/shutdown"))
            .header(TAKEOVER_HEADER, token.as_str());
        match req.send().await {
            Ok(resp) if resp.status().is_success() => wait = TAKEOVER_ACCEPTED_WAIT,
            Ok(resp) => {
                tracing::warn!(status = %resp.status(), %addr, "Предыдущий экземпляр отказался останавливаться");
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    format!(
                        "предыдущий экземпляр отклонил остановку (HTTP {})",
                        resp.status()
                    ),
                ));
            }
            Err(e) => tracing::debug!(error = %e, "Владелец порта не ответил на /api/shutdown"),
        }
    }
    wait_for_port(addr, wait).await
}

/// Спросить пользователя, остановить ли чужую программу на порту (окно Windows).
/// `true` — остановлена.
async fn ask_to_free_port(
    port: u16,
    config_path: Option<&std::path::Path>,
    config: &AppConfig,
) -> bool {
    let config_path = config_path.map(std::path::Path::to_path_buf);
    let record = crate::port_conflict::record_path(&config.server.data_dir);
    tokio::task::spawn_blocking(move || {
        crate::port_conflict::offer_to_free_port(port, config_path.as_deref(), record.as_deref())
    })
    .await
    .unwrap_or(false)
}

/// Кто занимает порт по данным ОС (для журнала и текста ошибки).
fn port_owner_summary(port: u16) -> String {
    crate::port_conflict::summarize(&crate::port_conflict::find_port_owners(port))
        .map(|s| format!(" Порт занимает: {s}."))
        .unwrap_or_default()
}

/// Ждать освобождения порта не дольше `wait`.
async fn wait_for_port(
    addr: SocketAddr,
    wait: std::time::Duration,
) -> std::io::Result<(tokio::net::TcpListener, bool)> {
    use std::time::Duration;
    use tokio::net::TcpListener;
    let started = std::time::Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        match TcpListener::bind(addr).await {
            Ok(l) => return Ok((l, true)),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && started.elapsed() < wait => {}
            Err(e) => return Err(e),
        }
    }
}

/// Сообщение для оператора, когда порт удержан другим процессом.
pub(crate) fn port_busy_message(addr: SocketAddr, detail: &str) -> String {
    format!(
        "Порт {addr} занят: уже запущен другой экземпляр OpenKKM (или другая программа), \
         и он не остановился штатно ({detail}). Возможно, выполняется фискальная или банковская \
         операция. Дождитесь её завершения и закройте прежний экземпляр (значок в трее → «Выход» \
         или systemctl stop openkkm), затем запустите OpenKKM снова."
    )
}

/// Переменная окружения «захват порта запрещён» (`1`). Её выставляет скачанная копия,
/// запуская установленный OpenKKM: отрицательная проверка `/health` не доказывает, что
/// установленный экземпляр не работает (мог не успеть ответить), и запущенная копия не
/// должна останавливать его через захват порта.
pub const NO_TAKEOVER_ENV: &str = "OPENKKM_NO_TAKEOVER";

static NO_TAKEOVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Запомнить запрет захвата порта из [`NO_TAKEOVER_ENV`] и убрать переменную из окружения
/// процесса, чтобы её не унаследовали перезапуски после обновления (новой версии захват
/// нужен). Вызывается в начале `main`, до запуска runtime и других потоков.
pub fn capture_no_takeover_env() {
    if std::env::var_os(NO_TAKEOVER_ENV).is_some_and(|v| v == "1") {
        NO_TAKEOVER.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    std::env::remove_var(NO_TAKEOVER_ENV);
}

fn takeover_forbidden() -> bool {
    NO_TAKEOVER.load(std::sync::atomic::Ordering::SeqCst)
}

/// Итог привязки к HTTP-порту при запуске.
enum StartupBind {
    /// Порт получен; `true` — прежний экземпляр штатно остановлен захватом.
    Bound(tokio::net::TcpListener, bool),
    /// Порт занят, а захват запрещён ([`NO_TAKEOVER_ENV`]): работает другой экземпляр.
    AlreadyRunning,
}

async fn bind_at_startup(
    addr: SocketAddr,
    token: &TakeoverCredential,
    no_takeover: bool,
) -> Result<StartupBind> {
    if no_takeover {
        return match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => Ok(StartupBind::Bound(l, false)),
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => Ok(StartupBind::AlreadyRunning),
            Err(e) => Err(OpenKkmError::Internal(format!(
                "Не удалось открыть HTTP-порт {addr}: {e}"
            ))),
        };
    }
    let (listener, replaced) = bind_or_replace_previous_instance(addr, token).await?;
    Ok(StartupBind::Bound(listener, replaced))
}

async fn bind_or_replace_previous_instance(
    addr: SocketAddr,
    token: &TakeoverCredential,
) -> Result<(tokio::net::TcpListener, bool)> {
    graceful_bind(addr, token).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::AddrInUse && e.to_string().starts_with(FOREIGN_PORT_OWNER)
        {
            OpenKkmError::Internal(format!(
                "Порт {addr} занят другой программой (это не OpenKKM): {e}.{} Закройте её или \
                 укажите в настройках OpenKKM другой порт (server.port), затем запустите OpenKKM снова.",
                port_owner_summary(addr.port())
            ))
        } else if e.kind() == std::io::ErrorKind::AddrInUse {
            OpenKkmError::Internal(format!(
                "{}{}",
                port_busy_message(addr, &e.to_string()),
                port_owner_summary(addr.port())
            ))
        } else {
            OpenKkmError::Internal(format!("Не удалось открыть HTTP-порт {addr}: {e}"))
        }
    })
}

/// Подписка на сигналы остановки: Ctrl+C и SIGTERM (Unix), Ctrl+C / Ctrl+Break /
/// закрытие консоли / завершение сеанса (Windows). Получение любого из них приводит к
/// штатной остановке с `shutdown_all()` — акторы устройств закрывают порты.
pub struct ShutdownSignals {
    #[cfg(unix)]
    term: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
    #[cfg(windows)]
    ctrl_close: tokio::signal::windows::CtrlClose,
    #[cfg(windows)]
    ctrl_shutdown: tokio::signal::windows::CtrlShutdown,
}

impl ShutdownSignals {
    /// Зарегистрировать обработчики (до этого момента сигналы обрабатываются по умолчанию).
    pub fn register() -> std::io::Result<Self> {
        Ok(Self {
            #[cfg(unix)]
            term: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?,
            #[cfg(windows)]
            ctrl_break: tokio::signal::windows::ctrl_break()?,
            #[cfg(windows)]
            ctrl_close: tokio::signal::windows::ctrl_close()?,
            #[cfg(windows)]
            ctrl_shutdown: tokio::signal::windows::ctrl_shutdown()?,
        })
    }

    /// Дождаться первого сигнала остановки и вернуть его имя.
    pub async fn wait(mut self) -> &'static str {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => "SIGINT",
                _ = self.term.recv() => "SIGTERM",
            }
        }
        #[cfg(windows)]
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => "CTRL_C",
                _ = self.ctrl_break.recv() => "CTRL_BREAK",
                _ = self.ctrl_close.recv() => "CTRL_CLOSE",
                _ = self.ctrl_shutdown.recv() => "CTRL_SHUTDOWN",
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = tokio::signal::ctrl_c().await;
            "CTRL_C"
        }
    }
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
        if cert_path.is_none()
            && crate::tls::localhost_cert_needs_upgrade(std::path::Path::new(data_dir))
        {
            tracing::warn!(
                "Локальный HTTPS-сертификат старого формата или истекает: переустановите его \
                 кнопкой «Установить HTTPS-сертификат» в веб-панели"
            );
        }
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
    /// Путь конфигурации задан явно (`--config` / `OPENKKM_CONFIG`).
    static SERVICE_CFG_EXPLICIT: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    define_windows_service!(ffi_service_main, service_main);

    /// Процесс запущен диспетчером служб Windows (окна пользователю показывать нельзя).
    pub fn is_running_as_service() -> bool {
        SERVICE_CFG_PATH.get().is_some()
    }

    pub fn dispatch(config_path: PathBuf, explicit: bool) -> openkkm_core::Result<()> {
        let _ = SERVICE_CFG_PATH.set(config_path);
        SERVICE_CFG_EXPLICIT.store(explicit, std::sync::atomic::Ordering::SeqCst);
        service_dispatcher::start(SERVICE_NAME, ffi_service_main).map_err(|e| {
            openkkm_core::OpenKkmError::Internal(format!("Windows Service dispatcher error: {e}"))
        })
    }

    fn service_main(_args: Vec<OsString>) {
        if let Err(e) = run_windows_service() {
            tracing::error!(error = %e, "OpenKKM Windows service failed");
        }
    }

    /// Дескриптор состояния службы: обработчик команд SCM сообщает «останавливается».
    static STATUS_HANDLE: OnceLock<windows_service::service_control_handler::ServiceStatusHandle> =
        OnceLock::new();

    fn run_windows_service() -> openkkm_core::Result<()> {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let status_handle =
            service_control_handler::register(
                SERVICE_NAME,
                move |control_event| match control_event {
                    ServiceControl::Stop | ServiceControl::Shutdown => {
                        // Остановка ждёт завершения принятых команд (до SHUTDOWN_DRAIN_LIMIT):
                        // SCM получает «останавливается» с запасом по времени.
                        if let Some(h) = STATUS_HANDLE.get() {
                            let _ = h.set_service_status(ServiceStatus {
                                service_type: ServiceType::OWN_PROCESS,
                                current_state: ServiceState::StopPending,
                                controls_accepted: ServiceControlAccept::empty(),
                                exit_code: ServiceExitCode::Win32(0),
                                checkpoint: 1,
                                wait_hint: crate::manager::SHUTDOWN_DRAIN_LIMIT
                                    + Duration::from_secs(30),
                                process_id: None,
                            });
                        }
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
        let _ = STATUS_HANDLE.set(status_handle);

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
        let mut config = openkkm_core::config::load_config_for_run(
            &cfg_path,
            SERVICE_CFG_EXPLICIT.load(std::sync::atomic::Ordering::SeqCst),
            &openkkm_core::config::DefaultPathEnv::detect(),
        )?;
        // Чистая установка: файл конфигурации создаётся до открытия журнала команд, чтобы
        // следующий запуск службы не зависел от того, успел ли пользователь пройти мастер.
        openkkm_core::AppConfig::create_default_if_missing(&cfg_path)?;
        if !config.server.data_dir.is_empty() {
            if let Some(dir) = cfg_path.parent() {
                config.server.data_dir = dir.join(&config.server.data_dir).display().to_string();
            }
        }
        // Already managed by Windows Service Control Manager, skip per-user HKCU Run.
        config.server.auto_start = false;

        // Зависшая блокирующая задача (вызов библиотеки терминала) не держит остановку службы.
        let res = crate::service::block_on_with_bounded_shutdown(run_server(
            config,
            Some(cfg_path),
            shutdown_rx,
        ))
        .and_then(|r| r);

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
    use std::sync::Arc;

    /// Автозапуск, который только запоминает вызовы; исходная запись неисправна.
    #[derive(Default)]
    struct BrokenAutostart {
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl BrokenAutostart {
        fn log(&self, call: String) -> Result<autostart::AutostartStatus> {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(call);
            }
            Ok(autostart::AutostartStatus {
                enabled: true,
                method: "тест".into(),
                target: String::new(),
                problem: None,
            })
        }
    }

    impl autostart::AutostartOps for BrokenAutostart {
        fn enable(&self, config: Option<&std::path::Path>) -> Result<autostart::AutostartStatus> {
            let config = config.map(|p| p.display().to_string()).unwrap_or_default();
            self.log(format!("enable {config}"))
        }
        fn disable(&self) -> Result<autostart::AutostartStatus> {
            self.log("disable".into())
        }
        fn snapshot(&self) -> Result<autostart::AutostartSnapshot> {
            Ok(autostart::AutostartSnapshot {
                entry: Some("удалённая сборка".into()),
                ..autostart::AutostartSnapshot::default()
            })
        }
        fn restore(&self, _: &autostart::AutostartSnapshot) -> Result<()> {
            Ok(())
        }
    }

    // Пробная сборка из E:\openkkm-build\integ\debug забирала автозапуск и ярлыки себе;
    // после очистки папки Windows при каждом входе показывала ошибку.
    #[test]
    fn trial_build_leaves_autostart_and_shortcuts_to_installed_copy() {
        let config = std::path::Path::new("openkkm.toml");
        for (trial, auto_start, expected) in [
            (true, true, None),
            (true, false, None),
            (false, true, Some("enable openkkm.toml")),
            (false, false, Some("disable")),
        ] {
            let ops = BrokenAutostart::default();
            let mut shortcuts = false;
            register_copy(&ops, trial, auto_start, Some(config), || {
                shortcuts = true;
                Ok(())
            });
            let calls = ops.calls.lock().map(|c| c.clone()).unwrap_or_default();
            assert_eq!(calls.first().map(String::as_str), expected);
            assert!(calls.len() <= 1, "{calls:?}");
            assert_eq!(shortcuts, !trial);
        }
    }

    // Новый экземпляр ждёт WAL, который держит работающий менеджер (то же имя файла,
    // что использует DeviceManager), и продолжает запуск после его освобождения.
    #[tokio::test]
    async fn startup_waits_for_wal_held_by_previous_instance() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("openkkm-svc-wal-{}", uuid::Uuid::new_v4()));
        let data_dir = dir.display().to_string();
        let mut cfg = AppConfig::default();
        cfg.server.data_dir = data_dir.clone();
        cfg.telemetry.enabled = false;
        cfg.devices.clear();
        let previous = DeviceManager::new(cfg, None)?;
        let busy = wait_for_data_dir_lock(&data_dir, std::time::Duration::from_millis(300)).await;
        assert!(busy.is_err(), "WAL занят прежним экземпляром");
        drop(previous);

        // Медленная остановка: блокировку отпускают через 700 мс.
        let store = openkkm_core::idempotency::CommandStore::open(
            Some(dir.join(openkkm_core::idempotency::WAL_FILE_NAME)),
            10,
        )?;
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(700));
            drop(store);
        });
        wait_for_data_dir_lock(&data_dir, std::time::Duration::from_secs(10)).await?;
        let _ = releaser.join();
        assert!(wait_for_data_dir_lock("", std::time::Duration::ZERO)
            .await
            .is_ok());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    /// Запоминает вызовы регистрации и по первому вызову останавливает сервер.
    struct RecordingIntegration {
        calls: std::sync::Mutex<Vec<Option<PathBuf>>>,
        stop: watch::Sender<bool>,
    }

    impl DesktopIntegration for RecordingIntegration {
        fn register(&self, _config: &AppConfig, config_path: Option<&std::path::Path>) {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(config_path.map(std::path::Path::to_path_buf));
            }
            self.stop.send_replace(true);
        }
    }

    fn startup_config(port: u16, data_dir: &std::path::Path) -> AppConfig {
        let mut cfg = AppConfig::default();
        cfg.server.bind_addr = "127.0.0.1".into();
        cfg.server.port = port;
        cfg.server.https_port = None;
        cfg.server.data_dir = data_dir.display().to_string();
        cfg.server.auto_start = true;
        cfg.server.open_ui_on_start = false;
        cfg.telemetry.enabled = false;
        cfg.updater.enabled = false;
        cfg.devices.clear();
        cfg
    }

    // Ревью: скачанный EXE другой версии, у которого перенос отменён (порт держит
    // установленная копия, токена захвата рядом с загрузкой нет), переписывал HKCU Run на
    // EXE и конфиг из «Загрузок» до ошибки захвата порта. Автозапуск и ярлыки меняются
    // только после получения порта и журнала команд.
    #[tokio::test]
    async fn failed_start_does_not_touch_autostart_and_successful_start_does(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = std::env::temp_dir().join(format!("openkkm-svc-int-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        // Порт держит «установленный экземпляр OpenKKM», токена захвата в каталоге нет.
        let owner = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let busy_port = owner.local_addr()?.port();
        let responder = tokio::spawn(async move {
            while let Ok((mut sock, _)) = owner.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"server":"OpenKKM","version":"0.0.1"}"#;
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        let cfg_path = dir.join("openkkm.toml");
        let (stop, stop_rx) = watch::channel(false);
        let integration = RecordingIntegration {
            calls: std::sync::Mutex::new(Vec::new()),
            stop,
        };
        let res = run_server_inner(
            startup_config(busy_port, &dir.join("data")),
            Some(cfg_path.clone()),
            true,
            None,
            stop_rx.clone(),
            &integration,
        )
        .await;
        assert!(res.is_err(), "порт занят установленной копией: {res:?}");
        assert!(
            integration
                .calls
                .lock()
                .map_err(|e| e.to_string())?
                .is_empty(),
            "автозапуск изменён до старта сервера"
        );
        responder.abort();

        // Свободный порт: регистрация выполняется после старта (и останавливает сервер).
        let free_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0")?;
            l.local_addr()?.port()
        };
        let (stop, stop_rx) = watch::channel(false);
        let integration = RecordingIntegration {
            calls: std::sync::Mutex::new(Vec::new()),
            stop,
        };
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            run_server_inner(
                startup_config(free_port, &dir.join("data")),
                Some(cfg_path.clone()),
                true,
                None,
                stop_rx,
                &integration,
            ),
        )
        .await?;
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(
            *integration.calls.lock().map_err(|e| e.to_string())?,
            vec![Some(cfg_path)]
        );
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    // Ревью 5 п.3: незавершённая блокирующая задача не держит завершение runtime дольше
    // предела (обычный drop runtime ждал бы её бессрочно).
    #[test]
    fn runtime_shutdown_does_not_wait_for_stuck_blocking_task() {
        let t0 = std::time::Instant::now();
        let res = block_on_bounded_within(
            async {
                drop(tokio::task::spawn_blocking(|| {
                    std::thread::sleep(std::time::Duration::from_secs(5));
                }));
                7
            },
            std::time::Duration::from_millis(200),
        );
        assert_eq!(res.ok(), Some(7));
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(3),
            "{:?}",
            t0.elapsed()
        );
    }

    // Ревью 4 п.8: незакрытое HTTP-соединение не блокирует остановку дольше лимита.
    #[tokio::test]
    async fn graceful_shutdown_is_bounded_by_limit(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let router = axum::Router::new().route(
            "/hang",
            axum::routing::get(|| async {
                std::future::pending::<()>().await;
                ""
            }),
        );
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let server = tokio::spawn(serve_with_bounded_shutdown(
            listener,
            router,
            async move {
                let _ = stop_rx.wait_for(|v| *v).await;
            },
            std::time::Duration::from_millis(300),
        ));
        let mut client = tokio::net::TcpStream::connect(addr).await?;
        client
            .write_all(b"GET /hang HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .await?;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!server.is_finished());
        stop_tx.send_replace(true);
        let res = tokio::time::timeout(std::time::Duration::from_secs(5), server).await;
        assert!(
            matches!(res, Ok(Ok(Ok(())))),
            "остановка не завершилась за лимит"
        );
        drop(client);
        Ok(())
    }

    type RequestLog = Arc<std::sync::Mutex<Vec<String>>>;
    type OwnerTask = tokio::task::JoinHandle<std::io::Result<Option<tokio::net::TcpListener>>>;

    const OPENKKM_HEALTH: &str = r#"{"status":"ok","server":"OpenKKM","version":"0.6.12"}"#;

    /// Фиктивный владелец порта: на `GET /health` отвечает `health` (`None` — 200 с телом
    /// OpenKKM), на прочие запросы — `other_status`. Возвращает заголовки всех запросов;
    /// завершается после первого запроса, отличного от `/health`; при ответе 2xx освобождает
    /// порт (как остановившийся экземпляр), иначе возвращает слушатель живым.
    fn fake_owner(
        listener: tokio::net::TcpListener,
        health: Option<&'static str>,
        other_status: &'static str,
    ) -> (RequestLog, OwnerTask) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&log);
        let task = tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await?;
                let mut reader = BufReader::new(socket);
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    if reader.read_line(&mut head).await? == 0 {
                        break;
                    }
                }
                let head = head.to_ascii_lowercase();
                let is_health = head.starts_with("get /health ");
                if let Ok(mut l) = seen.lock() {
                    l.push(head);
                }
                let resp = if is_health {
                    match health {
                        None => format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{OPENKKM_HEALTH}",
                            OPENKKM_HEALTH.len()
                        ),
                        Some(raw) => raw.to_string(),
                    }
                } else {
                    format!(
                        "HTTP/1.1 {other_status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                };
                reader.get_mut().write_all(resp.as_bytes()).await?;
                if !is_health {
                    return Ok((!other_status.starts_with('2')).then_some(listener));
                }
            }
        });
        (log, task)
    }

    fn test_token() -> TakeoverCredential {
        Ok(TakeoverToken(
            "test-token-0123456789abcdef0123456789".into(),
        ))
    }

    fn logged(log: &std::sync::Mutex<Vec<String>>) -> Vec<String> {
        log.lock().map(|l| l.clone()).unwrap_or_default()
    }

    // Ревью п.3: при захвате порта Basic Auth не отправляется вовсе — только токен захвата.
    #[tokio::test]
    async fn graceful_takeover_sends_token_and_never_password(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (previous, replaced) = graceful_bind("127.0.0.1:0".parse()?, &test_token()).await?;
        assert!(!replaced);
        let addr = previous.local_addr()?;
        let neighbour = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let (log, server) = fake_owner(previous, None, "200 OK");
        let token = TakeoverToken("token-0123456789abcdef0123456789abcdef".into());
        let (listener, replaced) = graceful_bind(addr, &Ok(token.clone())).await?;
        assert!(server.await??.is_none());
        let heads = logged(&log);
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert!(heads[0].starts_with("get /health "));
        let headers = &heads[1];
        assert!(headers.starts_with("post /api/shutdown "));
        assert!(
            headers.contains(&format!("\r\nx-openkkm-takeover: {}\r\n", token.as_str())),
            "{headers}"
        );
        assert!(
            heads.iter().all(|h| !h.contains("authorization:")),
            "Basic Auth не должен отправляться: {heads:?}"
        );
        assert!(replaced);
        assert_eq!(listener.local_addr()?, addr);
        assert_ne!(neighbour.local_addr()?, addr);
        Ok(())
    }

    /// Ревью: программе, которая не подтвердила по `/health`, что она OpenKKM, не уходят ни
    /// пароль, ни токен захвата.
    #[tokio::test]
    async fn credentials_are_not_sent_to_foreign_port_owner(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let foreign = [
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 13\r\nConnection: close\r\n\r\n<html></html>",
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}",
        ];
        for health in foreign {
            let owner = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let addr = owner.local_addr()?;
            let (log, server) = fake_owner(owner, Some(health), "200 OK");
            let started = std::time::Instant::now();
            let err = match bind_or_replace_previous_instance(addr, &test_token()).await {
                Ok(_) => return Err("порт чужой программы не должен освобождаться".into()),
                Err(e) => e.to_string(),
            };
            assert!(err.contains("другой программой"), "{err}");
            assert!(started.elapsed() < TAKEOVER_UNANSWERED_WAIT, "без ожидания");
            let heads = logged(&log);
            assert!(
                heads
                    .iter()
                    .all(|h| !h.contains("authorization:") && !h.contains("x-openkkm-takeover")),
                "учётные данные отправлены чужой программе: {heads:?}"
            );
            assert!(heads.iter().all(|h| !h.starts_with("post ")), "{heads:?}");
            server.abort();
        }
        Ok(())
    }

    /// Ревью 22 п.3: установленная копия, запущенная скачанной (захват запрещён), при
    /// занятом порту не просит работающий экземпляр остановиться — только сообщает, что
    /// он уже работает; свободный порт занимает как обычно.
    #[tokio::test]
    async fn startup_bind_without_takeover_never_stops_running_instance(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let owner = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = owner.local_addr()?;
        let (log, server) = fake_owner(owner, None, "200 OK");
        let outcome = bind_at_startup(addr, &test_token(), true).await?;
        assert!(
            matches!(outcome, StartupBind::AlreadyRunning),
            "занятый порт захвачен при запрете захвата"
        );
        assert!(
            logged(&log).iter().all(|h| !h.starts_with("post ")),
            "работающему экземпляру отправлена команда остановки"
        );
        server.abort();

        let free = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let free_addr = free.local_addr()?;
        drop(free);
        assert!(matches!(
            bind_at_startup(free_addr, &test_token(), true).await?,
            StartupBind::Bound(_, false)
        ));
        Ok(())
    }

    /// Ревью п.3: нет доступа к токену захвата — захват не выполняется, ошибка понятна,
    /// запрос остановки не отправляется.
    #[tokio::test]
    async fn takeover_without_token_is_not_attempted(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let owner = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = owner.local_addr()?;
        let (log, server) = fake_owner(owner, None, "200 OK");
        let dir = std::env::temp_dir().join(format!("openkkm-tk-{}", uuid::Uuid::new_v4()));
        let missing = TakeoverToken::read(&dir.display().to_string());
        let err = match bind_or_replace_previous_instance(addr, &missing).await {
            Ok(_) => return Err("порт не должен был освободиться".into()),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("токену захвата") && err.contains("уже запущен другой экземпляр"),
            "{err}"
        );
        assert!(logged(&log).iter().all(|h| !h.starts_with("post ")));
        server.abort();
        assert!(TakeoverToken::read("").is_err());
        Ok(())
    }

    #[test]
    fn takeover_token_file_roundtrip_is_private() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("openkkm-tk-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).map_err(|e| OpenKkmError::Storage(e.to_string()))?;
        let data_dir = dir.display().to_string();
        let token = TakeoverToken::generate();
        assert!(token.publish(&data_dir)?);
        let read = TakeoverToken::read(&data_dir).map_err(OpenKkmError::Storage)?;
        assert!(token.matches(read.as_str()));
        assert!(!token.matches(TakeoverToken::generate().as_str()));
        assert!(!token.matches(""));
        assert!(
            !format!("{token:?}").contains(token.as_str()),
            "токен не попадает в журнал"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(TAKEOVER_TOKEN_FILE))
                .map_err(|e| OpenKkmError::Storage(e.to_string()))?
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Следующий запуск публикует новый токен, прежний больше не действует.
        let next = TakeoverToken::generate();
        assert!(next.publish(&data_dir)?);
        let read = TakeoverToken::read(&data_dir).map_err(OpenKkmError::Storage)?;
        assert!(next.matches(read.as_str()) && !token.matches(read.as_str()));
        assert!(!TakeoverToken::generate().publish("")?);
        // Повреждённый файл (не ASCII, короткий) — ошибка, а не запрос с мусором.
        for junk in ["токен-захвата-0123456789abcdef0123456789", "short"] {
            std::fs::write(dir.join(TAKEOVER_TOKEN_FILE), junk)
                .map_err(|e| OpenKkmError::Storage(e.to_string()))?;
            assert!(TakeoverToken::read(&data_dir).is_err(), "{junk}");
        }
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    /// Ревью п.3: работающий экземпляр принимает захват порта только по своему токену и
    /// только с этой машины; Basic Auth для захвата не нужен и не помогает.
    #[tokio::test]
    async fn running_instance_accepts_only_its_takeover_token(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        use tower::ServiceExt;
        let mut cfg = AppConfig::default();
        cfg.server.data_dir.clear();
        cfg.telemetry.enabled = false;
        cfg.devices.clear();
        cfg.server.auth_user = "admin".into();
        cfg.server.auth_password = "пароль".into();
        let manager = DeviceManager::new(cfg, None)?;
        let token = TakeoverToken::generate();
        manager.set_takeover_token(token.clone());
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let router = build_router(AppState {
            manager: manager.clone(),
            updater: AutoUpdater::new(Default::default()),
            auth_user: "admin".into(),
            auth_password: "пароль".into(),
            shutdown_tx: Some(shutdown_tx),
        });

        // Не с этой машины — отказ даже с верным токеном.
        let mut remote = axum::http::Request::builder()
            .method("POST")
            .uri("/api/shutdown")
            .header(TAKEOVER_HEADER, token.as_str())
            .body(axum::body::Body::empty())?;
        remote
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(SocketAddr::from((
                [192, 168, 1, 7],
                50000,
            ))));
        let resp = router.clone().oneshot(remote).await?;
        assert_eq!(resp.status(), axum::http::StatusCode::FORBIDDEN);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let mut stop = shutdown_rx.clone();
        let server = tokio::spawn(serve_with_bounded_shutdown(
            listener,
            router,
            async move {
                let _ = stop.wait_for(|v| *v).await;
            },
            std::time::Duration::from_secs(2),
        ));
        let client = reqwest::Client::builder().no_proxy().build()?;
        let url = format!("http://{addr}/api/shutdown");
        let wrong = client
            .post(&url)
            .header(TAKEOVER_HEADER, TakeoverToken::generate().as_str())
            .basic_auth("admin", Some("пароль"))
            .send()
            .await?;
        assert_eq!(
            wrong.status(),
            reqwest::StatusCode::FORBIDDEN,
            "чужой токен"
        );
        let health = client
            .post(format!("http://{addr}/api/devices"))
            .header(TAKEOVER_HEADER, token.as_str())
            .send()
            .await?;
        assert_eq!(
            health.status(),
            reqwest::StatusCode::FORBIDDEN,
            "только /api/shutdown"
        );
        assert!(!*shutdown_rx.borrow());
        let ok = client
            .post(&url)
            .header(TAKEOVER_HEADER, token.as_str())
            .send()
            .await?;
        assert!(ok.status().is_success(), "{}", ok.status());
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            shutdown_rx.wait_for(|v| *v),
        )
        .await??;
        tokio::time::timeout(std::time::Duration::from_secs(10), server).await???;
        manager.shutdown_all().await;
        Ok(())
    }

    /// Владелец порта отказал в остановке (например, 403 или идёт операция) — новый экземпляр
    /// не трогает его процесс и выходит с понятной ошибкой, а старый продолжает работать.
    #[tokio::test]
    async fn refused_takeover_reports_running_instance_and_keeps_owner(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let owner = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = owner.local_addr()?;
        let (_log, server) = fake_owner(owner, None, "403 Forbidden");
        let err = match bind_or_replace_previous_instance(addr, &test_token()).await {
            Ok(_) => return Err("порт не должен был освободиться".into()),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("уже запущен другой экземпляр"), "{err}");
        let owner = server.await??.ok_or("владелец порта остановлен")?;
        assert_eq!(
            owner.local_addr()?,
            addr,
            "владелец порта должен остаться жив"
        );
        Ok(())
    }

    /// Порт занят процессом, который не отвечает по HTTP: принудительного завершения нет,
    /// после короткого ожидания — ошибка «уже запущен другой экземпляр».
    #[tokio::test]
    async fn silent_port_owner_is_never_killed(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let owner = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = owner.local_addr()?;
        let started = std::time::Instant::now();
        let res = bind_or_replace_previous_instance(addr, &test_token()).await;
        assert!(res.is_err());
        assert!(started.elapsed() < TAKEOVER_ACCEPTED_WAIT);
        assert!(owner.local_addr().is_ok());
        Ok(())
    }

    // Ревью п.7: `bind_addr = "[::1]"` даёт адрес и URL с одной парой скобок; непарные или
    // двойные скобки — ошибка конфигурации, а не молчаливое исправление.
    #[test]
    fn bracketed_ipv6_bind_addr_is_normalized() -> Result<()> {
        for bind in ["[::1]", "::1", " [::1] "] {
            let addr = server_addr(bind, 5893)?;
            assert_eq!(
                format!("http://{}/health", desktop_addr(addr)),
                "http://[::1]:5893/health"
            );
        }
        assert_eq!(server_addr("[127.0.0.1]", 1)?, server_addr("127.0.0.1", 1)?);
        assert!(server_addr("[::]", 1)?.ip().is_unspecified());
        for bad in ["[::1", "::1]", "[[::1]]", "[]", ""] {
            assert!(server_addr(bad, 1).is_err(), "{bad}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sigterm_triggers_graceful_shutdown(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let signals = ShutdownSignals::register()?;
        let waiter = tokio::spawn(signals.wait());
        let status = std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status()?;
        assert!(status.success());
        let name = tokio::time::timeout(std::time::Duration::from_secs(5), waiter).await??;
        assert_eq!(name, "SIGTERM");
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_signals_register() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        assert!(rt.is_ok_and(|rt| rt.block_on(async { ShutdownSignals::register().is_ok() })));
    }
}
