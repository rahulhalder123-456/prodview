//! Local web dashboard: the page, a state snapshot, a WebSocket event stream, and
//! controls for the traffic simulator.

use crate::hub::Hub;
use crate::traffic::LoadGen;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

const PAGE: &str = include_str!("../web/index.html");

#[derive(Clone)]
pub struct App {
    pub hub: Hub,
    pub loadgen: LoadGen,
    pub runner: crate::scenario::Runner,
    pub scenarios: crate::discover::SharedScenarios,
    pub alb_port: u16,
    pub mail_port: u16,
    pub project: crate::project::Project,
    pub faults: crate::chaos::Faults,
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim().to_lowercase();
    let bare = if let Some(rest) = h.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        h.split(':').next().unwrap_or("")
    };
    matches!(bare, "127.0.0.1" | "localhost" | "::1")
}

/// Guards local mutation endpoints against DNS rebinding and cross-origin POSTs.
pub async fn loopback_guard(req: Request, next: Next) -> Response {
    if let Some(host) = req.headers().get("host").and_then(|v| v.to_str().ok()) {
        if !is_loopback_host(host) {
            return (
                StatusCode::FORBIDDEN,
                "prodview: non-loopback Host rejected",
            )
                .into_response();
        }
    }
    if req.method() != axum::http::Method::GET && req.method() != axum::http::Method::HEAD {
        if let Some(origin) = req.headers().get("origin").and_then(|v| v.to_str().ok()) {
            let ok = origin
                .strip_prefix("http://")
                .or_else(|| origin.strip_prefix("https://"))
                .map(|rest| is_loopback_host(rest.split('/').next().unwrap_or("")))
                .unwrap_or(false);
            if !ok {
                return (
                    StatusCode::FORBIDDEN,
                    "prodview: cross-origin request rejected",
                )
                    .into_response();
            }
        }
    }
    next.run(req).await
}

pub fn router(app: App) -> Router {
    Router::new()
        .route("/", get(|| async { Html(PAGE) }))
        .route("/api/state", get(state))
        .route("/api/loadgen", post(loadgen))
        .route("/api/chaos", post(chaos))
        .route("/ws", get(ws))
        .layer(middleware::from_fn(loopback_guard))
        .with_state(app)
}

async fn state(State(app): State<App>) -> Json<Value> {
    let mut s = app.hub.snapshot();
    s["alb_port"] = json!(app.alb_port);
    s["mail_port"] = json!(app.mail_port);
    s["scenario_names"] = json!(app
        .scenarios
        .lock()
        .unwrap()
        .iter()
        .map(|x| x.name.clone())
        .collect::<Vec<_>>());
    Json(s)
}

#[derive(Deserialize)]
struct LoadReq {
    running: bool,
    mode: Option<String>,
    rps: Option<f64>,
    paths: Option<Vec<String>>,
    users: Option<u32>,
    scenarios: Option<Vec<String>>,
    shape: Option<String>,
    period: Option<f64>,
}

async fn chaos(State(app): State<App>, Json(d): Json<crate::chaos::Drill>) -> Json<Value> {
    match crate::chaos::run(&app.project, app.hub.clone(), app.faults.clone(), d) {
        Ok(msg) => Json(json!({"ok": true, "msg": msg})),
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn loadgen(State(app): State<App>, Json(r): Json<LoadReq>) -> Json<Value> {
    if r.running {
        let busy = app.hub.starting_services();
        if !busy.is_empty() {
            return Json(json!({
                "ok": false,
                "error": format!("services are still starting: {} — wait until they turn green", busy.join(", "))
            }));
        }
    }
    // only one generator at a time
    app.loadgen.stop(&app.hub);
    app.runner.stop(&app.hub);
    if r.running {
        let all = app.scenarios.lock().unwrap().clone();
        if r.mode.as_deref() == Some("scenarios") && !all.is_empty() {
            let pick = r.scenarios.unwrap_or_default();
            let chosen: Vec<_> = all
                .iter()
                .filter(|s| pick.is_empty() || pick.contains(&s.name))
                .cloned()
                .collect();
            app.runner.start(
                chosen,
                r.users.unwrap_or(10),
                r.shape.unwrap_or_else(|| "steady".into()),
                r.period.unwrap_or(120.0),
                app.alb_port,
                app.mail_port,
                app.hub.clone(),
            );
        } else {
            app.loadgen.start(
                r.rps.unwrap_or(5.0),
                r.paths.unwrap_or_default(),
                app.alb_port,
                app.hub.clone(),
            );
        }
    }
    Json(json!({"ok": true}))
}

async fn ws(State(app): State<App>, up: WebSocketUpgrade) -> impl IntoResponse {
    up.on_upgrade(move |socket| stream(socket, app.hub))
}

async fn stream(mut socket: WebSocket, hub: Hub) {
    let mut rx = hub.subscribe();
    loop {
        tokio::select! {
            msg = rx.recv() => match msg {
                Ok(text) => if socket.send(Message::Text(text.into())).await.is_err() { break },
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let snap = json!({"type": "snapshot", "state": hub.snapshot()}).to_string();
                    if socket.send(Message::Text(snap.into())).await.is_err() { break }
                }
                Err(_) => break,
            },
            incoming = socket.recv() => if !matches!(incoming, Some(Ok(_))) { break },
        }
    }
}
