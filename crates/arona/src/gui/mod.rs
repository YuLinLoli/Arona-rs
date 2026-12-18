//! 独立管理面板。宿主负责托盘与机器人，面板只持有界面状态和本地管道。
use crate::admin;
use crate::config::onebot::{ConnectionType, OneBotConfig};
use crate::runtime::{memory, paths};
use eframe::egui;
use ipc::{Client, Reply, Request, Snapshot};
use preferences::{CloseAction, GuiPrefs, ThemePref, load_prefs, save_prefs};
use std::time::{Duration, Instant};
use style::{apply_palette, pane_frame, scroll_y};

mod about;
mod assets;
mod connections;
mod dashboard;
mod groups;
mod ipc;
mod logs;
mod plugin_config;
mod plugins;
mod preferences;
mod renderer;
mod service;
mod startup;
mod style;
mod tray;

pub use startup::run;
pub(crate) use startup::{PANEL_ARG, run_panel};
pub const WINDOW_TITLE: &str = "Arona 管理面板";

#[derive(PartialEq, Eq, Clone, Copy, serde::Serialize, serde::Deserialize)]
enum Tab {
    Overview,
    Groups,
    Plugins,
    Connections,
    Logs,
    About,
}

#[derive(Default, PartialEq, Eq)]
enum CloseState {
    #[default]
    Open,
    Confirming,
    WaitingForCore,
    Approved,
}

struct Toast {
    text: String,
    error: bool,
    at: Instant,
}

struct AronaGui {
    client: Client,
    state: Box<Snapshot>,
    config: crate::config::arona::AronaConfig,
    window: Option<isize>,
    backend: &'static str,
    next_refresh: Instant,
    next_logs: Instant,
    refreshing: bool,
    logs_pending: Option<usize>,
    log_limit: usize,
    group_request: u64,
    tab: Tab,
    theme: ThemePref,
    theme_applied: Option<ThemePref>,
    palette_applied: Option<bool>,
    icon: Option<egui::TextureHandle>,
    toast: Option<Toast>,
    groups: Vec<admin::GroupInfo>,
    groups_error: Option<String>,
    loading_groups: bool,
    group_filter: String,
    selected: Option<i64>,
    members: Vec<admin::MemberInfo>,
    members_for: Option<i64>,
    member_request: u64,
    members_error: Option<String>,
    loading_members: bool,
    member_filter: String,
    only_blacklisted: bool,
    selected_plugin: Option<String>,
    plugin_fields: Option<plugin_config::CachedFields>,
    plugin_filter: String,
    changing_plugin: bool,
    plugin_group_input: String,
    list_edit: Option<plugin_config::ListEdit>,
    list_inputs: std::collections::BTreeMap<String, String>,
    onebot: Option<OneBotConfig>,
    saved_onebot: Option<OneBotConfig>,
    loading_onebot: bool,
    saving_onebot: bool,
    saving_direct: bool,
    onebot_error: Option<String>,
    new_type: ConnectionType,
    expanded: Option<String>,
    mem: memory::Sampler,
    log_lines: Vec<crate::runtime::log::LiveLine>,
    log_version: u64,
    log_auto_scroll: bool,
    log_filter: String,
    log_errors_only: bool,
    log_scope_all: bool,
    log_scope_chat: bool,
    log_scope_plugin: bool,
    log_max: usize,
    debug_enabled: bool,
    debug_port: String,
    debug_group: String,
    debug_lan: bool,
    debug_token: String,
    close_action: CloseAction,
    close_state: CloseState,
    confirm_remember: bool,
    tray: bool,
}

impl AronaGui {
    fn new(client: Client, window: isize, tray: bool, tab: Tab, backend: &'static str) -> Self {
        let debug = crate::debug::load_settings();
        let prefs = load_prefs();
        Self {
            client,
            state: Box::default(),
            config: Default::default(),
            window: Some(window),
            backend,
            next_refresh: Instant::now(),
            next_logs: Instant::now(),
            refreshing: false,
            logs_pending: None,
            log_limit: 0,
            group_request: 0,
            tab,
            theme: prefs.theme,
            theme_applied: None,
            palette_applied: None,
            icon: None,
            toast: None,
            groups: Vec::new(),
            groups_error: None,
            loading_groups: false,
            group_filter: String::new(),
            selected: None,
            members: Vec::new(),
            members_for: None,
            member_request: 0,
            members_error: None,
            loading_members: false,
            member_filter: String::new(),
            only_blacklisted: false,
            selected_plugin: None,
            plugin_fields: None,
            plugin_filter: String::new(),
            changing_plugin: false,
            plugin_group_input: String::new(),
            list_edit: None,
            list_inputs: Default::default(),
            onebot: None,
            onebot_error: None,
            saved_onebot: None,
            loading_onebot: false,
            saving_onebot: false,
            saving_direct: false,
            new_type: ConnectionType::WebSocket,
            expanded: None,
            mem: memory::Sampler::new(memory::SAMPLE_GAP),
            log_lines: Vec::new(),
            log_version: 0,
            log_auto_scroll: true,
            log_filter: String::new(),
            log_errors_only: false,
            log_scope_all: true,
            log_scope_chat: false,
            log_scope_plugin: false,
            log_max: 500,
            debug_enabled: debug.enabled,
            debug_port: debug.port.to_string(),
            debug_lan: debug.lan,
            debug_group: if debug.group > 0 {
                debug.group.to_string()
            } else {
                String::new()
            },
            debug_token: debug.token,
            close_action: prefs.close,
            close_state: CloseState::Open,
            confirm_remember: false,
            tray,
        }
    }

