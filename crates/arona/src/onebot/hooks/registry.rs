use super::{
    BodyFilter, EventBody, EventContext, EventHandler, EventKind, Hook, HookFlow, HookInfo,
    HookRegistry, ListenerPriority, MAX_HOOKS_PER_PLUGIN, OutboundContext, OutboundHandler,
    OutboundHook,
};
use crate::framework::Framework;
use crate::onebot::api::OneBotApi;
use crate::onebot::model::OneBotEvent;
use crate::onebot::protocol;
use crate::runtime::config::Gating;
use crate::runtime::message::{MessageTarget, OutgoingMessage};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock, Weak};

impl HookRegistry {
    pub(crate) fn new(
        gating: Arc<Gating>,
        health: Arc<crate::plugin::health::HealthBoard>,
    ) -> HookRegistry {
        HookRegistry {
            hooks: RwLock::new(Vec::new()),
            outbound: RwLock::new(Vec::new()),
            seq: AtomicU64::new(0),
            gating,
            health,
            framework: OnceLock::new(),
        }
    }

    pub(crate) fn attach(&self, framework: &Arc<Framework>) {
        let _ = self.framework.set(Arc::downgrade(framework));
    }

    /// 所属实例；没回填过（例如手工构造的 `HookRegistry`）时退回进程默认实例
    fn host(&self) -> Arc<Framework> {
        self.framework
            .get()
            .and_then(Weak::upgrade)
            .unwrap_or_else(Framework::global_arc)
    }

    /// 带优先级的订阅：先按 [`ListenerPriority`]（Monitor -> High -> Normal -> Low -> Lowest），
    /// 同优先级按注册顺序。多个插件共存时靠它决定谁先看事件、谁能短路谁。
    pub fn subscribe_at(
        &self,
        plugin: &str,
        kinds: &[EventKind],
        priority: ListenerPriority,
        handler: Arc<dyn EventHandler>,
    ) {
        self.subscribe_where(
            plugin,
            &kinds
                .iter()
                .copied()
                .map(BodyFilter::Kind)
                .collect::<Vec<_>>(),
            priority,
            handler,
        );
    }

    /// 订阅事件（`kinds` 为空表示全部类型），默认 [`ListenerPriority::Normal`]。
    pub fn subscribe(&self, plugin: &str, kinds: &[EventKind], handler: Arc<dyn EventHandler>) {
        self.subscribe_at(plugin, kinds, ListenerPriority::default(), handler);
    }

    /// 按**事件子类**订阅（mirai 的 `GroupMessageEvent`/`NudgeEvent` 这一族）：
    /// `&[BodyFilter::Notice(NoticeKind::GroupIncrease)]` 就只在有人进群时被叫到，
    /// 框架过滤，插件不必自己从 raw 里比字符串。不绑功能开关，见 [`subscribe_feature`]。
    ///
    /// [`subscribe_feature`]: HookRegistry::subscribe_feature
    pub fn subscribe_where(
        &self,
        plugin: &str,
        filters: &[BodyFilter],
        priority: ListenerPriority,
        handler: Arc<dyn EventHandler>,
    ) {
        self.subscribe_feature(plugin, "", filters, priority, handler);
    }

    /// 按子类订阅，并绑到本插件的某个分群功能开关上：那个开关在群里被关掉时，
    /// 这条钩子在该群就不投递（命令侧早就有这个门，钩子侧以前只查插件启停，
    /// 于是"关掉抽卡"只关掉了 `/抽卡`，还留着一条在监听所有消息的统计钩子）。
    ///
    /// 同一个处理器重复登记会被忽略（多半是热重载漏了撤销），每家插件的订阅数量另有上限：
    /// 钩子表是逐条 append 的，不设限的话一次泄漏就永久拖慢每一条事件。
    pub fn subscribe_feature(
        &self,
        plugin: &str,
        feature: &'static str,
        filters: &[BodyFilter],
        priority: ListenerPriority,
        handler: Arc<dyn EventHandler>,
    ) {
        let mut guard = self.hooks.write().unwrap();
        if guard
            .iter()
            .any(|hook| hook.plugin == plugin && Arc::ptr_eq(&hook.handler, &handler))
        {
            crate::runtime::log::warning(format!(
                "插件 {plugin} 重复订阅同一事件处理器（{} 档），本次忽略",
                priority.display_name()
            ));
            return;
        }
        let owned = guard.iter().filter(|hook| hook.plugin == plugin).count();
        if owned >= MAX_HOOKS_PER_PLUGIN {
            crate::runtime::log::error(format!(
                "插件 {plugin} 的事件订阅已达上限 {MAX_HOOKS_PER_PLUGIN}，本次丢弃——请检查是否重复装配未撤销"
            ));
            return;
        }
        guard.push(Hook {
            plugin: plugin.to_string(),
            filters: filters.to_vec(),
            feature,
            priority,
            handler,
            seq: self.seq.fetch_add(1, Ordering::SeqCst),
        });
    }

