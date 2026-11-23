//! 插件事件钩子：让插件听到 OneBot 的**全部**事件，而不是只等命令分发叫到名字。
//!
//! 框架原有的插件入口是「注册命令」——只有文本命中 `/抽卡` 这类前缀才会进插件。
//! 但很多功能要的是别的东西：成员进群打招呼、被踢后清理数据、有人申请加群、
//! 群名被改、别人引用了机器人的消息……这些都属于 notice/request/meta 事件，
//! 或者属于「命中命令之前先被看一眼」的消息事件。这里给出统一的订阅入口：
//!
//! ```ignore
//! // 插件 configure 阶段订阅（推荐入口：ctx 自带插件归属，门控按它匹配 disabled_plugins）
//! ctx.listen(
//!     &[arona::onebot::EventKind::Message],
//!     arona::onebot::hooks::ListenerPriority::Normal,
//!     arona::onebot::hooks::event_handler(|context| async move {
//!         if context.text.contains("早安") {
//!             let _ = context.reply("老师早安！").await;
//!             return arona::onebot::HookFlow::Handled; // 已处理，别再走命令分发
//!         }
//!         arona::onebot::HookFlow::Pass
//!     }),
//! );
//!
//! // 拿不到 ctx 时的等价底层入口（第一个参数是插件 id）
//! arona::onebot::hooks::on_message("hello", handler);
//! ```
//!
//! 门控语义（框架负责，插件不用自己判断）：
//! - `message`：先过「群授权 + 全局/群内黑名单」，再进钩子，最后才是命令分发；
//! - `notice` / `request` / `meta`：无条件投递（机器人被踢、有人申请加群这类事，
//!   黑名单用户也会触发，插件自己要清楚这一点）；
//! - 钩子先按 [`ListenerPriority`]（Monitor -> High -> Normal -> Low -> Lowest）、
//!   同优先级按注册顺序执行，任何一条返回 [`HookFlow::Handled`] 就停止后续钩子，
//!   并且不再走命令分发（等价于 mirai 的 `event.intercept()`）；
//! - 所属插件被禁用时（全局或该群），它的钩子一律跳过；
//!   订阅时用 `ctx.listen_feature(..)` 绑过分群功能开关的，关掉那个功能就等于
//!   把这条钩子也一起关掉（和同名命令保持一致，不会出现"功能显示已关、钩子还在收消息"）。
//!
//! 发送那一侧另有一道**出站前**订阅（mirai 的 `MessagePreSendEvent`）：`ctx.on_outgoing(..)`
//! 拿到 [`OutboundContext`]，用 [`rewrite`](OutboundContext::rewrite) 改写内容、
//! 用 [`cancel`](OutboundContext::cancel) 整条拦停，门控与优先级语义和入站一致。
//! 它挂在框架统一发送口上（命令回复、钩子内 `reply`、主动推送都过），
//! `OneBotApi` 的直连发送方法不过——那条路留给 GUI 与确实需要绕门的场景。
use crate::framework::Framework;
use crate::onebot::api::OneBotApi;
use crate::onebot::model::OneBotEvent;
use crate::runtime::config::Gating;
use crate::runtime::message::{BoxFuture, MessageSegment, MessageTarget, OutgoingMessage};
pub use crate::runtime::priority::ListenerPriority;
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock, Weak};

mod registry;

#[cfg(test)]
mod tests;

/// 事件大类（对应 OneBot 的 `post_type`）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventKind {
    /// 群/私聊消息
    Message,
    /// 群成员增减、撤回、群名变更等通知
    Notice,
    /// 加群/加好友请求
    Request,
    /// 心跳与生命周期
    Meta,
}

impl EventKind {
    fn from_post_type(post_type: &str) -> Option<EventKind> {
        match post_type {
            "message" => Some(EventKind::Message),
            "notice" => Some(EventKind::Notice),
            "request" => Some(EventKind::Request),
            "meta_event" | "meta" => Some(EventKind::Meta),
            _ => None,
        }
    }

    /// 中文名（GUI 展示用）
    pub fn display_name(self) -> &'static str {
        match self {
            EventKind::Message => "消息",
            EventKind::Notice => "通知",
            EventKind::Request => "请求",
            EventKind::Meta => "元事件",
        }
    }
}

/// 通知事件的子类（OneBot 的 `notice_type`，对应 mirai 的 `GroupNoticeEvent` 家族）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeKind {
    /// 群文件上传
    FileUpload,
    /// 群成员退群（含被踢）
    GroupDecrease,
    /// 群成员进群
    GroupIncrease,
    /// 群管理员变更
    GroupAdmin,
    /// 群成员被禁言/解除禁言
    GroupBan,
    /// 群内消息撤回
    GroupRecall,
    /// 戳一戳
    Poke,
    /// 窗一戳（QQ 的 poke 变体）
    Nudge,
    /// 群名片变更
    GroupCardUpdate,
    /// 群头衔变更
    GroupTitleUpdate,
    /// 好友/群内的普通通知（如被 @）
    Notify,
    /// 其余（实现端自定义的 notice_type）
    Other,
}

