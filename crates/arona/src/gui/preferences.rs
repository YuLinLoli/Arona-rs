use crate::runtime::paths;
use eframe::egui;

/// 界面外观偏好（持久化到 config/gui.txt）
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(super) enum ThemePref {
    /// 跟随系统（首次启动的默认值）
    System,
    /// 白天模式：浅色背景 + 黑色文字
    Light,
    /// 黑夜模式：深色背景 + 白色文字
    Dark,
}

impl ThemePref {
    pub(super) fn label(self) -> &'static str {
        match self {
            ThemePref::System => "跟随系统",
            ThemePref::Light => "白天模式",
            ThemePref::Dark => "黑夜模式",
        }
    }

    /// 写进 gui.txt 的值
    fn key(self) -> &'static str {
        match self {
            ThemePref::System => "system",
            ThemePref::Light => "light",
            ThemePref::Dark => "dark",
        }
    }

    fn parse(text: &str) -> ThemePref {
        match text.trim().to_ascii_lowercase().as_str() {
            "light" | "day" => ThemePref::Light,
            "dark" | "night" => ThemePref::Dark,
            _ => ThemePref::System,
        }
    }

    pub(super) fn to_egui(self) -> egui::ThemePreference {
        match self {
            ThemePref::System => egui::ThemePreference::System,
            ThemePref::Light => egui::ThemePreference::Light,
            ThemePref::Dark => egui::ThemePreference::Dark,
        }
    }
}

pub(super) fn save_theme(pref: ThemePref) {
    save_prefs(GuiPrefs {
        theme: pref,
        ..load_prefs()
    });
}

/// 点窗口右上角那个 × 时做什么。
///
/// 出厂是 [`CloseAction::Ask`]：第一次关窗一定先问清楚。机器人是长期在后台跑的东西，
/// 用户点 × 通常只想"把面板收起来"，而不是"把整台机器停掉"——但也不是所有人都这么想，
/// 所以别替他猜，问一次、记住答案就好。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CloseAction {
    Ask,
    /// 收进托盘，机器人继续跑
    Tray,
    /// 直接退出（连机器人一起停）
    Quit,
}

impl CloseAction {
    fn key(self) -> &'static str {
        match self {
            CloseAction::Ask => "ask",
            CloseAction::Tray => "tray",
            CloseAction::Quit => "quit",
        }
    }

    fn parse(text: &str) -> Option<CloseAction> {
        match text.trim().to_ascii_lowercase().as_str() {
            "ask" => Some(CloseAction::Ask),
            "tray" | "minimize" | "min" => Some(CloseAction::Tray),
            "quit" | "exit" => Some(CloseAction::Quit),
            _ => None,
        }
    }
}

/// GUI 的持久化偏好：外观 + 关窗行为，一起写进 `config/gui.txt`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct GuiPrefs {
    pub(super) theme: ThemePref,
    pub(super) close: CloseAction,
}

/// 读偏好。**兼容老格式**：以前这个文件里只有一行裸主题值（`dark`），
/// 现在改成 `键=值`；遇到没有 `=` 的行仍按主题解析，老用户的设置不会丢。
pub(super) fn load_prefs() -> GuiPrefs {
    std::fs::read_to_string(paths::gui_preference_file())
        .map(|text| parse_prefs(&text))
        .unwrap_or(GuiPrefs {
            theme: ThemePref::System,
            close: CloseAction::Ask,
        })
}

/// 解析 `config/gui.txt` 的正文（纯函数，便于单测）
fn parse_prefs(text: &str) -> GuiPrefs {
    let mut prefs = GuiPrefs {
        theme: ThemePref::System,
        close: CloseAction::Ask,
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match line.split_once('=') {
            Some((key, value)) => match key.trim() {
                "theme" => prefs.theme = ThemePref::parse(value),
                "close" => {
                    if let Some(action) = CloseAction::parse(value) {
                        prefs.close = action;
                    }
                }
                _ => {}
            },
            // 老格式：整行就是主题值
            None => prefs.theme = ThemePref::parse(line),
        }
    }
    prefs
}

/// 序列化成文件正文（纯函数，便于单测）
fn prefs_text(prefs: GuiPrefs) -> String {
    format!("theme={}\nclose={}\n", prefs.theme.key(), prefs.close.key())
}

pub(super) fn save_prefs(prefs: GuiPrefs) {
    let _ = std::fs::write(paths::gui_preference_file(), prefs_text(prefs));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 老版本 `gui.txt` 只有一行裸主题值（`dark`）：升级后不能把用户的外观设置读丢，
    /// 也不能因为文件里没写关窗行为就擅自替他决定（默认仍是问一次）。
    #[test]
    fn legacy_single_line_pref_still_reads() {
        let prefs = parse_prefs("dark\n");
        assert_eq!(prefs.theme, ThemePref::Dark);
        assert_eq!(prefs.close, CloseAction::Ask);
    }

    #[test]
    fn prefs_roundtrip_and_unknown_values_fall_back() {
        let prefs = GuiPrefs {
            theme: ThemePref::Light,
            close: CloseAction::Tray,
        };
        assert_eq!(parse_prefs(&prefs_text(prefs)), prefs);

        // 手改坏了：主题回落到跟随系统、关窗回落到「问」。
        // 关键是**不能**回落成 quit——写错一个词不该让程序下次被点一下就退掉。
        let broken = parse_prefs("theme=???\nclose=???\n");
        assert_eq!(broken.theme, ThemePref::System);
        assert_eq!(broken.close, CloseAction::Ask);
    }

    /// 三个关闭行为都要能原样存取；`quit` 是唯一允许"下次直接退"的值
    #[test]
    fn close_action_keys_are_stable() {
        for action in [CloseAction::Ask, CloseAction::Tray, CloseAction::Quit] {
            assert_eq!(CloseAction::parse(action.key()), Some(action));
        }
        assert_eq!(CloseAction::parse("min"), Some(CloseAction::Tray));
        assert_eq!(CloseAction::parse("whatever"), None);
    }

    /// 外观偏好的读写：gui.txt 里的值必须能原样读回来
    #[test]
    fn theme_pref_roundtrip() {
        for pref in [ThemePref::System, ThemePref::Light, ThemePref::Dark] {
            assert_eq!(ThemePref::parse(pref.key()), pref);
        }
        assert_eq!(ThemePref::parse("light\n"), ThemePref::Light);
        assert_eq!(ThemePref::parse("  Dark  "), ThemePref::Dark);
        assert_eq!(ThemePref::parse(""), ThemePref::System);
        assert_eq!(ThemePref::parse("乱写的"), ThemePref::System);
    }
}
