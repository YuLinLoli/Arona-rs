//! 轻量定时任务（对应原版 quartz/QuartzProvider + StandaloneTaskCommand 需要的能力）
//!
//! 原版基于 Quartz 支持完整 cron；独立模式只用到了三种形态：
//! 每天固定小时、固定间隔循环（首次立即执行）、单次延时/定时。这里用 tokio 实现同等语义，
//! 任务以名称注册，支持列出、手动触发、暂停/恢复与删除。

use crate::plugin::health::HealthBoard;
use chrono::{DateTime, Local, Timelike};
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock, Weak};
use std::time::Duration;

pub type JobFn = Arc<dyn Fn() + Send + Sync + 'static>;

/// 单次任务执行超过这么多秒，就判定为「卡住」：通报 `managers` 并停用该插件。
///
/// 3 分钟是用户 2026-10-12 定的。它比一轮正常检测（抓图、绘图、发若干条消息）宽，
/// 又远小于"卡到把线程白占十分钟"。想关掉把 `framework.slow_job_secs` 配成 0。
pub(crate) const SLOW_JOB_LIMIT_SECS: u64 = 180;

/// 全局递增的触发序号，每次 [`TaskEntry::begin_fire`] 取一个。
static FIRE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 看门狗线程的轮询步长：阈值最迟晚这么久才被兑现，对 180 秒这一档可以忽略。
const WATCH_TICK_SECS: u64 = 1;

/// 正在执行的那一次：任务名 → 到点该动用的处置凭据。
///
/// 特意做成旁路表而不是塞进 `TaskEntry`：那个结构体的布局历史上被插件 dll 按编译期偏移
/// 直接读过（见 [`TaskEntry::is_finished`] 上面那段注释），加字段就得重做旧 dll 的兼容性实测。
/// 它也不是插件可见的宿主状态——插件读不到、也不需要读这张表。
#[derive(Clone)]
struct FireRecord {
    /// 本次触发的序号。同名任务的下一次触发会盖掉这条记录，`end_fire` 据此认出
    /// 表里躺着的是不是自己那一次——别把别人的（或看门狗已经收走的那次）当成自己的摘掉。
    seq: u64,
    deadline: std::time::Instant,
    group: String,
    detail: String,
    board: Arc<HealthBoard>,
}

fn in_flight() -> &'static std::sync::Mutex<std::collections::HashMap<String, FireRecord>> {
    static TABLE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, FireRecord>>,
    > = std::sync::OnceLock::new();
    TABLE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 扫一遍表：拖过 deadline 的那些停用、通报，并从表里收掉。
fn sweep_in_flight() {
    let now = std::time::Instant::now();
    let overdue = {
        let mut table = in_flight().lock().unwrap();
        let mut hits = Vec::new();
        table.retain(|_, record| {
            if record.deadline <= now {
                hits.push(record.clone());
                false
            } else {
                true
            }
        });
        hits
    };
    // 处置在锁外做：isolate 要拿门控与注册表的锁，绝不能一边持着这张表一边去
    for record in overdue {
        record
            .board
            .isolate_and_report(&record.group, "定时任务执行超时", record.detail);
    }
}

/// 看门狗线程只起一次。
///
/// 计时**不能挂在 tokio 上**：任务体是同步跑的，它卡住一个 worker 线程时同一个 runtime 上的
/// 定时器一起被拖住——实测 1 秒的阈值要 2.2 秒才醒。而"卡住 worker"正是这条看门狗要看护的
/// 那种故障，拿被拖住的表去量它，等于在最该动手的那一刻闭眼。
fn spawn_watcher_once() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let started = std::thread::Builder::new()
            .name("arona-job-watchdog".to_string())
            .spawn(|| {
                loop {
                    std::thread::sleep(Duration::from_secs(WATCH_TICK_SECS));
                    sweep_in_flight();
                }
            });
        if let Err(err) = started {
            crate::runtime::log::warning(format!(
                "定时任务看门狗线程没起来：{err}——单次执行超时之后不会再有通报与停用"
            ));
        }
    });
}

/// 这条任务类型的可读描述，进通报正文。
fn kind_label(kind: &TaskKind) -> String {
    match kind {
        TaskKind::Daily { hour } => format!("每天 {hour:02} 点"),
        TaskKind::Repeat { interval_secs } => format!("每 {interval_secs} 秒"),
        TaskKind::SingleAt { ts_ms } => {
            let at = chrono::DateTime::from_timestamp_millis(*ts_ms)
                .map(|moment| {
                    moment
                        .with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M:%S")
                        .to_string()
                })
                .unwrap_or_else(|| format!("{ts_ms}"));
            format!("单次，排在 {at}")
        }
    }
}

/// 超时通报的正文：插件名 / 任务详情 / 内容 / 失败原因 四项各占一行。
///
/// 单独做成纯函数，是为了能用单测钉住"四项齐全"——这是运维唯一的现场证据，
/// 缺一项就得让人去翻日志猜是哪家插件、哪条任务。
///
/// 归属为空的条目是**框架自己的维护任务**（见 `runtime::purge::schedule` 那个空 owner），
/// 那里没有插件可停，所以最后一行不能照抄"已停用  的命令与事件订阅"——那是句谎话，
/// 而且空格加空插件名看起来像配置坏了。
fn slow_job_report(
    name: &str,
    plugin: &str,
    kind: &TaskKind,
    limit: std::time::Duration,
) -> String {
    let owner = if plugin.is_empty() {
        "（框架自身的维护任务）"
    } else {
        plugin
    };
    let headline = if plugin.is_empty() {
        "【Arona】定时任务执行超时（框架自身的维护任务，没有插件可停）"
    } else {
        "【Arona】定时任务执行超时，已停用该插件"
    };
    let action = if plugin.is_empty() {
        "任务体阻塞或没在时限内结束；它占着的那个线程要等宿主重启才回收"
    } else {
        "任务体阻塞或没在时限内结束；已停用该插件的命令与事件订阅，它占着的那个线程要等宿主重启才回收"
    };
    format!(
        "{headline}\n插件：{owner}\n任务：{name}（{}）\n内容：单次执行满 {} 秒仍未返回，超过 arona.yml 里 framework.slow_job_secs 这一档\n失败原因：{action}",
        kind_label(kind),
        limit.as_secs()
    )
}

#[derive(Clone)]
enum TaskKind {
    /// 每天 hour(0-23) 触发一次
    Daily { hour: u32 },
    /// 每 interval_secs 触发一次（首次立即执行）
    Repeat { interval_secs: u64 },
    /// 单次：在指定毫秒时间戳触发
    SingleAt { ts_ms: i64 },
}

pub struct TaskInfo {
    pub name: String,
    pub group: String,
    pub next_fire_ms: Option<i64>,
    pub last_fire_ms: Option<i64>,
}

/// 调度循环分段睡的步长：取消标志最多隔这么久就看得见。
/// 任务数量是「几个到几十」这个量级，每秒醒一次的开销可以忽略。
const CANCEL_POLL_MS: i64 = 1000;

