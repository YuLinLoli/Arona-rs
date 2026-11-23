//! Arona 管理 GUI（egui/eframe 原生窗口）
//! 功能：插件管理（全局/分群停用）、分群功能开关、群成员黑名单、OneBot 连接配置（支持多实例）与热重载、实时日志。
//! 构建：cargo build --release（GUI 默认启用，--no-default-features 可关闭）；
//! 运行：arona-rs 默认打开本面板，arona-rs --nogui 只启动命令行(黑窗口)
use crate::admin;
use crate::config::onebot::{ConnectionType, OneBotConfig};
use crate::runtime::paths;
use eframe::egui;
use plugin_config::ListEdit;
use preferences::{CloseAction, GuiPrefs, ThemePref, load_prefs, save_prefs, save_theme};
use std::sync::mpsc::{Receiver, Sender};
use style::{
    accent, apply_palette, bar_frame, error_color, ok_color, pane_frame, scroll_y, tab_button,
    theme_combo,
};

mod about;
mod assets;
mod connections;
mod groups;
mod logs;
mod plugin_config;
mod plugins;
mod preferences;
mod renderer;
mod startup;
mod style;
mod tray;

use assets::load_window_icon;
pub use startup::run;

/// 面板窗口标题。
///
/// **这不是随便一个字符串**：托盘线程靠 `FindWindowW` 按标题找窗口来唤回/退出，
/// 标题改了而那边没改，托盘就会变成"点了完全没反应"（窗口还藏着，egui 的 update 也不跑，
/// 没有任何报错）。所以两处都引用这一个常量，并有单测钉住。
pub const WINDOW_TITLE: &str = "Arona 管理面板";

/// 后台任务回传消息
enum Msg {
    Groups(Result<Vec<admin::GroupInfo>, String>),
    Members(i64, Result<Vec<admin::MemberInfo>, String>),
    Note(Result<String, String>),
    /// 托盘上发生的动作。走消息通道而不是每帧轮询：窗口收进托盘后就**不再渲染**，
    /// `update` 也就不会再被调，那时只有托盘线程能把人叫回来。
    Tray(tray::TrayAction),
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Tab {
    Groups,
    Plugins,
    Connections,
    Logs,
    About,
}

/// 这一帧该不该为内存那一格去问操作系统并挂下一次定时器。
/// 平台没报最小化状态（`None`）时按"没最小化"处理——宁可多问一次，也别把这一格永久冻住。
fn should_poll_memory(minimized: Option<bool>) -> bool {
    !minimized.unwrap_or(false)
}

/// 右上角运行状态：绿点=已有活动连接，灰点=还没连上任何 OneBot 实现；
/// 这一组最左边那一格是本进程的工作集内存（`None` 就不画，例如非 Windows 上没有实现）
fn status_chip(ui: &mut egui::Ui, mem: Option<u64>) {
    let dark = ui.visuals().dark_mode;
    let connections = crate::framework::Framework::global()
        .onebot()
        .registry()
        .map(|registry| registry.count())
        .unwrap_or(0);
    let dot = if connections > 0 {
        ok_color(dark)
    } else {
        if dark {
            egui::Color32::from_rgb(120, 130, 145)
        } else {
            egui::Color32::from_rgb(150, 160, 172)
        }
    };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.add(egui::Label::new(egui::RichText::new("●").size(11.0).color(dot)).selectable(false));
        ui.add(
            egui::Label::new(
                egui::RichText::new(format!(
                    "{} 个连接 · v{}",
                    connections,
                    env!("CARGO_PKG_VERSION")
                ))
                .size(12.0)
                .weak(),
            )
            .selectable(false),
        );
        if let Some(bytes) = mem {
            ui.add_space(10.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(crate::runtime::memory::format_working_set(bytes))
                        .size(12.0)
                        .weak(),
                )
                .selectable(false),
            )
            .on_hover_text(
                "框架进程自己的专用工作集——与任务管理器「进程 → 内存」同一口径，每 5 秒采样一次",
            );
        }
    });
}

struct Toast {
    text: String,
    error: bool,
    at: f64,
}

