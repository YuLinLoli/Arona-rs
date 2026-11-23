use super::*;
use crate::onebot::protocol;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

fn event(post_type: &str, group_id: Option<i64>) -> OneBotEvent {
    OneBotEvent {
        time: 0,
        self_id: 1,
        post_type: post_type.into(),
        notice_type: None,
        message_type: Some("group".into()),
        sub_type: None,
        message_id: Some(7),
        user_id: Some(100),
        operator_id: None,
        group_id,
        raw_message: None,
        message: Some(json!([{"type": "text", "data": {"text": "早安"}}])),
        sender: None,
        raw: json!({ "notice_type": "group_increase" }),
    }
}

/// 只负责「我被执行了」的标记，返回 Pass 让链路继续
fn passes(flag: Arc<AtomicBool>) -> Arc<dyn EventHandler> {
    event_handler(move |_ctx: Arc<EventContext>| {
        let flag = flag.clone();
        Box::pin(async move {
            flag.store(true, Ordering::SeqCst);
            HookFlow::Pass
        })
    })
}

/// 一张独立的钩子表：门控与健康度共用同一个 Gating，达阈值时的停用才真的作用在它身上
fn registry(gating: Arc<Gating>) -> Arc<HookRegistry> {
    let health = Arc::new(crate::plugin::health::HealthBoard::new(
        crate::framework::Framework::DEFAULT_PANIC_THRESHOLD,
        gating.clone(),
    ));
    Arc::new(HookRegistry::new(gating, health))
}

/// 回归：钩子执行时必须已经释放钩子表读锁，否则钩子里再 subscribe 会自死锁
#[tokio::test]
async fn hook_may_touch_registry_while_running() {
    let registry = registry(Arc::new(Gating::default()));
    let plugin = "HookReentryTestPlugin";
    let notice_flag = Arc::new(AtomicBool::new(false));
    registry.subscribe(
        plugin,
        &[EventKind::Message],
        event_handler({
            let notice_flag = notice_flag.clone();
            let registry = registry.clone();
            move |_ctx: Arc<EventContext>| {
                let notice_flag = notice_flag.clone();
                let registry = registry.clone();
                Box::pin(async move {
                    registry.subscribe(plugin, &[EventKind::Notice], passes(notice_flag.clone()));
                    assert_eq!(registry.hook_count(plugin), 2, "钩子内应立刻看到自己的注册");
                    HookFlow::Pass
                })
            }
        }),
    );
    assert!(
        !registry.dispatch(&event("message", Some(1))).await,
        "返回 Pass 时不应判定为已消费"
    );
    assert!(
        !notice_flag.load(Ordering::SeqCst),
        "message 事件不该命中 notice 订阅"
    );
    assert!(!registry.dispatch(&event("notice", Some(1))).await);
    assert!(
        notice_flag.load(Ordering::SeqCst),
        "钩子内注册的订阅应当立刻可用（说明执行时没有持着钩子表读锁）"
    );
}

/// 某个插件被全局禁用后，它的钩子必须一条都不执行
#[tokio::test]
async fn disabled_plugin_gets_no_events() {
    let gating = Arc::new(Gating::default());
    let registry = registry(gating.clone());
    let plugin = "HookDisabledTestPlugin";
    let flag = Arc::new(AtomicBool::new(false));
    registry.subscribe(plugin, &[EventKind::Message], passes(flag.clone()));
    gating.set_disabled_plugins(vec![plugin.to_string()]);
    assert!(
        !registry.dispatch(&event("message", Some(2))).await,
        "禁用插件不该收到事件"
    );
    assert!(!flag.load(Ordering::SeqCst), "禁用插件的钩子不应被执行");
}

/// 群内禁用只影响那个群
#[tokio::test]
async fn group_switch_only_affects_that_group() {
    let gating = Arc::new(Gating::default());
    let registry = registry(gating.clone());
    let plugin = "HookGroupSwitchTestPlugin";
    let group_id = 777_001_i64;
    let flag = Arc::new(AtomicBool::new(false));
    registry.subscribe(plugin, &[EventKind::Message], passes(flag.clone()));
    let mut settings = gating.group_settings();
    settings.insert(
        group_id.to_string(),
        crate::config::arona::GroupSetting {
            disabled_plugins: vec![plugin.to_string()],
            ..Default::default()
        },
    );
    gating.set_group_settings(settings);
    assert!(
        !registry.dispatch(&event("message", Some(group_id))).await,
        "该群禁用了此插件"
    );
    assert!(!flag.load(Ordering::SeqCst), "被禁用的群里不该执行钩子");
    assert!(
        !registry
            .dispatch(&event("message", Some(group_id + 1)))
            .await,
        "别的群仍应放行（返回值是 Pass）"
    );
    assert!(flag.load(Ordering::SeqCst), "别的群的钩子应正常执行");
}