    /// 订阅**出站**消息（机器人要说出去的话，mirai 的 `MessagePreSendEvent`）：
    /// 每条消息在发给实现端之前先过一遍订阅者，可改写可拦停。
    /// 去重与每家的条数上限和入站订阅同一套规则。
    pub fn subscribe_outbound(
        &self,
        plugin: &str,
        feature: &'static str,
        priority: ListenerPriority,
        handler: Arc<dyn OutboundHandler>,
    ) {
        let mut guard = self.outbound.write().unwrap();
        if guard
            .iter()
            .any(|hook| hook.plugin == plugin && Arc::ptr_eq(&hook.handler, &handler))
        {
            crate::runtime::log::warning(format!(
                "插件 {plugin} 重复订阅同一出站处理器（{} 档），本次忽略",
                priority.display_name()
            ));
            return;
        }
        let owned = guard.iter().filter(|hook| hook.plugin == plugin).count();
        if owned >= MAX_HOOKS_PER_PLUGIN {
            crate::runtime::log::error(format!(
                "插件 {plugin} 的出站订阅已达上限 {MAX_HOOKS_PER_PLUGIN}，本次丢弃——请检查是否重复装配未撤销"
            ));
            return;
        }
        guard.push(OutboundHook {
            plugin: plugin.to_string(),
            feature,
            priority,
            handler,
            seq: self.seq.fetch_add(1, Ordering::SeqCst),
        });
    }

    /// 当前全部订阅的摘要（调试接口 / 诊断用）。
    ///
    /// 只读，且**不参与 ABI**：它返回的是新建的值类型（[`HookInfo`]），
    /// 不是表里的条目本身——所以插件拿着它随便改都不会动到注册表。
    pub fn describe(&self) -> Vec<HookInfo> {
        let mut out = Vec::new();
        if let Ok(hooks) = self.hooks.read() {
            for hook in hooks.iter() {
                out.push(HookInfo {
                    plugin: hook.plugin.clone(),
                    feature: hook.feature,
                    priority: hook.priority,
                    filters: if hook.filters.is_empty() {
                        vec!["All".to_string()]
                    } else {
                        hook.filters.iter().map(BodyFilter::display_name).collect()
                    },
                    outbound: false,
                });
            }
        }
        if let Ok(outbound) = self.outbound.read() {
            for hook in outbound.iter() {
                out.push(HookInfo {
                    plugin: hook.plugin.clone(),
                    feature: hook.feature,
                    priority: hook.priority,
                    // 出站钩子不看事件体，它看的是要发出去的消息
                    filters: vec!["Outbound".to_string()],
                    outbound: true,
                });
            }
        }
        out
    }

    /// 某个插件一共订了多少条（入站 + 出站）。调试快照按插件汇总时用它。
    pub fn count_of_plugin(&self, plugin: &str) -> usize {
        let inbound = self
            .hooks
            .read()
            .map(|hooks| hooks.iter().filter(|hook| hook.plugin == plugin).count())
            .unwrap_or(0);
        let outbound = self
            .outbound
            .read()
            .map(|hooks| hooks.iter().filter(|hook| hook.plugin == plugin).count())
            .unwrap_or(0);
        inbound + outbound
    }

    /// 注销某个插件的全部钩子（入站 + 出站），返回收回的订阅数（框架停用插件时统一回收）
    pub fn unsubscribe(&self, plugin: &str) -> usize {
        let mut hooks = self.hooks.write().unwrap();
        let before = hooks.len();
        hooks.retain(|hook| hook.plugin != plugin);
        let mut outbound = self.outbound.write().unwrap();
        let before_out = outbound.len();
        outbound.retain(|hook| hook.plugin != plugin);
        (before - hooks.len()) + (before_out - outbound.len())
    }