/// 提示文案：配置写入成功时返回给用户看的文字
trait NoteText {
    fn note_text(self) -> String;
}

impl NoteText for String {
    fn note_text(self) -> String {
        self
    }
}

impl NoteText for () {
    fn note_text(self) -> String {
        "已保存并热生效".to_string()
    }
}

struct AronaGui {
    rt: tokio::runtime::Handle,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    tab: Tab,
    // 外观（黑夜/白天）
    theme: ThemePref,
    theme_applied: Option<ThemePref>,
    /// 已下发的配色对应的是深色还是浅色（跟随系统时系统换主题要重刷）
    palette_applied: Option<bool>,
    /// 品牌图（本 crate 的 assets/arona.png），标题栏与空状态用
    icon: Option<egui::TextureHandle>,
    started: bool,
    toast: Option<Toast>,
    // 群管理
    groups: Vec<admin::GroupInfo>,
    groups_error: Option<String>,
    loading_groups: bool,
    group_filter: String,
    selected: Option<i64>,
    // 群成员
    members: Vec<admin::MemberInfo>,
    members_for: Option<i64>,
    members_error: Option<String>,
    loading_members: bool,
    member_filter: String,
    only_blacklisted: bool,
    // 插件管理
    plugins: Vec<admin::PluginInfo>,
    /// 左栏选中的插件 id：这一页改成与「群管理」同形的「列表 + 详情」，只是索引方向反过来
    selected_plugin: Option<String>,
    plugin_filter: String,
    /// 「启用群」里那个待添加的群号输入框（填进去写的是 config.groups，机器人没在的群也能先填）
    plugin_group_input: String,
    /// 插件配置里正在就地编辑的列表条目
    list_edit: Option<ListEdit>,
    /// 插件配置里各列表的「新增」输入框内容，键是配置项路径
    list_inputs: std::collections::BTreeMap<String, String>,
    // OneBot 连接
    onebot: Option<OneBotConfig>,
    onebot_error: Option<String>,
    new_type: ConnectionType,
    expanded: Option<String>,
    /// 右上角那一格的进程内存采样器（5 秒问一次操作系统）
    mem: crate::runtime::memory::Sampler,
    // 实时日志
    log_lines: Vec<crate::runtime::log::LiveLine>,
    log_version: u64,
    log_auto_scroll: bool,
    log_filter: String,
    log_errors_only: bool,
    /// 三类勾选：「全部日志」是另两档的父集，勾上它时另两格直接禁用，
    /// 免得出现"全都勾了却以为在筛"的第三种状态
    log_scope_all: bool,
    log_scope_chat: bool,
    log_scope_plugin: bool,
    log_max: usize,
    // 关于页：调试接口（只读自省端点）
    debug_enabled: bool,
    debug_port: String,
    debug_group: String,
    /// 允许局域网访问（绑 0.0.0.0）。默认关：远程 Agent 需要它，但不该替用户默认开
    debug_lan: bool,
    /// 令牌明文：GUI 里是唯一能看到完整值的地方（用户要复制给 Agent）
    debug_token: String,
    // 关窗 / 托盘
    /// 记住的关窗选择（`Ask` = 每次问）
    close_action: CloseAction,
    /// 正在显示「退出还是最小化」那个弹窗
    confirm_close: bool,
    /// 弹窗里「不再提示」的勾选状态
    confirm_remember: bool,
    /// 已经决定退出：从这一帧起不再拦截关闭请求
    quitting: bool,
    /// 「升级插件」成功后的定时关窗：到点走 [`AronaGui::quit_app`] 放行关闭，
    /// `gui::run` 收尾才会看到重启标记并拉起新进程。None = 没有排期中的重启。
    restart_at: Option<std::time::Instant>,
    /// 窗口是否收在托盘里（决定要不要释放界面缓存）
    hidden: bool,
    /// 托盘图标；建不起来就是 `None`，面板照常可用
    tray: Option<tray::Tray>,
}

