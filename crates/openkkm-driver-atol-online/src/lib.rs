//! Драйвер облачной кассы **АТОЛ Онлайн** (протокол v5, ФФД 1.2).
//!
//! Чек отправляется запросом «Регистрация документа» с `external_id`, однозначно
//! вычисленным из `IdCommand` ([`mapping::external_id`]). Повтор той же команды (в том числе
//! фоновый повтор после обрыва связи) не создаёт второй чек: сервис отвечает ошибкой 33
//! «документ с таким external_id уже существует» и возвращает `uuid` уже созданного
//! документа, результат которого запрашивается по `report/<uuid>`.
//!
//! Если ответ на отправку чека не получен или результат обработки не пришёл до истечения
//! тайм-аута команды, касса получает `Status = 1` + `Indeterminate` (как и для локальных
//! ККТ), а драйвер в фоне выясняет судьбу чека и отдаёт итог серверу как поздний результат
//! ([`DeviceDriver::take_late_result`]): запись журнала команд и `GetRezult` с тем же
//! `IdCommand` получают фактический результат.
//!
//! Операции, которых у облачной кассы нет (смены, отчёты, денежный ящик, печать), явно
//! отклоняются с пояснением, а не имитируются.

pub mod client;
pub mod mapping;

use async_trait::async_trait;
use client::{
    AtolOnlineApi, Exchange, CODE_EXPIRED_TOKEN, CODE_EXTERNAL_ID_EXISTS, CODE_MISSING_TOKEN,
    CODE_STATE_NOT_FOUND,
};
use mapping::{FiscalInfo, Registration};
use openkkm_core::api::{CommandRequest, CommandResponse, KktInfo, UnitListItem};
use openkkm_core::config::{AtolOnlineSettings, DeviceConfig};
use openkkm_core::driver::DeviceDriver;
use openkkm_core::{OpenKkmError, Result};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

/// Тайм-аут команды по умолчанию, если в запросе нет `Timeout`.
const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// Запас до тайм-аута команды: ответ кассе приходит раньше, чем сервер перестанет ждать.
const DEADLINE_MARGIN: Duration = Duration::from_secs(1);
/// Минимальное время на команду.
const MIN_BUDGET: Duration = Duration::from_millis(500);
/// Предел очереди поздних результатов.
const LATE_LIMIT: usize = 256;

const PROTOCOL: &str = "АТОЛ Онлайн";

/// Итог отправки документа.
enum Submit {
    /// Документ принят (или уже существовал): `uuid` для запроса результата.
    Accepted(String),
    /// Сервис отклонил документ — чек не создан.
    Rejected(OpenKkmError),
    /// Запрос не отправлен (нет связи, нет токена) — чек этой попыткой не создан.
    NotSent(OpenKkmError),
    /// Исход неизвестен: запрос мог дойти до сервиса.
    Unknown(String),
}

/// Итог опроса результата обработки.
enum Poll {
    Done(Value),
    Failed(String),
    Pending(String),
}

/// Документ, отправленный в сервис.
#[derive(Clone)]
struct Job {
    request: Arc<CommandRequest>,
    id_command: String,
    num_device: u32,
    registration: Arc<Registration>,
}

