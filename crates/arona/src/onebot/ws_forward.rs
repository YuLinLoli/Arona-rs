//! 正向 WebSocket 连接（对应原版 OneBotWsForwardConnection）
use super::connection::ConnectionStatus;
use super::ws_queue::Queue;
use crate::config::onebot::ConnectionConfig;
use crate::onebot::connection::{
    ConnectionCore, OneBotConnection, SendWait, WRITE_TIMEOUT_MILLIS, begin_send, next_conn_id,
    receive_payload,
};
use crate::onebot::model::OneBotAction;
use crate::onebot::protocol;
use crate::runtime::log;
use crate::runtime::message::BoxFuture;
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

pub struct RunState {
    pub id: u64,
    pub url: String,
    pub token: String,
    pub heartbeat_interval_ms: u64,
    pub reconnect_interval_ms: u64,
    pub core: Arc<ConnectionCore>,
    session_tx: Mutex<Option<Queue<Message>>>,
    retrying: AtomicBool,
    pub stopped: AtomicBool,
    /// 当前是否握着一条活 socket：只在 0↔1 翻转时给插件发 lifecycle，重连过程中的每次失败不发
    pub online: AtomicBool,
    /// 读循环的唤醒信号：stop() 时用它立刻打断 select!（Notify 会保存一次许可，不会丢事件）
    pub stop_notify: tokio::sync::Notify,
}

impl RunState {
    pub fn new(endpoint: &ConnectionConfig, core: Arc<ConnectionCore>) -> Arc<RunState> {
        Arc::new(RunState {
            id: next_conn_id(),
            url: endpoint.url.clone(),
            token: endpoint.token.clone(),
            heartbeat_interval_ms: endpoint.heartbeat_interval,
            reconnect_interval_ms: endpoint.reconnect_interval.max(1000),
            core,
            session_tx: Mutex::new(None),
            stopped: AtomicBool::new(false),
            online: AtomicBool::new(false),
            stop_notify: tokio::sync::Notify::new(),
            retrying: AtomicBool::new(false),
        })
    }
}

/// 正向 WS 连接（对外暴露的 OneBotConnection）
pub struct WsForwardConnection {
    pub state: Arc<RunState>,
    pub task: Mutex<Option<JoinHandle<()>>>,
}

/// 供后台循环/事件处理复用的连接代理（共享同一 state）
pub struct WsProxy {
    pub state: Arc<RunState>,
}

impl WsProxy {
    /// 把一帧消息直接塞进写队列（Pong 等控制帧），不阻塞读循环
    pub fn send_message(&self, message: Message) {
        let sender = self.state.session_tx.lock().unwrap().clone();
        if let Some(tx) = sender
            && let Err(err) = tx.enqueue(message.len(), || message)
        {
            log::warning(err);
        }
    }
}

impl OneBotConnection for WsProxy {
    fn id(&self) -> u64 {
        self.state.id
    }

    fn send<'a>(
        &'a self,
        action: OneBotAction,
    ) -> BoxFuture<'a, Option<crate::onebot::model::OneBotActionResponse>> {
        let state = self.state.clone();
        Box::pin(async move {
            let tx = state.session_tx.lock().unwrap().clone();
            let wait: SendWait = match tx {
                Some(tx) => begin_send(
                    &state.core.pending,
                    move |payload| tx.enqueue(payload.len(), || Message::Text(payload.to_owned())),
                    action,
                ),
                None => SendWait::empty(),
            };
            wait.wait(std::time::Duration::from_millis(
                crate::onebot::connection::ACTION_TIMEOUT_MILLIS,
            ))
            .await
        })
    }

    fn send_raw(&self, payload: &str) {
        let sender = self.state.session_tx.lock().unwrap().clone();
        if let Some(tx) = sender
            && let Err(err) = tx.enqueue(payload.len(), || Message::Text(payload.to_owned()))
        {
            log::warning(err);
        }
    }

    fn start(&self) {}

    fn stop(&self) {
        self.state.stopped.store(true, Ordering::SeqCst);
        self.state.stop_notify.notify_one();
        self.state.session_tx.lock().unwrap().take();
    }
}

impl OneBotConnection for WsForwardConnection {
    fn status(&self) -> ConnectionStatus {
        if self.state.stopped.load(Ordering::Acquire) {
            ConnectionStatus::Stopped
        } else if self.state.online.load(Ordering::Acquire) {
            ConnectionStatus::Online
        } else if self.state.retrying.load(Ordering::Acquire) {
            ConnectionStatus::Reconnecting
        } else {
            ConnectionStatus::Connecting
        }
    }

    fn id(&self) -> u64 {
        self.state.id
    }

    fn send<'a>(
        &'a self,
        action: OneBotAction,
    ) -> BoxFuture<'a, Option<crate::onebot::model::OneBotActionResponse>> {
        let proxy = WsProxy {
            state: self.state.clone(),
        };
        Box::pin(async move { proxy.send(action).await })
    }

    fn send_raw(&self, payload: &str) {
        let proxy = WsProxy {
            state: self.state.clone(),
        };
        proxy.send_raw(payload);
    }

    fn start(&self) {
        let state = self.state.clone();
        let mut task = self.task.lock().unwrap();
        *task = Some(tokio::spawn(async move {
            run_forward(state).await;
        }));
    }

    fn stop(&self) {
        self.state.stopped.store(true, Ordering::SeqCst);
        self.state.stop_notify.notify_one();
        self.state.session_tx.lock().unwrap().take();
        super::connection::abort_task(&self.task);
    }

    fn wait_stopped(&self) -> BoxFuture<'_, ()> {
        Box::pin(super::connection::wait_task(&self.task))
    }
}

