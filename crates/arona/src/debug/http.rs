use super::{
    LIFECYCLE, Running, ServeConfig, collect_logs, is_loopback, running, stop_and_wait, to_json,
};
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use std::net::SocketAddr;

type LiveConfig = tokio::sync::watch::Receiver<ServeConfig>;

impl axum::extract::FromRef<LiveConfig> for ServeConfig {
    fn from_ref(state: &LiveConfig) -> Self {
        state.borrow().clone()
    }
}

pub async fn serve(config: &ServeConfig) -> Result<SocketAddr, String> {
    let _guard = LIFECYCLE.lock().await;
    reconfigure(config).await
}

pub(super) async fn reconfigure(config: &ServeConfig) -> Result<SocketAddr, String> {
    if config
        .token
        .as_deref()
        .is_none_or(|token| token.trim().is_empty())
        && !is_loopback(&config.bind)
    {
        return Err(format!("调试接口绑在 {} 上却没有 token", config.bind));
    }
    let candidates: Vec<_> = tokio::net::lookup_host(&config.bind)
        .await
        .map_err(|err| err.to_string())?
        .collect();
    let (previous_addr, previous_config) = {
        let guard = running().lock().unwrap();
        if let Some(run) = guard.as_ref() {
            if run.stop.is_some() && !run.task.is_finished() && candidates.contains(&run.addr) {
                run.config.send_replace(config.clone());
                return Ok(run.addr);
            }
            (
                Some(run.addr),
                run.stop.as_ref().map(|_| run.config.borrow().clone()),
            )
        } else {
            (None, None)
        }
    };
    // 回环与通配地址在同一端口有重叠，必须等旧监听退出；换端口则先绑新地址。
    let overlaps = previous_addr.is_some_and(|old| {
        candidates.iter().any(|new| {
            new.port() == old.port()
                && (old.ip() == new.ip() || old.ip().is_unspecified() || new.ip().is_unspecified())
        })
    });
    if overlaps {
        stop_and_wait().await;
    }
    match tokio::net::TcpListener::bind(candidates.as_slice()).await {
        Ok(listener) => {
            if !overlaps {
                stop_and_wait().await;
            }
            start_listener(listener, config)
        }
        Err(err) => {
            let reason = format!("调试接口绑定 {} 失败：{err}", config.bind);
            if overlaps && let (Some(addr), Some(old)) = (previous_addr, previous_config) {
                let listener = tokio::net::TcpListener::bind(addr)
                    .await
                    .map_err(|restore| format!("{reason}。恢复 {addr} 失败：{restore}"))?;
                start_listener(listener, &old)?;
            }
            Err(reason)
        }
    }
}

fn start_listener(
    listener: tokio::net::TcpListener,
    config: &ServeConfig,
) -> Result<SocketAddr, String> {
    let addr = listener.local_addr().map_err(|err| err.to_string())?;
    let (live, api) = tokio::sync::watch::channel(config.clone());
    let app = Router::<LiveConfig>::new()
        .route("/", get(index))
        .route("/debug/snapshot", get(snapshot_route))
        .route("/debug/logs", get(logs))
        .route("/debug/send-test", get(send_test))
        .route("/debug/healthz", get(healthz))
        .with_state(api);

    // 关停靠这条 oneshot：GUI 点「关闭」或改了端口，都得让旧 listener 真正退出。
    // 否则端口一直占着，会出现"旧的还能连、新的也起不来"的鬼现象。
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let server = axum::serve(listener, app).with_graceful_shutdown(async {
            let _ = stop_rx.await;
        });
        if let Err(err) = server.await {
            crate::runtime::log::error(format!("调试接口已停止: {err}"));
        }
    });
    *running().lock().unwrap() = Some(Running {
        addr,
        config: live,
        stop: Some(stop_tx),
        task,
    });
    Ok(addr)
}

