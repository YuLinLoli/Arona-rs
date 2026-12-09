use super::assets::{install_fonts, load_window_icon};
use super::renderer::{RendererAttempt, renderer_candidates, wgpu_options};
use super::{AronaGui, Msg, WINDOW_TITLE};
use eframe::egui;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

/// 每次尝试都要新建一份 App（AppCreator 是 FnOnce）。
///
/// eframe 只在**渲染器初始化成功、窗口已经拿在手里**之后才调用这个闭包
/// （CreationContext 里的 gl / wgpu_render_state 此时已经就绪），所以这里给看门狗
/// 发「后端起来了」的信号：闭包一直没被调用就说明这个后端卡住了。
fn app_creator(
    handle: tokio::runtime::Handle,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    ready: Arc<AtomicBool>,
    attempt_name: &'static str,
) -> eframe::AppCreator<'static> {
    Box::new(move |cc| {
        crate::runtime::log::info(format!("管理面板已就绪（渲染后端: {attempt_name}）"));
        ready.store(true, Ordering::SeqCst);
        install_fonts(&cc.egui_ctx);
        Ok(Box::new(AronaGui::new(
            handle,
            tx,
            rx,
            cc.egui_ctx.clone(),
            super::tray::Panel::from_context(cc),
        )))
    })
}

/// 渲染后端就绪的等待上限；超过这个时间还没起来就认为该后端**卡死**了。
///
/// wgpu 的默认值更短：正常的 wgpu 初始化 1~2 秒就能完成，卡死的话等再久也没用，
/// 不如早点换到 CPU 软渲染。`ARONA_GUI_TIMEOUT=<秒>` 可统一覆盖（支持小数，便于试验），
/// 设为 0 表示关掉看门狗。
fn gui_ready_timeout(is_wgpu: bool) -> Option<std::time::Duration> {
    const GLOW_SECS: u64 = 20;
    const WGPU_SECS: u64 = 6;
    let configured = std::env::var("ARONA_GUI_TIMEOUT")
        .ok()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|secs| secs.is_finite() && *secs >= 0.0);
    let secs = match configured {
        Some(value) if value <= 0.0 => return None,
        Some(value) => value,
        None => {
            if is_wgpu {
                WGPU_SECS as f64
            } else {
                GLOW_SECS as f64
            }
        }
    };
    Some(std::time::Duration::from_secs_f64(secs))
}

/// 日志里显示超时时间：整数秒不带小数点
fn format_timeout(timeout: std::time::Duration) -> String {
    if timeout.subsec_millis() == 0 {
        format!("{}", timeout.as_secs())
    } else {
        format!("{:.1}", timeout.as_secs_f64())
    }
}

/// 最多换几次后端（含软渲染）就放弃 GUI：防止两条路径互相踢皮球
const MAX_HANDOFFS: u32 = 3;

/// 一次尝试卡死之后换到哪去
enum Failover {
    /// 换到候选链里的第 N 个渲染后端（另起一个进程，跳过已经卡死的这一族）
    Attempt(usize),
    /// 用软件 OpenGL(llvmpipe) 重新启动（覆盖 `--renderer=` / `ARONA_RENDERER`）
    Softgl,
    /// 所有图形后端都不行：退回命令行模式，至少保证机器人继续跑
    NoGui,
}

/// 渲染后端族：wgpu 与 glow(含软渲染) 是两族，卡死时直接从一族跳到另一族，
/// 不用把 wgpu 的几档配置各等一遍超时
fn is_wgpu_renderer(renderer: eframe::Renderer) -> bool {
    matches!(renderer, eframe::Renderer::Wgpu)
}

/// 下一个「不是同一族」的候选下标
fn next_family_index(attempts: &[RendererAttempt], index: usize) -> Option<usize> {
    let current = attempts.get(index)?;
    let want_wgpu = !is_wgpu_renderer(current.renderer);
    (index + 1..attempts.len())
        .find(|&other| is_wgpu_renderer(attempts[other].renderer) == want_wgpu)
}

/// 第 `index` 个候选卡死之后怎么办。
///
/// `handoff` 是「已经换过几次后端」，到 [`MAX_HANDOFFS`] 就老老实实退回命令行模式：
/// 否则 `--softgl`（列表 [软渲染, wgpu 若干档]）与强制 `--renderer=wgpu` 的场景可能
/// 在软渲染和 wgpu 之间来回重启，永远停不下来。
fn failover_for(
    attempts: &[RendererAttempt],
    index: usize,
    softgl_available: bool,
    handoff: u32,
) -> Failover {
    if handoff >= MAX_HANDOFFS {
        return Failover::NoGui;
    }
    match next_family_index(attempts, index) {
        Some(next) => Failover::Attempt(next),
        None if softgl_available && !attempts[index].softgl => Failover::Softgl,
        None => Failover::NoGui,
    }
}

