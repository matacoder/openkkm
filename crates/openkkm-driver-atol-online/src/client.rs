//! HTTP-клиент АТОЛ Онлайн v5: авторизация (`getToken`), регистрация документа
//! (`<group_code>/<operation>`) и результат обработки (`<group_code>/report/<uuid>`).
//!
//! Токен и пароль не пишутся в журналы: токен передаётся только в заголовке `Token`,
//! пароль — только в теле запроса `getToken`; в тексты ошибок адрес запроса не попадает.

use openkkm_core::{OpenKkmError, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// Время жизни токена по протоколу — 24 часа; обновляем заранее.
const TOKEN_TTL: Duration = Duration::from_secs(23 * 3600);
/// Название интегратора (`source`) в запросе токена.
const SOURCE: &str = "OpenKKM";
/// Ограничение размера ответа сервиса.
const MAX_BODY: usize = 1024 * 1024;

/// Код ошибки 10: токен не распознан.
pub const CODE_MISSING_TOKEN: i64 = 10;
/// Код ошибки 11: срок действия токена истёк.
pub const CODE_EXPIRED_TOKEN: i64 = 11;
/// Код ошибки 33: документ с таким `external_id` уже существует.
pub const CODE_EXTERNAL_ID_EXISTS: i64 = 33;
/// Код ошибки 34: состояние чека не найдено (документ ещё обрабатывается).
pub const CODE_STATE_NOT_FOUND: i64 = 34;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiError {
    #[serde(default)]
    pub code: i64,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub error_id: String,
    #[serde(default, rename = "type")]
    pub kind: String,
}

impl ApiError {
    pub fn describe(&self) -> String {
        let text = self.text.trim();
        if text.is_empty() {
            format!("код {}", self.code)
        } else {
            format!("код {}: {text}", self.code)
        }
    }
}

/// Ответ сервиса (общие поля ответов 5.1–5.3).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiReply {
    #[serde(default)]
    pub uuid: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub error: Option<ApiError>,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub payload: Option<Value>,
    /// `external_id` документа (ответ на запрос результата обработки, раздел 5.3).
    #[serde(default)]
    pub external_id: Option<String>,
}

/// Итог HTTP-обмена.
#[derive(Debug)]
pub enum Exchange {
    /// Ответ получен и разобран.
    Reply { http: u16, reply: ApiReply },
    /// Запрос заведомо не дошёл до сервиса (соединение не установлено).
    NotSent(String),
    /// Запрос мог дойти: тайм-аут, обрыв, неразборчивый ответ.
    Unknown(String),
}

fn describe(e: reqwest::Error) -> String {
    if e.is_timeout() {
        "сервис не ответил за отведённое время".to_string()
    } else if e.is_connect() {
        "нет соединения с сервисом".to_string()
    } else {
        e.without_url().to_string()
    }
}

struct CachedToken {
    value: String,
    obtained: Instant,
}

pub struct AtolOnlineApi {
    http: reqwest::Client,
    base: String,
    group_code: String,
    login: String,
    password: String,
    timeout: Duration,
    token: tokio::sync::Mutex<Option<CachedToken>>,
}

impl AtolOnlineApi {
    pub fn new(
        base: String,
        group_code: String,
        login: String,
        password: String,
        timeout: Duration,
    ) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(timeout.min(Duration::from_secs(10)))
            // Перенаправления не выполняются: иначе пароль из запроса `getToken` ушёл бы
            // по адресу, который назвал сервер (или посредник), а не по адресу из настроек.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| OpenKkmError::Internal(format!("HTTP-клиент: {}", describe(e))))?;
        Ok(Self {
            http,
            base,
            group_code,
            login,
            password,
            timeout,
            token: tokio::sync::Mutex::new(None),
        })
    }

    async fn exchange(&self, builder: reqwest::RequestBuilder, limit: Duration) -> Exchange {
        let timeout = self.timeout.min(limit).max(Duration::from_millis(200));
        let resp = match builder.timeout(timeout).send().await {
            Ok(r) => r,
            Err(e) if e.is_connect() || e.is_builder() => return Exchange::NotSent(describe(e)),
            Err(e) => return Exchange::Unknown(describe(e)),
        };
        let http = resp.status().as_u16();
        if resp.status().is_redirection() {
            return Exchange::Unknown(format!(
                "HTTP {http}: сервис перенаправил запрос на другой адрес, перенаправления \
                 не выполняются — проверьте адрес API (api_url)"
            ));
        }
        let bytes = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => return Exchange::Unknown(describe(e)),
        };
        if bytes.len() > MAX_BODY {
            return Exchange::Unknown(format!("HTTP {http}: слишком большой ответ"));
        }
        match serde_json::from_slice::<ApiReply>(&bytes) {
            Ok(reply) => Exchange::Reply { http, reply },
            Err(_) => Exchange::Unknown(format!("HTTP {http}: ответ сервиса не разобран")),
        }
    }

    /// Действующий токен: из кеша или новый (`force` — получить новый).
    /// Ошибка авторизации — до отправки чека, чек не создан.
    pub async fn token(&self, force: bool, limit: Duration) -> Result<String> {
        let mut cached = self.token.lock().await;
        if !force {
            if let Some(t) = cached.as_ref().filter(|t| t.obtained.elapsed() < TOKEN_TTL) {
                return Ok(t.value.clone());
            }
        }
        let body = json!({ "login": self.login, "pass": self.password, "source": SOURCE });
        let req = self
            .http
            .post(format!("{}/getToken", self.base))
            .header("Content-Type", "application/json; charset=utf-8")
            .json(&body);
        match self.exchange(req, limit).await {
            Exchange::Reply { reply, .. } => {
                if let Some(err) = reply
                    .error
                    .as_ref()
                    .filter(|e| e.code != 0 || !e.text.is_empty())
                {
                    *cached = None;
                    return Err(OpenKkmError::FiscalDevice {
                        code: i32::try_from(err.code).unwrap_or(-1),
                        message: format!("АТОЛ Онлайн отказал в авторизации ({})", err.describe()),
                    });
                }
                let token = reply
                    .token
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .ok_or_else(|| OpenKkmError::Protocol {
                        protocol: "АТОЛ Онлайн".into(),
                        message: "в ответе на запрос авторизации нет токена".into(),
                    })?;
                *cached = Some(CachedToken {
                    value: token.clone(),
                    obtained: Instant::now(),
                });
                Ok(token)
            }
            Exchange::NotSent(m) | Exchange::Unknown(m) => Err(OpenKkmError::Transport {
                endpoint: "АТОЛ Онлайн (авторизация)".into(),
                message: m,
            }),
        }
    }

    /// Сбрасывает токен (ответ сервиса «токен не распознан / истёк»).
    pub async fn forget_token(&self) {
        *self.token.lock().await = None;
    }

    /// Регистрация документа: `POST <base>/<group_code>/<operation>`.
    pub async fn register(
        &self,
        operation: &str,
        body: &Value,
        token: &str,
        limit: Duration,
    ) -> Exchange {
        let req = self
            .http
            .post(format!("{}/{}/{operation}", self.base, self.group_code))
            .header("Content-Type", "application/json; charset=utf-8")
            .header("Token", token)
            .json(body);
        self.exchange(req, limit).await
    }

    /// Результат обработки документа: `GET <base>/<group_code>/report/<uuid>`.
    pub async fn report(&self, uuid: &str, token: &str, limit: Duration) -> Exchange {
        let req = self
            .http
            .get(format!("{}/{}/report/{uuid}", self.base, self.group_code))
            .header("Token", token);
        self.exchange(req, limit).await
    }
}
