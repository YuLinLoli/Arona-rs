//! OneBot 连接抽象（对应原版 OneBotConnection / AbstractOneBotConnection）
use crate::onebot::business::BusinessHandler;
use crate::onebot::model::{OneBotAction, OneBotActionResponse, ParsedPayload};
use crate::onebot::protocol;
use crate::runtime::message::BoxFuture;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

pub const ACTION_TIMEOUT_MILLIS: u64 = 15_000;

/// 一次 socket 写最多等多久（正向与反向 WS 共用）。
pub const WRITE_TIMEOUT_MILLIS: u64 = 20_000;

pub(super) fn abort_task(task: &Mutex<Option<tokio::task::JoinHandle<()>>>) {
    if let Some(handle) = task.lock().unwrap().as_ref() {
        handle.abort();
    }
}

pub(super) async fn wait_task(task: &Mutex<Option<tokio::task::JoinHandle<()>>>) {
    let handle = task.lock().unwrap().take();
    if let Some(handle) = handle {
        let _ = handle.await;
    }
}

static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

/// 等待动作响应的句柄
pub struct SendWait {
    rx: Option<tokio::sync::oneshot::Receiver<Value>>,
    registration: Option<(Arc<Pending>, String)>,
}

impl Drop for SendWait {
    fn drop(&mut self) {
        if let Some((pending, echo)) = self.registration.take() {
            pending.forget(&echo);
        }
    }
}

impl SendWait {
    pub fn empty() -> SendWait {
        SendWait {
            rx: None,
            registration: None,
        }
    }

    pub async fn wait(mut self, timeout: Duration) -> Option<OneBotActionResponse> {
        let rx = match self.rx.take() {
            Some(rx) => rx,
            None => return None,
        };
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(value)) => match protocol::parse_payload(&value.to_string()) {
                Some(ParsedPayload::Response(response)) => Some(response),
                _ => None,
            },
            _ => None,
        }
    }
}

/// 动作 echo -> 响应的等待表，带超时清理
#[derive(Default)]
pub struct Pending {
    map: Arc<Mutex<HashMap<String, tokio::sync::oneshot::Sender<Value>>>>,
}

impl Pending {
    pub fn new() -> Pending {
        Self::default()
    }

    pub fn track(&self, echo: &str, sender: tokio::sync::oneshot::Sender<Value>) {
        self.map.lock().unwrap().insert(echo.to_string(), sender);
        let echo = echo.to_string();
        let map = self.map.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(ACTION_TIMEOUT_MILLIS)).await;
            if let Ok(mut guard) = map.lock() {
                guard.remove(&echo);
            }
        });
    }

    /// 收到响应时按 echo 完成等待
    pub fn resolve(&self, response: &OneBotActionResponse) {
        let Some(echo) = &response.echo else { return };
        let sender = self.map.lock().unwrap().remove(echo);
        if let Some(sender) = sender {
            let _ = sender.send(response.raw.clone());
        }
    }

    /// 传输失败时移除（丢弃等待）
    pub fn forget(&self, echo: &str) {
        self.map.lock().unwrap().remove(echo);
    }
}

/// 连接注册表（对应原版 OneBotApplication 持有的连接列表）
#[derive(Default)]
pub struct ConnectionRegistry {
    connections: RwLock<Vec<Arc<dyn OneBotConnection>>>,
}

impl ConnectionRegistry {
    pub fn new() -> ConnectionRegistry {
        Self::default()
    }

    pub fn register(&self, connection: Arc<dyn OneBotConnection>) {
        self.connections.write().unwrap().push(connection);
    }

    pub fn first(&self) -> Option<Arc<dyn OneBotConnection>> {
        self.connections
            .read()
            .unwrap()
            .iter()
            .find(|conn| conn.status() == ConnectionStatus::Online)
            .cloned()
    }

    pub fn online_count(&self) -> usize {
        self.connections
            .read()
            .unwrap()
            .iter()
            .filter(|conn| conn.status() == ConnectionStatus::Online)
            .count()
    }

    pub fn count(&self) -> usize {
        self.connections.read().unwrap().len()
    }

    pub fn all(&self) -> Vec<Arc<dyn OneBotConnection>> {
        self.connections.read().unwrap().clone()
    }

    /// 清空注册表（连接热重载时使用）
    pub fn clear(&self) {
        self.connections.write().unwrap().clear();
    }

