//! 托盘图标：关窗最小化后的落脚点。
//!
//! 为什么用 `tray-icon` 而不是自己调 `Shell_NotifyIcon`：那套 API 要自己建隐藏窗口、
//! 手工分派 `WM_APP` 消息、还要管 `TaskbarCreated`（explorer 重启后图标会消失，得重加）。
//! `tray-icon` 在 Windows 上自己起一个消息线程并处理这些，宿主只要轮询它的事件通道。
//!
//! 事件通道是**进程级全局**的（`MenuEvent::receiver` / `TrayIconEvent::receiver`），
//! 所以托盘只做一个实例、长期存活：`AronaGui` 里那份 `Option<Tray>` 被 drop 时，
//! 图标跟着消失。这也意味着它不能每帧重建——重建等于反复摘挂图标，任务栏会闪。
//!
//! 只有 Windows 有托盘（内嵌的窗口图标也是 PNG 直出 RGBA）；Linux 版本来就不含 GUI。

use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// 托盘上能发出的两件事
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayAction {
    /// 左键单击，或菜单里的「打开管理面板」：把窗口叫回前台
    Open,
    /// 菜单里的「退出 Arona-rs」：真退出（连机器人一起停）
    Quit,
}

/// 托盘图标本体。字段里的 `icon` 只为了持有它——drop 即从任务栏消失。
pub struct Tray {
    _icon: TrayIcon,
    stop_watching: Option<std::sync::mpsc::Sender<()>>,
    open_id: tray_icon::menu::MenuId,
    quit_id: tray_icon::menu::MenuId,
}

impl Tray {
    /// 用窗口图标那份 RGBA 建托盘。建不起来（系统不允许、图标尺寸不对）时返回 `None`，
    /// 界面照常能用，只是关窗时只能选「退出」——不该让一个托盘拖垮整个面板。
    pub fn new(rgba: Vec<u8>, width: u32, height: u32) -> Option<Tray> {
        let icon = Icon::from_rgba(rgba, width, height).ok()?;
        let menu = Menu::new();
        let open = MenuItem::new("打开管理面板", true, None);
        let quit = MenuItem::new("退出 Arona-rs", true, None);
        // 分隔线是 `muda` 的预定义项：不加它，两个菜单项贴在一起，误点的概率明显变高
        menu.append_items(&[&open, &PredefinedMenuItem::separator(), &quit])
            .ok()?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            // 左键**不弹菜单**：只做「把面板叫回来」。tray-icon 默认是左键也弹菜单，
            // 结果是点一下既弹菜单又要唤回窗口，两个动作抢焦点，用起来像卡了一下。
            // 右键仍然弹菜单（打开面板 / 退出）。
            .with_menu_on_left_click(false)
            .with_tooltip("Arona 管理面板（左键打开，右键菜单）")
            .with_icon(icon)
            .build()
            .ok()?;
        Some(Tray {
            _icon: tray,
            stop_watching: None,
            open_id: open.id().clone(),
            quit_id: quit.id().clone(),
        })
    }