    /// 已订阅的钩子数（入站 + 出站，GUI「插件管理」页展示）
    pub fn hook_count(&self, plugin: &str) -> usize {
        self.hooks
            .read()
            .unwrap()
            .iter()
            .filter(|hook| hook.plugin == plugin)
            .count()
            + self
                .outbound
                .read()
                .unwrap()
                .iter()
                .filter(|hook| hook.plugin == plugin)
                .count()
    }

    /// 全部钩子的订阅概览：(插件名, 订阅范围展示名)
    pub fn subscriptions(&self) -> Vec<(String, Vec<String>)> {
        let mut result: Vec<(String, Vec<String>)> = Vec::new();
        let mut record = |plugin: &str, scopes: Vec<String>| match result
            .iter_mut()
            .find(|(name, _)| *name == plugin)
        {
            Some((_, existing)) => {
                for scope in scopes {
                    if !existing.contains(&scope) {
                        existing.push(scope);
                    }
                }
            }
            None => result.push((plugin.to_string(), scopes)),
        };
        for hook in self.hooks.read().unwrap().iter() {
            let scopes: Vec<String> = if hook.filters.is_empty() {
                vec![BodyFilter::All.display_name()]
            } else {
                hook.filters.iter().map(BodyFilter::display_name).collect()
            };
            record(&hook.plugin, scopes);
        }
        for hook in self.outbound.read().unwrap().iter() {
            record(&hook.plugin, vec!["出站消息".to_string()]);
        }
        result
    }

    /// 该插件此刻是否允许收事件（框架门控，见模块注释）：插件全局/群内启停，
    /// 外加这条钩子自己绑的功能开关（`feature` 为空时不看）
    fn gate_open(&self, plugin: &str, group_id: Option<i64>, feature: &str) -> bool {
        self.gating.plugin_enabled(plugin)
            && self.gating.plugin_enabled_in_group(plugin, group_id)
            && self.gating.feature_enabled(group_id, feature)
    }

    /// 把事件投给订阅者；返回 true 表示已被插件消费（消息事件不再走命令分发）
    pub async fn dispatch(&self, event: &OneBotEvent) -> bool {
        let Some((kind, body, hooks)) = self.matching_hooks(event) else {
            return false;
        };
        let self_id = if event.self_id != 0 {
            event.self_id
        } else {
            self.gating.bot_id()
        };
        let parsed = protocol::ParsedMessage::parse(event, self_id);
        self.invoke(kind, body, hooks, event, &parsed).await
    }

    /// 同上，但消息段由调用方**预先解析**好了。
    ///
    /// 事件入口本来就要取命令文本与引用编号（同一条消息解两三遍段是白付的钱），
    /// `business::on_event` 走这条；`EventContext` 里的 `text`/`command_text`/`segments`
    /// 因此和分发给命令的那份完全一致。
    pub async fn dispatch_parsed(
        &self,
        event: &OneBotEvent,
        parsed: &protocol::ParsedMessage,
    ) -> bool {
        let Some((kind, body, hooks)) = self.matching_hooks(event) else {
            return false;
        };
        self.invoke(kind, body, hooks, event, parsed).await
    }

    /// 命中本次事件的订阅者（已按优先级排好）；没有可跑的钩子时 `None`
    fn matching_hooks(&self, event: &OneBotEvent) -> Option<(EventKind, EventBody, Vec<Hook>)> {
        let body = EventBody::from_event(event);
        let kind = body
            .kind()
            .or_else(|| EventKind::from_post_type(&event.post_type))?;
        // 先把要跑的钩子取出来再执行：钩子里很可能回头 subscribe/unsubscribe，
        // 持着读锁回调会自死锁。
        let hooks = {
            let guard = self.hooks.read().unwrap();
            let mut hooks: Vec<Hook> = guard
                .iter()
                .filter(|hook| hook.filters.is_empty() || hook_wants(&hook.filters, &body))
                .filter(|hook| self.gate_open(&hook.plugin, event.group_id, hook.feature))
                .cloned()
                .collect();
            hooks.sort_by_key(|hook| (hook.priority.order(), hook.seq));
            hooks
        };
        (!hooks.is_empty()).then_some((kind, body, hooks))
    }

