use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub(super) enum Action {
    Open,
    Quit,
}

pub(super) struct Tray {
    _icon: TrayIcon,
    open: MenuId,
    quit: MenuId,
}

impl Tray {
    pub fn new() -> Option<Self> {
        let data = super::assets::load_window_icon()?;
        let icon = Icon::from_rgba(data.rgba, data.width, data.height).ok()?;
        let menu = Menu::new();
        let open = MenuItem::new("打开管理面板", true, None);
        let quit = MenuItem::new("退出 Arona-rs", true, None);
        menu.append_items(&[&open, &PredefinedMenuItem::separator(), &quit])
            .ok()?;
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("Arona-rs · 单击打开管理面板")
            .with_icon(icon)
            .build()
            .ok()?;
        Some(Self {
            _icon: icon,
            open: open.id().clone(),
            quit: quit.id().clone(),
        })
    }

    pub fn action(&self) -> Option<Action> {
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == self.quit {
                return Some(Action::Quit);
            }
            if event.id == self.open {
                return Some(Action::Open);
            }
        }
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                return Some(Action::Open);
            }
        }
        None
    }
}

// 托盘的 Win32 消息必须由创建图标的核心线程分派，面板进程可以完全退出。
#[cfg(windows)]
pub(super) fn pump(wait_ms: u32) -> bool {
    unsafe {
        MsgWaitForMultipleObjectsEx(
            0,
            std::ptr::null(),
            wait_ms,
            QS_ALLINPUT,
            MWMO_INPUTAVAILABLE,
        );
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            if msg.message == WM_QUIT {
                return false;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    true
}

#[cfg(not(windows))]
pub(super) fn pump(wait_ms: u32) -> bool {
    std::thread::sleep(std::time::Duration::from_millis(wait_ms.into()));
    true
}

pub(super) fn window_handle(_cc: &eframe::CreationContext<'_>) -> isize {
    #[cfg(windows)]
    {
        use wgpu::rwh::{HasWindowHandle, RawWindowHandle};
        if let Ok(RawWindowHandle::Win32(window)) = _cc.window_handle().map(|h| h.as_raw()) {
            return window.hwnd.get();
        }
    }
    0
}

pub(super) fn focus(_window: isize, _child: u32) {
    #[cfg(windows)]
    unsafe {
        let hwnd = _window as windows_sys::Win32::Foundation::HWND;
        let mut pid = 0;
        if GetWindowThreadProcessId(hwnd, &mut pid) != 0 && pid == _child {
            if IsIconic(hwnd) != 0 {
                ShowWindowAsync(hwnd, SW_RESTORE);
            }
            SetForegroundWindow(hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_bytes_must_match_the_square_size() {
        let icon = super::super::assets::load_window_icon().unwrap();
        assert!(Icon::from_rgba(icon.rgba, icon.width, icon.height).is_ok());
        assert!(Icon::from_rgba(vec![0; 8], 4, 4).is_err());
    }
}