struct TaskEntry {
    name: String,
    group: String,
    kind: TaskKind,
    run: JobFn,
    /// 这条任务是插件递过来的（见 [`PluginGuard`]）：宿主只握着不透明句柄，摘掉这一格时
    /// 由它把插件那个 `Box<JobFn>` 还给插件那一侧。框架自己排的任务是 None。
    ///
    /// 没有哪行代码读它——它的用处就是**被 drop 的那一刻**，所以别让编译器把它当死字段删掉。
    #[allow(dead_code)]
    plugin: Option<PluginGuard>,
    /// 归属插件的健康度记账（拿不到框架实例时为 None，只吞 panic 不停用）
    health: Option<Arc<HealthBoard>>,
    paused: AtomicBool,
    /// 取消标志。调度循环按 [`CANCEL_POLL_MS`] 分段睡，所以这个标志最多一秒就看得见，
    /// 不必等睡完这一觉（Daily 是最长 24 小时）——这期间这条任务连同 `run` 闭包（里面挂着
    /// 插件那一轮的上下文）一直占着内存，反复热重载就是照着这条攒出来的。
    canceled: AtomicBool,
    last_fire: RwLock<Option<i64>>,
    next_fire: RwLock<Option<i64>>,
}

/// 插件递过来的那次回调：宿主不解引用 `user`，只在到点时把它原样交回插件编译的 `run`。
#[derive(Clone, Copy)]
struct PluginThunk {
    user: *mut std::ffi::c_void,
    /// 返回 false 表示插件那一侧的处理器炸了（`extern "C"` 不让 panic 穿出去，见 `relay_run`）
    run: extern "C" fn(*mut std::ffi::c_void) -> bool,
}

unsafe impl Send for PluginThunk {}
unsafe impl Sync for PluginThunk {}

impl PluginThunk {
    /// 到点把控制权交回插件那一侧。
    ///
    /// 特意做成一个方法而不是在闭包里写 `call.run`/`call.user`：Rust 2021 的闭包按字段精确
    /// 捕获，直接点字段捕获的就是那个 `*mut c_void` 本身，`Sync`/`Send` 立刻不满足——
    /// 而我给 `PluginThunk` 写的那两行 unsafe impl 也就白写了。
    fn fire(&self) -> bool {
        (self.run)(self.user)
    }
}

/// [`PluginThunk`] 的所有权凭证：`Drop` 里把插件那个 `Box<JobFn>` 还回去。
///
/// 为什么必须确定性地放：这个 Box 是**插件的内存**，闭包里通常握着它那一轮的上下文
/// （`PluginContext`、配置句柄、上一轮的缓存）。宿主这边只要还留着条目，插件那头停用之后
/// 这些东西就一样都收不回去——正是这一轮刚修掉的那类滞留，只是换了个持有人。
///
/// 反过来，回调本身是安全的：装载器 `std::mem::forget` 掉了 `Library` 句柄，模块随进程常驻
/// （见 `plugin::dynamic::instantiate` 的注释「虚表与代码段随模块常驻」），所以 `dispose`
/// 指向的那段代码在宿主还留着条目的任何时候都还在。热重载也只是再映射一次，不会卸载。
struct PluginGuard {
    user: *mut std::ffi::c_void,
    dispose: extern "C" fn(*mut std::ffi::c_void),
}

unsafe impl Send for PluginGuard {}
unsafe impl Sync for PluginGuard {}

impl Drop for PluginGuard {
    fn drop(&mut self) {
        (self.dispose)(self.user);
    }
}

impl TaskEntry {
    /// 这条任务是否已经跑到头了：单次/延时任务不再有下一次。
    ///
    /// 表是按任务名长的，而延时任务的名字通常带着消息号，于是**每排一次就在表里留下一个
    /// `TaskEntry`**，连它 `run` 闭包里握着的东西一起不退——长跑几天就是几百 MB 的那个形状。
    /// 判完由 `Scheduler::register_with` 那次写锁顺手清扫，条目自己不动表。
    ///
    /// 为什么不叫任务自己从表里摘掉：那要么给 `TaskEntry` 加一个指回表的字段，要么把表包进
    /// `Arc`——两者都改了插件 dll 会直接读的结构体布局。dll 里编译着框架同一份源码的**另一份**
    /// 副本，它按自己编译期的偏移读写这两个结构；布局一错，旧 dll 排的任务在新宿主里就全落空，
    /// 而握手照样放行（实测：旧 dll + 改过布局的宿主 → 装载成功、插件启动、零条代发）。
    fn is_finished(&self) -> bool {
        matches!(self.kind, TaskKind::SingleAt { .. }) && self.next_fire.read().unwrap().is_none()
    }

    /// 取消这条任务：置标志，正在分段睡的那条循环下一格就看见。
    fn cancel(&self) {
        self.canceled.store(true, Ordering::SeqCst);
    }

    /// 开始一次执行：把「到点该动用谁的哪份说明」登记进旁路表，交给看门狗线程去量。
    /// 返回的序号交给 [`TaskEntry::end_fire`] 收尾。
    ///
    /// 计时必须握在任务体外部的线程上：如果等 JobFn 返回之后再测耗时，那真卡死的那一次
    /// 永远测不到；而挂在 tokio 定时器上，任务体卡住 worker 时连定时器一起被拖住（实测
    /// 1 秒阈值 2.2 秒才醒），正是它要看护的那种故障让自己闭眼。见 [`spawn_watcher_once`]。
    ///
    /// 局限要说清：超时后能做的是停用该插件（不再排它、摘掉它的路由），**没法中断已经在跑的那一次**，
    /// 它占着的那个 worker 线程要等宿主重启才回来。所以这条是"止损 + 报信"，不是"抢救"。
    fn begin_fire(&self) -> u64 {
        let seq = FIRE_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        let Some(health) = &self.health else {
            return seq;
        };
        let limit = health.slow_job_limit();
        if limit.as_secs() == 0 {
            return seq;
        }
        in_flight().lock().unwrap().insert(
            self.name.clone(),
            FireRecord {
                seq,
                deadline: std::time::Instant::now() + limit,
                group: self.group.clone(),
                detail: slow_job_report(&self.name, &self.group, &self.kind, limit),
                board: health.clone(),
            },
        );
        spawn_watcher_once();
        seq
    }

    /// 这一次执行返回了。
    ///
    /// 没超时就摘掉登记，看门狗线程下一拍看见表里没这条自然不动手。**超了时才回来的那一次照样报**：
    /// 那条线程按 [`WATCH_TICK_SECS`] 一拍一扫，任务恰好落在两拍之间返回的话，光靠扫描会把已经
    /// 发生过的超时漏掉——它确实占着那一格线程超过了阈值，事后回来了不改变这件事。
    fn end_fire(&self, seq: u64) {
        let mut table = in_flight().lock().unwrap();
        let Some(record) = table.get(&self.name) else {
            return;
        };
        if record.seq != seq {
            // 已经不是这一次触发的登记（同名任务重排过，或看门狗已经收走），别拿别人的记录动手
            return;
        }
        if record.deadline > std::time::Instant::now() {
            table.remove(&self.name);
            return;
        }
        let record = table.remove(&self.name).expect("刚在这张表里查到那一格");
        // 处置要在锁外做：isolate 拿的是门控与注册表的锁
        drop(table);
        record
            .board
            .isolate_and_report(&record.group, "定时任务执行超时", record.detail);
    }

    /// 跑一次任务体，返回是否发生了 panic。
    ///
    /// 不吞的话异常会顺着循环把整个 tokio 任务打死，而表里还留着一条
    /// 看起来正常、永远不会再触发的僵尸任务。
    fn invoke(&self) -> bool {
        let seq = self.begin_fire();
        // 任务体属于插件：它打的日志挂 `[插件名:定时 任务名]`，不混进 [Arona]
        let source = crate::plugin::log_source(&self.group, &format!("定时 {}", self.name));
        let outcome = crate::runtime::log::with_source(&source, || {
            std::panic::catch_unwind(AssertUnwindSafe(|| (self.run)()))
        });
        self.end_fire(seq);
        if outcome.is_ok() {
            if let Some(health) = &self.health {
                health.record_success(&self.group);
            }
            return false;
        }
        crate::runtime::log::error(format!(
            "定时任务「{}」的处理器 panic，本次已跳过并继续按表调度",
            self.name
        ));
        if let Some(health) = &self.health {
            // group 就是归属插件 id：连续 panic 到阈值同样隔离停用
            health.record_panic(&self.group, "定时任务");
        }
        true
    }