impl NoticeKind {
    /// 按 OneBot 的 `notice_type` 归位。`notify` 这一族在这里分不出具体是哪一种，
    /// 要用 [`NoticeKind::parse_with_action`] 把动作细分一起传进来。
    pub fn parse(value: &str) -> NoticeKind {
        NoticeKind::parse_with_action(value, "")
    }

    /// `notice_type` + 动作细分归位。戳一戳、群名片与头衔变更在 NapCat / LLOneBot 上
    /// 都是 `notice_type="notify"` 发出来的，真正的类型写在内层的 `sub_type`/`type` 里：
    /// 只看 notice_type 的话它们全落在 [`NoticeKind::Notify`]，插件又得自己比字符串。
    pub fn parse_with_action(notice_type: &str, action: &str) -> NoticeKind {
        let action = action.trim().to_ascii_lowercase();
        match notice_type {
            "group_upload" => NoticeKind::FileUpload,
            "group_decrease" => NoticeKind::GroupDecrease,
            "group_increase" => NoticeKind::GroupIncrease,
            "group_admin" => NoticeKind::GroupAdmin,
            "group_ban" => NoticeKind::GroupBan,
            "group_recall" => NoticeKind::GroupRecall,
            "poke" => NoticeKind::Poke,
            "nudge" => NoticeKind::Nudge,
            "group_card" | "group_card_update" => NoticeKind::GroupCardUpdate,
            "group_title" | "group_title_update" => NoticeKind::GroupTitleUpdate,
            "notify" | "friend_notify" => match action.as_str() {
                "poke" | "is_self_poke" => NoticeKind::Poke,
                "nudge" => NoticeKind::Nudge,
                "card" | "group_card" => NoticeKind::GroupCardUpdate,
                "title" | "group_title" | "honor" => NoticeKind::GroupTitleUpdate,
                _ => NoticeKind::Notify,
            },
            _ => NoticeKind::Other,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            NoticeKind::FileUpload => "群文件上传",
            NoticeKind::GroupDecrease => "成员退群",
            NoticeKind::GroupIncrease => "成员进群",
            NoticeKind::GroupAdmin => "管理员变更",
            NoticeKind::GroupBan => "禁言",
            NoticeKind::GroupRecall => "群消息撤回",
            NoticeKind::Poke => "戳一戳",
            NoticeKind::Nudge => "戳一戳（nudge）",
            NoticeKind::GroupCardUpdate => "群名片变更",
            NoticeKind::GroupTitleUpdate => "群头衔变更",
            NoticeKind::Notify => "通知",
            NoticeKind::Other => "其他通知",
        }
    }
}

/// 请求事件的子类（OneBot 的 `request_type`，对应 mirai 的 `VerifyMessage` 家族）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestKind {
    /// 加好友
    Friend,
    /// 加群（用户申请）
    AddGroup,
    /// 被邀请加群
    InviteGroup,
    /// 其余
    Other,
}

impl RequestKind {
    /// 按 OneBot 的 `request_type` 归位。群请求的"申请 / 邀请"之分不在这一层，
    /// 要用 [`RequestKind::parse_with_via`]。
    pub fn parse(value: &str) -> RequestKind {
        RequestKind::parse_with_via(value, "")
    }

    /// `request_type` + 来路归位。v11 把群邀请和主动申请都写成 `request_type="group"`，
    /// 只用 `sub_type`（add / invite）区分——各实现端字段名略有出入，`via` 由调用方
    /// 从 `sub_type`、`type` 里挑第一个非空值传进来。漏了这一步，"别人邀请机器人进群"
    /// 会被当成"某人申请加群"，自动通过申请的插件因此会把邀请放进来。
    pub fn parse_with_via(request_type: &str, via: &str) -> RequestKind {
        let via = via.trim().to_ascii_lowercase();
        match request_type {
            "friend" => RequestKind::Friend,
            "group" | "add_group" => {
                if via == "invite" || via == "invited" || via == "be_invite" {
                    RequestKind::InviteGroup
                } else {
                    RequestKind::AddGroup
                }
            }
            _ => RequestKind::Other,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            RequestKind::Friend => "好友申请",
            RequestKind::AddGroup => "加群申请",
            RequestKind::InviteGroup => "群邀请",
            RequestKind::Other => "其他申请",
        }
    }
}

/// 元事件的子类（OneBot 的 `meta_event_type`）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetaKind {
    Heartbeat,
    /// 客户端掉线、服务恢复等平台级事件（对应 mirai 的 `ClientLaunchFinishedStateEvent` 等）
    Lifecycle,
    Other,
}

impl MetaKind {
    pub fn parse(value: &str) -> MetaKind {
        match value {
            "heartbeat" => MetaKind::Heartbeat,
            "lifecycle" => MetaKind::Lifecycle,
            _ => MetaKind::Other,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            MetaKind::Heartbeat => "心跳",
            MetaKind::Lifecycle => "生命周期",
            MetaKind::Other => "其他元事件",
        }
    }
}