    async fn invoke(
        &self,
        kind: EventKind,
        body: EventBody,
        hooks: Vec<Hook>,
        event: &OneBotEvent,
        parsed: &protocol::ParsedMessage,
    ) -> bool {
        let context = Arc::new(EventContext {
            kind,
            text: parsed.text.clone(),
            command_text: parsed.command_text.clone(),
            segments: parsed.segments.clone(),
            body,
            event: event.clone(),
            api: OneBotApi::of(&self.host()),
        });
        // 本次分发内已被隔离停用的插件：它们剩下的钩子直接跳过，但别家照跑
        let action = format!("事件 {}", context.body.display_name());
        let mut quarantined: Vec<String> = Vec::new();
        for hook in hooks {
            if quarantined.iter().any(|p| p == &hook.plugin) {
                continue;
            } // 一次 panic 只废掉这一个处理器（mirai 的 broadcastAndDumpInterceptedExceptions）
            let flow = crate::plugin::health::guarded(
                &hook.plugin,
                &action,
                hook.handler.handle(context.clone()),
            )
            .await;
            match flow {
                Some(HookFlow::Handled) => {
                    self.health.record_success(&hook.plugin);
                    return true;
                }
                Some(HookFlow::Pass) => self.health.record_success(&hook.plugin),
                None => {
                    if self.health.record_panic(&hook.plugin, "事件处理器") {
                        // 该插件已被隔离停用：本次事件里它剩下的钩子不必再问。
                        // 只跳过这一家，别家插件的钩子必须照跑（这里曾经是 break）。
                        quarantined.push(hook.plugin.clone());
                    }
                }
            }
        }
        false
    }

    /// 消息发给实现端**之前**过一遍出站订阅者（mirai 的 `MessagePreSendEvent`）：
    /// 返回 true 表示可以发（`message` 里是改写后的内容），false 表示被某家插件拦停。
    ///
    /// 门控与入站一致：插件在该群被停用、或订阅绑的功能开关被关掉时，它的出站处理不参与。
    /// 处理器 panic 按"放行"处理并记账——不能因为一家出事就把机器人的话全掐了。
    pub async fn dispatch_outbound(
        &self,
        target: MessageTarget,
        message: &mut OutgoingMessage,
    ) -> bool {
        // 临时会话算在"来源群"的门控下：那是插件被授权的那个群，裸私聊才没有群号
        let group_id = target.group();
        let hooks: Vec<OutboundHook> = {
            let guard = self.outbound.read().unwrap();
            let mut hooks: Vec<OutboundHook> = guard
                .iter()
                .filter(|hook| self.gate_open(&hook.plugin, group_id, hook.feature))
                .cloned()
                .collect();
            hooks.sort_by_key(|hook| (hook.priority.order(), hook.seq));
            hooks
        };
        if hooks.is_empty() {
            return true;
        }
        let context = Arc::new(OutboundContext::new(target, message.clone()));
        let mut quarantined: Vec<String> = Vec::new();
        for hook in hooks {
            if quarantined.iter().any(|p| p == &hook.plugin) {
                continue;
            }
            let outcome = crate::plugin::health::guarded(
                &hook.plugin,
                "出站",
                hook.handler.handle(context.clone()),
            )
            .await;
            match outcome {
                Some(()) => self.health.record_success(&hook.plugin),
                None => {
                    if self.health.record_panic(&hook.plugin, "出站处理器") {
                        quarantined.push(hook.plugin.clone());
                    }
                }
            }
            // 已经被拦停就不必再问后面的订阅者，同时把"是谁拦的"留在日志里
            if context.is_cancelled() {
                crate::runtime::log::info(format!(
                    "插件 {} 拦下了一条发往 {target:?} 的消息",
                    hook.plugin
                ));
                break;
            }
        }
        *message = context.message();
        !context.is_cancelled()
    }
}

/// 订阅过滤器是否命中（`filters` 为空由调用方按"全收"处理）
fn hook_wants(filters: &[BodyFilter], body: &EventBody) -> bool {
    filters.iter().any(|filter| filter.matches(body))
}