    fn schedule_cycle(self: &Arc<Self>) {
        let entry = self.clone();
        let name = self.name.clone();
        // 重新装配插件时当前线程可能没有插件的 Tokio 上下文，统一用宿主登记的句柄投递。
        if crate::runtime::reactor::spawn(async move {
            loop {
                let now_ms = chrono::Utc::now().timestamp_millis();
                let Some(delay_ms) = entry.delay_until_next(now_ms) else {
                    // 单次任务到点却没有下一次：标成「不再有下一次」，条目等下一次排期时清扫
                    *entry.next_fire.write().unwrap() = None;
                    return;
                };
                // 分段睡：一觉睡到点的话（Daily 是最长 24 小时），被取消的任务在这期间不会醒。
                // 剩余量每段都按挂钟重算，而不是把请求的步长从预算里扣掉：唤醒总要比排定晚那么
                // 几毫秒（本机 180 段实测偏 1727 ms，每段约 9.6 ms，见测试
                // a_long_sleep_does_not_accumulate_wake_latency），
                // 扣步长等于把这点晚量按段数累进迟到时间——Daily 睡到次日整点是 86400 段，
                // 一晚上就能攒出十几分钟，8:00 的推送 8:09 才动身就是这么来的。
                // 重算之后每段只是「晚几毫秒才看一眼钟」，一次触发的迟到上界是一段唤醒量。
                let due_ms = now_ms + delay_ms;
                let mut remain = delay_ms;
                while remain > 0 {
                    let step = remain.min(CANCEL_POLL_MS);
                    tokio::time::sleep(Duration::from_millis(step as u64)).await;
                    if entry.canceled.load(Ordering::SeqCst) {
                        return;
                    }
                    remain = due_ms - chrono::Utc::now().timestamp_millis();
                }
                if entry.canceled.load(Ordering::SeqCst) {
                    return;
                }
                if entry.paused.load(Ordering::SeqCst) {
                    // 暂停时保持等待，直到恢复或下一轮
                    tokio::time::sleep(Duration::from_millis(1000)).await;
                    continue;
                }
                let fired_at = chrono::Utc::now().timestamp_millis();
                {
                    let mut last = entry.last_fire.write().unwrap();
                    *last = Some(fired_at);
                }
                entry.invoke();
                let after = chrono::Utc::now().timestamp_millis();
                let mut guard = entry.next_fire.write().unwrap();
                *guard = entry.compute_next_after(after);
                if guard.is_none() {
                    // 单次任务已经触发完：标成「不再有下一次」，条目等下一次排期时清扫
                    return;
                }
            }
        })
        .is_none()
        {
            crate::runtime::log::warning(format!(
                "定时任务「{name}」未能启动：tokio 运行时还没就绪"
            ));
        }
    }

    /// 返回距下一次触发需要等待的毫秒数
    fn delay_until_next(&self, now_ms: i64) -> Option<i64> {
        match &self.kind {
            TaskKind::Daily { hour } => {
                let next = next_daily_ms(*hour, now_ms);
                {
                    let mut guard = self.next_fire.write().unwrap();
                    *guard = Some(next);
                }
                Some(next - now_ms)
            }
            TaskKind::Repeat { interval_secs } => {
                let interval = *interval_secs as i64 * 1000;
                let last = self.last_fire.read().unwrap().unwrap_or(0);
                let delay = if last == 0 {
                    0
                } else {
                    (last + interval) - now_ms
                };
                Some(delay.max(0))
            }
            TaskKind::SingleAt { ts_ms } => {
                {
                    let mut guard = self.next_fire.write().unwrap();
                    *guard = Some(*ts_ms);
                }
                if now_ms >= *ts_ms {
                    None
                } else {
                    Some(*ts_ms - now_ms)
                }
            }
        }
    }

    fn compute_next_after(&self, after_ms: i64) -> Option<i64> {
        match &self.kind {
            TaskKind::Daily { hour } => Some(next_daily_ms(*hour, after_ms)),
            TaskKind::Repeat { interval_secs } => Some(after_ms + *interval_secs as i64 * 1000),
            TaskKind::SingleAt { .. } => None,
        }
    }
}

/// 计算下一次到达 hour 的毫秒时间戳
fn next_daily_ms(hour: u32, now_ms: i64) -> i64 {
    let now: DateTime<Local> = DateTime::from_timestamp_millis(now_ms)
        .map(|d| d.with_timezone(&Local))
        .unwrap_or_else(Local::now);
    let candidate = now
        .with_hour(hour)
        .and_then(|d| d.with_minute(0))
        .and_then(|d| d.with_second(0))
        .and_then(|d| d.with_nanosecond(0));
    let candidate = candidate.unwrap_or(now);
    let candidate_ms = candidate.timestamp_millis();
    if candidate_ms <= now_ms {
        // 明天同一时刻
        let tomorrow = candidate + chrono::Duration::days(1);
        tomorrow.timestamp_millis()
    } else {
        candidate_ms
    }
}

/// 定时任务表：任务按名称注册、按组（= 插件 id）整体回收。
/// 表实例由 [`crate::framework::Framework`] 持有，本模块的自由函数走进程默认实例。
#[derive(Default)]
pub struct Scheduler {
    tasks: RwLock<HashMap<String, Arc<TaskEntry>>>,
    /// 回填后，任务 panic 才能记到归属插件的健康度上（见 [`Scheduler::attach`]）
    framework: OnceLock<Weak<crate::framework::Framework>>,
}

impl Scheduler {
    /// 由 `Framework::new` 在整套注册表构造完成后回填（与 PluginManager/HealthBoard 同一手法）
    pub(crate) fn attach(&self, framework: &Arc<crate::framework::Framework>) {
        let _ = self.framework.set(Arc::downgrade(framework));
    }

    fn register_with(
        &self,
        name: &str,
        group: &str,
        kind: TaskKind,
        run: JobFn,
        plugin: Option<PluginGuard>,
    ) -> Arc<TaskEntry> {
        let health = self
            .framework
            .get()
            .and_then(|weak| weak.upgrade())
            .map(|framework| framework.health().clone());
        // 单次/延时任务一造出来就有下一次：条目不能有一瞬间看着像「跑完了」，
        // 否则下面那次清扫会把刚排上的它当成空壳删掉
        let seed_next = match &kind {
            TaskKind::SingleAt { ts_ms } => Some(*ts_ms),
            _ => None,
        };
        let entry = Arc::new(TaskEntry {
            name: name.to_string(),
            group: group.to_string(),
            kind,
            run,
            plugin,
            health,
            paused: AtomicBool::new(false),
            canceled: AtomicBool::new(false),
            last_fire: RwLock::new(None),
            next_fire: RwLock::new(seed_next),
        });
        {
            let mut tasks = self.tasks.write().unwrap();
            // 排期这个动作本来就是「表会变长」的时刻，顺手把跑完的单次条目收掉。
            // 条目自己摘自己要么加一个指回表的字段、要么把表包进 Arc，两者都会让
            // 旧插件 dll 里的同一份读写代码错位（见 [`TaskEntry::is_finished`]）。
            //
            // 注意这里是在**持着写锁**丢掉条目的：插件那条 `dispose` 会在这里跑，
            // 所以闭包的 Drop 里不能再回调排期接口（`ctx.remove_job` 之类），那是自己
            // 等自己的锁。现实中这个 Drop 只是放掉几个 Arc，够不着这条。
            tasks.retain(|_, live| !live.is_finished());
            if let Some(previous) = tasks.get(name) {
                previous.cancel();
            }
            tasks.insert(name.to_string(), entry.clone());
        }
        entry.schedule_cycle();
        entry
    }