/// `notice` 事件的细节（mirai 的各个 `*NoticeEvent` 子类带的字段）。
///
/// 光有 [`NoticeKind`] 分不开"自行退群"和"被踢"、"被禁言"和"解禁"，
/// 而这三者对插件来说是完全不同的事，所以把 OneBot 写在同一层的动作与 id 一起归位。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NoticeInfo {
    /// 同一 notice_type 下的动作：approve / leave / kick / kick_me / ban / unban /
    /// promote / demote / poke …（实现端没给时为 None）
    pub action: Option<String>,
    /// 操作者：谁踢的人、谁禁的言、谁撤回的消息、戳一戳的发起方
    pub operator_id: Option<i64>,
    /// 动作对象：戳一戳被戳的人、名片/头衔变更的那个成员
    pub target_id: Option<i64>,
    /// 禁言时长（秒），0 表示解除禁言
    pub duration: Option<i64>,
}

/// `request` 事件的细节：处理请求要回传的凭据与留言都在这。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestInfo {
    /// 处理凭据，`set_group_add_request` / `set_friend_add_request` 要求原样带回
    pub flag: Option<String>,
    /// 申请人留言（实现端的字段名 comment / message 两种都有）
    pub comment: Option<String>,
    /// 来路：add（主动申请）/ invite（被邀请）
    pub via: Option<String>,
}

/// `meta_event` 事件的细节。
///
/// v11 把 lifecycle 的状态写在 `sub_type`（connect / enable / disable），心跳的间隔写在
/// `interval`，而部分实现端另写一份 `state`。只看 `meta_event_type` 分不出"连上了"和
/// "断了"，所以把这一层取值一起归位——它也是框架自己合成连接状态事件时用的字段。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MetaInfo {
    /// 生命周期状态：connect / enable / disable（心跳等非 lifecycle 元事件为 None）
    pub state: Option<String>,
}

/// 强类型的事件体（对应 mirai 的 `GroupMessageEvent`/`NudgeEvent` 这一族）。
///
/// 插件不再靠 `field_str("notice_type") == Some("group_increase")` 这种字符串比较分支，
/// 而是 `match ctx.body` 或直接订阅 [`BodyFilter`]。原始字段仍可从 `ctx.event.raw` 取。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventBody {
    /// 群消息（`sub_type`：normal / anonymous / offline / online）
    GroupMessage {
        sub_type: Option<String>,
    },
    /// 私聊消息（`sub_type`：friend / group(临时会话) 等）
    PrivateMessage {
        sub_type: Option<String>,
    },
    Notice(NoticeKind, NoticeInfo),
    Request(RequestKind, RequestInfo),
    Meta(MetaKind, MetaInfo),
    /// 框架没认出大类的事件（实现端自定义 post_type）
    Other {
        post_type: String,
        sub_type: Option<String>,
    },
}

impl EventBody {
    /// 从 OneBot 事件归位
    pub fn from_event(event: &OneBotEvent) -> EventBody {
        let sub_type = {
            let value = detail(event, &["sub_type"]);
            (!value.is_empty()).then_some(value)
        };
        match event.post_type.as_str() {
            "message" => {
                if event.message_type.as_deref() == Some("group") || event.group_id.is_some() {
                    EventBody::GroupMessage { sub_type }
                } else {
                    EventBody::PrivateMessage { sub_type }
                }
            }
            "notice" => {
                let action = detail(event, &["sub_type", "type"]);
                EventBody::Notice(
                    NoticeKind::parse_with_action(
                        event.notice_type.as_deref().unwrap_or_default(),
                        &action,
                    ),
                    NoticeInfo {
                        action: (!action.is_empty()).then_some(action),
                        operator_id: event.operator_id.or_else(|| raw_i64(event, "operator_id")),
                        target_id: raw_i64(event, "target_id"),
                        duration: raw_i64(event, "duration"),
                    },
                )
            }
            "request" => {
                let via = detail(event, &["sub_type", "type"]);
                EventBody::Request(
                    RequestKind::parse_with_via(raw_str(event, "request_type"), &via),
                    RequestInfo {
                        flag: non_empty_string(event, "flag"),
                        comment: non_empty_string(event, "comment")
                            .or_else(|| non_empty_string(event, "message")),
                        via: (!via.is_empty()).then_some(via),
                    },
                )
            }
            "meta_event" | "meta" => {
                let state = detail(event, &["state", "sub_type"]);
                EventBody::Meta(
                    MetaKind::parse(raw_str(event, "meta_event_type")),
                    MetaInfo {
                        state: (!state.is_empty()).then_some(state),
                    },
                )
            }
            other => EventBody::Other {
                post_type: other.to_string(),
                sub_type,
            },
        }
    }

    /// 所属事件大类
    pub fn kind(&self) -> Option<EventKind> {
        match self {
            EventBody::GroupMessage { .. } | EventBody::PrivateMessage { .. } => {
                Some(EventKind::Message)
            }
            EventBody::Notice(..) => Some(EventKind::Notice),
            EventBody::Request(..) => Some(EventKind::Request),
            EventBody::Meta(..) => Some(EventKind::Meta),
            EventBody::Other { .. } => None,
        }
    }