/// 返回 Handled 的钩子要短路：后面的钩子与命令分发都不再执行
#[tokio::test]
async fn handled_flow_short_circuits() {
    let registry = registry(Arc::new(Gating::default()));
    let plugin = "HookHandledTestPlugin";
    let second = Arc::new(AtomicBool::new(false));
    registry.subscribe(
        plugin,
        &[EventKind::Message],
        event_handler(|_ctx: Arc<EventContext>| Box::pin(async { HookFlow::Handled })),
    );
    registry.subscribe(plugin, &[EventKind::Message], passes(second.clone()));
    assert!(
        registry.dispatch(&event("message", Some(3))).await,
        "Handled 应让框架判定事件已被消费"
    );
    assert!(!second.load(Ordering::SeqCst), "短路后的钩子不该再执行");
}

/// 多插件共存时靠优先级定序，而不是靠谁先注册（mirai EventPriority 语义）
#[tokio::test]
async fn priority_orders_listeners_ahead_of_registration() {
    use crate::runtime::priority::ListenerPriority;
    let registry = registry(Arc::new(Gating::default()));
    let plugin = "HookPriorityTestPlugin";
    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let record = |name: &'static str| {
        let order = order.clone();
        event_handler(move |_ctx: Arc<EventContext>| {
            let order = order.clone();
            Box::pin(async move {
                order.lock().unwrap().push(name);
                HookFlow::Pass
            })
        })
    };
    // Normal 先注册，Monitor 后注册：执行顺序仍应是 Monitor 在前
    registry.subscribe_at(
        plugin,
        &[EventKind::Message],
        ListenerPriority::Normal,
        record("normal"),
    );
    registry.subscribe_at(
        plugin,
        &[EventKind::Message],
        ListenerPriority::Monitor,
        record("monitor"),
    );
    registry.subscribe_at(
        plugin,
        &[EventKind::Message],
        ListenerPriority::Low,
        record("low"),
    );
    assert!(!registry.dispatch(&event("message", Some(9))).await);
    assert_eq!(
        *order.lock().unwrap(),
        vec!["monitor", "normal", "low"],
        "执行顺序应按优先级而非注册顺序"
    );
}

/// 一家插件 panic 到达阈值被隔离时，只该跳过它自己剩下的钩子，别家必须照跑。
/// 回归点：这里曾经是 `break`，一家出事把整条事件链上所有插件一起掐了。
#[tokio::test]
async fn quarantining_one_plugin_does_not_silence_the_other() {
    use crate::runtime::priority::ListenerPriority;
    let gating = Arc::new(Gating::default());
    let health = Arc::new(crate::plugin::health::HealthBoard::new(1, gating.clone()));
    let registry = Arc::new(HookRegistry::new(gating.clone(), health));
    let crasher = "HookQuarantineCrasher";
    let bystander = "HookQuarantineBystander";
    let survivor = Arc::new(AtomicBool::new(false));
    let same_plugin_second_hook = Arc::new(AtomicBool::new(false));

    registry.subscribe_at(
        crasher,
        &[EventKind::Message],
        ListenerPriority::Monitor,
        event_handler(|_ctx: Arc<EventContext>| {
            Box::pin(async move {
                panic!("测试用炸弹");
            })
        }),
    );
    registry.subscribe_at(
        crasher,
        &[EventKind::Message],
        ListenerPriority::Normal,
        passes(same_plugin_second_hook.clone()),
    );
    registry.subscribe_at(
        bystander,
        &[EventKind::Message],
        ListenerPriority::Low,
        passes(survivor.clone()),
    );

    assert!(!registry.dispatch(&event("message", Some(11))).await);
    assert!(
        survivor.load(Ordering::SeqCst),
        "被隔离的是出事那一家，别家插件的钩子必须照跑"
    );
    assert!(
        !same_plugin_second_hook.load(Ordering::SeqCst),
        "出事插件在本次事件里剩下的钩子应跳过"
    );
    assert!(!gating.plugin_enabled(crasher), "达阈值应停用该插件");
    assert!(gating.plugin_enabled(bystander), "别家不该被牵连");
}