    /// 创建每天固定小时触发的任务（同名存在则替换）
    pub fn create_daily(&self, hour: u32, name: &str, group: &str, run: JobFn) {
        self.register_with(name, group, TaskKind::Daily { hour }, run, None);
    }

    /// 创建固定间隔循环任务（首次立即执行）。间隔至少 1 秒：传 0 会退化成空转刷屏的死循环。
    pub fn create_repeat(&self, interval_secs: u64, name: &str, group: &str, run: JobFn) {
        self.register_with(
            name,
            group,
            TaskKind::Repeat {
                interval_secs: interval_secs.max(1),
            },
            run,
            None,
        );
    }

    /// 创建单次定时任务
    pub fn create_single_at(&self, ts_ms: i64, name: &str, group: &str, run: JobFn) {
        self.register_with(name, group, TaskKind::SingleAt { ts_ms }, run, None);
    }

    /// 创建延迟任务（秒）。group 传插件 id，插件停用时整组取消。
    pub fn create_delay(&self, delay_secs: u64, name: &str, group: &str, run: JobFn) {
        let ts = chrono::Utc::now().timestamp_millis() + delay_secs as i64 * 1000;
        self.register_with(name, group, TaskKind::SingleAt { ts_ms: ts }, run, None);
    }

    /// 插件递过来的那条任务（见 [`crate::plugin::abi::HostBridge::jobs`]）。
    ///
    /// 处理器是插件镜像里的一个 `extern "C"` 回调，宿主这一侧只握着一个不透明句柄；
    /// `guard` 负责在摘掉这一格时把插件那个 `Box<JobFn>` 还回去。
    fn create_plugin(
        &self,
        kind: TaskKind,
        name: &str,
        group: &str,
        thunk: PluginThunk,
        guard: PluginGuard,
    ) {
        let run: JobFn = {
            // 闭包只带着两个 Copy 的值，不碰 guard——释放时机钉死在条目被摘掉那一刻
            let call = thunk;
            Arc::new(move || {
                if !call.fire() {
                    // 插件那一侧已经把 panic 拦在它的 `extern "C"` 出口里了（穿出去就是
                    // abort），这里换成一条 panic，好让 invoke 照常记账：吞一次、连续炸到
                    // 阈值就隔离停用，跟框架自己的任务同一个口径。
                    panic!("插件的定时任务处理器 panic");
                }
            })
        };
        self.register_with(name, group, kind, run, Some(guard));
    }

    pub fn exists(&self, name: &str) -> bool {
        self.tasks.read().unwrap().contains_key(name)
    }

    pub fn remove(&self, name: &str) -> bool {
        if let Some(entry) = self.tasks.write().unwrap().remove(name) {
            entry.cancel();
            true
        } else {
            false
        }
    }

    /// 按任务组整体取消（插件被禁用时用：一次停掉自己全部的定时任务，不必逐个记名字）
    pub fn remove_group(&self, group: &str) -> usize {
        let removed: Vec<Arc<TaskEntry>> = self
            .tasks
            .write()
            .unwrap()
            .extract_if(|_, entry| entry.group == group)
            .map(|(_, entry)| entry)
            .collect();
        let count = removed.len();
        for entry in removed {
            entry.cancel();
        }
        count
    }

    pub fn trigger(&self, name: &str) -> Result<(), String> {
        let entry = self
            .tasks
            .read()
            .unwrap()
            .get(name)
            .cloned()
            .ok_or_else(|| format!("任务不存在: {name}"))?;
        crate::runtime::reactor::spawn(async move {
            // 手动触发同样要过隔离：这里以前是裸调 run()，插件 panic 会打死临时任务
            entry.invoke();
        })
        .map(|_| ())
        .ok_or_else(|| "tokio 运行时还没就绪，无法触发任务".to_string())
    }

    pub fn pause_all(&self) {
        let tasks = self.tasks.read().unwrap();
        for entry in tasks.values() {
            entry.paused.store(true, Ordering::SeqCst);
        }
    }

    pub fn resume_all(&self) {
        let tasks = self.tasks.read().unwrap();
        for entry in tasks.values() {
            entry.paused.store(false, Ordering::SeqCst);
        }
    }

    pub fn list(&self) -> Vec<TaskInfo> {
        let tasks = self.tasks.read().unwrap();
        let mut out: Vec<TaskInfo> = tasks
            .values()
            .map(|entry| TaskInfo {
                name: entry.name.clone(),
                group: entry.group.clone(),
                next_fire_ms: *entry.next_fire.read().unwrap(),
                last_fire_ms: *entry.last_fire.read().unwrap(),
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }
}

fn scheduler() -> &'static Scheduler {
    crate::framework::Framework::global().jobs()
}

// ==================== 跨镜像的那条通道 ====================

use crate::plugin::abi::{
    JOB_CREATE, JOB_DAILY, JOB_EXISTS, JOB_LIST, JOB_PAUSE_ALL, JOB_REMOVE, JOB_REMOVE_GROUP,
    JOB_REPEAT, JOB_RESUME_ALL, JOB_SINGLE_AT, JOB_TRIGGER, JobInfo, JobSpec, Jobs,
};
use std::ffi::{CStr, CString, c_void};
use std::os::raw::c_char;

/// dll 侧记下的宿主排期入口。宿主自己那份恒空，所以框架内部的调用落的就是本进程这张表
/// （`plugin::abi` 的自检用例会刻意让宿主接管一次，那正是为了验这条转发链）。
static JOBS: OnceLock<Jobs> = OnceLock::new();

/// dll 侧：记下宿主的通道（由 `plugin::abi::attach_host` 调用）
pub(crate) fn attach_host(jobs: Jobs) {
    let _ = JOBS.set(jobs);
}

/// 插件镜像里的两个出口：把宿主持着的那个不透明句柄还原成 `Box<JobFn>` 再用/再放。
///
/// 这两个函数编在 dll 里，所以解引用一定用的是**它自己那侧**的 `JobFn` 布局与分配器——
/// 宿主全程不知道也不关心 `user` 指向什么，跨界只有这两个它给过的函数指针。
extern "C" fn relay_run(user: *mut c_void) -> bool {
    // SAFETY: user 由本镜像的 bridge_create 造出来，指向一个 Box<JobFn>，在 relay_dispose
    // 之前一直有效；这里只借（不收回所有权）。
    let job = unsafe { &*user.cast::<JobFn>() };
    // 处理器炸了不能让它穿出 extern "C"（那是整个进程 abort），所以在这儿拦下来、
    // 用返回 false 告诉宿主，宿主的 invoke 照旧记账并吞掉这一次。
    std::panic::catch_unwind(AssertUnwindSafe(|| (job)())).is_ok()
}

extern "C" fn relay_dispose(user: *mut c_void) {
    // SAFETY: 宿主对同一个 user 只会调这一次，且必在 dll 还映射期间（装载器先回收再卸载）。
    let job = unsafe { Box::from_raw(user.cast::<JobFn>()) };
    // Drop 里再炸也绝不能穿出去
    let _ = std::panic::catch_unwind(AssertUnwindSafe(|| drop(job)));
}

/// 转成 C 字符串。名字里带 NUL 的任务本来就当不了键，当场念一句、这次操作跳过。
fn c_of(text: &str) -> Option<CString> {
    let value = CString::new(text).ok();
    if value.is_none() {
        crate::runtime::log::warning(format!(
            "定时任务的名字或分组里有 NUL 字节，这次操作已跳过：{text}"
        ));
    }
    value
}

/// 摆一次只需要 name/group 的操作。两个 CString 只在本次调用期间有效——宿主在返回之前
/// 就把它们拷成自己的值，这一条与 `runtime::http` 的 `HttpCall` 同一个约定。
fn bridge_call(op: Jobs, what: u32, name: &str, group: &str) -> i64 {
    let (name, group) = match (c_of(name), c_of(group)) {
        (Some(name), Some(group)) => (name, group),
        _ => return 0,
    };
    let spec = JobSpec {
        op: what,
        kind: 0,
        at: 0,
        name: name.as_ptr(),
        group: group.as_ptr(),
        run: None,
        dispose: None,
        sink: None,
        user: std::ptr::null_mut(),
    };
    op(&spec)
}

fn bridge_create(op: Jobs, kind: u32, at: i64, name: &str, group: &str, run: JobFn) {
    let (name, group) = match (c_of(name), c_of(group)) {
        (Some(name), Some(group)) => (name, group),
        _ => return,
    };
    // 闭包交出去的是本镜像 Box 出来的裸指针；宿主只当句柄握着
    let user = Box::into_raw(Box::new(run)).cast::<c_void>();
    let spec = JobSpec {
        op: JOB_CREATE,
        kind,
        at,
        name: name.as_ptr(),
        group: group.as_ptr(),
        run: Some(relay_run),
        dispose: Some(relay_dispose),
        sink: None,
        user,
    };
    if op(&spec) != 0 {
        // 宿主把这次排期判废了：闭包还归自己，别漏
        let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
            drop(unsafe { Box::from_raw(user.cast::<JobFn>()) })
        }));
    }
}