struct Inner {
    api: AtolOnlineApi,
    poll_interval: Duration,
    resolve_timeout: Duration,
    /// Поздние результаты для сервера.
    late: Mutex<VecDeque<CommandResponse>>,
    /// Документы, исход которых выясняется в фоне: `IdCommand` → `uuid` (если известен).
    pending: Mutex<HashMap<String, Option<String>>>,
    /// Число фоновых задач выяснения исхода.
    in_flight: AtomicUsize,
    /// Номер ФН и регистрационный номер ККТ из последнего чека.
    fiscal: Mutex<FiscalInfo>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `uuid` документа подставляется в адрес запроса — допускаются только безопасные символы.
fn valid_uuid(uuid: &str) -> bool {
    !uuid.is_empty()
        && uuid.len() <= 128
        && uuid
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

impl Inner {
    fn remaining(deadline: Instant) -> Duration {
        deadline.saturating_duration_since(Instant::now())
    }

    /// Отправляет документ. Повтор с тем же `external_id` безопасен (ошибка 33).
    async fn submit(&self, job: &Job, deadline: Instant) -> Submit {
        let reg = &job.registration;
        let mut refreshed = false;
        loop {
            let left = Self::remaining(deadline);
            if left.is_zero() {
                // Не `Timeout`: сервер считает тайм-аут неизвестным исходом, а чек не отправлялся.
                return Submit::NotSent(OpenKkmError::Transport {
                    endpoint: PROTOCOL.into(),
                    message: "время команды истекло до отправки чека".into(),
                });
            }
            let token = match self.api.token(refreshed, left).await {
                Ok(t) => t,
                Err(e) => return Submit::NotSent(e),
            };
            let left = Self::remaining(deadline);
            match self
                .api
                .register(reg.operation, &reg.body, &token, left)
                .await
            {
                Exchange::NotSent(m) => {
                    return Submit::NotSent(OpenKkmError::Transport {
                        endpoint: PROTOCOL.into(),
                        message: m,
                    })
                }
                Exchange::Unknown(m) => return Submit::Unknown(m),
                Exchange::Reply { http, reply } => {
                    let uuid = reply.uuid.clone().filter(|u| valid_uuid(u));
                    match reply.error {
                        Some(err) if err.code == CODE_EXTERNAL_ID_EXISTS => {
                            tracing::info!(
                                external_id = %reg.external_id,
                                "АТОЛ Онлайн: документ с этим external_id уже создан, запрашивается его результат"
                            );
                            return match uuid {
                                Some(u) => Submit::Accepted(u),
                                None => Submit::Unknown(format!(
                                    "документ с external_id {} уже существует, но uuid не получен",
                                    reg.external_id
                                )),
                            };
                        }
                        Some(err)
                            if matches!(err.code, CODE_MISSING_TOKEN | CODE_EXPIRED_TOKEN)
                                || (http == 401 && err.code != 12) =>
                        {
                            self.api.forget_token().await;
                            if refreshed {
                                // Чек с недействительным токеном не регистрируется.
                                return Submit::NotSent(OpenKkmError::FiscalDevice {
                                    code: i32::try_from(err.code).unwrap_or(-1),
                                    message: format!(
                                        "АТОЛ Онлайн не принял токен авторизации ({})",
                                        err.describe()
                                    ),
                                });
                            }
                            refreshed = true;
                            continue;
                        }
                        // Коды 0 и 1 — сбой обработки, 50 — ошибка сервера: исход не ясен.
                        Some(err) if http >= 500 || matches!(err.code, 0 | 1 | 50) => {
                            return Submit::Unknown(format!(
                                "ошибка сервиса АТОЛ Онлайн ({})",
                                err.describe()
                            ))
                        }
                        Some(err) if (400..500).contains(&http) => {
                            return Submit::Rejected(OpenKkmError::FiscalDevice {
                                code: i32::try_from(err.code).unwrap_or(-1),
                                message: format!("АТОЛ Онлайн отклонил чек ({})", err.describe()),
                            })
                        }
                        Some(err) => {
                            return Submit::Unknown(format!(
                                "HTTP {http}, ошибка сервиса ({})",
                                err.describe()
                            ))
                        }
                        None if reply.status.as_deref() == Some("fail") => {
                            return Submit::Rejected(OpenKkmError::FiscalDevice {
                                code: -1,
                                message: "АТОЛ Онлайн отклонил чек без описания ошибки".into(),
                            })
                        }
                        None => {
                            return match uuid {
                                Some(u) => Submit::Accepted(u),
                                None => Submit::Unknown(format!(
                                    "HTTP {http}: в ответе нет идентификатора документа"
                                )),
                            }
                        }
                    }
                }
            }
        }
    }

    /// Опрашивает результат обработки документа до итога или до `deadline`.
    async fn poll(&self, uuid: &str, deadline: Instant) -> Poll {
        let mut refreshed = false;
        let mut last = "документ ещё обрабатывается".to_string();
        loop {
            let left = Self::remaining(deadline);
            if left.is_zero() {
                return Poll::Pending(last);
            }
            match self.api.token(refreshed, left).await {
                Err(e) => last = e.to_string(),
                Ok(token) => match self
                    .api
                    .report(uuid, &token, Self::remaining(deadline))
                    .await
                {
                    Exchange::Reply { http, reply } => {
                        let err = reply
                            .error
                            .as_ref()
                            .filter(|e| e.code != 0 || !e.text.is_empty());
                        match (reply.status.as_deref(), err) {
                            (_, Some(e))
                                if matches!(e.code, CODE_MISSING_TOKEN | CODE_EXPIRED_TOKEN)
                                    || http == 401 =>
                            {
                                self.api.forget_token().await;
                                refreshed = true;
                                last = format!("токен не принят ({})", e.describe());
                                continue;
                            }
                            (Some("done"), _) => {
                                return Poll::Done(reply.payload.unwrap_or(Value::Null));
                            }
                            (Some("fail"), e) => {
                                return Poll::Failed(
                                    e.map(client::ApiError::describe)
                                        .unwrap_or_else(|| "без описания ошибки".into()),
                                );
                            }
                            (_, Some(e)) if e.code == CODE_STATE_NOT_FOUND => {
                                last = "документ ещё не обработан".into();
                            }
                            (Some("wait"), _) => last = "документ в очереди на ККТ".into(),
                            (_, Some(e)) => {
                                last = format!("ошибка запроса результата ({})", e.describe())
                            }
                            (_, None) => {
                                last = format!("HTTP {http}: неизвестный статус документа")
                            }
                        }
                        refreshed = false;
                    }
                    Exchange::NotSent(m) | Exchange::Unknown(m) => last = m,
                },
            }
            let left = Self::remaining(deadline);
            if left.is_zero() {
                return Poll::Pending(last);
            }
            tokio::time::sleep(self.poll_interval.min(left)).await;
        }
    }

    fn push_late(&self, resp: CommandResponse) {
        let mut late = lock(&self.late);
        late.push_back(resp);
        while late.len() > LATE_LIMIT {
            late.pop_front();
        }
    }

    fn success(&self, job: &Job, payload: &Value, uuid: &str) -> CommandResponse {
        let (resp, info) = mapping::success_response(
            &job.request,
            &job.id_command,
            job.num_device,
            payload,
            uuid,
            &job.registration.warnings,
        );
        if info.fn_number.is_some() || info.reg_number.is_some() {
            *lock(&self.fiscal) = info;
        }
        tracing::info!(
            external_id = %job.registration.external_id,
            uuid,
            fd = ?resp.check_number,
            "АТОЛ Онлайн: чек зарегистрирован"
        );
        resp
    }

    fn failed(job: &Job, text: &str) -> OpenKkmError {
        OpenKkmError::FiscalDevice {
            code: -1,
            message: format!(
                "АТОЛ Онлайн не зарегистрировал чек ({text}). Чек не создан, его можно отправить \
                 повторно с новым IdCommand (external_id {})",
                job.registration.external_id
            ),
        }
    }

    /// Фоновое выяснение исхода документа после ответа кассе «исход неизвестен».
    async fn resolve(self: Arc<Self>, job: Job, mut uuid: Option<String>) {
        let deadline = Instant::now() + self.resolve_timeout;
        let ext = job.registration.external_id.clone();
        let outcome: Option<std::result::Result<CommandResponse, OpenKkmError>> = loop {
            let u = match uuid.clone() {
                Some(u) => u,
                None => match self.submit(&job, deadline).await {
                    Submit::Accepted(u) => {
                        lock(&self.pending).insert(job.id_command.clone(), Some(u.clone()));
                        uuid = Some(u.clone());
                        u
                    }
                    Submit::Rejected(e) => break Some(Err(e)),
                    Submit::NotSent(e) => {
                        tracing::warn!(external_id = %ext, error = %e, "АТОЛ Онлайн: повтор отправки не удался");
                        if Self::remaining(deadline).is_zero() {
                            break None;
                        }
                        tokio::time::sleep(self.poll_interval.min(Self::remaining(deadline))).await;
                        continue;
                    }
                    Submit::Unknown(m) => {
                        tracing::warn!(external_id = %ext, reason = %m, "АТОЛ Онлайн: исход повторной отправки неизвестен");
                        if Self::remaining(deadline).is_zero() {
                            break None;
                        }
                        tokio::time::sleep(self.poll_interval.min(Self::remaining(deadline))).await;
                        continue;
                    }
                },
            };
            match self.poll(&u, deadline).await {
                Poll::Done(payload) => break Some(Ok(self.success(&job, &payload, &u))),
                Poll::Failed(text) => break Some(Err(Self::failed(&job, &text))),
                Poll::Pending(_) => break None,
            }
        };
        match outcome {
            Some(Ok(resp)) => self.push_late(resp),
            Some(Err(e)) => {
                tracing::warn!(external_id = %ext, error = %e, "АТОЛ Онлайн: чек не зарегистрирован");
                self.push_late(CommandResponse::from_error(
                    &job.request.command,
                    &job.id_command,
                    job.num_device,
                    &e,
                ));
            }
            None => tracing::error!(
                external_id = %ext,
                uuid = ?uuid,
                "АТОЛ Онлайн: исход чека не выяснен за отведённое время — проверьте чек в личном кабинете по external_id"
            ),
        }
        lock(&self.pending).remove(&job.id_command);
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Драйвер облачной кассы АТОЛ Онлайн v5.
pub struct AtolOnlineDriver {
    config: DeviceConfig,
    settings: AtolOnlineSettings,
    inner: Arc<Inner>,
}

impl AtolOnlineDriver {
    pub fn new(config: DeviceConfig) -> Result<Self> {
        let settings = config.atol_online.clone().unwrap_or_default();
        let api = AtolOnlineApi::new(
            settings.base_url(),
            settings.group_code.trim().to_string(),
            settings.login.trim().to_string(),
            settings.password.clone(),
            Duration::from_millis(settings.request_timeout_ms.max(500)),
        )?;
        let inner = Arc::new(Inner {
            api,
            poll_interval: Duration::from_millis(settings.poll_interval_ms.max(100)),
            resolve_timeout: Duration::from_secs(settings.resolve_timeout_secs.max(10)),
            late: Mutex::new(VecDeque::new()),
            pending: Mutex::new(HashMap::new()),
            in_flight: AtomicUsize::new(0),
            fiscal: Mutex::new(FiscalInfo::default()),
        });
        Ok(Self {
            config,
            settings,
            inner,
        })
    }

    fn check_settings(&self) -> Result<()> {
        let s = &self.settings;
        let missing: Vec<&str> = [
            ("login", s.login.trim().is_empty()),
            ("password", s.password.is_empty()),
            ("group_code", s.group_code.trim().is_empty()),
            ("inn", s.inn.trim().is_empty()),
            ("payment_address", s.payment_address.trim().is_empty()),
        ]
        .into_iter()
        .filter(|(_, empty)| *empty)
        .map(|(name, _)| name)
        .collect();
        if missing.is_empty() {
            Ok(())
        } else {
            Err(OpenKkmError::InvalidRequest(format!(
                "Не заполнены настройки облачной кассы АТОЛ Онлайн: {}",
                missing.join(", ")
            )))
        }
    }

    fn budget(req: &CommandRequest) -> Duration {
        let total = req
            .timeout
            .filter(|t| *t > 0)
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_COMMAND_TIMEOUT);
        // Запас до тайм-аута команды — секунда, для коротких тайм-аутов — четверть.
        let margin = DEADLINE_MARGIN.min(total / 4);
        total.saturating_sub(margin).max(MIN_BUDGET)
    }

    fn unsupported(reason: &str) -> OpenKkmError {
        OpenKkmError::UnsupportedCommand(format!("облачная касса АТОЛ Онлайн: {reason}"))
    }

    fn indeterminate(reg: &Registration, uuid: Option<&str>, reason: &str) -> OpenKkmError {
        OpenKkmError::Indeterminate(format!(
            "АТОЛ Онлайн: {reason}. Чек мог быть зарегистрирован; результат выясняется \
             автоматически (external_id {}{})",
            reg.external_id,
            uuid.map(|u| format!(", uuid {u}")).unwrap_or_default()
        ))
    }

    fn spawn_resolver(&self, job: Job, uuid: Option<String>) {
        lock(&self.inner.pending).insert(job.id_command.clone(), uuid.clone());
        self.inner.in_flight.fetch_add(1, Ordering::SeqCst);
        tokio::spawn(Arc::clone(&self.inner).resolve(job, uuid));
    }

    fn timestamp() -> String {
        chrono::Local::now().format("%d.%m.%Y %H:%M:%S").to_string()
    }

    async fn register_check(&mut self, req: &CommandRequest) -> Result<CommandResponse> {
        self.check_settings()?;
        let id_command = req.id_command.clone().unwrap_or_default();
        let registration =
            mapping::build_registration(req, &self.settings, &id_command, &Self::timestamp())?;
        if lock(&self.inner.pending).contains_key(&id_command) {
            return Err(Self::indeterminate(
                &registration,
                None,
                "исход этого чека ещё выясняется",
            ));
        }
        let deadline = Instant::now() + Self::budget(req);
        let job = Job {
            request: Arc::new(req.clone()),
            id_command: id_command.clone(),
            num_device: self.config.num_device,
            registration: Arc::new(registration),
        };
        let reg = Arc::clone(&job.registration);
        tracing::info!(
            num_device = self.config.num_device,
            operation = reg.operation,
            external_id = %reg.external_id,
            "АТОЛ Онлайн: отправка чека"
        );
        let uuid = match self.inner.submit(&job, deadline).await {
            Submit::Accepted(u) => u,
            Submit::Rejected(e) | Submit::NotSent(e) => return Err(e),
            Submit::Unknown(reason) => {
                tracing::warn!(external_id = %reg.external_id, %reason, "АТОЛ Онлайн: исход отправки неизвестен");
                self.spawn_resolver(job, None);
                return Err(Self::indeterminate(
                    &reg,
                    None,
                    &format!("ответ на отправку чека не получен ({reason})"),
                ));
            }
        };
        match self.inner.poll(&uuid, deadline).await {
            Poll::Done(payload) => Ok(self.inner.success(&job, &payload, &uuid)),
            Poll::Failed(text) => Err(Inner::failed(&job, &text)),
            Poll::Pending(reason) => {
                self.spawn_resolver(job, Some(uuid.clone()));
                Err(Self::indeterminate(
                    &reg,
                    Some(&uuid),
                    &format!("результат обработки чека не получен вовремя ({reason})"),
                ))
            }
        }
    }

    fn info(&self) -> KktInfo {
        let fiscal = lock(&self.inner.fiscal).clone();
        KktInfo {
            name_ofd: String::new(),
            name_organization: String::new(),
            tax_variant: self.settings.sno.clone(),
            address_settle: self.settings.payment_address.clone(),
            place_settle: self.settings.payment_address.clone(),
            sender_email: self.settings.company_email.clone(),
            internet_mode: true,
            inn_organization: self.settings.inn.clone(),
            fn_number: fiscal.fn_number.unwrap_or_default(),
            reg_number: fiscal.reg_number.unwrap_or_default(),
            fn_is_fiscal: true,
            // Сменами управляет сервис: для учётной системы смена всегда открыта.
            session_state: 2,
            ffd_version: "1.2".into(),
            ffd_version_fn: "1.2".into(),
            ffd_version_kkt: "1.2".into(),
            firmware_version: "АТОЛ Онлайн v5".into(),
            ofd_date_error_doc: "0001-01-01T00:00:00".into(),
            ..Default::default()
        }
    }
}

#[async_trait]
impl DeviceDriver for AtolOnlineDriver {
    fn config(&self) -> &DeviceConfig {
        &self.config
    }

    async fn init(&mut self) -> Result<()> {
        self.check_settings()?;
        let limit = Duration::from_millis(self.settings.request_timeout_ms.max(500));
        self.inner.api.token(false, limit).await.map(drop)
    }

    async fn execute(&mut self, request: &CommandRequest) -> Result<CommandResponse> {
        let id_cmd = request.id_command.clone().unwrap_or_default();
        let num = self.config.num_device;
        match request.command.as_str() {
            "DeviceTest" | "GetDataKKT" => {
                self.check_settings()?;
                self.inner.api.token(false, Self::budget(request)).await?;
                let mut resp = CommandResponse::ok(&request.command, id_cmd, num);
                resp.info = Some(self.info());
                resp.message = "Связь с АТОЛ Онлайн установлена, авторизация выполнена".into();
                Ok(resp)
            }
            "RegisterCheck" if request.is_fiscal_check.unwrap_or(true) => {
                self.register_check(request).await
            }
            "RegisterCheck" | "PrintDocument" | "GetLineLength" | "PrintLineLength" => {
                Err(Self::unsupported(
                    "печать документов недоступна — чек формируется только в электронном виде",
                ))
            }
            "OpenShift" | "CloseShift" => Err(Self::unsupported(
                "смены открывает и закрывает сервис АТОЛ Онлайн автоматически",
            )),
            "XReport" | "ReportX" | "OfdReport" | "GetCounters" => Err(Self::unsupported(
                "отчёты и счётчики смотрите в личном кабинете АТОЛ Онлайн",
            )),
            "OpenCashDrawer" | "PrintOpenCashDrawer" | "DepositingCash" | "PaymentCash" => {
                Err(Self::unsupported(
                    "денежного ящика нет, внесения и выплаты наличных не регистрируются",
                ))
            }
            "GetDataCheck" => Err(Self::unsupported(
                "чек по номеру ФД не запрашивается; результат чека — GetRezult с тем же IdCommand",
            )),
            "KkmRegOfd" | "RestartKKT" | "DoAdditionalAction" => Err(Self::unsupported(
                "регистрация и обслуживание ККТ выполняются в личном кабинете АТОЛ Онлайн",
            )),
            other => Err(Self::unsupported(&format!(
                "команда {other} не поддерживается"
            ))),
        }
    }

    fn validate_check(&self, request: &CommandRequest) -> Result<()> {
        self.check_settings()?;
        let id = request.id_command.as_deref().unwrap_or("проверка");
        mapping::build_registration(request, &self.settings, id, &Self::timestamp()).map(drop)
    }

    fn list_item(&self, active: bool) -> UnitListItem {
        let info = self.info();
        UnitListItem {
            num_device: self.config.num_device,
            id_device: self.config.id_device.clone(),
            on_off: self.config.enabled,
            active,
            type_device: self.config.kind.kkm_type_device().to_string(),
            id_type_device: self.config.kind.kkm_id_type_device().to_string(),
            firmware_version: info.firmware_version,
            ip: String::new(),
            port: "cloud".to_string(),
            name_device: self.config.name.clone(),
            unit_name: self.config.name.clone(),
            kkt_number: String::new(),
            inn: info.inn_organization.clone(),
            inn_kkm: info.inn_organization,
            reg_number: info.reg_number,
            fn_number: info.fn_number,
            inn_ofd: String::new(),
            name_organization: String::new(),
            address_settle: info.address_settle,
            tax_variant: info.tax_variant,
            add_date: chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S").to_string(),
            bso_mode: false,
            service_mode: false,
            ofd_error: String::new(),
            ofd_num_error_doc: 0,
            ofd_date_error_doc: info.ofd_date_error_doc,
            fn_date_end: String::new(),
            fn_mem_overflowl: false,
            fn_is_fiscal: true,
            paper_over: false,
            ffd_version: info.ffd_version,
            ffd_version_fn: info.ffd_version_fn,
            ffd_version_kkt: info.ffd_version_kkt,
            is_register_check: true,
        }
    }

    async fn reset_connection(&mut self) {}

    fn take_late_result(&mut self) -> Option<CommandResponse> {
        lock(&self.inner.late).pop_front()
    }

    fn operation_in_flight(&self) -> bool {
        self.inner.in_flight.load(Ordering::SeqCst) > 0
    }

    fn has_pending_late_results(&self) -> bool {
        !lock(&self.inner.late).is_empty()
    }

    fn effective_command_timeout(&self, req: &CommandRequest) -> Option<Duration> {
        let total = req
            .timeout
            .filter(|t| *t > 0)
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_COMMAND_TIMEOUT);
        Some(total.max(Self::budget(req)))
    }
}
