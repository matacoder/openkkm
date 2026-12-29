//! Управление парком. Проверки и изменения выполняются под одной блокировкой хранилища.
use super::*;
use crate::{
    auth::{generate_token, MIN_TOKEN_LEN},
    config::{GroupConfig, MAX_POINTS},
};
use axum::{http::Method, routing::put};
use serde_json::Value;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct Registry {
    pub points: BTreeMap<String, PointConfig>,
    groups: BTreeMap<String, GroupConfig>,
    #[serde(default)]
    muted_until: BTreeMap<String, DateTime<Utc>>,
}
impl Registry {
    pub fn new(cfg: &FleetServerConfig) -> Self {
        Self {
            points: cfg
                .points
                .iter()
                .map(|p| (p.id.clone(), p.clone()))
                .collect(),
            groups: cfg.groups.clone(),
            ..Self::default()
        }
    }
    pub fn validate(&self, cfg: &FleetServerConfig) -> Result<(), String> {
        if self.points.iter().any(|(id, p)| id != &p.id)
            || self
                .muted_until
                .keys()
                .any(|id| !self.points.contains_key(id))
        {
            return Err("Повреждён список точек в файле состояния".into());
        }
        let mut cfg = cfg.clone();
        cfg.points = self.points.values().cloned().collect();
        cfg.groups = self.groups.clone();
        cfg.validate()
    }
    pub fn muted(&self, id: &str, now: DateTime<Utc>) -> bool {
        self.muted_until.get(id).is_some_and(|t| *t > now)
    }
    pub fn window(&self, p: &PointConfig) -> Option<UpdateWindow> {
        p.update_window
            .clone()
            .or_else(|| self.groups.get(p.group.as_ref()?)?.update_window.clone())
    }
    fn group(&self, name: &str) -> Result<(), StatusCode> {
        self.groups
            .contains_key(name)
            .then_some(())
            .ok_or(StatusCode::NOT_FOUND)
    }
}

type StateRef = State<Arc<FleetState>>;
pub(super) fn routes(st: Arc<FleetState>) -> Router<Arc<FleetState>> {
    Router::new()
        .route(
            "/manage.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("manage.js"),
                )
            }),
        )
        .route("/api/v1/manage/config", get(config))
        .route(
            "/api/v1/manage/points/{id}",
            put(point).delete(delete_point),
        )
        .route("/api/v1/manage/points/{id}/rotate-token", post(rotate))
        .route(
            "/api/v1/manage/groups/{name}",
            put(group).delete(delete_group),
        )
        .route("/api/v1/manage/groups/{name}/bulk", post(group_bulk))
        .route("/api/v1/manage/bulk", post(bulk))
        .route_layer(axum::middleware::from_fn_with_state(st, guard))
}

async fn guard(
    State(st): StateRef,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let h = req.headers();
    if let Err(r) = authorize_admin(&st, h) {
        return r;
    }
    let origin_ok = match h.get(header::ORIGIN) {
        Some(origin) => {
            origin
                .to_str()
                .ok()
                .and_then(|v| {
                    v.strip_prefix("https://")
                        .or_else(|| v.strip_prefix("http://"))
                })
                .zip(h.get(header::HOST).and_then(|v| v.to_str().ok()))
                .is_some_and(|(o, host)| o.eq_ignore_ascii_case(host))
                && h.get_all(header::ORIGIN).iter().count() == 1
        }
        None => req.method() == Method::GET || bearer(h).is_some(),
    };
    if !origin_ok
        || h.get("sec-fetch-site").is_some_and(|v| {
            v == "cross-site" || (req.method() != Method::GET && v != "same-origin")
        })
    {
        return error(StatusCode::FORBIDDEN, "Запрос с другого сайта запрещён");
    }
    next.run(req).await
}

async fn config(State(st): StateRef) -> Json<Value> {
    let s = st.lock();
    let r = &s.registry;
    let now = Utc::now();
    let points: Vec<_> = r
        .points
        .values()
        .map(|p| {
            json!({
                "id":p.id, "name":p.name, "group":p.group,
                "update_window":p.update_window,
                "muted_until":r.muted_until.get(&p.id).filter(|t|**t>now)
            })
        })
        .collect();
    Json(json!({"groups":r.groups,"points":points}))
}