    /// notice 事件的子类（非通知事件为 None）
    pub fn notice_kind(&self) -> Option<NoticeKind> {
        match self {
            EventBody::Notice(kind, _) => Some(*kind),
            _ => None,
        }
    }

    /// request 事件的子类（非请求事件为 None）
    pub fn request_kind(&self) -> Option<RequestKind> {
        match self {
            EventBody::Request(kind, _) => Some(*kind),
            _ => None,
        }
    }

    /// 展示名（GUI 与日志用）
    pub fn display_name(&self) -> String {
        match self {
            EventBody::GroupMessage { .. } => "群消息".to_string(),
            EventBody::PrivateMessage { .. } => "私聊消息".to_string(),
            EventBody::Notice(kind, info) => match &info.action {
                Some(action) => format!("通知:{}({})", kind.display_name(), action),
                None => format!("通知:{}", kind.display_name()),
            },
            EventBody::Request(kind, info) => match &info.via {
                Some(via) => format!("申请:{}({})", kind.display_name(), via),
                None => format!("申请:{}", kind.display_name()),
            },
            EventBody::Meta(kind, info) => match &info.state {
                Some(state) => format!("元事件:{}({})", kind.display_name(), state),
                None => format!("元事件:{}", kind.display_name()),
            },
            EventBody::Other { post_type, .. } => format!("其他:{post_type}"),
        }
    }
}

/// 从事件原始 JSON 里取字符串字段（缺失/非字符串都给空串）
fn raw_str<'a>(event: &'a OneBotEvent, key: &str) -> &'a str {
    event
        .raw
        .get(key)
        .and_then(|value| value.as_str())
        .unwrap_or("")
}

/// 事件的细分值：v11 写字符串 `sub_type`，有的实现端用数字，也有的把动作放在内层 `type`。
/// 按 `keys` 的顺序取第一个非空、且不是 "unknown" 的写法。
fn detail(event: &OneBotEvent, keys: &[&str]) -> String {
    for key in keys {
        let value = match event.raw.get(*key) {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Number(number)) => match number.as_i64() {
                // 实现端的数字码各家不通用，留原文让上层按字符串匹配已知的几种写法
                Some(number) => number.to_string(),
                None => String::new(),
            },
            _ => String::new(),
        };
        let value = value.trim().to_string();
        if !value.is_empty() && !value.eq_ignore_ascii_case("unknown") {
            return value;
        }
    }
    String::new()
}

