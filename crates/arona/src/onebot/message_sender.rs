//! OneBot 消息发送器（对应原版 OneBotMessageSender）
use crate::onebot::connection::{ConnectionRegistry, OneBotConnection};
use crate::onebot::console;
use crate::onebot::model::OneBotAction;
use crate::onebot::protocol;
use crate::runtime::message::{
    BoxFuture, ForwardMessage, MessageReceipt, MessageSegment, MessageSender, MessageTarget,
    OutgoingMessage,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

pub struct OneBotMessageSender {
    pub connection: Option<Arc<dyn OneBotConnection>>,
    pub self_id: i64,
}

/// 每次发送时从注册表取首个可用连接的发送器（对应 AronaStandalone 设置的 RuntimeServices.messageSender）
pub struct DeferredMessageSender {
    pub registry: Arc<ConnectionRegistry>,
    pub application: std::sync::Weak<super::OneBotApplication>,
}

impl MessageSender for OneBotMessageSender {
    fn send<'a>(
        &'a self,
        target: MessageTarget,
        message: OutgoingMessage,
    ) -> BoxFuture<'a, MessageReceipt> {
        Box::pin(
            async move { send_via(self.connection.clone(), self.self_id, target, message).await },
        )
    }
}

impl MessageSender for DeferredMessageSender {
    fn send<'a>(
        &'a self,
        target: MessageTarget,
        message: OutgoingMessage,
    ) -> BoxFuture<'a, MessageReceipt> {
        let registry = self.registry.clone();
        let self_id = self
            .application
            .upgrade()
            .map_or(0, |app| app.business.self_id());
        Box::pin(async move {
            let connection = registry.first();
            send_via(connection, self_id, target, message).await
        })
    }
}

async fn send_via(
    connection: Option<Arc<dyn OneBotConnection>>,
    self_id: i64,
    target: MessageTarget,
    mut message: OutgoingMessage,
) -> MessageReceipt {
    // 出站钩子（mirai 的 MessagePreSendEvent）：插件可以改写内容，也可以整条拦下。
    // 打印排在它后面，日志里看到的才是真正发出去的那份。
    if !crate::framework::Framework::global()
        .hooks()
        .dispatch_outbound(target, &mut message)
        .await
    {
        return MessageReceipt::default();
    }
    console::print_outgoing(self_id, target, &message);
    // 合并转发段只能走 send_forward_msg，和别的段混在一条消息里时拆成两次发送：
    // 先发普通部分，再发转发，回执以先拿到的 message_id 为准（自动撤回只撤这一条）
    let mut nodes: Vec<ForwardMessage> = Vec::new();
    let mut rest: Vec<MessageSegment> = Vec::new();
    for segment in &message.segments {
        match segment {
            MessageSegment::Forward { messages, .. } => nodes.extend(messages.iter().cloned()),
            other => rest.push(other.clone()),
        }
    }
    let mut receipt = MessageReceipt::default();
    if !rest.is_empty() {
        let plain = OutgoingMessage {
            segments: rest,
            revoke_after_millis: None,
        };
        if let Some(conn) = &connection {
            receipt = send_normal(conn.clone(), target, &plain).await;
        }
    }
    if !nodes.is_empty() {
        let forward_receipt = match &connection {
            Some(conn) => send_forward(conn.clone(), target, &nodes).await,
            None => MessageReceipt::default(),
        };
        if receipt.message_id.is_none() {
            receipt = forward_receipt;
        }
    }
    // 出站记账：只有连机器人说出的话一起留档，才还原得了「用户引用了机器人的回复」
    crate::runtime::chatlog::record_outgoing(target, &message, &receipt);
    schedule_revoke(connection, receipt.clone(), message.revoke_after_millis);
    receipt
}

/// 从发送响应里取回执：NapCat / LLOWeb 会连着给一个 `real_id`，
/// 撤回与回查只认它，事件里带的 message_id 有时只是个临时号
fn receipt_of(data: Option<Value>) -> MessageReceipt {
    let map = data.and_then(|data| data.as_object().cloned());
    let id = |key: &str| {
        map.as_ref()
            .and_then(|map| map.get(key))
            .and_then(|value| value.as_i64())
    };
    MessageReceipt {
        message_id: id("message_id"),
        real_id: id("real_id"),
    }
}

fn build_send_params(
    target: MessageTarget,
    message: Option<&OutgoingMessage>,
) -> (serde_json::Value, String) {
    match target {
        MessageTarget::Group(group_id) => {
            let params = match message {
                Some(message) => {
                    json!({ "group_id": group_id, "message": protocol::message_to_json(message) })
                }
                None => json!({ "group_id": group_id }),
            };
            (params, "send_group_msg".to_string())
        }
        MessageTarget::Private(user_id) => {
            let params = match message {
                Some(message) => {
                    json!({ "user_id": user_id, "message": protocol::message_to_json(message) })
                }
                None => json!({ "user_id": user_id }),
            };
            (params, "send_private_msg".to_string())
        }
        // 临时会话只能走 send_msg：两个号都给，实现端据此判"以同群成员身份单聊"
        MessageTarget::Temp { group_id, user_id } => {
            let params = match message {
                Some(message) => json!({
                    "group_id": group_id,
                    "user_id": user_id,
                    "message": protocol::message_to_json(message),
                }),
                None => json!({ "group_id": group_id, "user_id": user_id }),
            };
            (params, "send_msg".to_string())
        }
    }
}