/// 单次渲染后端尝试的看门狗。
///
/// 为什么需要它：eframe/wgpu 在部分环境里**不是**返回 Err，而是卡死不返回
/// （服务器上实测 wgpu(DX12) 停在实例创建阶段：不出窗口、不报错、也没有任何 wgpu 日志），
/// 那样「失败就换下一个后端」的兜底链直接断掉，用户看到的就是「双击没反应」。
/// 这里给每次尝试加一个超时：超时仍没等到渲染器就绪，就按 `failover` 另起一个进程
/// （卡死在 wgpu 里的线程没法从进程内干掉），然后结束当前进程。
///
/// 不会和机器人抢资源：子进程继承当前令牌（不再弹 UAC），并且带 1.5 秒启动延迟，
/// 等当前进程彻底退出后再去占端口/数据库。
fn spawn_attempt_watchdog(
    args: &[String],
    attempt_name: &'static str,
    is_wgpu: bool,
    failover: Failover,
    handoff: u32,
    ready: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
) {
    let Some(timeout) = gui_ready_timeout(is_wgpu) else {
        return;
    };
    let args = args.to_vec();
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if ready.load(Ordering::SeqCst) || finished.load(Ordering::SeqCst) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        if ready.load(Ordering::SeqCst) || finished.load(Ordering::SeqCst) {
            return;
        }
        crate::runtime::log::error(format!(
            "{attempt_name} 后端在 {} 秒内没有完成初始化，判定为卡死",
            format_timeout(timeout)
        ));
        // 别再弹一次 UAC；再等 1.5 秒，让当前进程先彻底退出（端口/数据库句柄）
        let start_delay = [("ARONA_START_DELAY_MS", "1500")];
        let progress = format!("--gui-handoff={}", handoff + 1);
        let (extra, envs, remove_envs, strip_prefixes, message) = match failover {
            Failover::Attempt(next) => (
                vec![
                    format!("--gui-attempt={next}"),
                    progress,
                    "--arona-elevated".to_string(),
                ],
                start_delay.to_vec(),
                Vec::new(),
                vec!["--gui-attempt=", "--gui-handoff="],
                "已用下一个渲染后端重新启动管理面板（当前进程退出）",
            ),
            Failover::Softgl => (
                vec![
                    "--softgl".to_string(),
                    progress,
                    "--arona-elevated".to_string(),
                ],
                vec![("ARONA_START_DELAY_MS", "1500"), ("ARONA_SOFTGL", "1")],
                vec!["ARONA_RENDERER"],
                vec!["--gui-attempt=", "--gui-handoff=", "--renderer="],
                "已改用随程序附带的软件 OpenGL(llvmpipe) 重新启动管理面板（当前进程退出）",
            ),
            Failover::NoGui => (
                vec!["--nogui".to_string(), "--arona-elevated".to_string()],
                start_delay.to_vec(),
                Vec::new(),
                vec!["--gui-attempt=", "--gui-handoff="],
                "所有图形后端都不可用，已改用命令行模式重新启动（机器人继续运行）",
            ),
        };
        match crate::runtime::relaunch::spawn_self(
            &args,
            &extra,
            &envs,
            &remove_envs,
            &[],
            &strip_prefixes,
        ) {
            Ok(()) => {
                crate::runtime::log::warning(message);
                std::process::exit(0);
            }
            Err(err) => {
                crate::runtime::crash::report(
                    "GUI 启动失败",
                    &format!("{attempt_name} 后端卡死，且无法重新启动自身: {err}"),
                );
                std::process::exit(2);
            }
        }
    });
}

/// 崩溃看门狗的标记：子进程带着它启动，就不会再自己拉起一份（只盯一层，避免进程套娃）
const CRASH_GUARD_ENV: &str = "ARONA_GUI_GUARDED";

/// [`guard_first_launch`] 的结论
enum Guard {
    /// 盯的那一份已经正常退出：本进程直接收工，别再开第二份
    Done,
    /// 那一份被渲染后端整个干掉了（既没返回 Err 也没 panic，例如 access violation 闪退）：
    /// 本进程接着跑，但把 CPU 软件渲染提到降级链最前面
    RetrySoftgl,
    /// 不接管：本进程按原来的降级链自己跑
    Off,
}

