//! 反向 WebSocket 连接（对应原版 OneBotWsReverseConnection）
use super::connection::ConnectionStatus;
use super::ws_queue::Queue;
use crate::config::onebot::ConnectionConfig;
use crate::onebot::connection::{
    ConnectionCore, OneBotConnection, SendWait, WRITE_TIMEOUT_MILLIS, begin_send, next_conn_id,
    receive_payload,
};
use crate::onebot::model::OneBotAction;
use crate::runtime::log;
use crate::runtime::message::BoxFuture;
use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::task::JoinHandle;

pub struct WsReverseState {
    pub id: u64,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub token: String,
    pub heartbeat_interval_ms: u64,
    pub core: Arc<ConnectionCore>,
    clients: Mutex<Vec<Queue<Message>>>,
    shutdown: tokio::sync::watch::Sender<bool>,
    listening: AtomicBool,
    pub stopped: AtomicBool,
    /// 当前握着的客户端 socket 数：反向 WS 是"实现端来连我们"，0↔非 0 才是连接状态翻转，
    /// 中间那条断开不该让插件以为整个连接没了
    pub live_clients: AtomicU64,
}

impl WsReverseState {
    /// 给插件的 lifecycle 事件当来源标识用（反向 WS 是"实现端来连我们"，这里写的是我们监听的地址）
    fn endpoint(&self) -> String {
        format!("ws://{}:{}{}", self.host, self.port, self.path)
    }

    pub fn new(endpoint: &ConnectionConfig, core: Arc<ConnectionCore>) -> Arc<WsReverseState> {
        Arc::new(WsReverseState {
            id: next_conn_id(),
            host: endpoint.host.clone(),
            port: endpoint.port,
            path: if endpoint.path.is_empty() {
                "/".to_string()
            } else {
                endpoint.path.clone()
            },
            token: endpoint.token.clone(),
            heartbeat_interval_ms: endpoint.heartbeat_interval,
            core,
            clients: Mutex::new(Vec::new()),
            shutdown: tokio::sync::watch::channel(false).0,
            listening: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            live_clients: AtomicU64::new(0),
        })
    }
}

pub struct WsReverseConnection {
    pub state: Arc<WsReverseState>,
    pub task: Mutex<Option<JoinHandle<()>>>,
}

/// 代理（供事件处理与动作回复使用，与连接对象共享 state）
pub struct WsReverseProxy {
    pub state: Arc<WsReverseState>,
}

impl WsReverseProxy {
    /// 把一帧消息直接塞进写队列（Pong 等控制帧），不阻塞读循环
    pub fn send_message(&self, message: Message) {
        let bytes = match &message {
            Message::Text(text) => text.len(),
            Message::Binary(data) | Message::Ping(data) | Message::Pong(data) => data.len(),
            Message::Close(frame) => frame.as_ref().map_or(0, |frame| frame.reason.len() + 2),
        };
        let clients = self.state.clients.lock().unwrap();
        for client in clients.iter() {
            if let Err(err) = client.enqueue(bytes, || message.clone()) {
                log::warning(err);
            }
        }
    }
}

impl OneBotConnection for WsReverseProxy {
    fn id(&self) -> u64 {
        self.state.id
    }

    fn send<'a>(
        &'a self,
        action: OneBotAction,
    ) -> BoxFuture<'a, Option<crate::onebot::model::OneBotActionResponse>> {
        let state = self.state.clone();
        Box::pin(async move {
            let clients = state.clients.lock().unwrap().clone();
            let wait: SendWait = begin_send(
                &state.core.pending,
                move |payload| {
                    let mut result = Err("反向 WebSocket 没有在线客户端".to_string());
                    for client in &clients {
                        match client
                            .enqueue(payload.len(), || Message::Text(payload.to_string().into()))
                        {
                            Ok(()) => result = Ok(()),
                            Err(err) if result.is_err() => result = Err(err),
                            Err(err) => log::warning(err),
                        }
                    }
                    result
                },
                action,
            );
            wait.wait(std::time::Duration::from_millis(
                crate::onebot::connection::ACTION_TIMEOUT_MILLIS,
            ))
            .await
        })
    }

    fn send_raw(&self, payload: &str) {
        let clients = self.state.clients.lock().unwrap();
        for client in clients.iter() {
            if let Err(err) =
                client.enqueue(payload.len(), || Message::Text(payload.to_owned().into()))
            {
                log::warning(err);
            }
        }
    }

    fn start(&self) {}

    fn stop(&self) {
        self.state.stopped.store(true, Ordering::SeqCst);
        self.state.shutdown.send_replace(true);
    }
}