async fn connect(
    state: &Arc<RunState>,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    String,
> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = state
        .url
        .as_str()
        .into_client_request()
        .map_err(|e| e.to_string())?;
    if !state.token.is_empty() {
        let value = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&format!(
            "Bearer {}",
            state.token
        ))
        .map_err(|e| e.to_string())?;
        request.headers_mut().insert("Authorization", value);
    }
    let (ws, _) = tokio_tungstenite::connect_async(request)
        .await
        .map_err(|e| e.to_string())?;
    Ok(ws)
}

async fn run_forward(state: Arc<RunState>) {
    let mut fail_count: u32 = 0;
    while !state.stopped.load(Ordering::SeqCst) {
        let ws = match connect(&state).await {
            Ok(ws) => ws,
            Err(err) => {
                log::warning(format!("[OneBot WS] 连接失败: {err}"));
                fail_count += 1;
                state.retrying.store(true, Ordering::Release);
                let rest = fail_count.is_multiple_of(5);
                let delay_ms = if rest {
                    30_000
                } else {
                    state.reconnect_interval_ms
                };
                if rest {
                    log::warning("[OneBot WS] 连续 5 次连接失败，休息 30 秒后重试");
                } else {
                    log::warning(format!(
                        "[OneBot WS] 连接失败（第 {fail_count} 次），{} 秒后重试",
                        delay_ms / 1000
                    ));
                }
                if state.stopped.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                continue;
            }
        };
        fail_count = 0;
        log::info(format!("[OneBot WS] 已连接: {}", state.url));
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = Queue::<Message>::new();
        *state.session_tx.lock().unwrap() = Some(tx);
        if !state.online.swap(true, Ordering::SeqCst) {
            state.core.business.notify_lifecycle("connect", &state.url);
        }
        {
            let writer_state = state.clone();
            let writer = async move {
                while let Some((message, _reservation)) = rx.recv().await {
                    if matches!(&message, Message::Text(text) if text.is_empty()) {
                        break;
                    }
                    if writer_state.stopped.load(Ordering::SeqCst) {
                        break;
                    }
                    let closing = matches!(message, Message::Close(_));
                    match tokio::time::timeout(
                        std::time::Duration::from_millis(WRITE_TIMEOUT_MILLIS),
                        sink.send(message),
                    )
                    .await
                    {
                        Err(_) => {
                            // 对端整整 WRITE_TIMEOUT_MILLIS 都没读过 socket 才会走到这里：把它当已废的连接处理
                            log::warning(format!(
                                "[OneBot WS] 写出超时（{} 秒没写出去），断开这条连接以丢掉出站积压",
                                WRITE_TIMEOUT_MILLIS / 1000
                            ));
                            break;
                        }
                        Ok(Err(_)) => break,
                        Ok(Ok(())) => {
                            if closing {
                                break;
                            }
                        }
                    }
                }
            };
            tokio::pin!(writer);
            let proxy = Arc::new(WsProxy {
                state: state.clone(),
            });
            let heartbeat_ms = state.heartbeat_interval_ms.max(1000);
            let mut heartbeat =
                tokio::time::interval(std::time::Duration::from_millis(heartbeat_ms));
            heartbeat.tick().await;
            loop {
                if state.stopped.load(Ordering::SeqCst) {
                    break;
                }
                tokio::select! {
                    msg = stream.next() => {
                        match msg {
                            Some(Ok(Message::Text(text))) => {
                                receive_payload(&state.core, proxy.clone(), &text);
                            }
                            Some(Ok(Message::Binary(bin))) => {
                                if let Ok(text) = String::from_utf8(bin.to_vec()) {
                                    receive_payload(&state.core, proxy.clone(), &text);
                                }
                            }
                            Some(Ok(Message::Ping(payload))) => {
                                proxy.send_message(Message::Pong(payload));
                            }
                            Some(Ok(Message::Pong(_))) => {}
                            Some(Ok(_)) => {}
                            Some(Err(err)) => {
                                log::warning(format!("[OneBot WS] 连接错误: {err}"));
                                break;
                            }
                            None => {
                                log::info("[OneBot WS] 连接已断开");
                                break;
                            }
                        }
                    }
                    // 心跳不能在本循环里 await 响应：get_status 最长等 15 秒(ACTION_TIMEOUT_MILLIS)，
                    // 期间 select! 整体停摆，收到的消息既不打印也不处理 —— 「控制台卡住」的成因之一。
                    // 这里丢给独立任务发送，读循环立刻回来继续收消息。
                    _ = heartbeat.tick() => {
                        let proxy = proxy.clone();
                        tokio::spawn(async move {
                            let params = json!({ "status": true, "good": true });
                            let _ = proxy.send(protocol::action("get_status", params)).await;
                        });
                    }
                    // stop() 唤醒：立刻退出，不再傻等 stream
                    _ = state.stop_notify.notified() => break,
                    // 写任务判定这条 socket 已废（写出超时）：读循环跟着退出，走下面的正常收尾与重连
                    _ = &mut writer => break,
                }
            }
        }
        state.retrying.store(true, Ordering::Release);
        *state.session_tx.lock().unwrap() = None;
        if state.online.swap(false, Ordering::SeqCst) {
            state.core.business.notify_lifecycle("disable", &state.url);
        }
        if !state.stopped.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(
                state.reconnect_interval_ms,
            ))
            .await;
        }
    }
}