    fn send(&mut self, request: Request) -> bool {
        match self.client.send(request) {
            Ok(()) => true,
            Err(err) => {
                self.note(Err(err));
                false
            }
        }
    }

    fn note(&mut self, result: Result<String, String>) {
        let error = result.is_err();
        self.toast = Some(Toast {
            text: result.unwrap_or_else(|err| err),
            error,
            at: Instant::now(),
        });
    }

    fn switch(&mut self, ctx: &egui::Context, to: Tab) {
        if self.tab == to {
            return;
        }
        if self.tab == Tab::Plugins {
            self.finish_config_edit(ctx);
        }
        self.tab = to;
        self.next_refresh = Instant::now();
        self.next_logs = Instant::now();
        if to == Tab::Connections && self.onebot.is_none() && self.state.ready {
            self.load_onebot();
        }
        ctx.request_repaint();
    }

    fn close(&mut self, ctx: &egui::Context, choice: CloseAction) {
        if self.changing_plugin || self.close_state != CloseState::Open {
            return;
        }
        if self.saving_onebot || self.saving_direct {
            self.note(Err("正在保存连接设置，请稍后再关闭".into()));
            return;
        }
        if self.onebot != self.saved_onebot
            || choice == CloseAction::Ask
            || (choice == CloseAction::Tray && !self.tray)
        {
            self.confirm_remember = false;
            self.close_state = CloseState::Confirming;
            return;
        }
        self.close_confirmed(ctx, choice);
    }

    fn close_confirmed(&mut self, ctx: &egui::Context, choice: CloseAction) {
        let request = match choice {
            CloseAction::Quit => Request::Quit,
            CloseAction::Tray if self.tray => Request::Hide(self.tab),
            _ => return,
        };
        self.finish_config_edit(ctx);
        if self.send(request) {
            self.close_state = CloseState::WaitingForCore;
        }
    }