/// 令牌对不对。比较用整串相等——这里防的是"随手扫到的端口"，不是抗时序攻击的场景，
/// 而且令牌本身要求够长（见 [`ServeConfig::token`] 的说明）。
fn allowed(api: &ServeConfig, headers: &HeaderMap, uri: &Uri) -> bool {
    let Some(expected) = api.token.as_deref() else {
        return true;
    };
    if let Some(value) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
    {
        if value == expected {
            return true;
        }
    }
    query_param(uri, "token").as_deref() == Some(expected)
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [("content-type", "text/plain; charset=utf-8")],
        "缺少或错误的 token：加 Authorization: Bearer <token>，或 ?token=<token>",
    )
        .into_response()
}

async fn index() -> Html<&'static str> {
    Html(
        r#"<!doctype html><meta charset="utf-8"><title>Arona 运行期自省</title>
<style>body{font:14px/1.6 system-ui,sans-serif;margin:2rem;max-width:52rem}
input{width:22rem;padding:.3rem}pre{background:#f4f4f6;padding:1rem;overflow:auto;max-height:60vh}</style>
<h2>Arona 运行期自省</h2>
<p>令牌：<input id="t" placeholder="--debug-token 给的那个"> <button onclick="load()">取快照</button></p>
<pre id="out">（尚未加载）</pre>
<script>
async function load(){
  const t=document.getElementById('t').value.trim();
  const r=await fetch('/debug/snapshot?token='+encodeURIComponent(t));
  document.getElementById('out').textContent=await r.text();
}
</script>"#,
    )
}

async fn healthz() -> &'static str {
    "ok"
}

fn query_param(uri: &Uri, key: &str) -> Option<String> {
    form_urlencoded::parse(uri.query()?.as_bytes())
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned())
}

/// 往调试群发一条带固定前缀的测试消息，用来确认**发送链路**通不通。
///
/// 读状态走 `/debug/snapshot`（Agent 直接读端口），这条只回答一个问句：
/// 「现在这一秒，机器人能不能把消息送进这个群」。返回里带 message_id 与耗时，
/// 主人那边看群有没有弹出消息，两边一对就知道断在哪一层（插件没发 / 端口 / OneBot / 群号错）。
async fn send_test(State(api): State<ServeConfig>, headers: HeaderMap, uri: Uri) -> Response {
    if !allowed(&api, &headers, &uri) {
        return unauthorized();
    }
    let group = api.group;
    if group <= 0 {
        return (StatusCode::BAD_REQUEST, "请先在 GUI「关于」页配置调试群").into_response();
    }
    if query_param(&uri, "group").is_some_and(|value| value.parse::<i64>() != Ok(group)) {
        return (StatusCode::FORBIDDEN, "只能向已配置的调试群发送自检消息").into_response();
    }
    let text = super::test_message(&query_param(&uri, "text").unwrap_or_default());
    let started = std::time::Instant::now();
    match crate::bot::Bot::current()
        .api()
        .send_group_msg(group, text)
        .await
    {
        Ok(id) => (
            StatusCode::OK,
            format!(
                "已投递到群 {group}：message_id={id}，耗时 {} ms。请主人在群里确认是否收到。",
                started.elapsed().as_millis()
            ),
        )
            .into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            format!("投递到群 {group} 失败：{err}。先确认 OneBot 在线、机器人确实在这个群里。"),
        )
            .into_response(),
    }
}

async fn snapshot_route(State(api): State<ServeConfig>, headers: HeaderMap, uri: Uri) -> Response {
    if !allowed(&api, &headers, &uri) {
        return unauthorized();
    }
    let tail = query_param(&uri, "tail")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(api.log_tail);
    let mut snap = super::snapshot();
    snap.logs = collect_logs(tail);
    (
        StatusCode::OK,
        [("content-type", "application/json; charset=utf-8")],
        to_json(&snap),
    )
        .into_response()
}

async fn logs(State(api): State<ServeConfig>, headers: HeaderMap, uri: Uri) -> Response {
    if !allowed(&api, &headers, &uri) {
        return unauthorized();
    }
    let tail = query_param(&uri, "tail")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(api.log_tail);
    let text = collect_logs(tail)
        .into_iter()
        .map(|line| format!("{} {}", line.time, line.text))
        .collect::<Vec<_>>()
        .join("\n");
    (
        StatusCode::OK,
        [("content-type", "text/plain; charset=utf-8")],
        text,
    )
        .into_response()
}