/// 命令行里没有任何「用户自己做主」的痕迹时才挂看门狗（纯函数，便于单测）：
/// 显式指定过后端、已经在命令行模式、或者本来就是看门狗换后端重启的下一棒，都不插手。
fn guardable_args(args: &[String]) -> bool {
    args.iter().all(|arg| {
        arg != "--nogui"
            && !arg.starts_with("--renderer=")
            && !arg.starts_with("--gui-attempt=")
            && !arg.starts_with("--gui-handoff=")
    })
}

/// 要不要为这一次启动挂崩溃看门狗。本地没有软件 OpenGL 时插手也没意义（重试还是同一条链）。
fn should_guard(args: &[String], softgl_available: bool) -> bool {
    softgl_available
        && guardable_args(args)
        && std::env::var_os(CRASH_GUARD_ENV).is_none()
        && std::env::var("ARONA_RENDERER")
            .ok()
            .is_none_or(|value| value.trim().is_empty())
        && !crate::runtime::softgl::requested(args)
}

/// 另起一份进程去跑整条渲染降级链，本进程只等它的退出码。
///
/// 为什么需要：进程内的兜链只能处理「返回 Err」和「panic」两种情况，而显卡驱动 /
/// DX12 出问题时常见的是**直接把进程干掉**（闪退，什么都来不及写）——那样最好的那档
/// 一崩，后面所有兜底都没机会跑，用户看到的就是窗口一闪就没。
fn guard_first_launch(args: &[String]) -> Guard {
    let mut child =
        match crate::runtime::relaunch::spawn_self_child(args, &[], &[(CRASH_GUARD_ENV, "1")]) {
            Ok(child) => child,
            Err(err) => {
                crate::runtime::console::eprint_safe(&format!(
                    "[Arona] {err}；改由本进程直接启动管理面板"
                ));
                return Guard::Off;
            }
        };
    match child.wait() {
        Ok(status) if status.success() => Guard::Done,
        Ok(status) => {
            crate::runtime::log::error(format!(
                "管理面板进程异常退出（{status}），最可能是渲染后端把进程干掉了；\
                 本进程改用 CPU 软件渲染档重新启动"
            ));
            Guard::RetrySoftgl
        }
        // 连退出状态都拿不到：那份可能还在跑，本进程绝不能再起一个实例抢端口/数据库
        Err(_) => Guard::Done,
    }
}