/// 原始 JSON 里的整数字段（数字与数字字符串都收）
fn raw_i64(event: &OneBotEvent, key: &str) -> Option<i64> {
    match event.raw.get(key)? {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn non_empty_string(event: &OneBotEvent, key: &str) -> Option<String> {
    event
        .raw
        .get(key)
        .and_then(|value| value.as_str())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// 订阅过滤器：比 [`EventKind`] 更细一层，直接对上事件子类
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BodyFilter {
    /// 全部事件
    All,
    /// 某个大类
    Kind(EventKind),
    /// 群消息 / 私聊消息
    GroupMessage,
    PrivateMessage,
    /// 私聊消息 + `sub_type`：`friend`（好友）/ `group`（从群里发起的临时会话）/ `other`。
    /// mirai 把这些拆成 `FriendMessageEvent` 与 `TempMessageEvent`：只用
    /// [`PrivateMessage`](BodyFilter::PrivateMessage) 的话，临时会话也会一起被收进来。
    PrivateSubType(String),
    Notice(NoticeKind),
    /// 通知子类 + 动作（[`NoticeInfo::action`]）：
    /// `BodyFilter::notice(NoticeKind::GroupDecrease, "kick")` 只收"被踢出群"，
    /// 自行退群是 "leave"、被自家机器人踢走是 "kick_me"。
    NoticeAction(NoticeKind, String),
    Request(RequestKind),
    Meta(MetaKind),
    /// 元事件子类 + 状态（[`MetaInfo::state`]）：
    /// `BodyFilter::meta(MetaKind::Lifecycle, "connect")` 只收"连接建立"，
    /// 掉线是 "disable"。框架在传输层 0↔1 翻转时合成的就是这一族。
    MetaState(MetaKind, String),
}

impl BodyFilter {
    /// 通知子类；`action` 非空时只收该动作（如 `("group_decrease", "kick")`）
    pub fn notice(kind: NoticeKind, action: &str) -> BodyFilter {
        if action.is_empty() {
            return BodyFilter::Notice(kind);
        }
        BodyFilter::NoticeAction(kind, action.trim().to_ascii_lowercase())
    }

    /// 元事件子类；`state` 非空时只收该状态（如 `("lifecycle", "connect")`）
    pub fn meta(kind: MetaKind, state: &str) -> BodyFilter {
        if state.is_empty() {
            return BodyFilter::Meta(kind);
        }
        BodyFilter::MetaState(kind, state.trim().to_ascii_lowercase())
    }

    /// 私聊消息；`sub_type` 非空时只收那一类（`friend` / `group` / `other`）
    pub fn private(sub_type: &str) -> BodyFilter {
        if sub_type.is_empty() {
            return BodyFilter::PrivateMessage;
        }
        BodyFilter::PrivateSubType(sub_type.trim().to_ascii_lowercase())
    }

    /// 这个过滤器是否收该事件
    pub fn matches(&self, body: &EventBody) -> bool {
        match self {
            BodyFilter::All => true,
            BodyFilter::Kind(kind) => body.kind() == Some(*kind),
            BodyFilter::GroupMessage => matches!(body, EventBody::GroupMessage { .. }),
            BodyFilter::PrivateMessage => matches!(body, EventBody::PrivateMessage { .. }),
            BodyFilter::PrivateSubType(want) => matches!(
                body,
                EventBody::PrivateMessage { sub_type: found }
                    if found
                        .as_deref()
                        .is_some_and(|found| same_private_sub(found, want))
            ),
            BodyFilter::Notice(kind) => {
                matches!(body, EventBody::Notice(found, _) if found == kind)
            }
            BodyFilter::NoticeAction(kind, action) => matches!(
                body,
                EventBody::Notice(found, info)
                    if found == kind
                        && info.action.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(action))
            ),
            BodyFilter::Request(kind) => {
                matches!(body, EventBody::Request(found, _) if found == kind)
            }
            BodyFilter::Meta(kind) => matches!(body, EventBody::Meta(found, _) if found == kind),
            BodyFilter::MetaState(kind, state) => matches!(
                body,
                EventBody::Meta(found, info)
                    if found == kind
                        && info.state.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(state))
            ),
        }
    }

    pub fn display_name(&self) -> String {
        match self {
            BodyFilter::All => "全部事件".to_string(),
            BodyFilter::Kind(kind) => kind.display_name().to_string(),
            BodyFilter::GroupMessage => "群消息".to_string(),
            BodyFilter::PrivateMessage => "私聊消息".to_string(),
            BodyFilter::PrivateSubType(sub_type) => {
                format!("私聊消息({sub_type})")
            }
            BodyFilter::Notice(kind) => format!("通知:{}", kind.display_name()),
            BodyFilter::NoticeAction(kind, action) => {
                format!("通知:{}({})", kind.display_name(), action)
            }
            BodyFilter::Request(kind) => format!("申请:{}", kind.display_name()),
            BodyFilter::Meta(kind) => format!("元事件:{}", kind.display_name()),
            BodyFilter::MetaState(kind, state) => {
                format!("元事件:{}({})", kind.display_name(), state)
            }
        }
    }
}

/// 私聊 sub_type 的两种写法是不是同一件事。
///
/// v11 写字符串（`friend` / `group` / `other`），沿用 CQ 码的实现端直接写数字
/// （`0` / `1` / `2`）。插件按哪一种订阅都该收到同一种消息，否则它得自己记住"这家给的是 0"。
fn same_private_sub(found: &str, want: &str) -> bool {
    let family = |list: &[&str]| {
        list.iter().any(|v| found.eq_ignore_ascii_case(v))
            && list.iter().any(|v| want.eq_ignore_ascii_case(v))
    };
    family(&["friend", "0"])
        || family(&["group", "temp", "1"])
        || family(&["other", "2"])
        || found.eq_ignore_ascii_case(want)
}

/// 投递给钩子的上下文
pub struct EventContext {
    pub kind: EventKind,
    /// 原始事件（`raw` 里能取到 notice_type / request_type 等细节字段）
    pub event: OneBotEvent,
    /// 强类型事件体：`match ctx.body` 就能按子类分支，不必再比字符串
    pub body: EventBody,
    /// 消息纯文本（非消息事件为空串；@ 段渲染成 `@qq号`）
    pub text: String,
    /// 剥掉"@机器人 前缀"的文本。插件想自己在钩子里匹配命令时用这个而不是 `text`
    pub command_text: String,
    /// 消息段（非消息事件为空）
    pub segments: Vec<MessageSegment>,
    /// OneBot 动作出口：回复、撤回、查资料都走它
    pub api: OneBotApi,
}

impl EventContext {
    /// 协议层动作出口（mirai 的 `bot.callApi`）：`reply` / `recall` 没覆盖的动作都走它。
    /// 就是构造上下文时带来的那一份，绑的是**投递这条事件的实例**上的连接池，
    /// 插件 dll 里调用同样落在宿主真正那条连接。
    pub fn api(&self) -> crate::onebot::api::OneBotApi {
        self.api.clone()
    }

    /// mirai 风格的对象模型入口：`ctx.bot().group(123).send_text("老师")`
    pub fn bot(&self) -> crate::bot::Bot {
        crate::bot::Bot::of(self.api.framework())
    }

    pub fn user_id(&self) -> i64 {
        self.event.user_id.unwrap_or_default()
    }

    pub fn group_id(&self) -> Option<i64> {
        self.event.group_id
    }

    pub fn is_group(&self) -> bool {
        self.event.message_type.as_deref() == Some("group")
    }

    pub fn is_private(&self) -> bool {
        self.event.message_type.as_deref() == Some("private")
    }

    pub fn message_id(&self) -> Option<i64> {
        self.event.message_id
    }

    /// 发送者在事件里给出的群名片，没有则退回昵称（命令上下文用的是同一套优先级）
    pub fn sender_name(&self) -> Option<&str> {
        let sender = self.event.sender.as_ref()?;
        let text = |key: &str| {
            sender
                .get(key)
                .and_then(|value| value.as_str())
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
        };
        text("card").or_else(|| text("nickname"))
    }

    /// 发送者的群身份（`sender.role`）：私聊、notice 事件没有 sender 对象时为 None
    pub fn sender_role(&self) -> Option<crate::runtime::dispatcher::GroupRole> {
        self.event
            .sender
            .as_ref()
            .and_then(crate::runtime::dispatcher::GroupRole::from_sender)
    }

    /// 发送者是不是群管理员或群主（身份未知时为 false，宁可少做判断）
    pub fn sender_is_admin(&self) -> bool {
        self.sender_role()
            .is_some_and(|role| role >= crate::runtime::dispatcher::GroupRole::Admin)
    }

    /// 这条消息引用了哪条消息（reply/quote 段）。`text` 与 `command_text` 里都已剥掉它，
    /// 想区分"引用回复"和"直接发言"的插件看这个
    pub fn quoted(&self) -> Option<i64> {
        self.segments.iter().find_map(|segment| match segment {
            MessageSegment::Reply(message_id) => Some(*message_id),
            _ => None,
        })
    }

    /// notice_type / request_type / meta_event_type / sub_type 等字符串字段
    pub fn field_str(&self, key: &str) -> Option<&str> {
        self.event
            .raw
            .get(key)
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty())
    }

    /// 某个 notice/request/meta 的原始字段（例如 flag、target_id）
    pub fn field(&self, key: &str) -> Option<&Value> {
        self.event.raw.get(key)
    }

    /// 发送目标的回退顺序：群 -> 私聊发送者 -> None（meta 事件没有可回复对象）
    ///
    /// 群这一档**只看 `group_id`**：OneBot 11 只在消息事件里给 `message_type`，notice/request
    /// 事件带着 `group_id` 却没有 `message_type` 是常态（进群、退群、群名片变更、加群请求都这样），
    /// 早先这里额外要求 `is_group()`，于是钩子里 `e.reply(..)` 对整类通知静默失效。
    /// 私聊那一档仍只认消息事件：加群请求的 `user_id` 是对方账号，擅自回一句私聊比不回更难排查。
    pub fn target(&self) -> Option<MessageTarget> {
        if self.kind == EventKind::Meta {
            return None;
        }
        match self.group_id() {
            Some(group_id) => Some(MessageTarget::Group(group_id)),
            None => match self.event.user_id {
                Some(user_id) if self.kind == EventKind::Message => {
                    Some(MessageTarget::Private(user_id))
                }
                _ => None,
            },
        }
    }

    /// 回到事件来源（群或私聊发送者）；meta 事件没有来源时返回 None
    ///
    /// 走框架的统一出口（`runtime::services` 的发送器）而不是直连 `api.send`：
    /// 出站钩子、控制台打印、合并转发拆分与自动撤回都在那条路上，
    /// 直连会让钩子里回的消息变成出站门控的漏网之鱼。
    pub async fn reply_message(
        &self,
        message: OutgoingMessage,
    ) -> Result<Option<i64>, crate::onebot::api::OneBotError> {
        let Some(target) = self.target() else {
            crate::runtime::log::warning(format!(
                "钩子想回话，但这条{}事件没有可回复对象（既无 group_id 也不是消息），已丢弃",
                self.kind.display_name()
            ));
            return Ok(None);
        };
        if !crate::runtime::services::sender_ready() {
            return Err(crate::onebot::api::OneBotError::NoConnection);
        }
        Ok(crate::runtime::services::send_message(target, message)
            .await
            .message_id)
    }

    pub async fn reply(
        &self,
        text: impl Into<String>,
    ) -> Result<Option<i64>, crate::onebot::api::OneBotError> {
        self.reply_message(OutgoingMessage::text(text)).await
    }

    /// 撤回指定消息（自己发的，或有管理权限时撤回别人的）。
    /// 先按框架的聊天记录库把 id 换成实现端认的那个号：NapCat / LLOWeb 的 `delete_msg`
    /// 只吃 `real_id`，拿事件里的 message_id 直接去撤会报「消息不存在」。
    pub async fn recall(&self, message_id: i64) -> Result<(), crate::onebot::api::OneBotError> {
        self.api.framework().chatlog_api().recall(message_id).await
    }

    /// 引用回复：把这条事件引用的那条消息一起带回去。协议层还引用得到就挂原生 reply 段，
    /// 来不及了就由框架的聊天记录库还原成文字加图；这条事件本身没引用时等同于
    /// [`reply_message`](Self::reply_message)。
    pub async fn reply_with_quote(
        &self,
        mut message: OutgoingMessage,
    ) -> Result<Option<i64>, crate::onebot::api::OneBotError> {
        let at = self.event.time;
        let prefix = self
            .api
            .framework()
            .chatlog_api()
            .quote_prefix(self.quoted(), at)
            .await;
        if let Some(prefix) = prefix {
            message.segments.splice(0..0, prefix);
        }
        self.reply_message(message).await
    }
}