    fn confirm_dialog(&mut self, ctx: &egui::Context) {
        if self.close_state != CloseState::Confirming {
            return;
        }
        let mut choice = None;
        let modal = egui::Modal::new(egui::Id::new("close-panel")).show(ctx, |ui| {
            ui.set_width(390.0);
            ui.heading("关闭管理面板");
            if self.onebot != self.saved_onebot {
                ui.colored_label(
                    style::warn_color(ui.visuals().dark_mode),
                    "OneBot 有未保存的改动，关闭面板会丢弃这些改动。取消后可返回连接页保存。",
                );
            }
            ui.label(if self.tray {
                "收进托盘会释放面板内存，机器人继续运行。单击托盘图标即可重新打开。"
            } else {
                "托盘不可用。退出程序会同时停止机器人和插件。"
            });
            ui.checkbox(&mut self.confirm_remember, "记住我的选择");
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if self.tray && ui.button("收进托盘").clicked() {
                    choice = Some(CloseAction::Tray);
                }
                if ui.button("退出程序").clicked() {
                    choice = Some(CloseAction::Quit);
                }
                if ui.button("取消").clicked() {
                    self.close_state = CloseState::Open;
                }
            });
        });
        if modal.should_close() {
            self.close_state = CloseState::Open;
        }
        if let Some(choice) = choice {
            if self.confirm_remember {
                self.close_action = choice;
                save_prefs(GuiPrefs {
                    theme: self.theme,
                    close: choice,
                });
            }
            self.close_confirmed(ctx, choice);
        }
    }

    fn sync_groups(&mut self) {
        let config = &self.config;
        self.groups.retain(|g| {
            !g.local_only
                || config.groups.contains(&g.group_id)
                || config.blocked_groups.contains(&g.group_id)
        });
        for id in config.groups.iter().chain(&config.blocked_groups) {
            if !self.groups.iter().any(|group| group.group_id == *id) {
                self.groups.push(admin::GroupInfo {
                    group_id: *id,
                    name: "本地配置".into(),
                    member_count: 0,
                    enabled: false,
                    all_groups: false,
                    blacklist_count: 0,
                    disabled_count: 0,
                    local_only: true,
                });
            }
        }
        for group in &mut self.groups {
            let rule = config.group_settings.get(&group.group_id.to_string());
            group.enabled = config.allows_group(group.group_id);
            group.all_groups = config.mode() == crate::config::arona::GroupMode::All;
            group.disabled_count = rule.map_or(0, |g| g.disabled_features.len());
            group.blacklist_count = rule.map_or(0, |g| g.blacklist.len());
        }
        if let Some(id) = self.selected {
            if !self.groups.iter().any(|group| group.group_id == id) {
                self.selected = None;
                self.members.clear();
            }
            let rule = config.group_settings.get(&id.to_string());
            for member in &mut self.members {
                member.blacklisted = rule.is_some_and(|g| g.blacklist.contains(&member.user_id));
                member.global_blacklisted = config.global_blacklist.contains(&member.user_id);
            }
        }
    }

    fn drain(&mut self, ctx: &egui::Context) {
        while let Ok(reply) = self.client.rx.try_recv() {
            match reply {
                Reply::Close => {
                    self.close_state = CloseState::Approved;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Reply::Snapshot(mut state) => {
                    let connected = self.state.online == 0 && state.online > 0;
                    let ready = !self.state.ready && state.ready;
                    if let Some(config) = state.config.take() {
                        self.config = config;
                        self.sync_groups();
                    }
                    self.state = state;
                    self.refreshing = false;
                    if connected && !self.loading_groups {
                        self.fetch_groups(ctx);
                    }
                    if ready && self.tab == Tab::Connections {
                        self.load_onebot();
                    }
                }
                Reply::Groups(seq, result) if seq == self.group_request => {
                    self.loading_groups = false;
                    match result {
                        Ok(groups) => {
                            self.groups = groups;
                            self.groups_error = None;
                            self.sync_groups();
                        }
                        Err(err) => self.groups_error = Some(err),
                    }
                }
                Reply::Members(id, seq, result)
                    if self.selected == Some(id) && seq == self.member_request =>
                {
                    self.loading_members = false;
                    match result {
                        Ok(members) => {
                            self.members = members;
                            self.members_for = Some(id);
                            self.members_error = None;
                            self.sync_groups();
                        }
                        Err(err) => self.members_error = Some(err),
                    }
                }
                Reply::Fields(id, modified, result)
                    if self.selected_plugin.as_ref() == Some(&id) =>
                {
                    self.plugin_fields = Some(plugin_config::CachedFields { modified, result });
                    self.list_edit = None;
                }
                Reply::Logs(version, count, mut lines) => {
                    self.log_limit = self.logs_pending.take().unwrap_or_default();
                    self.log_version = version;
                    let remove = self
                        .log_lines
                        .len()
                        .saturating_sub(count.saturating_sub(lines.len()));
                    self.log_lines.drain(..remove);
                    self.log_lines.append(&mut lines);
                }
                Reply::OneBot(result) => {
                    self.loading_onebot = false;
                    match result {
                        Ok(config) => {
                            self.saved_onebot = Some(config.clone());
                            self.onebot = Some(config);
                            self.onebot_error = None;
                        }
                        Err(err) => self.onebot_error = Some(err),
                    }
                }
                Reply::DirectImage(on, result) => {
                    self.saving_direct = false;
                    if result.is_ok()
                        && let Some(config) = &mut self.onebot
                    {
                        config.send_image_as_file = on;
                    }
                    if result.is_ok()
                        && let Some(config) = &mut self.saved_onebot
                    {
                        config.send_image_as_file = on;
                    }
                    self.note(result);
                }
                Reply::SavedOneBot(result) => {
                    self.saving_onebot = false;
                    if result.is_ok() {
                        self.saved_onebot = self.onebot.clone();
                        self.group_request = self.group_request.wrapping_add(1);
                        self.loading_groups = false;
                        self.selected = None;
                        self.groups.clear();
                        self.members.clear();
                        self.sync_groups();
                        self.state.online = 0;
                    }
                    self.note(result);
                }
                Reply::Note(result) => self.note(result),
                Reply::PluginChange(result) => {
                    self.changing_plugin = result.is_ok();
                    self.note(result);
                }
                _ => {}
            }
        }
    }

    fn refresh(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        if now >= self.next_refresh {
            if !self.refreshing {
                self.refreshing = self.send(Request::Refresh(matches!(
                    self.tab,
                    Tab::Groups | Tab::Plugins
                )));
            }
            if self.tab == Tab::Plugins
                && let Some(plugin) = self.selected_plugin.clone()
            {
                self.send(match &self.plugin_fields {
                    Some(cache) => Request::CheckFields(plugin, cache.modified),
                    None => Request::Fields(plugin),
                });
            }
            self.next_refresh = now
                + if self.state.ready {
                    Duration::from_secs(3)
                } else {
                    Duration::from_millis(500)
                };
        }
        ctx.request_repaint_after(self.next_refresh.saturating_duration_since(now));
        if matches!(self.tab, Tab::Logs | Tab::Overview) {
            if now >= self.next_logs {
                if self.logs_pending.is_none() {
                    let limit = if self.tab == Tab::Logs {
                        self.log_max
                    } else {
                        4
                    };
                    let version = if self.log_limit < limit {
                        0
                    } else {
                        self.log_version
                    };
                    if self.send(Request::Logs(version, limit)) {
                        self.logs_pending = Some(limit);
                    }
                }
                self.next_logs =
                    now + Duration::from_millis(if self.tab == Tab::Logs { 650 } else { 3000 });
            }
            ctx.request_repaint_after(self.next_logs.saturating_duration_since(now));
        }
        self.mem.read();
        if self
            .toast
            .as_ref()
            .is_some_and(|t| t.at.elapsed() > Duration::from_secs(6))
        {
            self.toast = None;
        }
    }

    fn empty_state(&self, ui: &mut egui::Ui, title: &str, hint: &str) {
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.24).max(18.0));
            if let Some(icon) = &self.icon {
                ui.add(
                    egui::Image::from_texture(icon)
                        .corner_radius(39)
                        .max_size(egui::Vec2::splat(78.0)),
                );
            }
            ui.add_space(10.0);
            ui.set_width(ui.available_width().min(360.0));
            ui.heading(title);
            ui.weak(hint);
        });
    }
}