impl OneBotConnection for WsReverseConnection {
    fn status(&self) -> ConnectionStatus {
        if self.state.stopped.load(Ordering::Acquire) {
            ConnectionStatus::Stopped
        } else if self.state.live_clients.load(Ordering::Acquire) > 0 {
            ConnectionStatus::Online
        } else if self.state.listening.load(Ordering::Acquire) {
            ConnectionStatus::Listening
        } else {
            ConnectionStatus::Connecting
        }
    }

    fn wait_stopped(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            super::connection::wait_task(&self.task).await;
            self.state.shutdown.closed().await;
        })
    }

    fn id(&self) -> u64 {
        self.state.id
    }

    fn send<'a>(
        &'a self,
        action: OneBotAction,
    ) -> BoxFuture<'a, Option<crate::onebot::model::OneBotActionResponse>> {
        let proxy = WsReverseProxy {
            state: self.state.clone(),
        };
        Box::pin(async move { proxy.send(action).await })
    }

    fn send_raw(&self, payload: &str) {
        let proxy = WsReverseProxy {
            state: self.state.clone(),
        };
        proxy.send_raw(payload);
    }

    fn start(&self) {
        let state = self.state.clone();
        let mut task = self.task.lock().unwrap();
        *task = Some(tokio::spawn(async move {
            run_reverse_server(state).await;
        }));
    }

    fn stop(&self) {
        self.state.stopped.store(true, Ordering::SeqCst);
        self.state.shutdown.send_replace(true);
        super::connection::abort_task(&self.task);
    }
}

fn authorized(headers: &HeaderMap, token: &str) -> bool {
    if token.is_empty() {
        return true;
    }
    headers
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .map(|v| v == format!("Bearer {token}"))
        .unwrap_or(false)
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<Arc<WsReverseState>>,
) -> Response {
    if !authorized(&headers, &state.token) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }
    ws.on_upgrade(move |socket| handle_socket(socket, state.clone()))
        .into_response()
}

async fn handle_socket(socket: WebSocket, state: Arc<WsReverseState>) {
    let mut shutdown = state.shutdown.subscribe();
    if *shutdown.borrow_and_update() {
        return;
    }
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = Queue::<Message>::new();
    {
        let mut clients = state.clients.lock().unwrap();
        clients.push(tx.clone());
    }
    log::info(format!("[OneBot reverse WS] 客户端已连接: {}", state.id));
    if state.live_clients.fetch_add(1, Ordering::SeqCst) == 0 {
        state
            .core
            .business
            .notify_lifecycle("connect", &state.endpoint());
    }
    let writer_state = state.clone();
    let writer = async move {
        while let Some((message, _reservation)) = rx.recv().await {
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
                    log::warning(format!(
                        "[OneBot reverse WS] 写出超时（{} 秒没写出去），断开这个客户端以丢掉出站积压",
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
    let proxy = Arc::new(WsReverseProxy {
        state: state.clone(),
    });
    loop {
        tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            _ = &mut writer => break,
            msg = stream.next() => {
                if state.stopped.load(Ordering::Acquire) { break; }
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        receive_payload(&state.core, proxy.clone(), text.as_str());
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
                        log::warning(format!("[OneBot reverse WS] 错误: {err}"));
                        break;
                    }
                    None => break,
                }
            }
        }
    }
    {
        let mut clients = state.clients.lock().unwrap();
        clients.retain(|client| !client.same_client(&tx));
    }
    if state.live_clients.fetch_sub(1, Ordering::SeqCst) == 1 {
        state
            .core
            .business
            .notify_lifecycle("disable", &state.endpoint());
    }
    log::info("[OneBot reverse WS] 客户端断开");
}

async fn run_reverse_server(state: Arc<WsReverseState>) {
    let address = format!("{}:{}", state.host, state.port);
    let listener = match tokio::net::TcpListener::bind(&address).await {
        Ok(listener) => listener,
        Err(err) => {
            log::warning(format!("[OneBot reverse WS] 启动失败: {err}"));
            // 重试绑定
            while !state.stopped.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                match tokio::net::TcpListener::bind(&address).await {
                    Ok(listener) => {
                        run_server(state.clone(), listener).await;
                        return;
                    }
                    Err(_) => continue,
                }
            }
            return;
        }
    };
    run_server(state.clone(), listener).await;
}

async fn run_server(state: Arc<WsReverseState>, listener: tokio::net::TcpListener) {
    state.listening.store(true, Ordering::Release);
    log::info(format!(
        "[OneBot reverse WS] 已启动: {}:{}",
        state.host, state.port
    ));
    let app = Router::new()
        .route(&state.path, get(ws_handler))
        .with_state(state.clone());
    if let Err(err) = axum::serve(listener, app).await {
        log::warning(format!("[OneBot reverse WS] 服务退出: {err}"));
    }
    state.listening.store(false, Ordering::Release);
    log::warning(format!(
        "[OneBot reverse WS] 服务已停止: {}:{}",
        state.host, state.port
    ));
}
