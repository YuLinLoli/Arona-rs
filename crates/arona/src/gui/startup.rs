use super::ipc::{self, Launch};
use super::renderer::{Backend, renderer_candidates, wgpu_options};
use super::{AronaGui, WINDOW_TITLE, assets, service, tray};
use crate::runtime::{self, log};
use eframe::egui;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub(crate) const PANEL_ARG: &str = "--arona-panel";
const RENDERER_ERROR: i32 = 31;

pub(crate) fn run_panel() {
    if let Err(err) = panel_main() {
        runtime::crash::report("面板启动失败", &err);
        std::process::exit(RENDERER_ERROR);
    }
}

fn panel_main() -> Result<(), String> {
    let output = ipc::panel_output().map_err(|err| err.to_string())?;
    let launch: Launch =
        ipc::read_frame(&mut std::io::stdin().lock()).map_err(|err| err.to_string())?;
    runtime::paths::mark_migrated();
    log::install_logger();
    std::panic::set_hook(Box::new(|info| {
        runtime::crash::report("面板异常", &info.to_string())
    }));
    if launch.backend == Backend::Mesa && !runtime::softgl::activate() {
        return Err("软件 OpenGL 运行库不可用".into());
    }
    let client = ipc::Client::connect(output);
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1200.0, 780.0])
        .with_min_inner_size([900.0, 560.0])
        .with_title(WINDOW_TITLE);
    if let Some(icon) = assets::load_window_icon() {
        viewport = viewport.with_icon(icon);
    }
    let mut options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    match launch.backend {
        Backend::Glow | Backend::Mesa => options.renderer = eframe::Renderer::Glow,
        Backend::Wgpu(flavor) => {
            options.renderer = eframe::Renderer::Wgpu;
            options.wgpu_options = wgpu_options(flavor);
        }
    }
    eframe::run_native(
        WINDOW_TITLE,
        options,
        Box::new(move |cc| {
            assets::install_fonts(&cc.egui_ctx);
            client.attach(&cc.egui_ctx);
            Ok(Box::new(AronaGui::new(
                client,
                tray::window_handle(cc),
                launch.tray,
                launch.tab,
                launch.backend.name(),
            )))
        }),
    )
    .map_err(|err| err.to_string())
}

fn deadline(backend: Backend, fallback: bool, configured: Option<&str>) -> Option<Duration> {
    let default = if matches!(backend, Backend::Wgpu(_)) {
        6.0
    } else {
        20.0
    };
    let secs = configured
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .filter(|_| !(fallback && matches!(backend, Backend::Mesa)))
        .unwrap_or(default);
    (secs > 0.0).then(|| Duration::from_secs_f64(secs.min(3600.0)))
}

struct Panel {
    child: Child,
    session: Arc<service::Session>,
    deadline: Option<Instant>,
    backend: Backend,
    disconnect: Option<Instant>,
}

impl Panel {
    fn spawn(
        launch: Launch,
        fallback: bool,
        started: Instant,
        handle: &tokio::runtime::Handle,
    ) -> std::io::Result<Self> {
        let backend = launch.backend;
        let mut child = Command::new(std::env::current_exe()?)
            .arg(PANEL_ARG)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let timeout = deadline(
            backend,
            fallback,
            std::env::var("ARONA_GUI_TIMEOUT").ok().as_deref(),
        );
        let session = service::serve(
            child.stdout.take().unwrap(),
            child.stdin.take().unwrap(),
            launch,
            handle.clone(),
            started,
        );
        log::info(format!(
            "管理面板进程 {} 启动中（{}）",
            child.id(),
            backend.name()
        ));
        Ok(Self {
            child,
            session,
            deadline: timeout.map(|t| Instant::now() + t),
            backend,
            disconnect: None,
        })
    }