    /// 广播事件给其它连接（对应 broadcastExcept）
    pub fn broadcast_except(&self, event: &Value, except_id: u64) {
        let payload = event.to_string();
        let connections = self.connections.read().unwrap();
        for connection in connections.iter() {
            if connection.id() != except_id {
                connection.send_raw(&payload);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionStatus {
    Connecting,
    Listening,
    Online,
    Reconnecting,
    Stopped,
}

pub trait OneBotConnection: Send + Sync {
    fn id(&self) -> u64;

    fn status(&self) -> ConnectionStatus {
        ConnectionStatus::Online
    }

    fn wait_stopped(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    /// 发送动作并等待响应（15 秒超时，失败/超时返回 None）
    fn send<'a>(&'a self, action: OneBotAction) -> BoxFuture<'a, Option<OneBotActionResponse>>;

    fn send_raw(&self, payload: &str);

    fn start(&self);

    fn stop(&self);
}

/// 共享的连接核心：pending 表 + 业务处理器
pub struct ConnectionCore {
    pub pending: Arc<Pending>,
    pub business: Arc<BusinessHandler>,
}

impl ConnectionCore {
    pub fn new(business: Arc<BusinessHandler>) -> ConnectionCore {
        ConnectionCore {
            pending: Arc::new(Pending::new()),
            business,
        }
    }
}

impl Clone for ConnectionCore {
    fn clone(&self) -> ConnectionCore {
        ConnectionCore {
            pending: self.pending.clone(),
            business: self.business.clone(),
        }
    }
}

pub fn next_conn_id() -> u64 {
    NEXT_CONN_ID.fetch_add(1, Ordering::SeqCst)
}

/// 注册发送等待并尝试投递文本，返回 SendWait
pub fn begin_send(
    pending: &Arc<Pending>,
    deliver: impl FnOnce(&str) -> Result<(), String>,
    action: OneBotAction,
) -> SendWait {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let echo = action.echo.clone();
    pending.map.lock().unwrap().insert(echo.clone(), tx);
    let payload = protocol::serialize_action(&action);
    match deliver(&payload) {
        Ok(()) => SendWait {
            rx: Some(rx),
            registration: Some((pending.clone(), echo)),
        },
        Err(reason) => {
            crate::runtime::log::warning(&reason);
            pending.forget(&echo);
            let (sender, receiver) = tokio::sync::oneshot::channel();
            let _ = sender.send(
                serde_json::json!({"status":"failed", "retcode":-1, "message":reason, "echo":echo}),
            );
            SendWait {
                rx: Some(receiver),
                registration: None,
            }
        }
    }
}

/// 处理收到的 payload（事件/动作/响应）
pub fn receive_payload(core: &ConnectionCore, conn: Arc<dyn OneBotConnection>, payload: &str) {
    let Some(parsed) = protocol::parse_payload(payload) else {
        crate::runtime::log::warning(format!("[OneBot invalid JSON] {payload}"));
        return;
    };
    match parsed {
        ParsedPayload::Event(event) => core.business.on_event(event, conn),
        ParsedPayload::Action(action) => {
            let business = core.business.clone();
            let conn = conn.clone();
            let echo = action.echo.clone();
            tokio::spawn(async move {
                let result = business.handle_action(&action).await;
                let response = match result {
                    Ok(data) => {
                        let data = data.unwrap_or(Value::Null);
                        serde_json::json!({
                            "status": "ok",
                            "retcode": 0,
                            "data": data,
                            "echo": echo,
                        })
                    }
                    Err(err) => serde_json::json!({
                        "status": "failed",
                        "retcode": 1,
                        "data": Value::Null,
                        "message": err,
                        "echo": echo,
                    }),
                };
                conn.send_raw(&response.to_string());
            });
        }
        ParsedPayload::Response(response) => {
            core.pending.resolve(&response);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn refused_and_cancelled_actions_release_pending_entries() {
        let pending = Arc::new(Pending::new());
        let action = || protocol::action("get_status", Value::Null);
        let wait = begin_send(&pending, |_| Ok(()), action());
        assert_eq!(pending.map.lock().unwrap().len(), 1);
        drop(wait);
        assert!(pending.map.lock().unwrap().is_empty());
        let refused = begin_send(&pending, |_| Err("发送队列已满".into()), action());
        let response = refused.wait(Duration::from_millis(100)).await.unwrap();
        assert_eq!(response.retcode, -1);
        assert_eq!(response.message.as_deref(), Some("发送队列已满"));
        assert!(pending.map.lock().unwrap().is_empty());
    }
}