const BAD: StatusCode = StatusCode::BAD_REQUEST;
type Change = Result<Value, StatusCode>;
fn parse<T: serde::de::DeserializeOwned>(b: &Bytes) -> Result<T, StatusCode> {
    serde_json::from_slice(b).map_err(|_| BAD)
}
async fn change(
    st: Arc<FleetState>,
    f: impl FnOnce(&mut Store) -> Change + Send + 'static,
) -> Response {
    let result = tokio::task::spawn_blocking(move || {
        let value = {
            let mut s = st.lock();
            let value = f(&mut s)?;
            s.managed = true;
            st.dirty.store(true, Ordering::Release);
            value
        };
        // Не держим хранилище при захвате блокировки сохранения.
        st.persist_if_dirty(&st.cfg.state_file)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(value)
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(StatusCode::NOT_FOUND)) => {
            error(StatusCode::NOT_FOUND, "Точка или группа не найдена")
        }
        Ok(Err(StatusCode::CONFLICT)) => error(
            StatusCode::CONFLICT,
            "В группе есть точки. Сначала отвяжите их",
        ),
        Ok(Err(BAD)) => error(
            BAD,
            "Проверьте параметры запроса, окно, идентификаторы и длину токена",
        ),
        _ => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Не удалось подтвердить сохранение. Проверьте состояние парка",
        ),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PointInput {
    #[serde(default)]
    name: String,
    group: Option<String>,
    update_window: Option<UpdateWindow>,
    token: Option<String>,
    #[serde(default)]
    generate_token: bool,
}
fn check_window(w: &Option<UpdateWindow>) -> Result<(), StatusCode> {
    if let Some(w) = w {
        w.validate().map_err(|_| BAD)?
    }
    Ok(())
}
fn fresh() -> Result<String, StatusCode> {
    generate_token().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}
async fn point(State(st): StateRef, AxPath(id): AxPath<String>, body: Bytes) -> Response {
    change(st, move |s| {
        let p: PointInput = parse(&body)?;
        let r = &mut s.registry;
        if !is_valid_point_id(&id)
            || matches!(id.as_str(), "." | "..")
            || p.name.chars().any(char::is_control)
            || p.name.chars().count() > MAX_TEXT_LEN
            || (!r.points.contains_key(&id) && r.points.len() >= MAX_POINTS)
            || p.generate_token && p.token.is_some()
        {
            return Err(BAD);
        }
        check_window(&p.update_window)?;
        if let Some(g) = &p.group {
            r.group(g)?
        }
        let mut reply = json!({"ok":true,"id":id});
        let hash = if p.generate_token {
            let token = fresh()?;
            let hash = sha256_hex(&token);
            reply["token"] = Value::String(token);
            hash
        } else if let Some(t) = p.token {
            if t.len() < MIN_TOKEN_LEN || !t.bytes().all(|b| b.is_ascii_graphic()) {
                return Err(BAD);
            }
            sha256_hex(&t)
        } else {
            r.points.get(&id).ok_or(BAD)?.token_sha256.clone()
        };
        r.points.insert(
            id.clone(),
            PointConfig {
                id,
                name: p.name,
                group: p.group,
                update_window: p.update_window,
                token_sha256: hash,
            },
        );
        Ok(reply)
    })
    .await
}

async fn rotate(State(st): StateRef, AxPath(id): AxPath<String>) -> Response {
    change(st, move |s| {
        let p = s
            .registry
            .points
            .get_mut(&id)
            .ok_or(StatusCode::NOT_FOUND)?;
        let token = fresh()?;
        p.token_sha256 = sha256_hex(&token);
        Ok(json!({"ok":true,"token":token}))
    })
    .await
}

async fn delete_point(State(st): StateRef, AxPath(id): AxPath<String>) -> Response {
    change(st, move |s| {
        s.registry.points.remove(&id).ok_or(StatusCode::NOT_FOUND)?;
        s.registry.muted_until.remove(&id);
        s.points.remove(&id);
        s.history.remove(&id);
        s.known.remove(&id);
        if let Some(n) = &mut s.notified {
            n.remove(&id);
        }
        for q in s.outbox.values_mut() {
            q.items.retain(|(_, a)| a.point_id != id);
        }
        Ok(json!({"ok":true}))
    })
    .await
}

async fn group(State(st): StateRef, AxPath(name): AxPath<String>, body: Bytes) -> Response {
    change(st, move |s| {
        let g: GroupConfig = parse(&body)?;
        if name.trim() != name
            || name.is_empty()
            || name.chars().count() > 64
            || matches!(name.as_str(), "." | "..")
            || !name
                .chars()
                .all(|c| c.is_alphanumeric() || " ._-".contains(c))
        {
            return Err(BAD);
        }
        check_window(&g.update_window)?;
        s.registry.groups.insert(name, g);
        Ok(json!({"ok":true}))
    })
    .await
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct DeleteGroup {
    detach_points: bool,
}
async fn delete_group(State(st): StateRef, AxPath(name): AxPath<String>, body: Bytes) -> Response {
    change(st, move |s| {
        let options: DeleteGroup = if body.is_empty() {
            DeleteGroup::default()
        } else {
            parse(&body)?
        };
        let r = &mut s.registry;
        r.group(&name)?;
        for p in r
            .points
            .values_mut()
            .filter(|p| p.group.as_ref() == Some(&name))
        {
            if !options.detach_points {
                return Err(StatusCode::CONFLICT);
            }
            p.group = None;
        }
        r.groups.remove(&name);
        Ok(json!({"ok":true}))
    })
    .await
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    SetWindow { update_window: Value },
    MoveGroup { target_group: String },
    Mute { minutes: u32 },
    ClearHistory,
}
#[derive(Deserialize)]
struct Bulk {
    point_ids: Option<Vec<String>>,
    group: Option<String>,
    #[serde(flatten)]
    action: Action,
}
async fn group_bulk(State(st): StateRef, AxPath(name): AxPath<String>, b: Bytes) -> Response {
    change(st, move |s| apply_bulk(s, Some(name), parse(&b)?)).await
}
async fn bulk(State(st): StateRef, b: Bytes) -> Response {
    change(st, move |s| apply_bulk(s, None, parse(&b)?)).await
}
fn apply_bulk(s: &mut Store, path: Option<String>, b: Bulk) -> Change {
    let r = &mut s.registry;
    if path.is_some() && b.group.is_some() {
        return Err(BAD);
    }
    let ids = match (path.or(b.group), b.point_ids) {
        (Some(name), None) => {
            r.group(&name)?;
            r.points
                .values()
                .filter(|p| p.group.as_ref() == Some(&name))
                .map(|p| p.id.clone())
                .collect()
        }
        (None, Some(mut ids)) if !ids.is_empty() && ids.len() <= MAX_POINTS => {
            ids.sort();
            ids.dedup();
            if ids.iter().any(|id| !r.points.contains_key(id)) {
                return Err(StatusCode::NOT_FOUND);
            }
            ids
        }
        _ => return Err(BAD),
    };
    match b.action {
        Action::SetWindow { update_window } => {
            let window: Option<UpdateWindow> =
                serde_json::from_value(update_window).map_err(|_| BAD)?;
            check_window(&window)?;

            for id in &ids {
                if let Some(p) = r.points.get_mut(id) {
                    p.update_window = window.clone();
                }
            }
        }
        Action::MoveGroup { target_group } => {
            r.group(&target_group)?;
            for id in &ids {
                if let Some(p) = r.points.get_mut(id) {
                    p.group = Some(target_group.clone());
                }
            }
        }
        Action::Mute { minutes } => {
            let until = Utc::now() + Duration::minutes(i64::from(minutes));
            for id in &ids {
                if minutes == 0 {
                    r.muted_until.remove(id);
                } else {
                    r.muted_until.insert(id.clone(), until);
                }
            }
            if minutes > 0 {
                for q in s.outbox.values_mut() {
                    q.items
                        .retain(|(_, a)| ids.binary_search(&a.point_id).is_err());
                }
            }
        }
        Action::ClearHistory => {
            for id in &ids {
                s.history.remove(id);
            }
        }
    }
    Ok(json!({"ok":true,"affected":ids.len(),"point_ids":ids}))
}