/// 同一个处理器重复订阅只算一条（热重载漏撤销时的兜底），换处理器才算新增；
/// 每家的订阅条数另有上限，防止无界增长把每条事件都拖慢。
#[tokio::test]
async fn duplicate_subscription_collapses_and_count_is_capped() {
    let registry = registry(Arc::new(Gating::default()));
    let plugin = "HookDedupeTestPlugin";
    let shared = passes(Arc::new(AtomicBool::new(false)));
    registry.subscribe(plugin, &[EventKind::Message], shared.clone());
    registry.subscribe(plugin, &[EventKind::Message], shared.clone());
    assert_eq!(registry.hook_count(plugin), 1, "同一处理器重复登记应被忽略");
    registry.subscribe(
        plugin,
        &[EventKind::Message],
        passes(Arc::new(AtomicBool::new(false))),
    );
    assert_eq!(registry.hook_count(plugin), 2, "不同处理器各算一条");
    for _ in 0..(MAX_HOOKS_PER_PLUGIN + 8) {
        registry.subscribe(
            plugin,
            &[EventKind::Notice],
            passes(Arc::new(AtomicBool::new(false))),
        );
    }
    assert_eq!(
        registry.hook_count(plugin),
        MAX_HOOKS_PER_PLUGIN,
        "超出上限的订阅应被丢弃而不是无限增长"
    );
}

/// 非消息事件也要能投递；未知 post_type 直接忽略
#[tokio::test]
async fn notice_dispatches_and_unknown_post_type_does_not() {
    let registry = registry(Arc::new(Gating::default()));
    let plugin = "HookNoticeTestPlugin";
    let flag = Arc::new(AtomicBool::new(false));
    registry.subscribe(plugin, &[EventKind::Notice], passes(flag.clone()));
    assert!(!registry.dispatch(&event("notice", Some(4))).await);
    assert!(flag.load(Ordering::SeqCst), "notice 应投递给订阅者");
    assert_eq!(registry.unsubscribe(plugin), 1);
    assert!(
        !registry
            .dispatch(&event("unknown_post_type", Some(5)))
            .await,
        "未知 post_type 不该命中任何钩子"
    );
}

/// 事件入口已经解过一遍消息段，`dispatch_parsed` 必须用调用方那份结果，别再解一次
#[tokio::test]
async fn dispatch_parsed_reuses_the_callers_parse() {
    let registry = registry(Arc::new(Gating::default()));
    let plugin = "ParsedReuseTestPlugin";
    let seen = Arc::new(Mutex::new((String::new(), Vec::new())));
    let sink = seen.clone();
    registry.subscribe_where(
        plugin,
        &[BodyFilter::Kind(EventKind::Message)],
        ListenerPriority::Normal,
        event_handler(move |context: Arc<EventContext>| {
            let sink = sink.clone();
            Box::pin(async move {
                *sink.lock().unwrap() = (
                    context.command_text.clone(),
                    context
                        .segments
                        .iter()
                        .map(|segment| format!("{segment:?}"))
                        .collect(),
                );
                HookFlow::Pass
            })
        }),
    );
    // 事件自带的是「早安」，传进去的解析结果是另一个值——钩子看到的必须是后者
    let parsed = protocol::ParsedMessage {
        segments: vec![MessageSegment::Text("入口解出来的那份".into())],
        text: "入口解出来的那份".into(),
        command_text: "/入口解出来的那份".into(),
    };
    assert!(
        !registry
            .dispatch_parsed(&event("message", Some(4)), &parsed)
            .await
    );
    let (command_text, segments) = seen.lock().unwrap().clone();
    assert_eq!(command_text, "/入口解出来的那份");
    assert_eq!(segments.len(), 1);
    assert!(segments[0].contains("入口解出来的那份"), "{segments:?}");
}