/// 启动 GUI（内部会先启动机器人主流程）；返回 Err 表示所有渲染后端都没能创建窗口，
/// 由调用方决定是否回退到命令行模式（见 main.rs）。
pub fn run(args: Vec<String>) -> Result<(), String> {
    let softgl_available = crate::runtime::softgl::dir().is_some();
    let mut crash_fallback = false;
    if should_guard(&args, softgl_available) {
        match guard_first_launch(&args) {
            Guard::Done => return Ok(()),
            Guard::RetrySoftgl => crash_fallback = true,
            Guard::Off => {}
        }
    }
    let candidates = renderer_candidates(&args, crash_fallback);
    let total = candidates.len();
    // 看门狗换后端时会带上 --gui-attempt=N：跳过已经试过（并且卡死）的那几个
    let skip = crate::find_arg(&args, "--gui-attempt=")
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0)
        .min(total);
    // 看门狗每换一次后端就 +1，防止一直在两个后端之间重启
    let handoff = crate::find_arg(&args, "--gui-handoff=")
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(0);

    // 软件 OpenGL 必须在任何 GL 调用（也必须在创建任何线程）之前把 DLL 搜索目录塞好；
    // 只要候选链里有一个要用软渲染，就在这里统一启用
    if candidates[skip..].iter().any(|attempt| attempt.softgl) {
        crate::runtime::softgl::activate();
    }

    let runtime = crate::runtime::runtime_builder()
        .build()
        .map_err(|err| format!("创建 tokio 运行时失败: {err}"))?;
    let handle = runtime.handle().clone();
    // 面板线程没有 runtime 上下文，插件在面板上被停用→重新启用时要靠这个句柄投递任务
    crate::runtime::reactor::set(handle.clone());
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let bot_args = args.clone();
    let bot = handle.spawn(async move {
        if let Err(err) = crate::run_bot(bot_args, Some(shutdown_rx)).await {
            crate::runtime::crash::report("机器人运行失败", &err);
        }
    });

    // 不等机器人就绪：先让窗口显示出来，连接状态由面板自行轮询/刷新
    // 这里的尺寸是「逻辑点」，winit 会按屏幕缩放比换算成物理像素（150% 屏上开出 1800x1170）。
    // 换算成立的前提是 assets/arona.manifest 声明了 DPI 感知，别把它删掉。
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1200.0, 780.0])
        .with_min_inner_size([900.0, 560.0])
        .with_title(WINDOW_TITLE);
    match load_window_icon() {
        Some(icon) => viewport = viewport.with_icon(icon),
        None => crate::runtime::console::eprint_safe(
            "[Arona] 未能加载窗口图标：内嵌的 assets/arona.png 解不开",
        ),
    }

    // 依次尝试各个渲染后端：能用显卡就用显卡，之后才是随程序附带的软件 OpenGL；
    // 每次尝试都挂看门狗，卡死（wgpu 在部分服务器上会静默卡住）时自动换一个
    let failovers: Vec<Failover> = (0..total)
        .map(|index| failover_for(&candidates, index, softgl_available, handoff))
        .collect();
    let mut errors: Vec<String> = Vec::new();
    let mut outcome: Result<(), String> = Err("没有可用的渲染后端".to_string());
    for ((index, attempt), failover) in candidates.into_iter().enumerate().zip(failovers).skip(skip)
    {
        let (tx, rx) = channel();
        let ready = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        spawn_attempt_watchdog(
            &args,
            attempt.name,
            is_wgpu_renderer(attempt.renderer),
            failover,
            handoff,
            ready.clone(),
            finished.clone(),
        );
        let creator = app_creator(handle.clone(), tx, rx, ready, attempt.name);
        let options = eframe::NativeOptions {
            viewport: viewport.clone(),
            renderer: attempt.renderer,
            wgpu_options: wgpu_options(attempt.flavor),
            ..Default::default()
        };
        crate::runtime::log::info(format!(
            "管理面板启动中（渲染后端: {}）{}",
            attempt.name,
            if index == skip { "" } else { " [备用方案]" }
        ));
        // 渲染后端在初始化阶段 panic（wgpu 历史上出过）时不能带走整个进程：兜底链后面还有
        // 候选，机器人也已经在这个进程的 tokio 运行时里跑起来了。
        let attempt_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            eframe::run_native(WINDOW_TITLE, options, creator)
        }));
        finished.store(true, Ordering::SeqCst);
        let result = match attempt_result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(err.to_string()),
            Err(panic) => Err(format!("初始化时发生 panic: {}", panic_detail(&*panic))),
        };
        match result {
            Ok(()) => {
                outcome = Ok(());
                break;
            }
            Err(reason) => {
                let message = format!("{} 后端启动失败: {reason}", attempt.name);
                crate::runtime::log::warning(&message);
                errors.push(message);
                // main.rs 靠 "后端启动失败" 判断是不是渲染环境的问题，从而决定要不要用
                // 软件 OpenGL(llvmpipe) 重启自己再试一次
                outcome = Err(format!("渲染后端启动失败: {}", errors.join("；")));
            }
        }
    }
    // 关闭窗口 = 关闭机器人
    let _ = shutdown_tx.send(());
    runtime.block_on(async {
        if tokio::time::timeout(std::time::Duration::from_secs(5), bot)
            .await
            .is_err()
        {
            crate::runtime::log::warning("机器人关闭超时，正在结束运行时");
        }
    });
    runtime.shutdown_timeout(std::time::Duration::from_secs(5));
    // 「升级插件」挂的重启标记：正常收尾之后重新拉起自己，新进程加载的是已换好的 dll
    if crate::plugin::upgrade::restart_requested() {
        crate::runtime::log::info("插件已更新，正在重启框架");
        // 失败绝不能吞：用户面前是"关掉就没回来"，日志里必须留一句为什么
        if let Err(err) = crate::runtime::relaunch::spawn_self(
            &args,
            &[],
            &[("ARONA_START_DELAY_MS", "1500")],
            &[CRASH_GUARD_ENV],
            &[],
            &["--gui-attempt=", "--gui-handoff="],
        ) {
            crate::runtime::log::error(format!("自动重启失败，请手动启动框架：{err}"));
        }
    }
    outcome
}