/// 创建每天固定小时触发的任务（同名存在则替换）
pub fn create_daily(hour: u32, name: &str, group: &str, run: JobFn) {
    submit_daily(
        crate::framework::Framework::global(),
        hour,
        name,
        group,
        run,
    );
}

/// 创建固定间隔循环任务（首次立即执行）
pub fn create_repeat(interval_secs: u64, name: &str, group: &str, run: JobFn) {
    submit_repeat(
        crate::framework::Framework::global(),
        interval_secs,
        name,
        group,
        run,
    );
}

/// 创建单次定时任务
pub fn create_single_at(ts_ms: i64, name: &str, group: &str, run: JobFn) {
    submit_single_at(
        crate::framework::Framework::global(),
        ts_ms,
        name,
        group,
        run,
    );
}

/// 创建延迟任务（秒）。group 传插件 id，插件停用时整组取消。
pub fn create_delay(delay_secs: u64, name: &str, group: &str, run: JobFn) {
    submit_delay(
        crate::framework::Framework::global(),
        delay_secs,
        name,
        group,
        run,
    );
}

// 下面这组 `submit_*` 是 `PluginContext` 的落点。**该不该跨界**要看两件事，缺一不可：
// 接到了宿主通道，且这套实例就是进程默认实例。dll 里 ctx 带过来的那一份正是 `adopt_host`
// 认领进来的宿主实例，两条一起成立；宿主自己的隔离实例（`Framework::new()`，单测与多实例
// 场景用的都是它）必须留在本地，否则它排的任务会跑到进程默认那张表里去。
fn bridge_for(target: &crate::framework::Framework) -> Option<Jobs> {
    JOBS.get()
        .copied()
        .filter(|_| std::ptr::eq(target, crate::framework::Framework::global()))
}

/// 见 [`create_daily`]
pub(crate) fn submit_daily(
    target: &crate::framework::Framework,
    hour: u32,
    name: &str,
    group: &str,
    run: JobFn,
) {
    match bridge_for(target) {
        Some(op) => bridge_create(op, JOB_DAILY, hour as i64, name, group, run),
        None => target.jobs().create_daily(hour, name, group, run),
    }
}

/// 见 [`create_repeat`]
pub(crate) fn submit_repeat(
    target: &crate::framework::Framework,
    interval_secs: u64,
    name: &str,
    group: &str,
    run: JobFn,
) {
    match bridge_for(target) {
        Some(op) => bridge_create(op, JOB_REPEAT, interval_secs as i64, name, group, run),
        None => target.jobs().create_repeat(interval_secs, name, group, run),
    }
}

/// 见 [`create_single_at`]
pub(crate) fn submit_single_at(
    target: &crate::framework::Framework,
    ts_ms: i64,
    name: &str,
    group: &str,
    run: JobFn,
) {
    match bridge_for(target) {
        Some(op) => bridge_create(op, JOB_SINGLE_AT, ts_ms, name, group, run),
        None => target.jobs().create_single_at(ts_ms, name, group, run),
    }
}

/// 见 [`create_delay`]
pub(crate) fn submit_delay(
    target: &crate::framework::Framework,
    delay_secs: u64,
    name: &str,
    group: &str,
    run: JobFn,
) {
    match bridge_for(target) {
        Some(op) => {
            let ts = chrono::Utc::now().timestamp_millis() + delay_secs as i64 * 1000;
            bridge_create(op, JOB_SINGLE_AT, ts, name, group, run)
        }
        None => target.jobs().create_delay(delay_secs, name, group, run),
    }
}

/// 见 [`remove`]
pub(crate) fn submit_remove(target: &crate::framework::Framework, name: &str) -> bool {
    match bridge_for(target) {
        Some(op) => bridge_call(op, JOB_REMOVE, name, "") == 1,
        None => target.jobs().remove(name),
    }
}

pub fn exists(name: &str) -> bool {
    match JOBS.get() {
        Some(op) => bridge_call(*op, JOB_EXISTS, name, "") == 1,
        None => scheduler().exists(name),
    }
}

pub fn remove(name: &str) -> bool {
    submit_remove(crate::framework::Framework::global(), name)
}

/// 按任务组整体取消（插件被禁用时用）
pub fn remove_group(group: &str) -> usize {
    match JOBS.get() {
        Some(op) => bridge_call(*op, JOB_REMOVE_GROUP, "", group).max(0) as usize,
        None => scheduler().remove_group(group),
    }
}

pub fn trigger(name: &str) -> Result<(), String> {
    match JOBS.get() {
        Some(op) => {
            let code = bridge_call(*op, JOB_TRIGGER, name, "");
            if code == 0 {
                Ok(())
            } else {
                Err("宿主没有按这个名字找到定时任务".to_string())
            }
        }
        None => scheduler().trigger(name),
    }
}

pub fn pause_all() {
    if let Some(op) = JOBS.get() {
        bridge_call(*op, JOB_PAUSE_ALL, "", "");
        return;
    }
    scheduler().pause_all();
}

pub fn resume_all() {
    if let Some(op) = JOBS.get() {
        bridge_call(*op, JOB_RESUME_ALL, "", "");
        return;
    }
    scheduler().resume_all();
}