/// 群名/名片之外的细节字段从 raw 里取（GUI 与插件都靠这个判断子类型）
#[test]
fn context_reads_raw_detail_fields() {
    let context = EventContext {
        kind: EventKind::Notice,
        event: event("notice", Some(6)),
        body: EventBody::Notice(NoticeKind::GroupIncrease, NoticeInfo::default()),
        text: String::new(),
        command_text: String::new(),
        segments: Vec::new(),
        api: OneBotApi::global(),
    };
    assert_eq!(context.field_str("notice_type"), Some("group_increase"));
    assert_eq!(context.field_str("missing"), None);
    assert_eq!(context.group_id(), Some(6));
    assert_eq!(context.message_id(), Some(7));
    assert_eq!(context.body.kind(), Some(EventKind::Notice));
    assert_eq!(context.body.notice_kind(), Some(NoticeKind::GroupIncrease));
}

/// notice/request 事件带 `group_id` 却没有 `message_type`（v11 只在消息事件里给这个字段），
/// 钩子里 `e.reply(..)` 必须仍然回到那个群 —— 早先这里要求 `is_group()`，
/// 于是进群欢迎语整类通知静默不回话，端到端实测才抓出来。
#[test]
fn notices_without_message_type_still_reply_to_the_group() {
    let increase = context_from(json!({
        "post_type": "notice",
        "notice_type": "group_increase",
        "group_id": 20001,
        "user_id": 100,
    }));
    assert!(!increase.is_group(), "notice 事件本来就不带 message_type");
    assert_eq!(increase.target(), Some(MessageTarget::Group(20001)));

    let invited = context_from(json!({
        "post_type": "request",
        "request_type": "group",
        "sub_type": "invite",
        "group_id": 30002,
        "user_id": 456,
    }));
    assert_eq!(invited.target(), Some(MessageTarget::Group(30002)));

    // 加好友请求只有对方账号：不能顺手回一条私聊，宁可没有目标
    let friend = context_from(json!({
        "post_type": "request",
        "request_type": "friend",
        "user_id": 456,
    }));
    assert_eq!(friend.target(), None);

    // 元事件（心跳、#58 的合成 lifecycle）同样没有可回复对象
    let heartbeat = context_from(json!({
        "post_type": "meta_event",
        "meta_event_type": "heartbeat",
        "group_id": 20001,
    }));
    assert_eq!(heartbeat.target(), None);

    // 消息事件的原有回落顺序不变：群优先，私聊看 user_id
    assert_eq!(
        context_from(json!({
            "post_type": "message",
            "message_type": "group",
            "group_id": 20001,
            "user_id": 100,
            "message": [{ "type": "text", "data": { "text": "早安" } }],
        }))
        .target(),
        Some(MessageTarget::Group(20001))
    );
    assert_eq!(
        context_from(json!({
            "post_type": "message",
            "message_type": "private",
            "user_id": 100,
            "message": [{ "type": "text", "data": { "text": "在吗" } }],
        }))
        .target(),
        Some(MessageTarget::Private(100))
    );
}

/// 从实现端样子的原始 JSON 造一个上下文（kind 由 post_type 决定，与投递时一致）
fn context_from(raw: serde_json::Value) -> EventContext {
    let event = raw_event(raw.clone());
    let kind = EventKind::from_post_type(&event.post_type).expect("post_type 应能认出来");
    let parsed = protocol::ParsedMessage::parse(&event, event.self_id);
    EventContext {
        kind,
        body: EventBody::from_event(&event),
        event,
        text: parsed.text,
        command_text: parsed.command_text,
        segments: parsed.segments,
        api: OneBotApi::global(),
    }
}

/// 用一段原始 JSON 造事件（细节字段全看 raw，正是实现端发来的样子）
fn raw_event(raw: serde_json::Value) -> OneBotEvent {
    match protocol::parse_payload(&raw.to_string()).expect("应能解析成事件") {
        crate::onebot::ParsedPayload::Event(found) => found,
        other => panic!("应为事件：{other:?}"),
    }
}