impl AronaGui {
    fn new(
        rt: tokio::runtime::Handle,
        tx: Sender<Msg>,
        rx: Receiver<Msg>,
        egui_ctx: egui::Context,
    ) -> AronaGui {
        // 调试接口的开关与端口存在 config/debug.yml（不是 arona.yml：那个结构体跨插件边界，
        // 加字段要抬 ABI）。这里只是把磁盘上的值搬进输入框。
        let debug_settings = crate::debug::load_settings();
        let prefs = load_prefs();
        // 托盘要拿窗口图标那份 RGBA。图标解不出来（资源缺了）就不建托盘，
        // 面板本身照常用——关窗时只能选退出。
        let tray = match load_window_icon() {
            Some(data) => {
                let built = tray::Tray::new(data.rgba, data.width, data.height);
                match &built {
                    // 事件用独立线程收：窗口收进托盘后不再渲染，`update` 也不再被调，
                    // 只有这个线程能把"用户点了图标"翻译成一次唤醒
                    Some(tray) => tray.start_watching(tx.clone(), egui_ctx.clone()),
                    None => crate::runtime::log::warning(
                        "托盘图标创建失败（系统不允许或图标尺寸不对）：关闭窗口时只能选择退出",
                    ),
                }
                built
            }
            None => None,
        };
        AronaGui {
            rt,
            tx,
            rx,
            tab: Tab::Groups,
            theme: prefs.theme,
            theme_applied: None,
            palette_applied: None,
            icon: None,
            started: false,
            toast: None,
            groups: Vec::new(),
            groups_error: None,
            loading_groups: false,
            group_filter: String::new(),
            selected: None,
            members: Vec::new(),
            members_for: None,
            members_error: None,
            loading_members: false,
            member_filter: String::new(),
            only_blacklisted: false,
            plugins: Vec::new(),
            selected_plugin: None,
            plugin_filter: String::new(),
            plugin_group_input: String::new(),
            list_edit: None,
            list_inputs: std::collections::BTreeMap::new(),
            onebot: None,
            onebot_error: None,
            new_type: ConnectionType::WebSocket,
            expanded: None,
            mem: crate::runtime::memory::Sampler::new(crate::runtime::memory::SAMPLE_GAP),
            log_lines: Vec::new(),
            log_version: 0,
            log_auto_scroll: true,
            log_filter: String::new(),
            log_errors_only: false,
            log_scope_all: true,
            log_scope_chat: false,
            log_scope_plugin: false,
            log_max: 500,
            debug_enabled: debug_settings.enabled,
            debug_port: debug_settings.port.to_string(),
            debug_lan: debug_settings.lan,
            debug_group: if debug_settings.group > 0 {
                debug_settings.group.to_string()
            } else {
                String::new()
            },
            debug_token: debug_settings.token,
            close_action: prefs.close,
            confirm_close: false,
            confirm_remember: false,
            quitting: false,
            restart_at: None,
            hidden: false,
            tray,
        }
    }

    // ==================== 关窗 / 托盘 ====================

    /// 拦截窗口关闭请求，按记住的选择决定「问 / 收托盘 / 真退出」。
    fn handle_close(&mut self, ctx: &egui::Context) {
        if !ctx.input(|input| input.viewport().close_requested()) {
            return;
        }
        // 已经决定退出：这一次放行，让 eframe 正常返回。
        // 托盘那条路不经过消息队列（窗口藏着时没人消费消息），所以还要看那个原子标志。
        if self.quitting || tray::panel::quit_requested() {
            self.quitting = true;
            return;
        }
        // 其余情况一律先取消这次关闭，再按偏好走后续动作
        ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        match self.close_action {
            CloseAction::Quit => self.quit_app(ctx),
            CloseAction::Tray => self.hide_to_tray(ctx),
            CloseAction::Ask => self.confirm_close = true,
        }
    }