/// 钩子对事件的处置
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookFlow {
    /// 不处理，交给下一个钩子（消息事件最后还会走命令分发）
    Pass,
    /// 已处理：后续钩子与命令分发都不再执行
    Handled,
}

/// 事件处理器（用 [`event_handler`] 包异步函数即可，不必自己实现 trait）
pub trait EventHandler: Send + Sync {
    fn handle<'a>(&'a self, context: Arc<EventContext>) -> BoxFuture<'a, HookFlow>;
}

struct FnEventHandler<F> {
    inner: F,
}

impl<F, Fut> EventHandler for FnEventHandler<F>
where
    F: Fn(Arc<EventContext>) -> Fut + Send + Sync,
    Fut: std::future::Future<Output = HookFlow> + Send,
{
    fn handle<'a>(&'a self, context: Arc<EventContext>) -> BoxFuture<'a, HookFlow> {
        Box::pin(async move { crate::runtime::reactor::scoped((self.inner)(context)).await })
    }
}

/// 把异步闭包包装成事件处理器
pub fn event_handler<F, Fut>(inner: F) -> Arc<dyn EventHandler>
where
    F: Fn(Arc<EventContext>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = HookFlow> + Send + 'static,
{
    Arc::new(FnEventHandler { inner })
}

#[derive(Clone)]
struct Hook {
    plugin: String,
    /// 订阅范围；空表示 [`BodyFilter::All`]
    filters: Vec<BodyFilter>,
    /// 绑定的分群功能开关 key（install 阶段 `ctx.feature` 登记的那个）；
    /// 空串表示这条钩子不属于任何开关，只跟插件本身的启停走
    feature: &'static str,
    priority: ListenerPriority,
    handler: Arc<dyn EventHandler>,
    /// 登记序号：同优先级下保持注册顺序稳定
    seq: u64,
}

/// 单个插件允许持有的事件订阅条数上限（防重复装配泄漏，正常插件远用不到）
const MAX_HOOKS_PER_PLUGIN: usize = 64;

/// 投递给出站钩子的上下文（mirai 的 `MessagePreSendEvent`）。
///
/// 两个动作：**改写**（[`rewrite`](Self::rewrite)：加统一后缀、换掉失效图链、删掉某一段）
/// 与 **拦停**（[`cancel`](Self::cancel)：这条别发出去）。多家订阅者按优先级依次过，
/// 后面的能看到前面改写后的结果。
pub struct OutboundContext {
    pub target: MessageTarget,
    message: RwLock<OutgoingMessage>,
    cancelled: std::sync::atomic::AtomicBool,
}

impl OutboundContext {
    fn new(target: MessageTarget, message: OutgoingMessage) -> OutboundContext {
        OutboundContext {
            target,
            message: RwLock::new(message),
            cancelled: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// 当前这份待发消息（快照；要改请用 [`Self::rewrite`]）
    pub fn message(&self) -> OutgoingMessage {
        self.message.read().unwrap().clone()
    }

    /// 改写待发消息：闭包拿到的就是到目前为止各家订阅者改过的内容
    pub fn rewrite(&self, edit: impl FnOnce(&mut OutgoingMessage)) {
        edit(&mut self.message.write().unwrap());
    }

    /// 拦停这条消息（发送方拿到空回执，实现端不会收到任何动作）
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// 出站处理器（用 [`outbound_handler`] 包异步函数即可，不必自己实现 trait）
pub trait OutboundHandler: Send + Sync {
    /// 返回值没有语义：改写用 `context.rewrite(..)`，拦停用 `context.cancel()`
    fn handle<'a>(&'a self, context: Arc<OutboundContext>) -> BoxFuture<'a, ()>;
}

struct FnOutboundHandler<F> {
    inner: F,
}

impl<F, Fut> OutboundHandler for FnOutboundHandler<F>
where
    F: Fn(Arc<OutboundContext>) -> Fut + Send + Sync,
    Fut: std::future::Future<Output = ()> + Send,
{
    fn handle<'a>(&'a self, context: Arc<OutboundContext>) -> BoxFuture<'a, ()> {
        Box::pin(async move { crate::runtime::reactor::scoped((self.inner)(context)).await })
    }
}

/// 把异步闭包包装成出站处理器
pub fn outbound_handler<F, Fut>(inner: F) -> Arc<dyn OutboundHandler>
where
    F: Fn(Arc<OutboundContext>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    Arc::new(FnOutboundHandler { inner })
}

#[derive(Clone)]
struct OutboundHook {
    plugin: String,
    /// 绑定的分群功能开关 key，语义同 [`Hook::feature`]
    feature: &'static str,
    priority: ListenerPriority,
    handler: Arc<dyn OutboundHandler>,
    seq: u64,
}

/// 一张事件钩子表：订阅者按归属插件记账，投递时先过门控
pub struct HookRegistry {
    hooks: RwLock<Vec<Hook>>,
    /// 出站订阅表（mirai 的 MessagePreSend 侧）
    outbound: RwLock<Vec<OutboundHook>>,
    /// 登记序号发号器（表内单调即可）
    seq: AtomicU64,
    gating: Arc<Gating>,
    health: Arc<crate::plugin::health::HealthBoard>,
    /// 所属框架实例：钩子上下文里的 `api()` / `bot()` 要靠它取回**这一套**的连接与缓存。
    /// 注册表先于 Framework 造出来，所以由 Framework 在建成后回填（见 [`Self::attach`]）。
    framework: OnceLock<Weak<Framework>>,
}

/// 一条事件订阅的摘要（[`HookRegistry::describe`] 的产物）
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookInfo {
    pub plugin: String,
    /// 绑定的分群功能开关；空串表示只跟插件启停走
    pub feature: &'static str,
    pub priority: ListenerPriority,
    /// 订阅范围的可读说法（`All` / `群消息` / …）；出站钩子固定为 `Outbound`
    pub filters: Vec<String>,
    pub outbound: bool,
}

/// 便捷入口：只订阅某一类事件
pub fn on_message(plugin: &str, handler: Arc<dyn EventHandler>) {
    subscribe(plugin, &[EventKind::Message], handler);
}

pub fn on_notice(plugin: &str, handler: Arc<dyn EventHandler>) {
    subscribe(plugin, &[EventKind::Notice], handler);
}

pub fn on_request(plugin: &str, handler: Arc<dyn EventHandler>) {
    subscribe(plugin, &[EventKind::Request], handler);
}

pub fn on_meta(plugin: &str, handler: Arc<dyn EventHandler>) {
    subscribe(plugin, &[EventKind::Meta], handler);
}

pub fn on_all(plugin: &str, handler: Arc<dyn EventHandler>) {
    subscribe(
        plugin,
        &[
            EventKind::Message,
            EventKind::Notice,
            EventKind::Request,
            EventKind::Meta,
        ],
        handler,
    );
}

fn global() -> &'static HookRegistry {
    crate::framework::Framework::global().hooks()
}

