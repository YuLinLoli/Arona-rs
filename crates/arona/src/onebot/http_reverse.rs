//! 反向 HTTP 连接（对应原版 OneBotHttpReverseConnection）
use crate::config::onebot::ConnectionConfig;
use crate::onebot::connection::{ConnectionCore, OneBotConnection, next_conn_id};
use crate::onebot::model::{OneBotAction, OneBotActionResponse, ParsedPayload};
use crate::onebot::protocol;
use crate::runtime::log;
use crate::runtime::message::BoxFuture;
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::task::JoinHandle;

pub struct HttpReverseState {
    pub id: u64,
    pub url: String,
    pub token: String,
    pub heartbeat_interval_ms: u64,
    pub core: Arc<ConnectionCore>,
    pub stopped: AtomicBool,
    /// 上一次心跳有没有打到实现端：反向 HTTP 没有长连接，"连上/断了"只能看心跳的成败
    pub online: AtomicBool,
}

impl HttpReverseState {
    pub fn new(endpoint: &ConnectionConfig, core: Arc<ConnectionCore>) -> Arc<HttpReverseState> {
        Arc::new(HttpReverseState {
            id: next_conn_id(),
            url: endpoint.url.clone(),
            token: endpoint.token.clone(),
            heartbeat_interval_ms: endpoint.heartbeat_interval,
            core,
            stopped: AtomicBool::new(false),
            online: AtomicBool::new(false),
        })
    }
}

pub struct HttpReverseConnection {
    pub state: Arc<HttpReverseState>,
    pub task: Mutex<Option<JoinHandle<()>>>,
}

pub struct HttpReverseProxy {
    pub state: Arc<HttpReverseState>,
}

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

async fn post(state: &Arc<HttpReverseState>, payload: &str) -> Option<OneBotActionResponse> {
    if state.stopped.load(Ordering::Acquire) {
        return None;
    }
    let mut request = client()
        .post(&state.url)
        .header("Content-Type", "application/json; charset=utf-8");
    if !state.token.is_empty() {
        request = request.header("Authorization", format!("Bearer {}", state.token));
    }
    let response = match request.body(payload.to_string()).send().await {
        Ok(response) => response,
        Err(err) => {
            log::warning(format!("[OneBot reverse HTTP] {err}"));
            return None;
        }
    };
    let body = response.text().await.unwrap_or_default();
    match protocol::parse_payload(&body) {
        Some(ParsedPayload::Response(response)) => Some(response),
        _ => None,
    }
}

impl OneBotConnection for HttpReverseProxy {
    fn id(&self) -> u64 {
        self.state.id
    }

    fn send<'a>(&'a self, action: OneBotAction) -> BoxFuture<'a, Option<OneBotActionResponse>> {
        let state = self.state.clone();
        Box::pin(async move { post(&state, &protocol::serialize_action(&action)).await })
    }

    fn send_raw(&self, payload: &str) {
        let state = self.state.clone();
        let payload = payload.to_string();
        tokio::spawn(async move {
            let _ = post(&state, &payload).await;
        });
    }

    fn start(&self) {}

    fn stop(&self) {
        self.state.stopped.store(true, Ordering::SeqCst);
    }
}

impl OneBotConnection for HttpReverseConnection {
    fn status(&self) -> super::connection::ConnectionStatus {
        use super::connection::ConnectionStatus;
        if self.state.stopped.load(Ordering::Acquire) {
            ConnectionStatus::Stopped
        } else if self.state.online.load(Ordering::Acquire) {
            ConnectionStatus::Online
        } else {
            ConnectionStatus::Connecting
        }
    }

    fn id(&self) -> u64 {
        self.state.id
    }

    fn send<'a>(&'a self, action: OneBotAction) -> BoxFuture<'a, Option<OneBotActionResponse>> {
        let proxy = HttpReverseProxy {
            state: self.state.clone(),
        };
        Box::pin(async move { proxy.send(action).await })
    }

    fn send_raw(&self, payload: &str) {
        let proxy = HttpReverseProxy {
            state: self.state.clone(),
        };
        proxy.send_raw(payload);
    }

    fn start(&self) {
        log::info(format!("[OneBot reverse HTTP] 目标: {}", self.state.url));
        let state = self.state.clone();
        let mut task = self.task.lock().unwrap();
        *task = Some(tokio::spawn(async move {
            // 心跳：HTTP 反向同样周期性发送 get_status
            let heartbeat_ms = state.heartbeat_interval_ms.max(1000);
            let mut interval =
                tokio::time::interval(std::time::Duration::from_millis(heartbeat_ms));
            while !state.stopped.load(Ordering::SeqCst) {
                interval.tick().await;
                let params = json!({ "status": true, "good": true });
                let action = crate::onebot::model::OneBotAction {
                    action: "get_status".to_string(),
                    params,
                    echo: protocol::new_echo(),
                };
                let proxy = HttpReverseProxy {
                    state: state.clone(),
                };
                let reachable = proxy.send(action).await.is_some();
                // 心跳打不通就等于掉线：反向 HTTP 没有长连接，这是唯一能观察到状态翻转的地方
                if state.online.swap(reachable, Ordering::SeqCst) != reachable {
                    state.core.business.notify_lifecycle(
                        if reachable { "connect" } else { "disable" },
                        &state.url,
                    );
                }
            }
        }));
    }

    fn stop(&self) {
        self.state.stopped.store(true, Ordering::SeqCst);
        super::connection::abort_task(&self.task);
    }

    fn wait_stopped(&self) -> BoxFuture<'_, ()> {
        Box::pin(super::connection::wait_task(&self.task))
    }
}