impl eframe::App for AronaGui {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if ctx.input(|i| i.viewport().close_requested()) {
            if self.close_state == CloseState::Approved {
                return;
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close(ctx, self.close_action);
        }
        self.drain(ctx);
        let minimized = ctx.input(|i| i.viewport().minimized == Some(true));
        if let Some(hwnd) = self.window {
            if frame.info().cpu_usage.is_some() || minimized {
                self.window = None;
                self.refreshing = self.send(Request::Ready(hwnd));
                crate::runtime::log::info("管理面板首帧渲染完成");
            } else {
                ctx.request_repaint();
            }
        }
        if matches!(
            self.close_state,
            CloseState::WaitingForCore | CloseState::Approved
        ) || minimized
        {
            return;
        }
        if self.theme_applied != Some(self.theme) {
            ctx.set_theme(self.theme.to_egui());
            self.theme_applied = Some(self.theme);
        }
        let dark = ctx.style().visuals.dark_mode;
        if self.palette_applied != Some(dark) {
            self.palette_applied = Some(dark);
            apply_palette(ctx, dark);
        }
        if self.icon.is_none()
            && let Some(icon) = assets::load_window_icon()
        {
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [icon.width as usize, icon.height as usize],
                &icon.rgba,
            );
            self.icon = Some(ctx.load_texture("arona", image, egui::TextureOptions::LINEAR));
        }
        if self.window.is_none() {
            self.refresh(ctx);
        }
        self.navigation(ctx);
        if self.tab == Tab::Groups || self.tab == Tab::Plugins {
            let groups = self.tab == Tab::Groups;
            egui::SidePanel::left(if groups { "groups" } else { "plugins" })
                .resizable(true)
                .default_width(if groups { 290.0 } else { 248.0 })
                .width_range(230.0..=410.0)
                .frame(pane_frame(ctx).fill(ctx.style().visuals.window_fill))
                .show(ctx, |ui| {
                    if groups {
                        self.group_list(ui, ctx);
                    } else {
                        self.plugin_list_panel(ui);
                    }
                });
        }
        egui::CentralPanel::default()
            .frame(pane_frame(ctx))
            .show(ctx, |ui| {
                ui.push_id(self.tab as u8, |ui| match self.tab {
                    Tab::Overview => scroll_y(ui, |ui| self.overview(ui)),
                    Tab::Groups => scroll_y(ui, |ui| self.group_detail(ui, ctx)),
                    Tab::Plugins => scroll_y(ui, |ui| self.plugin_detail(ui)),
                    Tab::Connections => scroll_y(ui, |ui| self.connections(ui)),
                    Tab::Logs => self.logs(ui),
                    Tab::About => scroll_y(ui, |ui| self.about(ui)),
                });
            });
        self.confirm_dialog(ctx);
    }
}

fn open_dir(dir: &std::path::Path) {
    let _ = std::fs::create_dir_all(dir);
    let _ = std::process::Command::new(if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    })
    .arg(dir)
    .spawn();
}

fn open_logs_dir() {
    open_dir(&paths::logs_dir());
}
