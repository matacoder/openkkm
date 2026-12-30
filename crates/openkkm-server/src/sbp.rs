//! Прямые платежи СБП. Состояние операции и настройки банка фиксируются при создании QR.
use super::{DeviceManager, LiveServerEvent};
use openkkm_core::{
    api::{CommandRequest, CommandResponse, ExecuteStatus, NonCashPaymentDetail},
    config::{SbpConfig, SbpProviderKind as Bank},
    sbp::{parse_sbp_url, SbpPaymentStatus as Status},
};
use reqwest::{Client, Method, Url};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{sync::Mutex, time::Instant};

type Result<T> = std::result::Result<T, &'static str>;
const INVALID: &str = "Некорректный ответ банка СБП";
const FAILED: &str = "Не удалось выполнить запрос к банку СБП";
fn safe_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

fn base(c: &SbpConfig) -> Result<Url> {
    let default = match c.provider {
        Bank::Raiffeisen => "https://pay.raif.ru/api/sbp/v2",
        Bank::Tochka => "https://enter.tochka.com/uapi/sbp/v1.0",
        Bank::Emulator => return Err("У эмулятора нет адреса банка"),
    };
    let err = "Недопустимый адрес банка СБП";
    let url = Url::parse(c.api_base_url.as_deref().unwrap_or(default)).map_err(|_| err)?;
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !(url.scheme() == "https"
            || url.scheme() == "http"
                && c.allow_insecure_http
                && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")))
    {
        return Err(err);
    }
    Ok(url)
}
pub(crate) fn validate(c: &SbpConfig) -> Result<()> {
    if !(60..=3600).contains(&c.qr_ttl_secs) || !(500..=10000).contains(&c.poll_interval_ms) {
        return Err("Срок QR должен быть 60–3600 с, интервал опроса 500–10000 мс");
    }
    if c.provider != Bank::Emulator {
        base(c)?;
        if c.enabled
            && (!safe_id(&c.merchant_id)
                || c.secret_token.trim().is_empty()
                || c.provider == Bank::Tochka && !c.account_id.split('/').all(safe_id))
        {
            return Err("Проверьте реквизиты и токен банка СБП");
        }
    }
    Ok(())
}
async fn request(
    c: &SbpConfig,
    method: Method,
    path: &[&str],
    body: Option<Value>,
) -> Result<Value> {
    let mut url = base(c)?;
    url.path_segments_mut()
        .map_err(|_| FAILED)?
        .pop_if_empty()
        .extend(path);
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| FAILED)?;
    let mut req = client
        .request(method.clone(), url)
        .bearer_auth(&c.secret_token);
    if let Some(data) = body {
        req = req.json(&data)
    }
    let mut response = req.send().await.map_err(|_| FAILED)?;
    if !response.status().is_success() {
        return Err(FAILED);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| FAILED)? {
        if bytes.len() + chunk.len() > 65536 {
            return Err(INVALID);
        }
        bytes.extend_from_slice(&chunk)
    }
    if method == Method::DELETE {
        return Ok(Value::Null);
    }
    let data: Value = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
    if data.to_string().contains(&c.secret_token) {
        return Err(INVALID);
    }
    Ok(data)
}
fn emulator(sum: i64) -> (String, String) {
    let id = format!(
        "AD{:.30}",
        uuid::Uuid::new_v4().simple().to_string().to_uppercase()
    );
    let url = format!("https://qr.nspk.ru/{id}?type=02&bank=100000000004&sum={sum}&cur=RUB&crc=");
    let mut crc = 0xffffu16;
    for b in url.bytes() {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            }
        }
    }
    (id, format!("{url}{crc:04X}"))
}
async fn register(c: &SbpConfig, r: &CommandRequest, sum: i64) -> Result<(String, String)> {
    let minutes = c.qr_ttl_secs.div_ceil(60);
    let desc = r.sbp_description.as_deref().unwrap_or("Оплата покупки");
    let data = match c.provider {
        Bank::Emulator => return Ok(emulator(sum)),
        Bank::Raiffeisen => {
            let body = json!({
                "amount": sum as f64 / 100.0,
                "currency": "RUB",
                "orderId": r.sbp_order_id.as_ref().or(r.id_command.as_ref()),
                "sbpMerchantId": c.merchant_id,
                "qrType": "qrDynamic",
                "expirationDate": format!("+{minutes}M"),
                "qrDescription": desc,
                "extra": {"apiClient":"OpenKKM", "apiClientVersion":env!("CARGO_PKG_VERSION")}
            });
            request(c, Method::POST, &["qrs"], Some(body)).await?
        }
        Bank::Tochka => {
            let body = json!({"Data":{
                "amount":sum, "currency":"RUB", "paymentPurpose":desc,
                "qrcType":"02", "ttl":minutes
            }});
            let path = ["qr-code", "merchant", &c.merchant_id, &c.account_id];
            request(c, Method::POST, &path, Some(body)).await?
        }
    };
    let (id, url) = if c.provider == Bank::Tochka {
        (&data["Data"]["qrcId"], data["Data"]["payload"].as_str())
    } else {
        (
            &data["qrId"],
            data["payload"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or(data["qrUrl"].as_str()),
        )
    };
    let id = id.as_str().filter(|id| safe_id(id)).ok_or(INVALID)?;
    let url = url.ok_or(INVALID)?;
    let link = parse_sbp_url(url)?;
    if link.sum != sum as u64 || link.qr_type != "02" || link.qrc_id != id {
        return Err(INVALID);
    }
    Ok((id.into(), url.into()))
}

#[derive(Default)]
pub(super) struct Sessions {
    payments: HashMap<String, Arc<Mutex<Payment>>>,
    active: Option<Value>,
}
#[derive(Clone)]
struct Payment {
    cfg: SbpConfig,
    id: String,
    url: String,
    status: Status,
    trx: Option<String>,
    paid_at: Option<String>,
    expires: Instant,
}
impl Payment {
    async fn refresh(&mut self, cancel: bool) -> Result<()> {
        if self.status != Status::Pending {
            return Ok(());
        }
        let c = &self.cfg;
        if cancel {
            match c.provider {
                Bank::Raiffeisen => {
                    request(c, Method::DELETE, &["qrs", &self.id], None).await?;
                }
                Bank::Tochka => return Err("Банк не поддерживает отмену этого QR через API"),
                Bank::Emulator => {}
            }
            self.status = Status::Cancelled;
        } else if c.provider != Bank::Emulator {
            let (status, trx) = if c.provider == Bank::Raiffeisen {
                let d = request(c, Method::GET, &["qrs", &self.id], None).await?;
                self.paid_at = d["paymentDate"].as_str().map(str::to_owned);
                (
                    match d["status"].as_str() {
                        Some("NEW" | "IN_PROGRESS") => Status::Pending,
                        Some("PAID") => Status::Paid,
                        Some("CANCELLED") => Status::Cancelled,
                        Some("EXPIRED") => Status::Expired,
                        _ => return Err(INVALID),
                    },
                    d["transactionId"].clone(),
                )
            } else {
                let d = request(
                    c,
                    Method::GET,
                    &["qr-code", &self.id, "payment-status"],
                    None,
                )
                .await?;
                let p = &d["Data"]["paymentList"][0];
                (
                    match p["status"].as_str() {
                        Some("Accepted") => Status::Paid,
                        Some("NotStarted" | "Received" | "InProgress") => Status::Pending,
                        Some("Rejected") => Status::Cancelled,
                        None if d["Data"]["paymentList"]
                            .as_array()
                            .is_some_and(Vec::is_empty) =>
                        {
                            Status::Pending
                        }
                        _ => return Err(INVALID),
                    },
                    p["trxId"].clone(),
                )
            };
            self.status = status;
            if status == Status::Paid {
                self.trx = match trx {
                    Value::String(s) if safe_id(&s) => Some(s),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                }
            }
        }
        if self.status == Status::Pending && Instant::now() >= self.expires {
            self.status = Status::Expired
        }
        Ok(())
    }
    fn attach(&self, out: &mut CommandResponse) {
        out.sbp_qr_id = Some(self.id.clone());
        out.sbp_status = Some(self.status);
        out.sbp_trx_id = self.trx.clone();
        if out.qr_code.is_none() {
            out.qr_code = Some(self.url.clone())
        }
    }
}

fn amount(r: &CommandRequest) -> Result<i64> {
    let a = r.amount.unwrap_or_default();
    openkkm_core::money::to_kopecks(a)
        .filter(|v| *v > 0 && *v <= 9_007_199_254_740_991 && (*v as f64 / 100.0 - a).abs() < 1e-9)
        .ok_or("Укажите положительную сумму Amount с точностью до копейки")
}
fn detail(sum: f64, id: String) -> NonCashPaymentDetail {
    NonCashPaymentDetail {
        sum,
        method: 2,
        id: Some(id),
        additional_info: None,
    }
}
pub(super) fn prepare(r: &mut CommandRequest) -> Result<()> {
    let sum = amount(r)? as f64 / 100.;
    if r.type_check.unwrap_or_default() != 0
        || r.is_fiscal_check == Some(false)
        || r.pay_by_processing == Some(true)
        || r.non_cash_payments.is_some()
        || [
            r.digital_ruble,
            r.cash_less_type1,
            r.cash_less_type2,
            r.cash_less_type3,
        ]
        .into_iter()
        .flatten()
        .any(|a| a != 0.)
        || r.electronic_payment.is_some_and(|a| a != 0. && a != sum)
    {
        return Err("Для PayBySbp нужен чек прихода без другой электронной оплаты");
    }
    r.command = "RegisterCheck".into();
    r.electronic_payment = Some(sum);
    r.non_cash_payments = Some(vec![detail(sum, "9".repeat(super::NON_CASH_ID_MAX))]);
    Ok(())
}

impl DeviceManager {
    pub(crate) async fn save_sbp(&self, mut c: SbpConfig) -> Result<()> {
        let old = self.config.read().await.sbp.clone();
        if c.secret_token.is_empty()
            && c.provider == old.provider
            && c.api_base_url == old.api_base_url
        {
            c.secret_token = old.secret_token
        }
        validate(&c)?;
        self.save_config_with(|app| app.sbp = c.clone())
            .await
            .map_err(|_| "Не удалось сохранить настройки СБП")?;
        Ok(())
    }
    pub(crate) async fn active_sbp(&self) -> Value {
        let mut sessions = self.sbp.lock().await;
        if sessions
            .active
            .as_ref()
            .and_then(|a| a["expires_at"].as_i64())
            .is_some_and(|t| t <= chrono::Utc::now().timestamp_millis())
        {
            sessions.active = None
        }
        sessions.active.clone().unwrap_or(Value::Null)
    }
    async fn transition(&self, id: &str, cancel: bool, emulate: bool) -> Result<Payment> {
        let entry = self
            .sbp
            .lock()
            .await
            .payments
            .get(id)
            .cloned()
            .ok_or("QR СБП не найден")?;
        let mut p = entry.lock().await;
        if emulate && p.cfg.provider != Bank::Emulator {
            return Err("Это не QR эмулятора");
        }
        if p.status == Status::Pending {
            p.refresh(cancel).await?;
            if emulate && !cancel && p.status == Status::Pending {
                p.status = Status::Paid;
                p.trx = Some(uuid::Uuid::new_v4().simple().to_string())
            }
            if p.status != Status::Pending {
                let mut sessions = self.sbp.lock().await;
                if sessions.active.as_ref().is_some_and(|a| a["qr_id"] == id) {
                    sessions.active = None
                }
                let qr_id = id.to_owned();
                let _ = self.events_tx.send(if p.status == Status::Paid {
                    LiveServerEvent::SbpQrPaid { qr_id }
                } else {
                    LiveServerEvent::SbpQrCancelled { qr_id }
                });
            }
        }
        Ok(p.clone())
    }
    pub(crate) async fn emulate_sbp(&self, id: &str, cancel: bool) -> Result<Status> {
        let c = self.config.read().await.sbp.clone();
        if !c.enabled || c.provider != Bank::Emulator {
            return Err("Эмулятор СБП выключен");
        }
        Ok(self.transition(id, cancel, true).await?.status)
    }
    async fn create_sbp(&self, r: &CommandRequest, c: SbpConfig) -> Result<Payment> {
        let sum = amount(r)?;
        let (id, url) = register(&c, r, sum).await?;
        let svg = crate::sbp_qr::svg(&url)?;
        let expires_at = chrono::Utc::now().timestamp_millis() + c.qr_ttl_secs as i64 * 1000;
        let p = Payment {
            expires: Instant::now() + Duration::from_secs(c.qr_ttl_secs),
            cfg: c,
            id: id.clone(),
            url: url.clone(),
            status: Status::Pending,
            trx: None,
            paid_at: None,
        };
        let mut sessions = self.sbp.lock().await;
        if sessions.payments.len() >= 1024 {
            sessions.payments.retain(|_, entry| {
                entry
                    .try_lock()
                    .map_or(true, |p| p.expires > Instant::now())
            })
        }
        if sessions.payments.contains_key(&id) {
            return Err("Банк повторно выдал идентификатор QR");
        }
        sessions
            .payments
            .insert(id.clone(), Arc::new(Mutex::new(p.clone())));
        let amount = sum as f64 / 100.;
        sessions.active = Some(
            json!({"qr_id":id,"payload":url,"amount":amount,"svg":svg,"expires_at":expires_at}),
        );
        let _ = self.events_tx.send(LiveServerEvent::SbpQrCreated {
            qr_id: id,
            payload: url,
            amount,
            svg,
            expires_at,
        });
        Ok(p)
    }
    pub(super) async fn run_sbp(&self, r: &CommandRequest, wait: bool) -> CommandResponse {
        let cmd = if wait { "PayBySbp" } else { &r.command };
        let id = r.id_command.as_deref().unwrap_or_default();
        let error =
            |msg: &str| CommandResponse::error(cmd, id, r.num_device, ExecuteStatus::Error, msg);
        let mut out = CommandResponse::ok(cmd, id, r.num_device);
        let c = self.config.read().await.sbp.clone();
        if !c.enabled {
            return error("Прямой СБП выключен");
        }
        if let Err(e) = validate(&c) {
            return error(e);
        }
        let cancel = cmd == "CancelSbpQr";
        if cancel || cmd == "GetSbpStatus" {
            let Some(qr) = r.sbp_qr_id.as_deref() else {
                return error("Не указан SbpQrId");
            };
            return match self.transition(qr, cancel, false).await {
                Ok(p) => {
                    if cancel && p.status != Status::Cancelled {
                        out = error("QR уже не активен")
                    }
                    p.attach(&mut out);
                    out
                }
                Err(e) => error(e),
            };
        }
        let print = r.print_qr.unwrap_or(c.auto_print_qr);
        let mut p = match self.create_sbp(r, c).await {
            Ok(p) => p,
            Err(e) => return error(e),
        };
        if print {
            let mut doc = r.clone();
            doc.code_qr = Some(p.url.clone());
            if self.handle_print_sbp_qr(&doc).await.status != ExecuteStatus::Ok {
                out.warning = "Не удалось напечатать QR. Используйте экран покупателя".into()
            }
        }
        if wait {
            let deadline = p
                .expires
                .min(Instant::now() + Duration::from_secs(r.timeout.unwrap_or(p.cfg.qr_ttl_secs)));
            while p.status == Status::Pending {
                let next =
                    deadline.min(Instant::now() + Duration::from_millis(p.cfg.poll_interval_ms));
                tokio::time::sleep_until(next).await;
                let timed_out = Instant::now() >= deadline;
                let result = self.transition(&p.id, false, false).await;
                match result {
                    Ok(updated) => p = updated,
                    Err(_) if !timed_out => continue,
                    Err(e) => {
                        out = error(e);
                        self.clear_sbp(&p.id).await;
                        out.requires_reconciliation = true;
                        break;
                    }
                }
                if timed_out && p.status == Status::Pending {
                    out = error("Истекло время ожидания оплаты СБП");
                    match self.transition(&p.id, true, false).await {
                        Ok(updated) => {
                            p = updated;
                            if p.status == Status::Paid {
                                out = CommandResponse::ok(cmd, id, r.num_device)
                            }
                        }
                        Err(_) => {
                            out.requires_reconciliation = true;
                            self.clear_sbp(&p.id).await
                        }
                    }
                    break;
                }
            }
            if matches!(p.status, Status::Expired | Status::Cancelled) {
                out = error("Операция СБП отменена или истёк срок QR")
            }
        }
        p.attach(&mut out);
        out
    }
    async fn clear_sbp(&self, id: &str) {
        let mut sessions = self.sbp.lock().await;
        if sessions.active.as_ref().is_some_and(|a| a["qr_id"] == id) {
            sessions.active = None;
            let _ = self
                .events_tx
                .send(LiveServerEvent::SbpQrCancelled { qr_id: id.into() });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        http::{HeaderMap, Uri},
        routing::any,
        Json, Router,
    };
    #[tokio::test]
    async fn banks() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        async fn mock(method: Method, uri: Uri, headers: HeaderMap, body: String) -> Json<Value> {
            assert_eq!(headers["authorization"], "Bearer test-secret");
            let path = uri.path();
            let url =
                "https://qr-test.nspk.ru/AD123?type=02&bank=100000000004&sum=1234&cur=RUB&crc=AB75";
            let data: Value = serde_json::from_str(&body).unwrap_or_default();
            Json(match (method, path) {
                (Method::POST, "/qrs") => {
                    assert_eq!(data["amount"], 12.34);
                    assert_eq!(data["expirationDate"], "+5M");
                    json!({"qrId":"AD123","payload":url})
                }
                (Method::POST, "/qr-code/merchant/shop/123%2F456") => {
                    assert_eq!(data["Data"]["amount"], 1234);
                    assert_eq!(data["Data"]["ttl"], 5);
                    json!({"Data":{"qrcId":"AD123","payload":url}})
                }
                (Method::GET, "/qrs/AD123") => json!({"status":"PAID","transactionId":345}),
                (Method::GET, "/qr-code/AD123/payment-status") => {
                    json!({"Data":{"paymentList":[{"status":"Accepted","trxId":"345"}]}})
                }
                (Method::DELETE, "/qrs/AD123") => json!({}),
                _ => Value::Null,
            })
        }
        let app = Router::new().fallback(any(mock));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        for provider in [Bank::Raiffeisen, Bank::Tochka] {
            let mut cfg = SbpConfig {
                enabled: true,
                provider,
                merchant_id: "shop".into(),
                account_id: "123/456".into(),
                api_base_url: Some(format!("http://{address}")),
                secret_token: "test-secret".into(),
                ..Default::default()
            };
            assert!(validate(&cfg).is_err());
            cfg.allow_insecure_http = true;
            validate(&cfg)?;
            let (id, url) = register(
                &cfg,
                &CommandRequest {
                    amount: Some(12.34),
                    ..Default::default()
                },
                1234,
            )
            .await?;
            let mut p = Payment {
                cfg,
                id,
                url,
                status: Status::Pending,
                trx: None,
                paid_at: None,
                expires: Instant::now() + Duration::from_secs(30),
            };
            if provider == Bank::Raiffeisen {
                let mut other = p.clone();
                other.refresh(true).await?;
                assert_eq!(other.status, Status::Cancelled)
            }
            p.refresh(false).await?;
            assert_eq!(p.status, Status::Paid);
            assert_eq!(p.trx.as_deref(), Some("345"));
        }
        server.abort();
        Ok(())
    }
}

#[cfg(test)]
#[tokio::test]
async fn emulator_access_and_secrets() -> std::result::Result<(), Box<dyn std::error::Error>> {
    use crate::http::{build_router, csrf_token, AppState, CSRF_HEADER};
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let mut cfg = openkkm_core::config::AppConfig::default();
    cfg.telemetry.enabled = false;
    cfg.server.data_dir.clear();
    cfg.sbp.enabled = true;
    cfg.sbp.secret_token = "sbp-private-value".into();
    assert!(!crate::diag_archive::redact_config(&cfg)
        .to_string()
        .contains(&cfg.sbp.secret_token));
    assert!(!format!("{cfg:?}").contains(&cfg.sbp.secret_token));
    let manager = DeviceManager::new(cfg, None)?;
    let app = build_router(AppState {
        manager: manager.clone(),
        updater: crate::updater::AutoUpdater::new(Default::default()),
        auth_user: String::new(),
        auth_password: String::new(),
        shutdown_tx: None,
    });
    let res = app
        .clone()
        .oneshot(
            Request::get("/api/sbp")
                .header("Host", "localhost")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res.status(), StatusCode::OK);
    let settings: Value = serde_json::from_slice(&to_bytes(res.into_body(), 65536).await?)?;
    assert!(settings.get("secret_token").is_none());
    let req = CommandRequest {
        command: "CreateSbpQr".into(),
        amount: Some(2.5),
        ..Default::default()
    };
    let out = manager.execute_command(req).await;
    let id = out.sbp_qr_id.ok_or("Нет QR")?;
    for (origin, token, expected) in [
        (None, true, StatusCode::FORBIDDEN),
        (Some("http://localhost"), false, StatusCode::FORBIDDEN),
        (Some("http://localhost"), true, StatusCode::OK),
    ] {
        let mut builder =
            Request::post(format!("/api/sbp/emulator/{id}/pay")).header("Host", "localhost");
        if let Some(origin) = origin {
            builder = builder.header("Origin", origin)
        }
        if token {
            builder = builder.header(CSRF_HEADER, csrf_token())
        }
        let res = app.clone().oneshot(builder.body(Body::empty())?).await?;
        assert_eq!(res.status(), expected)
    }
    let status = manager
        .execute_command(CommandRequest {
            command: "GetSbpStatus".into(),
            sbp_qr_id: Some(id),
            ..Default::default()
        })
        .await;
    assert_eq!(status.sbp_status, Some(Status::Paid));
    Ok(())
}