    /// 收进托盘：窗口不可见、机器人继续跑，界面缓存当场放掉。
    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        // 这里**不能**用 `if self.hidden { return }` 提前退出：托盘的「打开」是 Win32 直接
        // 显示窗口的，`hidden` 标记要等下一帧 Msg 才同步；那一小段窗口里用户点 ×，
        // 会被这条 early-return 吞掉，表现成"关不掉"。重复隐藏本身没有副作用。
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        self.hidden = true;
        self.confirm_close = false;
        self.release_ui_memory();
        crate::runtime::log::info(
            "管理面板已收进托盘：界面缓存（列表/日志/纹理）已释放，机器人与插件照常运行",
        );
    }

    /// 从托盘叫回前台。叫回来之后重新拉数据——隐藏时那些都被清掉了。
    fn show_window(&mut self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        if self.hidden {
            self.hidden = false;
            // `started=false` 会在本帧末尾重新拉群列表；日志版本归零则整段重取
            self.started = false;
            self.log_version = 0;
            crate::runtime::log::info("管理面板已从托盘唤回");
        }
    }

    /// 真退出：放行关闭请求。eframe 返回后 `gui::run` 会停机器人并退出进程。
    fn quit_app(&mut self, ctx: &egui::Context) {
        if self.quitting {
            return;
        }
        self.quitting = true;
        self.confirm_close = false;
        if self.hidden {
            // 隐藏的窗口不渲染，`Close` 命令没人处理就会"点了退出却没退"。
            // 先把它叫回可见，下一帧的 `close_requested` 才走得到放行那一条。
            // 视觉上会闪一下——这一点点闪烁比退不掉强。
            self.hidden = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        ctx.request_repaint();
    }

    /// 把界面这一层的内存还掉。
    ///
    /// 边界要说清楚：**窗口、渲染上下文与 GPU 资源回收不了**——winit 一个进程只能有一个
    /// 事件循环，窗口销毁后没法再建回来，所以这部分只能随进程常驻。能还的是数据：
    /// 日志行（GUI 这份副本最多能跟全局环形缓冲一样大，8 MB 量级）、群/成员/插件列表、
    /// 品牌图纹理。这也正是"弹出就加载"的实现方式：隐藏时清空，显示时 `started` 归零重拉。
    fn release_ui_memory(&mut self) {
        self.icon = None;
        self.log_lines = Vec::new();
        self.log_lines.shrink_to_fit();
        self.groups = Vec::new();
        self.groups.shrink_to_fit();
        self.members = Vec::new();
        self.members.shrink_to_fit();
        self.plugins = Vec::new();
        self.plugins.shrink_to_fit();
        self.onebot = None;
        self.selected = None;
        self.selected_plugin = None;
        self.members_for = None;
        self.groups_error = None;
        self.members_error = None;
        self.onebot_error = None;
        self.toast = None;
    }

    /// 「退出还是最小化」那个弹窗，居中画在所有页之上。
    fn confirm_dialog(&mut self, ctx: &egui::Context) {
        if !self.confirm_close {
            return;
        }
        let mut remember = self.confirm_remember;
        let mut decision: Option<CloseAction> = None;
        let mut cancel = false;
        let tray_missing = self.tray.is_none();
        egui::Window::new("关闭窗口")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_min_width(400.0);
                ui.label(
                    "退出会连同机器人与插件一起停掉；最小化则收进托盘，\
                     机器人和插件继续在后台跑，点托盘图标随时回来。",
                );
                ui.add_space(8.0);
                ui.checkbox(&mut remember, "记住这个选择，以后不再弹出");
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("最小化到托盘").clicked() {
                        decision = Some(CloseAction::Tray);
                    }
                    if ui.button("退出程序").clicked() {
                        decision = Some(CloseAction::Quit);
                    }
                    if ui.button("取消").clicked() {
                        cancel = true;
                    }
                });
                if tray_missing {
                    ui.add_space(6.0);
                    ui.weak("注意：本次运行没能创建托盘图标，最小化后只能用任务管理器结束进程。");
                }
            });
        self.confirm_remember = remember;
        if let Some(action) = decision {
            self.confirm_close = false;
            if remember {
                self.close_action = action;
                save_prefs(GuiPrefs {
                    theme: self.theme,
                    close: action,
                });
            }
            match action {
                CloseAction::Tray => self.hide_to_tray(ctx),
                CloseAction::Quit => self.quit_app(ctx),
                CloseAction::Ask => {}
            }
        } else if cancel {
            self.confirm_close = false;
        }
    }

    fn spawn<F>(&self, ctx: &egui::Context, future: F)
    where
        F: std::future::Future<Output = Msg> + Send + 'static,
    {
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let message = future.await;
            let _ = tx.send(message);
            ctx.request_repaint();
        });
    }

    fn note<T: NoteText>(&mut self, result: Result<T, String>) {
        let (text, error) = match result {
            Ok(value) => (value.note_text(), false),
            Err(err) => (err, true),
        };
        self.toast = Some(Toast {
            text,
            error,
            at: now_secs(),
        });
    }

    /// 载入品牌图（只解码一次，之后复用 egui 的纹理）
    fn ensure_icon(&mut self, ctx: &egui::Context) {
        if self.icon.is_some() {
            return;
        }
        const PNG: &[u8] = include_bytes!("../../assets/arona.png");
        let Ok(rgba) = image::load_from_memory(PNG).map(|image| image.to_rgba8()) else {
            return;
        };
        let size = [rgba.width() as usize, rgba.height() as usize];
        let image = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
        self.icon = Some(ctx.load_texture("arona-icon", image, egui::TextureOptions::LINEAR));
    }

    /// 空状态：居中放一张品牌图 + 两句说明，比孤零零一行小箭头友好
    ///
    /// 用 `vertical_centered` 而不是 `centered_and_justified`：后者沿主方向（这里就是纵向）
    /// 也做 justify，图标会被拉高、两句说明直接被顶到面板外面看不见。
    /// 折行宽度靠 `set_width` 限定，否则说明文字按内容收缩，长句子会溢出右边界。
    fn empty_state(&self, ui: &mut egui::Ui, title: &str, hint: &str) {
        let width = ui.available_width().min(460.0);
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.26).max(24.0));
            if let Some(icon) = &self.icon {
                ui.add(
                    egui::Image::from_texture(icon)
                        .max_size(egui::vec2(104.0, 104.0))
                        .sense(egui::Sense::hover()),
                );
            }
            ui.add_space(14.0);
            ui.set_width(width);
            ui.add(
                egui::Label::new(egui::RichText::new(title).strong().size(16.0))
                    .selectable(false)
                    .wrap_mode(egui::TextWrapMode::Wrap),
            );
            ui.add(
                egui::Label::new(egui::RichText::new(hint).weak())
                    .selectable(false)
                    .wrap_mode(egui::TextWrapMode::Wrap),
            );
        });
    }

    fn drain(&mut self, ctx: &egui::Context) {
        while let Ok(message) = self.rx.try_recv() {
            match message {
                Msg::Groups(result) => {
                    self.loading_groups = false;
                    match result {
                        Ok(groups) => {
                            self.groups = groups;
                            self.groups_error = None;
                            if let Some(selected) = self.selected {
                                if !self.groups.iter().any(|info| info.group_id == selected) {
                                    self.selected = None;
                                }
                            }
                        }
                        Err(err) => self.groups_error = Some(err),
                    }
                }
                Msg::Members(group_id, result) => {
                    self.loading_members = false;
                    match result {
                        Ok(members) => {
                            self.members = members;
                            self.members_for = Some(group_id);
                            self.members_error = None;
                        }
                        Err(err) => self.members_error = Some(err),
                    }
                }
                Msg::Note(result) => {
                    self.note(result);
                    if self.tab == Tab::Connections {
                        // 热重载后连接状态变化，无需重载配置
                    }
                }
                Msg::Tray(action) => match action {
                    tray::TrayAction::Open => self.show_window(ctx),
                    tray::TrayAction::Quit => self.quit_app(ctx),
                },
            }
        }
        if let Some(toast) = &self.toast {
            if now_secs() - toast.at > 10.0 {
                self.toast = None;
            }
        }
        // 需要重绘以刷新提示超时
        ctx.request_repaint_after(std::time::Duration::from_millis(500));
    }

    // ==================== 顶部 ====================

    fn header(&mut self, ui: &mut egui::Ui) {
        let dark = ui.visuals().dark_mode;
        let mut to_tray = false;
        // 第一行：品牌 + 运行状态 + 外观；第二行：页签。
        // 分成两行是因为状态文字较长，和四个页签挤在同一行时会把右侧控件顶出窗口。
        ui.horizontal(|ui| {
            if let Some(icon) = &self.icon {
                ui.add(
                    egui::Image::from_texture(icon)
                        .max_size(egui::vec2(34.0, 34.0))
                        .sense(egui::Sense::hover()),
                );
            }
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.add(
                    egui::Label::new(
                        egui::RichText::new("Arona")
                            .strong()
                            .size(20.0)
                            .color(accent(dark)),
                    )
                    .selectable(false),
                );
                ui.add(
                    egui::Label::new(egui::RichText::new("管理面板").size(11.0).weak())
                        .selectable(false),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let mut theme = self.theme;
                if theme_combo(ui, &mut theme) {
                    self.theme = theme;
                    save_theme(theme);
                }
                ui.add_space(4.0);
                ui.label("外观");
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(10.0);
                status_chip(ui, self.mem.peek());
                // 显式的「收进托盘」入口：有人习惯用 − 最小化到任务栏，也有人想直接收走。
                // 没有托盘图标时不画这一格——点了就再也找不回来。
                if self.tray.is_some() {
                    ui.add_space(10.0);
                    if ui
                        .button("收进托盘")
                        .on_hover_text("窗口收起来，机器人与插件继续在后台跑；点托盘图标随时回来")
                        .clicked()
                    {
                        to_tray = true;
                    }
                }
            });
        });
        if to_tray {
            let ctx = ui.ctx().clone();
            self.hide_to_tray(&ctx);
        }
        ui.add_space(9.0);
        ui.horizontal(|ui| {
            for (tab, label) in [
                (Tab::Groups, "群管理"),
                (Tab::Plugins, "插件管理"),
                (Tab::Connections, "OneBot 连接"),
                (Tab::Logs, "实时日志"),
                (Tab::About, "关于"),
            ] {
                if tab_button(ui, self.tab == tab, label) {
                    self.tab = tab;
                }
                ui.add_space(3.0);
            }
        });
    }
}

fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

impl eframe::App for AronaGui {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 关窗请求优先处理：egui 只在那一帧置位，晚一步 `CancelClose` 就变成"点了没反应"
        self.handle_close(ctx);
        // 「升级插件」排期中的自动重启：到点就走正常退出链，`gui::run` 收尾时拉起新进程
        if let Some(at) = self.restart_at {
            if std::time::Instant::now() >= at {
                self.restart_at = None;
                self.quit_app(ctx);
            } else {
                ctx.request_repaint_after(at - std::time::Instant::now());
            }
        }
        // 外观：只在偏好变化时下发，避免每帧改 options 触发额外重绘
        if self.theme_applied != Some(self.theme) {
            self.theme_applied = Some(self.theme);
            ctx.set_theme(self.theme.to_egui());
        }
        // Arona 配色按「实际生效」的深浅下发：跟随系统时系统换主题也能跟上
        let dark = ctx.style().visuals.dark_mode;
        if self.palette_applied != Some(dark) {
            self.palette_applied = Some(dark);
            apply_palette(ctx, dark);
        }
        // 右上角那格内存：到点才问操作系统。窗口最小化时连定时器都不挂——面板空闲时
        // 不该被自己的定时器叫醒（实时日志页是非虚拟化排版，一次重排几百到几千行）。
        // 恢复可见后第一帧就会重采：缓存那个时间点早就过 5 秒了。
        if should_poll_memory(ctx.input(|i| i.viewport().minimized)) {
            self.mem.read();
            ctx.request_repaint_after(self.mem.next_in());
        }
        self.ensure_icon(ctx);
        self.drain(ctx);
        if self.onebot.is_none() {
            self.load_onebot();
        }
        egui::TopBottomPanel::top("header")
            .frame(bar_frame(ctx))
            .show(ctx, |ui| self.header(ui));
        // 底栏必须排在 CentralPanel 之前：egui 的中央面板会吃掉剩余空间，
        // 之后再补底栏就会盖在内容上面（实时日志的最后几行会被底栏切掉）
        egui::TopBottomPanel::bottom("footer")
            .frame(bar_frame(ctx))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if let Some(toast) = &self.toast {
                        let color = if toast.error {
                            error_color(dark)
                        } else {
                            ok_color(dark)
                        };
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(toast.text.as_str())
                                    .color(color)
                                    .strong(),
                            )
                            .selectable(false),
                        );
                    } else {
                        ui.weak(
                            "提示：插件/功能开关/黑名单改动立即写入 arona.yml 并热生效；连接改动需点「保存并热重载」",
                        );
                    }
                });
            });
        match self.tab {
            Tab::Groups => {
                egui::SidePanel::left("group_panel")
                    .resizable(true)
                    .default_width(300.0)
                    .width_range(220.0..=460.0)
                    .frame(pane_frame(ctx))
                    .show(ctx, |ui| self.group_list(ui, ctx));
                egui::CentralPanel::default()
                    .frame(pane_frame(ctx))
                    .show(ctx, |ui| {
                        // 同连接页：CentralPanel 不滚动，群详情卡片一多下面就被裁掉
                        scroll_y(ui, |ui| self.group_detail(ui, ctx));
                    });
            }
            Tab::Plugins => {
                if self.plugins.is_empty() {
                    self.plugins = admin::plugin_list();
                }
                // 与「群管理」同形：左边一列可以选，右边一栏做管理
                egui::SidePanel::left("plugin_panel")
                    .resizable(true)
                    .default_width(260.0)
                    .width_range(200.0..=420.0)
                    .frame(pane_frame(ctx))
                    .show(ctx, |ui| self.plugin_list_panel(ui));
                egui::CentralPanel::default()
                    .frame(pane_frame(ctx))
                    .show(ctx, |ui| {
                        scroll_y(ui, |ui| self.plugin_detail(ui));
                    });
            }
            Tab::Connections => {
                egui::CentralPanel::default()
                    .frame(pane_frame(ctx))
                    .show(ctx, |ui| {
                        // CentralPanel 不会自己滚动，连接多了下面就被裁掉，所以整页套一层滚动区
                        scroll_y(ui, |ui| self.connections(ui, ctx));
                    });
            }
            Tab::Logs => {
                egui::CentralPanel::default()
                    .frame(pane_frame(ctx))
                    .show(ctx, |ui| self.logs(ui));
            }
            Tab::About => {
                egui::CentralPanel::default()
                    .frame(pane_frame(ctx))
                    .show(ctx, |ui| {
                        scroll_y(ui, |ui| self.about(ui, ctx));
                    });
            }
        }
        if !self.started {
            self.started = true;
            self.fetch_groups(ctx);
        }
        // 弹窗画在所有页之上：它是模态的，不该被页内容挡住
        self.confirm_dialog(ctx);
    }
}