/// NapCat / LLOneBot 的戳一戳、名片与头衔变更都写成 `notice_type="notify"`，
/// 真正的类型在内层 sub_type/type：只看 notice_type 的话插件只能自己比字符串。
#[test]
fn notify_notices_fall_into_their_real_kind() {
    let cases: [(&str, NoticeKind); 4] = [
        (
            r#""sub_type":"poke","target_id":1,"operator_id":2"#,
            NoticeKind::Poke,
        ),
        (r#""type":"nudge""#, NoticeKind::Nudge),
        (r#""sub_type":"group_card""#, NoticeKind::GroupCardUpdate),
        (r#""sub_type":"honor""#, NoticeKind::GroupTitleUpdate),
    ];
    for (extra, expected) in cases {
        let raw: serde_json::Value = serde_json::from_str(&format!(
            r#"{{"post_type":"notice","notice_type":"notify",{extra}}}"#
        ))
        .unwrap();
        let body = EventBody::from_event(&raw_event(raw));
        assert_eq!(body.notice_kind(), Some(expected), "原始 JSON: {extra}");
    }
    // 认不出的 notify 仍归 Notify，不要瞎猜成别的子类
    let raw: serde_json::Value =
        serde_json::from_str(r#"{"post_type":"notice","notice_type":"notify","sub_type":"gift"}"#)
            .unwrap();
    assert_eq!(
        EventBody::from_event(&raw_event(raw)).notice_kind(),
        Some(NoticeKind::Notify)
    );
}

/// 群邀请与主动申请在 v11 里同为 `request_type="group"`：漏了 sub_type 就会把邀请
/// 当成申请，自动通过申请的插件因此会把机器人被人拉进群这件事放过去。
#[test]
fn invited_group_request_is_not_an_application() {
    let invite = EventBody::from_event(&raw_event(json!({
        "post_type": "request",
        "request_type": "group",
        "sub_type": "invite",
        "group_id": 123,
        "user_id": 456,
        "flag": "flag-1",
    })));
    let (kind, info) = match &invite {
        EventBody::Request(kind, info) => (*kind, info.clone()),
        other => panic!("应为请求事件：{other:?}"),
    };
    assert_eq!(kind, RequestKind::InviteGroup);
    assert_eq!(info.flag.as_deref(), Some("flag-1"), "处理凭据要能直接回传");
    assert_eq!(info.via.as_deref(), Some("invite"));

    let applied = EventBody::from_event(&raw_event(json!({
        "post_type": "request",
        "request_type": "group",
        "sub_type": "add",
        "comment": " 我是来加群的 ",
    })));
    let (kind, info) = match &applied {
        EventBody::Request(kind, info) => (*kind, info.clone()),
        other => panic!("应为请求事件：{other:?}"),
    };
    assert_eq!(kind, RequestKind::AddGroup);
    assert_eq!(
        info.comment.as_deref(),
        Some("我是来加群的"),
        "留言顺手裁掉空白"
    );

    // 实现端没给 sub_type 时退回"申请"，但绝不回到不可达的旧行为
    assert_eq!(
        RequestKind::parse("group"),
        RequestKind::AddGroup,
        "只有 request_type 时按主动申请处理"
    );
}

/// notice 的操作者/时长/动作要落到 EventBody：封禁类插件靠"谁干的"和"多久"分支
#[test]
fn notice_details_reach_the_body() {
    let body = EventBody::from_event(&raw_event(json!({
        "post_type": "notice",
        "notice_type": "group_ban",
        "sub_type": "ban",
        "group_id": 1,
        "user_id": 2,
        "operator_id": 3,
        "duration": 600,
    })));
    let info = match &body {
        EventBody::Notice(kind, info) => {
            assert_eq!(*kind, NoticeKind::GroupBan);
            info.clone()
        }
        other => panic!("应为通知事件：{other:?}"),
    };
    assert_eq!(info.action.as_deref(), Some("ban"));
    assert_eq!(info.operator_id, Some(3));
    assert_eq!(info.duration, Some(600));
    assert_eq!(body.display_name(), "通知:禁言(ban)");

    // 被踢与自行退群靠动作分开订阅
    let kicked = EventBody::from_event(&raw_event(json!({
        "post_type": "notice",
        "notice_type": "group_decrease",
        "sub_type": "kick",
        "user_id": 2,
        "operator_id": 3,
    })));
    assert!(
        BodyFilter::notice(NoticeKind::GroupDecrease, "kick").matches(&kicked),
        "被踢应命中 kick 订阅"
    );
    assert!(
        !BodyFilter::notice(NoticeKind::GroupDecrease, "leave").matches(&kicked),
        "被踢不该命中「自行退群」的订阅"
    );
    assert!(
        BodyFilter::Notice(NoticeKind::GroupDecrease).matches(&kicked),
        "整类订阅仍然命中"
    );
    assert_eq!(
        BodyFilter::notice(NoticeKind::GroupDecrease, "").display_name(),
        "通知:成员退群",
        "空动作就是整类"
    );
}

/// 连接状态的写法：v11 把 lifecycle 的状态写在 `sub_type`，实现端常另写一份 `state`，
/// 两种都得归到 [`MetaInfo::state`]，插件才不必自己比字符串
#[test]
fn lifecycle_state_lands_in_the_body() {
    for key in ["sub_type", "state"] {
        let mut raw = json!({ "post_type": "meta_event", "meta_event_type": "lifecycle" });
        raw[key] = json!("connect");
        let body = EventBody::from_event(&raw_event(raw));
        assert!(
            matches!(
                &body,
                EventBody::Meta(MetaKind::Lifecycle, info)
                    if info.state.as_deref() == Some("connect")
            ),
            "{key} 写法都得归到 MetaInfo::state：{body:?}"
        );
        assert_eq!(body.display_name(), "元事件:生命周期(connect)");
    }

    // 心跳没有状态，别给它编一个出来
    let heartbeat = EventBody::from_event(&raw_event(json!({
        "post_type": "meta_event",
        "meta_event_type": "heartbeat",
        "interval": 5000,
    })));
    assert!(
        matches!(&heartbeat, EventBody::Meta(MetaKind::Heartbeat, info) if info.state.is_none())
    );
}

/// 只订阅"连上了"的钩子不该被掉线叫醒
#[test]
fn meta_state_filter_narrows_the_lifecycle() {
    let connect = EventBody::from_event(&raw_event(json!({
        "post_type": "meta_event", "meta_event_type": "lifecycle", "sub_type": "connect",
    })));
    let disable = EventBody::from_event(&raw_event(json!({
        "post_type": "meta_event", "meta_event_type": "lifecycle", "sub_type": "disable",
    })));
    let on_connect = BodyFilter::meta(MetaKind::Lifecycle, "connect");
    assert!(on_connect.matches(&connect), "connect 应命中");
    assert!(
        !on_connect.matches(&disable),
        "掉线不该叫醒只订阅 connect 的钩子"
    );
    assert!(
        BodyFilter::Meta(MetaKind::Lifecycle).matches(&disable),
        "整族订阅两种状态都收"
    );
    assert_eq!(on_connect.display_name(), "元事件:生命周期(connect)");
    // 空串退化成整族，和 notice() 一个口径
    assert_eq!(
        BodyFilter::meta(MetaKind::Lifecycle, ""),
        BodyFilter::Meta(MetaKind::Lifecycle)
    );
}

/// 私聊的 sub_type 有字符串与数字两种写法，而"临时会话"不算好友消息：
/// mirai 的 `FriendMessageEvent` 与 `TempMessageEvent` 就是这么分开的
#[test]
fn private_sub_type_filter_separates_friends_from_temp_sessions() {
    let private = |sub: serde_json::Value| {
        EventBody::from_event(&raw_event(json!({
            "post_type": "message",
            "message_type": "private",
            "sub_type": sub,
        })))
    };
    let friend = private(json!("friend"));
    let temp = private(json!("group"));

    assert!(BodyFilter::private("friend").matches(&friend));
    assert!(
        !BodyFilter::private("friend").matches(&temp),
        "临时会话不是好友私聊"
    );
    assert!(BodyFilter::private("group").matches(&temp));

    // 沿用 CQ 码的实现端给的是数字，得归到同一档
    assert!(
        BodyFilter::private("friend").matches(&private(json!(0))),
        "0 就是好友"
    );
    assert!(
        BodyFilter::private("1").matches(&temp),
        "订阅写数字也该命中临时会话"
    );
    assert!(
        BodyFilter::PrivateMessage.matches(&temp),
        "整类订阅仍然命中"
    );
    assert_eq!(BodyFilter::private(""), BodyFilter::PrivateMessage);
    assert_eq!(
        BodyFilter::private("friend").display_name(),
        "私聊消息(friend)"
    );

    // 群消息永远不落在私聊档里
    let group = EventBody::from_event(&raw_event(json!({
        "post_type": "message",
        "message_type": "group",
        "sub_type": "normal",
    })));
    assert!(!BodyFilter::private("friend").matches(&group));
}

/// 发送者身份与引用：钩子侧要和命令侧看到同样的信息
#[test]
fn context_reads_sender_and_quote() {
    let raw = raw_event(json!({
        "post_type": "message",
        "message_type": "group",
        "group_id": 1,
        "user_id": 2,
        "sender": { "card": " 小雨 ", "nickname": "小雨的昵称", "role": "admin" },
        "message": [
            { "type": "reply", "data": { "id": 501 } },
            { "type": "text", "data": { "text": "抽卡" } },
        ],
    }));
    let context = EventContext {
        kind: EventKind::Message,
        event: raw,
        body: EventBody::GroupMessage {
            sub_type: Some("normal".into()),
        },
        text: "抽卡".into(),
        command_text: "抽卡".into(),
        segments: vec![
            MessageSegment::Reply(501),
            MessageSegment::Text("抽卡".into()),
        ],
        api: OneBotApi::global(),
    };
    assert_eq!(context.sender_name(), Some("小雨"), "名片优先于昵称");
    assert_eq!(
        context.sender_role(),
        Some(crate::runtime::dispatcher::GroupRole::Admin)
    );
    assert!(context.sender_is_admin());
    assert_eq!(context.quoted(), Some(501));
}

/// 私聊没有 sender 对象时各读取器要给 None，而不是空串或 panic
#[test]
fn context_reads_survive_missing_sender() {
    let raw = raw_event(json!({
        "post_type": "message",
        "message_type": "private",
        "user_id": 2,
        "message": [{ "type": "text", "data": { "text": "在吗" } }],
    }));
    let context = EventContext {
        kind: EventKind::Message,
        event: raw,
        body: EventBody::PrivateMessage { sub_type: None },
        text: "在吗".into(),
        command_text: "在吗".into(),
        segments: Vec::new(),
        api: OneBotApi::global(),
    };
    assert_eq!(context.sender_name(), None);
    assert_eq!(context.sender_role(), None);
    assert!(!context.sender_is_admin());
    assert_eq!(context.quoted(), None);
}

/// 绑了功能开关的钩子要跟着开关一起关：只关掉同名命令、留着钩子在收事件，
/// 面板上显示"功能已关闭"就是假的
#[tokio::test]
async fn feature_switch_silences_the_hooks_bound_to_it() {
    let gating = Arc::new(Gating::default());
    gating.register_feature(
        crate::runtime::config::Feature {
            key: "history",
            name: "聊天记账",
            description: "记录群消息",
        },
        "HookFeaturePlugin",
    );
    let registry = registry(gating.clone());
    let plugin = "HookFeaturePlugin";
    let bound = Arc::new(AtomicBool::new(false));
    let unbound = Arc::new(AtomicBool::new(false));
    registry.subscribe_feature(
        plugin,
        "history",
        &[BodyFilter::GroupMessage],
        ListenerPriority::Normal,
        passes(bound.clone()),
    );
    registry.subscribe(plugin, &[EventKind::Notice], passes(unbound.clone()));
    let group_id = 777_002_i64;
    let mut settings = gating.group_settings();
    settings.insert(
        group_id.to_string(),
        crate::config::arona::GroupSetting {
            disabled_features: vec!["history".to_string()],
            ..Default::default()
        },
    );
    gating.set_group_settings(settings);

    let message = event("message", Some(group_id));
    assert!(!registry.dispatch(&message).await);
    assert!(
        !bound.load(Ordering::SeqCst),
        "该群关掉了 history 功能，绑它的钩子不该再收消息"
    );

    // 没绑开关的钩子不受牵连
    gating.set_group_settings(BTreeMap::new());
    assert!(!registry.dispatch(&event("notice", Some(group_id))).await);
    assert!(
        unbound.load(Ordering::SeqCst),
        "同一插件未绑开关的订阅仍要执行"
    );
}

/// 拼出全部文本段（断言改写结果用）
fn text_of(message: &OutgoingMessage) -> String {
    message
        .segments
        .iter()
        .filter_map(|segment| match segment {
            MessageSegment::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .concat()
}

/// 追加一段文本的出站处理器（用来观察改写与顺序）
fn outbound_append(marker: &'static str) -> Arc<dyn OutboundHandler> {
    outbound_handler(move |context: Arc<OutboundContext>| {
        Box::pin(async move {
            context.rewrite(|message| {
                message
                    .segments
                    .push(MessageSegment::Text(marker.to_string()));
            });
        })
    })
}

fn outbound_cancel() -> Arc<dyn OutboundHandler> {
    outbound_handler(|context: Arc<OutboundContext>| Box::pin(async move { context.cancel() }))
}

/// 出站订阅者按优先级依次改写，任何一家 Cancel 就整条不发；改写结果仍要交回调用方
#[tokio::test]
async fn outbound_hooks_rewrite_in_priority_order_and_can_veto() {
    let registry = registry(Arc::new(Gating::default()));
    let plugin = "HookOutboundPlugin";
    registry.subscribe_outbound(plugin, "", ListenerPriority::High, outbound_append("[高]"));
    registry.subscribe_outbound(plugin, "", ListenerPriority::Low, outbound_append("[低]"));
    let mut message = OutgoingMessage::text("正文");
    assert!(
        registry
            .dispatch_outbound(MessageTarget::Group(21), &mut message)
            .await,
        "没人拦停时应放行"
    );
    assert_eq!(text_of(&message), "正文[高][低]", "改写应按优先级顺序叠加");

    registry.subscribe_outbound(plugin, "", ListenerPriority::Lowest, outbound_cancel());
    let mut vetoed = OutgoingMessage::text("正文");
    assert!(
        !registry
            .dispatch_outbound(MessageTarget::Private(7), &mut vetoed)
            .await,
        "Cancel 应让这条消息发不出去"
    );
    assert_eq!(
        text_of(&vetoed),
        "正文[高][低]",
        "拦停也要把已改写到什么程度告诉调用方（日志/记账要用）"
    );
}

/// 被停用的插件不该还有拦停别人出站消息的权力
#[tokio::test]
async fn disabled_plugin_cannot_touch_outbound() {
    let gating = Arc::new(Gating::default());
    let registry = registry(gating.clone());
    let blocker = "HookOutboundBlocker";
    let editor = "HookOutboundEditor";
    registry.subscribe_outbound(blocker, "", ListenerPriority::Monitor, outbound_cancel());
    registry.subscribe_outbound(
        editor,
        "",
        ListenerPriority::Normal,
        outbound_append("[改]"),
    );
    gating.set_disabled_plugins(vec![blocker.to_string()]);
    let mut message = OutgoingMessage::text("正文");
    assert!(
        registry
            .dispatch_outbound(MessageTarget::Group(22), &mut message)
            .await,
        "被停用插件的出站订阅不该参与"
    );
    assert_eq!(text_of(&message), "正文[改]");
}

/// 一家出站处理器 panic 不能把机器人的话整条吞掉；达阈值只停用出事那家
#[tokio::test]
async fn panicking_outbound_handler_does_not_swallow_the_message() {
    let gating = Arc::new(Gating::default());
    let health = Arc::new(crate::plugin::health::HealthBoard::new(1, gating.clone()));
    let registry = Arc::new(HookRegistry::new(gating.clone(), health));
    let crasher = "HookOutboundCrasher";
    registry.subscribe_outbound(crasher, "", ListenerPriority::Monitor, {
        outbound_handler(|_context: Arc<OutboundContext>| {
            Box::pin(async move {
                panic!("测试用炸弹");
            })
        })
    });
    registry.subscribe_outbound(
        "HookOutboundBystander",
        "",
        ListenerPriority::Normal,
        outbound_append("[后]"),
    );
    let mut message = OutgoingMessage::text("正文");
    assert!(
        registry
            .dispatch_outbound(MessageTarget::Group(23), &mut message)
            .await,
        "一家出事不该让消息消失"
    );
    assert_eq!(text_of(&message), "正文[后]");
    assert!(!gating.plugin_enabled(crasher), "达阈值应停用出事那家");
}

/// 停用插件时入站与出站订阅一起收回（框架回收资源按返回值记日志）
#[tokio::test]
async fn unsubscribe_collects_both_directions() {
    let registry = registry(Arc::new(Gating::default()));
    let plugin = "HookOutboundRevokePlugin";
    registry.subscribe(
        plugin,
        &[EventKind::Message],
        passes(Arc::new(AtomicBool::new(false))),
    );
    registry.subscribe_outbound(plugin, "", ListenerPriority::Normal, outbound_append("[x]"));
    assert_eq!(registry.hook_count(plugin), 2, "出站订阅也要计入");
    assert_eq!(registry.unsubscribe(plugin), 2, "两个方向一起收回");
    assert_eq!(registry.hook_count(plugin), 0);
}