pub fn list() -> Vec<TaskInfo> {
    let Some(op) = JOBS.get() else {
        return scheduler().list();
    };
    // 收集盒由本镜像 new、本镜像收回：宿主只在回调期间把它交给 collect_info
    let user = Box::into_raw(Box::new(Vec::<TaskInfo>::new())).cast::<c_void>();
    let spec = JobSpec {
        op: JOB_LIST,
        kind: 0,
        at: 0,
        name: std::ptr::null(),
        group: std::ptr::null(),
        run: None,
        dispose: None,
        sink: Some(collect_info),
        user,
    };
    (*op)(&spec);
    // 收集盒从头到尾只被本镜像的 collect_info 用过，宿主只是把指针交回来
    unsafe { *Box::from_raw(user.cast::<Vec<TaskInfo>>()) }
}

/// dll 侧的收件口：把宿主报过来的一条任务概览拷成本镜像的 `TaskInfo`。
extern "C" fn collect_info(info: *const JobInfo, user: *mut c_void) -> bool {
    // SAFETY: 两个指针都由本次调用给出，且在返回之前有效
    let (Some(info), Some(sink)) = (unsafe { info.as_ref() }, unsafe {
        user.cast::<Vec<TaskInfo>>().as_mut()
    }) else {
        return false;
    };
    sink.push(TaskInfo {
        name: read_c(info.name),
        group: read_c(info.group),
        next_fire_ms: if info.next_ms >= 0 {
            Some(info.next_ms)
        } else {
            None
        },
        last_fire_ms: if info.last_ms >= 0 {
            Some(info.last_ms)
        } else {
            None
        },
    });
    true
}

/// 读一个 C 字符串：空指针当空串，非法 UTF-8 走 lossy（跨边界不该因为对面手滑而崩）。
/// 跨边界的几条通道都用这一份（[`crate::views`] 的展示板上报也一样），免得两处各写一遍
/// "怎么才不算读坏别人的内存"。
pub(crate) fn read_c(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    // SAFETY: 约定这一项指向 NUL 结尾的合法地址，本次调用期间有效
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

// ==================== 宿主侧的入口 ====================

/// 宿主侧：接住插件递来的一次排期操作。返回值含义见 [`crate::plugin::abi`] 里各操作号的说明。
pub(crate) extern "C" fn host_jobs(spec: *const JobSpec) -> i64 {
    // dll 直接调进来的入口：判空、非法 UTF-8、锁中毒这些都得就地变成返回码——
    // panic 穿出 extern "C" 是整个进程 abort，插件手滑不该把宿主带崩。
    let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| match unsafe { spec.as_ref() } {
        None => -1,
        Some(spec) => host_job_op(spec),
    }));
    match outcome {
        Ok(code) => code,
        Err(_) => {
            crate::runtime::log::error("定时任务通道内部异常，这次操作已丢弃");
            -2
        }
    }
}