    fn focus(&self) {
        tray::focus(self.session.window.load(Ordering::Acquire), self.child.id());
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn next_backend(choices: &[Backend], index: usize, crashed: bool, timeout: bool) -> Option<usize> {
    let remaining = index + 1..choices.len();
    if crashed
        && let Some(mesa) = remaining
            .clone()
            .find(|&i| matches!(choices[i], Backend::Mesa))
    {
        return Some(mesa);
    }
    remaining.into_iter().find(|&i| {
        !(timeout
            && matches!(
                (choices[index], choices[i]),
                (Backend::Wgpu(_), Backend::Wgpu(_))
            ))
    })
}

pub fn run(args: Vec<String>) -> Result<(), String> {
    let runtime = runtime::runtime_builder()
        .build()
        .map_err(|err| err.to_string())?;
    let handle = runtime.handle().clone();
    runtime::reactor::set(handle.clone());
    let started = Instant::now();
    let tray = tray::Tray::new();
    if tray.is_none() {
        log::warning("无法建立系统托盘，关闭面板时可选择退出程序");
    }
    let choices = renderer_candidates(&args);
    let (shutdown, stop) = tokio::sync::oneshot::channel();
    let mut bot = handle.spawn(crate::run_bot(args.clone(), Some(stop)));
    let mut next = Some(0);
    let mut selected = 0;
    let mut panel: Option<Panel> = None;
    let mut restart = None;
    let mut console = false;
    let mut reopen = false;
    let mut tab = super::Tab::Overview;
    while !bot.is_finished() {
        if crate::plugin::upgrade::restart_requested() {
            let at = restart.get_or_insert_with(|| Instant::now() + Duration::from_secs(2));
            if Instant::now() >= *at {
                break;
            }
        }
        if let Some(index) = next.take() {
            selected = index;
            let launch = Launch {
                backend: choices[index],
                tray: tray.is_some(),
                tab,
            };
            match Panel::spawn(launch, index > 0, started, &handle) {
                Ok(open) => panel = Some(open),
                Err(err) => {
                    log::error(format!("启动管理面板失败：{err}"));
                    console = true;
                }
            }
        }
        if let Some(open) = panel.as_mut() {
            if open.session.quit.load(Ordering::Acquire) {
                break;
            }
            let ready = open.session.ready.load(Ordering::Acquire);
            let timed_out = !ready && open.deadline.is_some_and(|at| Instant::now() >= at);
            let status = open.child.try_wait();
            // 关闭确认发出后，渲染驱动可能在销毁窗口时卡住，不能阻塞下一次打开。
            if open.session.broken.load(Ordering::Acquire)
                || open.session.hiding.load(Ordering::Acquire)
            {
                open.disconnect.get_or_insert_with(Instant::now);
            }
            let disconnected = open
                .disconnect
                .is_some_and(|since| since.elapsed() >= Duration::from_secs(1));
            if timed_out || !matches!(status, Ok(None)) || disconnected {
                let status = status.ok().flatten();
                if open.session.quit.load(Ordering::Acquire) {
                    break;
                }
                let name = open.backend.name();
                if let Some(last) = open.session.resume.lock().unwrap().take() {
                    tab = last;
                }
                let success = open.session.hiding.load(Ordering::Acquire);
                drop(panel.take());
                if success {
                    log::info("管理面板已退出，机器人继续在后台运行");
                    if tray.is_none() {
                        break;
                    }
                    if reopen {
                        next = Some(selected);
                    }
                } else {
                    let crash =
                        !timed_out && !status.is_some_and(|s| s.code() == Some(RENDERER_ERROR));
                    let reason = if timed_out {
                        "首帧超时"
                    } else if crash {
                        "进程异常退出"
                    } else {
                        "初始化失败"
                    };
                    log::warning(format!("管理面板 {name} {reason}，核心继续运行"));
                    next = next_backend(&choices, selected, crash, timed_out);
                    if next.is_none() {
                        console = true;
                    }
                }
                reopen = false;
            }
        }
        if console {
            runtime::console::attach_console();
            log::warning("所有图形后端均不可用，已切换到命令行，托盘可重试打开面板");
            console = false;
        }
        if next.is_some() {
            continue;
        }
        if !tray::pump(if panel.is_some() { 75 } else { 500 }) {
            break;
        }
        match tray.as_ref().and_then(|t| t.action()) {
            Some(tray::Action::Quit)
                if panel
                    .as_ref()
                    .is_some_and(|p| p.session.changing_plugin.load(Ordering::Acquire)) =>
            {
                log::info("插件检查或替换正在进行，请稍后退出");
            }
            Some(tray::Action::Quit) => break,
            Some(tray::Action::Open) => match &panel {
                Some(open)
                    if open.session.broken.load(Ordering::Acquire)
                        || open.session.hiding.load(Ordering::Acquire) =>
                {
                    reopen = true
                }
                Some(open) => open.focus(),
                None => next = Some(selected),
            },
            None => {}
        }
    }
    drop(panel);
    drop(tray);
    let _ = shutdown.send(());
    runtime.block_on(async {
        match tokio::time::timeout(Duration::from_secs(5), &mut bot).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(err))) => runtime::crash::report("机器人运行失败", &err),
            Ok(Err(err)) => runtime::crash::report("机器人异常退出", &err.to_string()),
            Err(_) => {
                bot.abort();
                log::warning("机器人关闭超时");
            }
        }
    });
    runtime.shutdown_timeout(Duration::from_secs(5));
    if crate::plugin::upgrade::restart_requested()
        && let Err(err) = runtime::relaunch::restart_after_upgrade(&args)
    {
        log::error(format!("自动重启失败，请手动启动框架：{err}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::renderer::WgpuFlavor;

    #[test]
    fn smoke_crash_guard_covers_hardware_attempts_only() {
        let choices = [Backend::Glow, Backend::Wgpu(WgpuFlavor::Dxc), Backend::Mesa];
        assert_eq!(next_backend(&choices, 0, true, false), Some(2));
        assert_eq!(next_backend(&choices, 0, false, false), Some(1));
        assert_eq!(next_backend(&choices, 2, true, false), None);
    }

    #[test]
    fn smoke_failover_stops_after_last_backend() {
        let choices = [
            Backend::Wgpu(WgpuFlavor::Dxc),
            Backend::Wgpu(WgpuFlavor::Fxc),
            Backend::Mesa,
        ];
        assert_eq!(next_backend(&choices, 0, false, true), Some(2));
        assert_eq!(next_backend(&choices, 0, false, false), Some(1));
        assert_eq!(next_backend(&choices, 2, false, true), None);
        assert_eq!(next_backend(&choices[..2], 0, false, true), None);
    }

    #[test]
    fn gui_ready_timeout_is_configurable() {
        let wgpu = Backend::Wgpu(WgpuFlavor::Dxc);
        assert_eq!(deadline(wgpu, false, None), Some(Duration::from_secs(6)));
        assert_eq!(
            deadline(wgpu, false, Some("0.5")),
            Some(Duration::from_millis(500))
        );
        assert_eq!(deadline(Backend::Glow, false, Some("0")), None);
        assert_eq!(
            deadline(Backend::Mesa, true, Some("0.01")),
            Some(Duration::from_secs(20))
        );
    }
}