/// panic 载荷里的信息（`String`/`&str` 之外只能给出通用提示）
fn panic_detail(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_string()
    } else {
        "无法解析的 panic 载荷".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::renderer::candidates_for;

    /// 崩溃看门狗的适用范围：只在「什么都没指定」的首启动插手
    #[test]
    fn crash_guard_only_for_plain_launch() {
        let arg = |values: &[&str]| -> Vec<String> {
            values.iter().map(|value| value.to_string()).collect()
        };
        assert!(guardable_args(&arg(&["arona-rs.exe"])));
        // 用户自己做主 / 已经是命令行模式 / 看门狗重启的下一棒
        assert!(!guardable_args(&arg(&["arona-rs.exe", "--renderer=wgpu"])));
        assert!(!guardable_args(&arg(&["arona-rs.exe", "--nogui"])));
        assert!(!guardable_args(&arg(&["arona-rs.exe", "--gui-attempt=2"])));
        assert!(!guardable_args(&arg(&["arona-rs.exe", "--gui-handoff=1"])));
        // 没有软件 OpenGL 兜底时不插手：重试还是同一条链，白白多起一个进程
        assert!(!should_guard(&arg(&["arona-rs.exe"]), false));
    }

    /// 卡死换后端：wgpu 卡住时直接跳到另一族（软渲染），不用把 wgpu 几档配置各等一遍超时
    #[test]
    fn failover_jumps_across_renderer_families() {
        let no_icd = candidates_for(None, false, true, false, true);
        // [wgpu x4, 软渲染]：第一个 wgpu 卡死 -> 直接跳到软渲染
        assert_eq!(next_family_index(&no_icd, 0), Some(4));
        assert_eq!(next_family_index(&no_icd, 3), Some(4));
        // 软渲染卡死 -> 后面没有别的族了
        assert_eq!(next_family_index(&no_icd, 4), None);

        // [glow(硬件), wgpu x4]：硬件 glow 卡死 -> 跳到第一个 wgpu
        let desktop = candidates_for(None, true, true, false, true);
        assert_eq!(next_family_index(&desktop, 0), Some(1));
    }

    /// 卡死换后端只换有限次：软渲染与 wgpu 互相踢皮球会在两个进程间无限重启
    #[test]
    fn failover_stops_after_max_handoffs() {
        let no_icd = candidates_for(None, false, true, false, true);
        assert!(matches!(
            failover_for(&no_icd, 0, true, 0),
            Failover::Attempt(4)
        ));
        assert!(matches!(
            failover_for(&no_icd, 0, true, MAX_HANDOFFS),
            Failover::NoGui
        ));
        // 软渲染自己卡死、后面又没有别的族 -> 命令行模式（不会回头再试 wgpu）
        assert!(matches!(failover_for(&no_icd, 4, true, 0), Failover::NoGui));

        // 强制 --renderer=wgpu（候选里没有软渲染）卡死时：转到软件 OpenGL 再试一次
        let forced = candidates_for(Some("wgpu"), true, true, false, false);
        assert!(matches!(
            failover_for(&forced, 0, true, 0),
            Failover::Softgl
        ));
        assert!(matches!(
            failover_for(&forced, 0, false, 0),
            Failover::NoGui
        ));
    }

    /// 看门狗超时时间：wgpu 默认 6 秒（卡死就早点换），glow/软渲染 20 秒；
    /// ARONA_GUI_TIMEOUT 可统一覆盖，0 表示关闭
    #[test]
    fn gui_ready_timeout_is_configurable() {
        // SAFETY: 只在本用例里读写这个变量，键名与其它用例不冲突
        unsafe { std::env::set_var("ARONA_GUI_TIMEOUT", "0") };
        assert!(gui_ready_timeout(true).is_none(), "0 表示关闭看门狗");
        unsafe { std::env::set_var("ARONA_GUI_TIMEOUT", "5") };
        assert_eq!(
            gui_ready_timeout(true),
            Some(std::time::Duration::from_secs(5))
        );
        assert_eq!(
            gui_ready_timeout(false),
            Some(std::time::Duration::from_secs(5))
        );
        unsafe { std::env::set_var("ARONA_GUI_TIMEOUT", "0.5") };
        assert_eq!(
            gui_ready_timeout(true),
            Some(std::time::Duration::from_millis(500)),
            "支持小数秒（便于试验/快速排障）"
        );
        unsafe { std::env::remove_var("ARONA_GUI_TIMEOUT") };
        assert_eq!(
            gui_ready_timeout(true),
            Some(std::time::Duration::from_secs(6)),
            "wgpu 默认 6 秒"
        );
        assert_eq!(
            gui_ready_timeout(false),
            Some(std::time::Duration::from_secs(20)),
            "glow/软渲染默认 20 秒"
        );
    }
}