fn host_job_op(spec: &JobSpec) -> i64 {
    let table = crate::framework::Framework::global().jobs();
    match spec.op {
        JOB_CREATE => {
            let (Some(run), Some(dispose)) = (spec.run, spec.dispose) else {
                return -1;
            };
            if spec.user.is_null() {
                return -1;
            }
            let kind = match spec.kind {
                JOB_DAILY => TaskKind::Daily {
                    hour: spec.at.clamp(0, 23) as u32,
                },
                JOB_REPEAT => TaskKind::Repeat {
                    interval_secs: spec.at.max(1) as u64,
                },
                JOB_SINGLE_AT => TaskKind::SingleAt { ts_ms: spec.at },
                _ => return -1,
            };
            let (name, group) = (read_c(spec.name), read_c(spec.group));
            if name.is_empty() {
                crate::runtime::log::warning("插件排期缺任务名，已拒");
                return -1;
            }
            table.create_plugin(
                kind,
                &name,
                &group,
                PluginThunk {
                    user: spec.user,
                    run,
                },
                PluginGuard {
                    user: spec.user,
                    dispose,
                },
            );
            0
        }
        JOB_REMOVE => i64::from(table.remove(&read_c(spec.name))),
        JOB_EXISTS => i64::from(table.exists(&read_c(spec.name))),
        JOB_REMOVE_GROUP => table.remove_group(&read_c(spec.group)) as i64,
        JOB_TRIGGER => match table.trigger(&read_c(spec.name)) {
            Ok(()) => 0,
            Err(reason) => {
                crate::runtime::log::warning(format!("手动触发定时任务失败：{reason}"));
                1
            }
        },
        JOB_PAUSE_ALL => {
            table.pause_all();
            0
        }
        JOB_RESUME_ALL => {
            table.resume_all();
            0
        }
        JOB_LIST => {
            let Some(sink) = spec.sink else { return -1 };
            let mut sent = 0i64;
            for info in table.list() {
                // 两条 C 字符串只在这次回调期间有效，插件那侧必须当场拷走（collect_info 就是）
                let (Ok(name), Ok(group)) = (CString::new(info.name), CString::new(info.group))
                else {
                    continue;
                };
                let row = JobInfo {
                    name: name.as_ptr(),
                    group: group.as_ptr(),
                    next_ms: info.next_fire_ms.unwrap_or(-1),
                    last_ms: info.last_fire_ms.unwrap_or(-1),
                };
                if !(sink)(&row, spec.user) {
                    break;
                }
                sent += 1;
            }
            sent
        }
        other => {
            crate::runtime::log::warning(format!("认不出的定时任务操作 {other}，已拒"));
            -1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::sync::{Notify, mpsc};
    use tokio::time::timeout;

    #[tokio::test]
    async fn smoke_successful_job_resets_consecutive_panics() {
        let host = crate::framework::Framework::new();
        let attempts = AtomicUsize::new(0);
        let task = host.jobs().register_with(
            "alternating",
            "recovering",
            TaskKind::SingleAt {
                ts_ms: i64::MAX / 2,
            },
            Arc::new(move || {
                if attempts.fetch_add(1, Ordering::SeqCst).is_multiple_of(2) {
                    panic!("expected");
                }
            }),
            None,
        );
        for _ in 0..6 {
            assert!(task.invoke());
            assert_eq!(host.health().failures("recovering"), 1);
            assert!(!task.invoke());
            assert_eq!(host.health().failures("recovering"), 0);
        }
        host.jobs().remove("alternating");
    }

    /// 排定时刻与实际触发时刻的偏差。服务器上出现过「8:00 的推送 8:24 才发」与
    /// 「23:00 的预警 23:32 才发」，先钉住调度器本身准不准。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn single_at_fires_on_the_scheduled_moment() {
        let framework = crate::framework::Framework::new();
        let base = chrono::Utc::now().timestamp_millis();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let offsets = [400, 800, CANCEL_POLL_MS + 200];
        for (step, offset) in offsets.into_iter().enumerate() {
            let at = base + offset;
            let sink = tx.clone();
            framework.jobs().create_single_at(
                at,
                &format!("QuartzProbe{step}"),
                "QuartzProbePlugin",
                Arc::new(move || {
                    let _ = sink.send((step, chrono::Utc::now().timestamp_millis() - at));
                }),
            );
        }
        let mut seen = [false; 3];
        for _ in offsets {
            let (step, drift) = timeout(Duration::from_secs(3), rx.recv())
                .await
                .expect("单次任务未按时触发")
                .unwrap();
            assert!(!seen[step], "任务 {step} 重复触发");
            seen[step] = true;
            assert!(drift.abs() < 300, "任务 {step} 比排定时刻偏了 {drift} ms");
        }
    }

    /// 分段睡**不许**把每段的唤醒延迟累进迟到时间。
    ///
    /// 上面那条用例只等一两段，所以「按段数线性累积晚量」这种
    /// 错法它照不出来——服务器上是 8:00 的推送 8:09 才动身、更早那版甚至 8:24，而这几条用例全绿。
    /// 这里排一次 180 段之后的任务，本机实测：扣步长的写法偏 **1727 ms**（每段 9.6 ms，正好是
    /// 一晚攒出十几分钟的那个量级），按挂钟重算偏 **3 ms**。慢，所以默认跳过。
    /// 运行: cargo test --release quartz::tests::a_long_sleep -- --ignored --nocapture
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "要等三分钟, 手工跑: cargo test --release quartz::tests::a_long_sleep -- --ignored --nocapture"]
    async fn a_long_sleep_does_not_accumulate_wake_latency() {
        let framework = crate::framework::Framework::new();
        let at = chrono::Utc::now().timestamp_millis() + 180_000;
        let drift = Arc::new(std::sync::Mutex::new(None::<i64>));
        let sink = drift.clone();
        framework.jobs().create_single_at(
            at,
            "QuartzLongSleepProbe",
            "QuartzLongSleepPlugin",
            Arc::new(move || {
                *sink.lock().unwrap() = Some(chrono::Utc::now().timestamp_millis() - at);
            }),
        );
        tokio::time::sleep(Duration::from_millis(183_000)).await;
        let drift = *drift.lock().unwrap();
        println!("180 段之后偏差(ms) = {drift:?}");
        let drift = drift.expect("单次任务排到三分钟后却没触发");
        assert!(
            drift.abs() < 300,
            "长睡眠把每段的唤醒延迟累了起来：偏了 {drift} ms（180 段）"
        );
    }

    /// 任务体 panic 只废掉那一次触发：循环必须继续按表走。
    /// 回归点：以前 panic 会顺着 async 块打死整个 tokio 任务，
    /// 表里却留一条状态正常、永远不会再触发的僵尸任务。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn panicking_job_keeps_being_scheduled() {
        let first = AtomicBool::new(true);
        let recovered = Arc::new(Notify::new());
        let signal = recovered.clone();
        let framework = crate::framework::Framework::new();
        framework.jobs().create_repeat(
            1,
            "QuartzPanicJob",
            "QuartzPanicPlugin",
            Arc::new(move || {
                if first.swap(false, Ordering::SeqCst) {
                    panic!("任务炸弹");
                }
                signal.notify_one();
            }),
        );
        timeout(Duration::from_secs(3), recovered.notified())
            .await
            .expect("panic 之后调度循环不该消失");
        framework.jobs().remove("QuartzPanicJob");
    }

    /// 取消必须**即时**生效，不能等下一次触发才醒。
    ///
    /// 回归点：原先 `canceled` 只是个标志，那条循环一觉睡到点（Daily 就是最长 24 小时），
    /// 取消之后还要挂到下一个触发点才醒；这期间它连同 `run` 闭包里握着的插件上下文都不肯放手，
    /// 反复热重载就是照这条攒出内存台阶的。这里用一只"闭包被放掉时响一声"的哨子，
    /// 量的正是放手的时刻，而不是有没有响过。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn canceled_task_releases_its_job_at_once() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let framework = crate::framework::Framework::new();
        // 一小时一跳：取消不即时生效的话，这条要再挂一个小时才放手
        framework.jobs().create_repeat(
            3600,
            "QuartzCancelNow",
            "QuartzCancelPlugin",
            Arc::new(move || {
                let _ = tx.send(());
            }),
        );
        // 先确认循环真跑起来了（首次立即触发），否则下面的断言会空过
        assert_eq!(
            timeout(Duration::from_secs(3), rx.recv()).await.unwrap(),
            Some(())
        );
        assert!(framework.jobs().remove("QuartzCancelNow"));
        let next = timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("取消之后 3 秒内没放掉任务闭包");
        assert_eq!(next, None, "取消后重复触发");
    }

    /// 单次任务触发完就是一次排期清扫的当口：跑完的那格要被收掉，刚排上的那格不许被误收。
    ///
    /// 回归点：原来那条循环只是 `return`，条目连它 `run` 闭包里握着的东西一起永远留在表里。
    /// 而延时任务的名字通常带着消息号（撤回占位、延迟清理都是按条消息起的），于是
    /// **每延一次时表里就长一格**——长跑几天攒出几百 MB 就是这条，跟热重载无关。
    /// 清扫放在 `register` 里而不是让条目自己摘自己：后者要么给 `TaskEntry` 加一个指回表的字段、
    /// 要么把表包进 `Arc`，两者都改了插件 dll 会直接读的结构体布局，旧 dll 排的任务会在新宿主里全落空。
    #[tokio::test]
    async fn a_single_shot_task_is_swept_by_the_next_registration() {
        let fired = Arc::new(Notify::new());
        let flag = fired.clone();
        let scheduler = Scheduler::default();
        scheduler.create_delay(
            1,
            "QuartzOnceJob",
            "QuartzOncePlugin",
            Arc::new(move || {
                flag.notify_one();
            }),
        );
        assert!(
            scheduler.exists("QuartzOnceJob"),
            "登记之后表里就该有这一格"
        );
        timeout(Duration::from_secs(3), fired.notified())
            .await
            .expect("延时任务未触发");
        // 再排一条：这一趟 register 会把跑完的那格收掉
        scheduler.create_delay(
            60,
            "QuartzSweepTrigger",
            "QuartzOncePlugin",
            Arc::new(|| {}),
        );
        assert!(
            !scheduler.exists("QuartzOnceJob"),
            "单次任务跑完之后条目还留在表里——那就是那条只会变长的泄漏"
        );
        // 刚排上的单次任务有一瞬间 next_fire 还没被循环填过，误收就等于任务压根没排上
        assert!(
            scheduler.exists("QuartzSweepTrigger"),
            "清扫把刚登记、还没触发的那格一起收了"
        );
    }

    /// GUI 的事件循环在主线程，那里没有 tokio 上下文：在面板上把插件停用再启用时，
    /// 装配是在这条线程上同步做的，登记定时任务不能炸「there is no reactor running」
    #[test]
    fn registering_a_job_without_runtime_context() {
        let runtime = crate::runtime::runtime_builder().build().expect("建运行时");
        crate::runtime::reactor::set(runtime.handle().clone());
        let framework = crate::framework::Framework::new();
        framework
            .jobs()
            .create_repeat(1, "NoContextJob", "NoContextPlugin", Arc::new(|| {}));
        assert!(framework.jobs().remove("NoContextJob"));
        runtime.shutdown_background();
    }

    /// 间隔传 0 会退化成空转刷屏，登记时就得夹住
    #[tokio::test]
    async fn zero_interval_is_clamped() {
        let scheduler = Scheduler::default();
        scheduler.create_repeat(0, "QuartzClampJob", "QuartzClampPlugin", Arc::new(|| {}));
        let entry = scheduler
            .tasks
            .read()
            .unwrap()
            .get("QuartzClampJob")
            .unwrap()
            .clone();
        assert!(
            matches!(entry.kind, TaskKind::Repeat { interval_secs } if interval_secs >= 1),
            "0 秒间隔应被夹到至少 1 秒"
        );
        entry.canceled.store(true, Ordering::SeqCst);
    }

    /// 只需要 name/group 的那几档，摆一份描述出来。
    fn simple_spec(op: u32, name: &CString, group: &CString) -> JobSpec {
        JobSpec {
            op,
            kind: 0,
            at: 0,
            name: name.as_ptr(),
            group: group.as_ptr(),
            run: None,
            dispose: None,
            sink: None,
            user: std::ptr::null_mut(),
        }
    }

    /// 插件递过来的闭包必须**落在宿主的表里**，并且摘掉那一格时**确实被放掉**。
    ///
    /// 这条通道就是这次重构的全部理由：跨界只传一个不透明句柄，宿主既不读它的布局也不碰它的
    /// 分配器，释放靠插件自己编译出来的 `dispose`。少了 `dispose` 那一半就是换个地方漏闭包，
    /// 所以两头都要量：落表（不是安静写进 dll 自己那份空表）与放掉。
    #[test]
    fn a_plugin_job_lands_in_the_host_table_and_is_freed_on_removal() {
        // 探针：闭包里揣着一个 Sender。Box<JobFn> 被收回的那一刻它消失，接收端立刻报断。
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let job: JobFn = Arc::new(move || {
            let _hold = &tx;
        });
        let user = Box::into_raw(Box::new(job)).cast::<c_void>();
        let name = CString::new("BridgeProbe").unwrap();
        let group = CString::new("bridge-probe").unwrap();
        let create = JobSpec {
            op: JOB_CREATE,
            kind: JOB_REPEAT,
            at: 3600,
            name: name.as_ptr(),
            group: group.as_ptr(),
            run: Some(relay_run),
            dispose: Some(relay_dispose),
            sink: None,
            user,
        };
        assert_eq!(host_jobs(&create), 0, "这次排期该被宿主接走");
        assert!(
            crate::framework::Framework::global()
                .jobs()
                .exists("BridgeProbe"),
            "插件递的任务必须落在宿主真正在跑的那张表里"
        );
        assert_eq!(
            host_jobs(&simple_spec(JOB_EXISTS, &name, &group)),
            1,
            "在表里就该报 1"
        );
        assert_eq!(
            host_jobs(&simple_spec(JOB_REMOVE, &name, &group)),
            1,
            "取消必须报「确实删掉了一条」"
        );
        // 只认「通道已断开」：等超时也是 Err，但那种是闭包还活着，正是这条要拒的状态
        match rx.recv_timeout(std::time::Duration::from_secs(3)) {
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {}
            other => panic!(
                "dispose 没被调用，插件那个 Box 漏在宿主手里（recv 实际返回 {:?}）",
                other.err()
            ),
        }
        // 缺句柄的排期必须当场拒掉，不能把空指针存进表里等着到点回调
        let hollow = JobSpec {
            user: std::ptr::null_mut(),
            ..create
        };
        assert_eq!(host_jobs(&hollow), -1, "没有句柄的排期该当场拒");
    }

    /// 插件的处理器炸了必须**报回来**，不能把宿主带崩：panic 穿出 `extern "C"` 是整个进程
    /// abort，所以 `relay_run` 自己拦住、报 false，宿主的 `invoke` 照旧吞掉这一次并记健康度。
    #[test]
    fn a_panicking_plugin_job_reports_back_instead_of_aborting_the_host() {
        let job: JobFn = Arc::new(|| panic!("插件里炸了"));
        let user = Box::into_raw(Box::new(job)).cast::<c_void>();
        assert!(
            !relay_run(user),
            "panic 必须被拦在 extern \"C\" 出口里，并用 false 报给宿主"
        );
        // 报回来之后同一个句柄还得能正常放掉
        relay_dispose(user);
    }

    /// 单次执行拖过阈值的任务，要把归属插件从路由上摘掉；按点返回的那条不许被牵连。
    ///
    /// 这一族没有 panic 可记：任务体只是不返回。改造前它会一直占着一个 worker 线程，
    /// 而插件的命令与事件照旧全开，用户那边只看得到"机器人越来越慢"，日志里一句没有。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_job_outliving_the_limit_quarantines_its_plugin() {
        let framework = crate::framework::Framework::new();
        let dir = std::env::temp_dir().join(format!("arona-slow-job-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("arona.yml");
        // 阈值写 1 秒：默认 180 秒没法在测试里等
        std::fs::write(&path, "framework:\n  slow_job_secs: 1\n").expect("写入测试配置失败");
        framework
            .settings()
            .init(path.clone())
            .expect("测试配置应能加载");
        assert_eq!(framework.settings().config().framework.slow_job_secs, 1);

        framework.jobs().create_repeat(
            3600,
            "QuartzStuckJob",
            "QuartzStuckPlugin",
            Arc::new(|| std::thread::sleep(Duration::from_millis(1_600))),
        );
        framework.jobs().create_repeat(
            3600,
            "QuartzQuickJob",
            "QuartzQuickPlugin",
            Arc::new(|| {}),
        );

        let mut quarantined = false;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if framework
                .gating()
                .disabled_plugins()
                .iter()
                .any(|entry| entry == "QuartzStuckPlugin")
            {
                quarantined = true;
                break;
            }
        }
        framework.jobs().remove("QuartzStuckJob");
        framework.jobs().remove("QuartzQuickJob");
        assert!(
            quarantined,
            "拖过 1 秒阈值的任务没有被停用——看门狗压根没动手"
        );
        let list = framework.gating().disabled_plugins();
        assert!(
            !list.iter().any(|entry| entry == "QuartzQuickPlugin"),
            "按点返回的那条被一起停用了：看门狗误杀的正是它不该碰的插件"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 通报正文的四项是运维唯一的现场证据：少一项就得让人去翻日志猜是哪家插件、哪条任务。
    #[test]
    fn the_slow_job_report_carries_all_four_items() {
        let text = slow_job_report(
            "BiliDetectCycle",
            "bilibili-dynamic",
            &TaskKind::Repeat { interval_secs: 300 },
            Duration::from_secs(180),
        );
        for item in [
            "插件：bilibili-dynamic",
            "任务：BiliDetectCycle",
            "内容：",
            "失败原因：",
        ] {
            assert!(
                text.contains(item),
                "通报正文缺了「{item}」这一项：\n{text}"
            );
        }
        // 任务详情要说得出形态与间隔，阈值要说得出数字，否则收到消息也没法复现
        assert!(text.contains("每 300 秒"), "{text}");
        assert!(text.contains("180 秒"), "{text}");
    }

    /// 归属留空的那条是**框架自己的维护任务**（`runtime::purge::schedule` 传的空 owner）。
    /// 它越线时既不该被"停用"成一个空插件名——那份名单是插件 id 的表，写进一个空串就得靠人
    /// 手工去 arona.yml 里擦——也不该在通报里说"已停用"，那是句谎话。
    #[test]
    fn an_ownerless_maintenance_job_is_reported_but_never_quarantined() {
        let text = slow_job_report(
            "PurgeChatLog",
            "",
            &TaskKind::Repeat {
                interval_secs: 345_600,
            },
            Duration::from_secs(180),
        );
        for item in ["插件：", "任务：PurgeChatLog", "内容：", "失败原因："] {
            assert!(
                text.contains(item),
                "通报正文缺了「{item}」这一项：\n{text}"
            );
        }
        assert!(text.contains("（框架自身的维护任务）"), "{text}");
        assert!(!text.contains("已停用"), "{text}");

        let framework = crate::framework::Framework::new();
        assert!(
            !framework.health().isolate("", "定时任务执行超时"),
            "空归属不该被当成一次成功的停用"
        );
        assert!(
            framework.gating().disabled_plugins().is_empty(),
            "停用名单里被塞进了一个空插件名：{:?}",
            framework.gating().disabled_plugins()
        );
    }
}