/// 用系统文件管理器打开目录
fn open_dir(dir: &std::path::Path) {
    let _ = std::fs::create_dir_all(dir);
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(dir).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

/// 用系统文件管理器打开日志目录
fn open_logs_dir() {
    open_dir(&paths::logs_dir());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 最小化时不采样也不挂定时器；平台没报状态时按"没最小化"处理，别把这一格冻住
    #[test]
    fn a_minimized_panel_stops_polling_memory() {
        assert!(!should_poll_memory(Some(true)));
        assert!(should_poll_memory(Some(false)));
        assert!(
            should_poll_memory(None),
            "拿不到最小化状态时不该把这一格永久冻住"
        );
    }

    /// 右上角那一格：有值就画得出「内存 …」，取不到值就整段不占位
    #[test]
    fn the_header_shows_the_memory_chip_only_when_it_has_a_value() {
        let render = |mem: Option<u64>| {
            let ctx = egui::Context::default();
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(900.0, 60.0),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| status_chip(ui, mem));
                },
            );
            output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::epaint::Shape::Text(shape) => Some(shape.galley.text()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" ")
        };

        let with_value = render(Some(312 * 1024 * 1024));
        assert!(
            with_value.contains("内存 312 MiB"),
            "头部没画出内存那一格: {with_value}"
        );
        assert!(
            with_value.contains("个连接"),
            "内存格不该把连接状态挤掉: {with_value}"
        );
        let without = render(None);
        assert!(
            !without.contains("内存"),
            "取不到值时这一格该整段不画: {without}"
        );
    }
}