    /// 起一个收货线程，把托盘事件翻成 [`super::Msg::Tray`]。
    ///
    /// 为什么不是每帧 `try_recv`：**窗口收进托盘后就不再渲染**，`update` 也不会再被调，
    /// 那时候没人轮询就等于托盘彻底失灵。这个线程是唯一能把"用户点了图标"变成一次唤醒
    /// 的地方——它发出消息后调 `request_repaint()`，主线程才会跑一帧把窗口显示出来。
    ///
    pub fn start_watching(
        &mut self,
        panel: Panel,
        tx: std::sync::mpsc::Sender<super::Msg>,
        ctx: super::egui::Context,
    ) {
        let (stop, stopped) = std::sync::mpsc::channel();
        self.stop_watching = Some(stop);
        let open_id = self.open_id.clone();
        let quit_id = self.quit_id.clone();
        std::thread::spawn(move || {
            loop {
                let mut action = None;
                if let Ok(event) = TrayIconEvent::receiver().try_recv() {
                    // 只认「左键抬起」：按下也认的话，点一下会闪两次（按下+抬起各一次）
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        action = Some(TrayAction::Open);
                    }
                }
                if let Ok(event) = MenuEvent::receiver().try_recv() {
                    if event.id == open_id {
                        action = Some(TrayAction::Open);
                    } else if event.id == quit_id {
                        action = Some(TrayAction::Quit);
                    }
                }
                if let Some(action) = action {
                    // 关键一步：先用 Win32 把窗口叫出来，别指望 egui 的 update 去处理。
                    // 窗口藏着的时候它根本不跑，消息发过去只会烂在队列里。
                    match action {
                        TrayAction::Open => {
                            let shown = panel.show();
                            crate::runtime::log::info(if shown {
                                "托盘：打开管理面板"
                            } else {
                                "托盘：收到打开请求，但没找到面板窗口（标题被人改过？）"
                            });
                        }
                        TrayAction::Quit => {
                            let closed = panel.request_quit();
                            crate::runtime::log::info(if closed {
                                "托盘：收到退出请求，正在停止机器人并退出"
                            } else {
                                "托盘：收到退出请求，但没找到面板窗口，正在走备用路径"
                            });
                        }
                    }
                    // 面板已经关了（接收端断了）就收工，别留一个空转线程
                    if tx.send(super::Msg::Tray(action)).is_err() {
                        break;
                    }
                    // 兜底：窗口没找着的情况下，至少让 egui 试着跑一帧
                    ctx.request_repaint();
                }
                // Tray 析构时发送端断开，空闲线程也能立即退出。
                if stopped.recv_timeout(std::time::Duration::from_millis(80))
                    != Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                {
                    break;
                }
            }
        });
    }
}

/// eframe 创建的主窗口。托盘线程在窗口隐藏时也能唤回同一个窗口。
#[derive(Clone, Copy)]
pub(super) struct Panel {
    #[cfg(windows)]
    hwnd: isize,
}

impl Panel {
    pub(super) fn from_context(_cc: &eframe::CreationContext<'_>) -> Self {
        #[cfg(windows)]
        {
            use wgpu::rwh::{HasWindowHandle, RawWindowHandle};
            let hwnd = match _cc.window_handle().map(|handle| handle.as_raw()) {
                Ok(RawWindowHandle::Win32(window)) => window.hwnd.get(),
                _ => 0,
            };
            Self { hwnd }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }

    fn show(self) -> bool {
        #[cfg(windows)]
        if self.is_own_window() {
            // SAFETY: 句柄来自本实例的根视口，调用前已检查所属进程。
            unsafe {
                ShowWindowAsync(self.hwnd, 9); // SW_RESTORE
                SetForegroundWindow(self.hwnd);
            }
            return true;
        }
        false
    }

    pub(super) fn request_quit(self) -> bool {
        #[cfg(windows)]
        if self.is_own_window() {
            QUIT_REQUESTED.store(true, std::sync::atomic::Ordering::Release);
            unsafe {
                ShowWindowAsync(self.hwnd, 9); // 隐藏或最小化时也要恢复绘制以处理 WM_CLOSE
                return PostMessageW(self.hwnd, 0x0010, 0, 0) != 0;
            }
        }
        false
    }

    #[cfg(windows)]
    fn is_own_window(self) -> bool {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(self.hwnd, &mut pid) };
        self.hwnd != 0 && pid == std::process::id()
    }
}

static QUIT_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub(super) fn quit_requested() -> bool {
    QUIT_REQUESTED.load(std::sync::atomic::Ordering::Acquire)
}

#[cfg(windows)]
#[link(name = "user32")]
unsafe extern "system" {
    fn ShowWindowAsync(hwnd: isize, cmd: i32) -> i32;
    fn SetForegroundWindow(hwnd: isize) -> i32;
    fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
    fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 托盘要的 RGBA 必须是「宽高相乘正好这么多字节」——窗口图标那份数据满足，
    /// 但尺寸传错（比如把 64 传成 32）会让 `Icon::from_rgba` 直接失败，
    /// 表现为"别的都正常，就是没有托盘图标"，最难查。这里把不变式钉住。
    #[test]
    fn icon_bytes_must_match_the_square_size() {
        let side = 4u32;
        let rgba = vec![0u8; (side * side * 4) as usize];
        assert!(Icon::from_rgba(rgba, side, side).is_ok());

        let short = vec![0u8; 8];
        assert!(
            Icon::from_rgba(short, side, side).is_err(),
            "字节数与宽高对不上时必须报错，而不是画出一张花屏图标"
        );
    }
}