/// 订阅事件（`kinds` 为空表示全部类型），默认 [`ListenerPriority::Normal`]。
pub fn subscribe(plugin: &str, kinds: &[EventKind], handler: Arc<dyn EventHandler>) {
    global().subscribe(plugin, kinds, handler);
}

/// 带优先级的订阅（进程默认实例）
pub fn subscribe_at(
    plugin: &str,
    kinds: &[EventKind],
    priority: ListenerPriority,
    handler: Arc<dyn EventHandler>,
) {
    global().subscribe_at(plugin, kinds, priority, handler);
}

/// 注销某个插件的全部钩子，返回收回的订阅数（框架停用插件时统一回收）
pub fn unsubscribe(plugin: &str) -> usize {
    global().unsubscribe(plugin)
}

/// 已订阅的钩子数（GUI「插件管理」页展示）
pub fn hook_count(plugin: &str) -> usize {
    global().hook_count(plugin)
}

/// 全部钩子的订阅概览：(插件名, 订阅范围展示名)
pub fn subscriptions() -> Vec<(String, Vec<String>)> {
    global().subscriptions()
}

/// 按事件子类订阅（进程默认实例）
pub fn subscribe_where(
    plugin: &str,
    filters: &[BodyFilter],
    priority: ListenerPriority,
    handler: Arc<dyn EventHandler>,
) {
    global().subscribe_where(plugin, filters, priority, handler);
}

/// 按事件子类订阅并绑功能开关（进程默认实例）
pub fn subscribe_feature(
    plugin: &str,
    feature: &'static str,
    filters: &[BodyFilter],
    priority: ListenerPriority,
    handler: Arc<dyn EventHandler>,
) {
    global().subscribe_feature(plugin, feature, filters, priority, handler);
}

/// 把事件投给订阅者；返回 true 表示已被插件消费（消息事件不再走命令分发）
pub async fn dispatch(event: &OneBotEvent) -> bool {
    global().dispatch(event).await
}

/// 订阅出站消息（进程默认实例）
pub fn subscribe_outbound(
    plugin: &str,
    feature: &'static str,
    priority: ListenerPriority,
    handler: Arc<dyn OutboundHandler>,
) {
    global().subscribe_outbound(plugin, feature, priority, handler);
}

/// 消息发给实现端前的最后一道订阅（进程默认实例）
pub async fn dispatch_outbound(target: MessageTarget, message: &mut OutgoingMessage) -> bool {
    global().dispatch_outbound(target, message).await
}