async fn send_normal(
    connection: Arc<dyn OneBotConnection>,
    target: MessageTarget,
    message: &OutgoingMessage,
) -> MessageReceipt {
    let (params, action_name) = build_send_params(target, Some(message));
    let response = connection
        .send(OneBotAction {
            action: action_name,
            params,
            echo: protocol::new_echo(),
        })
        .await;
    receipt_of(response.and_then(|r| r.data))
}

async fn send_forward(
    connection: Arc<dyn OneBotConnection>,
    target: MessageTarget,
    messages: &[ForwardMessage],
) -> MessageReceipt {
    let (params, _) = build_send_params(target, None);
    let mut map = params.as_object().cloned().unwrap_or_default();
    map.insert(
        "messages".into(),
        protocol::forward_messages_to_json(messages),
    );
    let response = connection
        .send(OneBotAction {
            action: "send_forward_msg".to_string(),
            params: json!(map),
            echo: protocol::new_echo(),
        })
        .await;
    // 合并转发节点常含大图 base64，实现端上传处理可能超过 15 秒才响应；
    // 只有实现端明确报错才降级为平铺发送，超时/异步受理时转发往往已实际发出，再发会重复
    match response {
        Some(response) if response.success() => receipt_of(response.data),
        // retcode=1 / status=async：已提交处理，消息会随后发出
        Some(response) if response.async_accepted() => MessageReceipt::default(),
        Some(response) => {
            crate::runtime::log::warning(format!(
                "发送合并转发失败(status={}, retcode={})，降级为平铺消息重发",
                response.status, response.retcode
            ));
            let flat_segments: Vec<MessageSegment> = messages
                .iter()
                .flat_map(|node| node.content.clone())
                .collect();
            let flat = OutgoingMessage {
                segments: flat_segments,
                revoke_after_millis: None,
            };
            send_normal(connection, target, &flat).await
        }
        // 超时/连接中断：无法确认转发是否已发出，不能再平铺重发一遍
        None => {
            crate::runtime::log::warning(
                "发送合并转发后未收到响应(可能超时)，为避免重复消息不再平铺重发",
            );
            MessageReceipt::default()
        }
    }
}

fn schedule_revoke(
    connection: Option<Arc<dyn OneBotConnection>>,
    receipt: MessageReceipt,
    revoke_after_millis: Option<u64>,
) {
    // 自动撤回认实现端给的真实 id（NapCat 一类只认它），没有才退回 message_id
    let Some(message_id) = receipt.real_id.or(receipt.message_id) else {
        return;
    };
    let Some(delay_millis) = revoke_after_millis else {
        return;
    };
    if delay_millis == 0 {
        return;
    }
    let Some(connection) = connection else { return };
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(delay_millis)).await;
        let params = json!({ "message_id": message_id });
        let _ = connection
            .send(OneBotAction {
                action: "delete_msg".to_string(),
                params,
                echo: protocol::new_echo(),
            })
            .await;
    });
}

#[cfg(test)]
mod tests {
    use super::build_send_params;
    use crate::runtime::message::{MessageTarget, OutgoingMessage};
    use serde_json::json;

    /// 临时会话必须落到 `send_msg`，且群号与 QQ 号一起给：只带 user_id 的裸私聊在多数
    /// 实现端会因"对方不是好友"直接拒发，动作名拼错就等于这条路根本走不通。
    #[test]
    fn temp_conversation_sends_via_send_msg_with_both_ids() {
        let message = OutgoingMessage::text("在吗");
        let (params, action) = build_send_params(
            MessageTarget::Temp {
                group_id: 20001,
                user_id: 100,
            },
            Some(&message),
        );
        assert_eq!(action, "send_msg");
        assert_eq!(params["group_id"], json!(20001));
        assert_eq!(params["user_id"], json!(100));
        assert!(params["message"].is_array(), "消息段要一起带上");

        // 群与私聊仍各自走自己的动作，没被顺手并进 send_msg
        let (params, action) = build_send_params(MessageTarget::Group(20001), Some(&message));
        assert_eq!(action, "send_group_msg");
        assert!(params.get("user_id").is_none(), "群消息不该带 user_id");
        let (params, action) = build_send_params(MessageTarget::Private(100), Some(&message));
        assert_eq!(action, "send_private_msg");
        assert!(params.get("group_id").is_none(), "裸私聊不该带群号");
    }
}
