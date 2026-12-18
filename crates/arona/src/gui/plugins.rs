use super::open_dir;
use super::style::{accent, card_row, section_title, warn_color};
use super::{AronaGui, Request, ipc::PluginInfo};
use crate::admin;
use eframe::egui;

impl AronaGui {
    fn change_plugin(&mut self, id: Option<String>) {
        let Some(path) = crate::runtime::dialog::pick_dll() else {
            return;
        };
        if self.send(Request::PluginChange(id, path)) {
            self.changing_plugin = true;
            self.note(Ok("正在检查插件…".to_string()));
        }
    }

    /// 左栏：插件列表。形状照「群管理」的群列表，只是索引方向反过来——
    /// 这里一行是一个插件，点它到右栏管它的功能、启用群和订阅条目。
    pub(super) fn plugin_list_panel(&mut self, ui: &mut egui::Ui) {
        section_title(ui, "插件列表");
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button("刷新").clicked() {
                self.plugin_fields = None;
                self.next_refresh = std::time::Instant::now();
                ui.ctx().request_repaint();
            }
            // 装一个还没登记的新插件：选 dll → ABI 体检 → plugins/<id>/ → 重启加载
            if ui
                .add_enabled(
                    !self.changing_plugin && self.state.ready,
                    egui::Button::new("安装插件"),
                )
                .clicked()
            {
                self.change_plugin(None);
            }
        });
        ui.add_space(2.0);
        ui.add(
            egui::TextEdit::singleline(&mut self.plugin_filter)
                .hint_text("搜索插件名或 id")
                .desired_width(f32::INFINITY),
        );
        ui.add_space(4.0);
        let filter = self.plugin_filter.clone();
        let plugins = &self.state.plugins;
        let matched = plugins
            .iter()
            .filter(|info| plugin_matches(info, &filter))
            .count();
        ui.add(
            egui::Label::new(
                egui::RichText::new(if filter.trim().is_empty() {
                    format!("共 {} 个插件", plugins.len())
                } else {
                    format!("匹配 {matched} / {} 个插件", plugins.len())
                })
                .size(12.0)
                .weak(),
            )
            .selectable(false),
        );
        ui.separator();
        let mut clicked: Option<String> = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 5.0;
                if plugins.is_empty() {
                    ui.weak("未加载任何功能插件（框架只提供 OneBot 通道与管理面板）。");
                }
                for info in plugins {
                    if !plugin_matches(info, &filter) {
                        continue;
                    }
                    let mark = if info.enabled { "●" } else { "○" };
                    let label = egui::RichText::new(format!(
                        "{mark} {}\n　{} v{}",
                        info.name, info.id, info.version
                    ))
                    .size(13.5);
                    if ui
                        .selectable_label(
                            self.selected_plugin.as_deref() == Some(info.id.as_str()),
                            label,
                        )
                        .clicked()
                    {
                        clicked = Some(info.id.clone());
                    }
                }
            });
        if let Some(id) = clicked {
            self.select_plugin(ui.ctx(), Some(id));
        }
    }

    pub(super) fn select_plugin(&mut self, ctx: &egui::Context, id: Option<String>) {
        if self.selected_plugin != id {
            self.finish_config_edit(ctx);
            self.selected_plugin = id;
            if let Some(id) = self.selected_plugin.clone() {
                self.send(Request::Fields(id));
            }
            self.plugin_fields = None;
            self.list_edit = None;
            self.list_inputs.clear();
            self.plugin_group_input.clear();
        }
    }

    /// 右栏：当前插件的状态、功能开关、分群设置、订阅和配置。
    pub(super) fn plugin_detail(&mut self, ui: &mut egui::Ui) {
        let dark = ui.visuals().dark_mode;
        let Some(id) = self.selected_plugin.clone() else {
            self.empty_state(
                ui,
                "选择插件",
                "在左侧选择已安装的插件，查看功能、群授权和配置。",
            );
            return;
        };
        let Some(info) = self
            .state
            .plugins
            .iter()
            .find(|plugin| plugin.id == id)
            .cloned()
        else {
            section_title(ui, "插件详情");
            ui.weak("这个插件已经不在列表里了（刚被卸载或改过配置），点左边的「刷新」重取一份。");
            return;
        };
        // 群名只在连着 OneBot 时才拉得回来，读不到就只显群号（用户要的正是这个降级）
        self.plugin_overview(ui, dark, &info);
        self.plugin_features(ui, dark, &info);
        self.plugin_groups(ui, dark, &info);
        self.plugin_subscriptions(ui, dark, &info);
        ui.add_space(8.0);
        self.plugin_config_card(ui, dark, &info.id);
    }

    fn plugin_overview(&mut self, ui: &mut egui::Ui, dark: bool, info: &PluginInfo) {
        section_title(ui, &info.name);
        ui.add_space(6.0);
        let mut toggle: Option<bool> = None;
        let mut upgrade_clicked = false;
        card_row(ui, dark, |ui| {
            ui.horizontal(|ui| {
                let mut enabled = info.enabled;
                let state = if enabled { "已启用" } else { "已停用" };
                if ui.checkbox(&mut enabled, state).changed() {
                    toggle = Some(enabled);
                }
                ui.colored_label(accent(dark), format!("v{}", info.version));
                if !info.enabled {
                    ui.colored_label(warn_color(dark), "(不装配、不接收任何消息与事件)");
                }
            });
            if !info.description.is_empty() {
                ui.weak(info.description.as_str());
            }
            let value_width = (ui.available_width() - 92.0).max(120.0);
            egui::Grid::new(format!("plugin_{}_grid", info.id))
                .num_columns(2)
                .max_col_width(value_width)
                .spacing([12.0, 4.0])
                .show(ui, |ui| {
                    ui.weak("插件 id");
                    ui.label(egui::RichText::new(info.id.as_str()).monospace().size(12.5));
                    ui.end_row();
                    ui.weak("事件钩子");
                    ui.label(if info.hooks.is_empty() {
                        "未订阅".to_string()
                    } else {
                        info.hooks.join(" / ")
                    });
                    ui.end_row();
                    ui.weak("插件文件");
                    if let Some(path) = &info.library_path {
                        ui.horizontal(|ui| {
                            path_label(ui, path, value_width);
                            if ui
                                .add_enabled(!self.changing_plugin, egui::Button::new("升级插件"))
                                .clicked()
                            {
                                upgrade_clicked = true;
                            }
                        });
                    } else {
                        ui.weak("（内置插件，不通过文件升级）");
                    }
                    ui.end_row();
                    ui.weak("配置文件");
                    ui.horizontal(|ui| {
                        path_label(ui, &info.config_file, value_width);
                        if ui.button("打开").clicked()
                            && let Some(dir) = info.config_file.parent()
                        {
                            open_dir(dir);
                        }
                    });
                    ui.end_row();
                    ui.weak("数据目录");
                    ui.horizontal(|ui| {
                        path_label(ui, &info.data_dir, value_width);
                        if ui.button("打开").clicked() {
                            open_dir(&info.data_dir);
                        }
                    });
                    ui.end_row();
                });
        });
        if let Some(enabled) = toggle {
            self.send(Request::Plugin(info.id.clone(), enabled));
        }
        if upgrade_clicked {
            self.change_plugin(Some(info.id.clone()));
        }
    }

    fn plugin_features(&mut self, ui: &mut egui::Ui, dark: bool, info: &PluginInfo) {
        // ---- 功能：主开关在插件这一页，逐群那一层只能继续往下关 ----
        ui.add_space(8.0);
        let mut toggle = None;
        card_row(ui, dark, |ui| {
            section_title(ui, "功能开关");
            ui.weak("全局开关适用于所有群及私聊。展开功能可单独停用某些群。");
            ui.add_space(4.0);
            if info.features.is_empty() {
                ui.weak("这个插件没有登记功能开关（功能由各插件在登记阶段声明）。");
            }
            for feature in &info.features {
                let mut global = !self.config.disabled_features.contains(&feature.key);
                let off_groups: Vec<i64> = self
                    .config
                    .group_settings
                    .iter()
                    .filter(|(_, rule)| rule.disabled_features.contains(&feature.key))
                    .filter_map(|(id, _)| id.parse().ok())
                    .collect();
                let id = ui.make_persistent_id(("plugin_feature_panel", &info.id, &feature.key));
                let mut state =
                    egui::containers::collapsing_header::CollapsingState::load_with_default_open(
                        ui.ctx(),
                        id,
                        false,
                    );
                ui.horizontal(|ui| {
                    // 展开箭头自绘：默认字体没有 ▸/▾ 这个字形，画出来才不出现方框
                    let (caret_id, caret_rect) =
                        ui.allocate_space(egui::vec2(ui.spacing().indent, ui.spacing().icon_width));
                    let caret = ui.interact(caret_rect, caret_id, egui::Sense::click());
                    egui::containers::collapsing_header::paint_default_icon(
                        ui,
                        if state.is_open() { 1.0 } else { 0.0 },
                        &caret,
                    );
                    let title = ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("{} {}", feature.key, feature.name))
                                .strong()
                                .size(14.0),
                        )
                        .selectable(false)
                        .sense(egui::Sense::click()),
                    );
                    if caret.clicked() || title.clicked() {
                        state.toggle(ui);
                    }
                    title.on_hover_text("点一下展开/收起各群的开关");
                    if ui
                        .checkbox(&mut global, "全局启用")
                        .on_hover_text(&feature.description)
                        .changed()
                    {
                        toggle = Some(Request::Feature(None, feature.key.clone(), global));
                    }
                    if off_groups.is_empty() {
                        ui.weak("没有群单独关掉");
                    } else {
                        ui.colored_label(
                            warn_color(dark),
                            format!("{} 个群单独关着", off_groups.len()),
                        );
                    }
                });
                // 展开状态直接决定画不画，不走 show_body_indented：那条按动画插值取可见性，
                // 插值首帧是 0，收起/展开的观感反而不确定
                if state.is_open() {
                    ui.indent(id, |ui| {
                        // 主人声明过不按群生效 → 这一档根本没有可关的群，别摆一排勾了没用的框
                        if !info.group_scoped {
                            ui.weak("这个插件声明了自己不按群生效，功能开关只有上面那一个总开关。");
                        } else {
                            let rows = admin::rows_for(&self.config, &info.id);
                            if rows.is_empty() {
                                ui.weak(
                                    "列不出群：arona.yml 的 groups 是空的，也还没写过分群设置。",
                                );
                            }
                            for row in rows {
                                let name = group_name(&self.groups, row.group_id);
                                let mut enabled = !off_groups.contains(&row.group_id);
                                let label = group_display(row.group_id, &name);
                                if ui.checkbox(&mut enabled, label).changed() {
                                    toggle = Some(Request::Feature(
                                        Some(row.group_id),
                                        feature.key.clone(),
                                        enabled,
                                    ));
                                }
                            }
                        }
                    });
                }
                state.store(ui.ctx());
            }
        });
        if let Some(request) = toggle {
            self.send(request);
        }
    }

    fn plugin_groups(&mut self, ui: &mut egui::Ui, dark: bool, info: &PluginInfo) {
        // ---- 启用的群：群号集合 = 授权名单 ∪ 写过例外的群 ----
        // 声明过不按群生效的插件（纯私聊那一类）这一整格都不画：摆了就是永远勾不动的复选框，
        // 而"勾不动"和"没作用"在界面上长得一模一样，用户只能猜
        if info.group_scoped {
            ui.add_space(8.0);
            let mut plugin_group: Option<(i64, bool)> = None;
            card_row(ui, dark, |ui| {
                section_title(ui, "启用的群");
                ui.weak("取消勾选只影响该群，私聊和其他群保持原设置。");
                ui.add_space(4.0);
                let rows = admin::rows_for(&self.config, &info.id);
                if rows.is_empty() {
                    ui.weak("暂无群设置，可在下方预先添加群号。");
                }
                for row in rows {
                    let name = group_name(&self.groups, row.group_id);
                    let mut enabled = row.enabled;
                    if ui
                        .checkbox(&mut enabled, group_display(row.group_id, &name))
                        .changed()
                    {
                        plugin_group = Some((row.group_id, enabled));
                    }
                    if !row.authorized {
                        ui.colored_label(warn_color(dark), "(不在授权名单，机器人在这个群还不理)");
                    }
                }
            });
            if let Some((group_id, enabled)) = plugin_group {
                self.send(Request::GroupPlugin(group_id, info.id.clone(), enabled));
            }
            ui.add_space(4.0);
            let mut added: Option<i64> = None;
            let mut invalid: Option<String> = None;
            ui.horizontal(|ui| {
                ui.weak("添加群号");
                ui.add(
                    egui::TextEdit::singleline(&mut self.plugin_group_input)
                        .hint_text("比如 123456789")
                        .desired_width(150.0),
                );
                if ui.button("加进来").clicked() {
                    let raw = self.plugin_group_input.trim().to_string();
                    match raw.parse::<i64>() {
                        Ok(group_id) => {
                            added = Some(group_id);
                            self.plugin_group_input.clear();
                        }
                        Err(_) => invalid = Some(format!("「{raw}」不是群号：只填数字")),
                    }
                }
            });
            if let Some(group_id) = added {
                self.send(Request::Group(group_id, true));
            } else if let Some(err) = invalid {
                self.note(Err(err));
            }
        } else {
            ui.add_space(8.0);
            ui.weak(
                "这个插件声明了自己不按群生效（只收私聊），所以这里没有「启用的群」那一格；\n\
                 要停它就停整体。",
            );
        }
    }

    fn plugin_subscriptions(&self, ui: &mut egui::Ui, dark: bool, info: &PluginInfo) {
        // ---- 订阅条目：字全是插件给的，框架这边只搬运 ----
        ui.add_space(8.0);
        card_row(ui, dark, |ui| {
            section_title(ui, "订阅条目");
            ui.add_space(4.0);
            let rows: Vec<_> = self
                .state
                .views
                .iter()
                .filter(|(_, id, _)| id == &info.id)
                .flat_map(|(group, _, rows)| rows.iter().map(move |row| (*group, row)))
                .collect();
            if rows.is_empty() {
                ui.weak("这个插件还没上报任何条目。");
            }
            for (group_id, row) in rows {
                let name = group_name(&self.groups, group_id);
                let items = if row.items.is_empty() {
                    "（现在没有）".to_string()
                } else {
                    row.items.join("、")
                };
                ui.label(format!(
                    "{} · {}：{items}",
                    group_display(group_id, &name),
                    row.label
                ));
            }
        });
    }
}

/// 插件页左栏的过滤：名字或 id 任一命中就算。关键字在这里自己归一（trim + 小写），
/// 不靠调用方记得先转——否则"输入 BILI 一家都不显示"这种毛病只会在界面上冒出来。
fn plugin_matches(info: &PluginInfo, filter: &str) -> bool {
    let needle = filter.trim().to_lowercase();
    needle.is_empty()
        || info.name.to_lowercase().contains(&needle)
        || info.id.to_lowercase().contains(&needle)
}

fn path_label(ui: &mut egui::Ui, path: &std::path::Path, width: f32) {
    let root = crate::runtime::paths::root();
    let label = path
        .strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string();
    ui.allocate_ui(egui::vec2((width - 110.0).max(90.0), 22.0), |ui| {
        ui.add(egui::Label::new(egui::RichText::new(label).monospace().size(12.5)).truncate())
            .on_hover_text(path.display().to_string());
    });
}

/// 群号对应的群名。只有连着 OneBot 拉到群列表时才认得；拉不到返回空串，
/// 调用方那就只显群号——预添加的群本来也可能还没被机器人加进去。
fn group_name(groups: &[admin::GroupInfo], group_id: i64) -> String {
    groups
        .iter()
        .find(|info| info.group_id == group_id)
        .map(|info| info.name.clone())
        .unwrap_or_default()
}

/// 一列群号的展示文案：有群名就跟在后面，读不到就只剩群号。
/// 拼不出群名时不能留那个分隔符——那会让人以为群名被吞了，而不是"这台机器还没连上"。
fn group_display(group_id: i64, name: &str) -> String {
    if name.is_empty() {
        group_id.to_string()
    } else {
        format!("{group_id}　{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 插件页左栏的过滤：名字与 id 任一命中就算（大小写不敏感），空串一律放行。
    /// 插件只有几家，但"填了关键字结果整列消失"这类毛病正是这条能钉住的。
    #[test]
    fn the_plugin_list_filter_matches_name_and_id_case_insensitively() {
        fn info(name: &str, id: &str) -> PluginInfo {
            PluginInfo {
                id: id.to_string(),
                name: name.to_string(),
                version: "0.1.0".to_string(),
                description: String::new(),
                enabled: true,
                group_scoped: true,
                features: Vec::new(),
                hooks: Vec::new(),
                plugin_dir: std::path::PathBuf::new(),
                config_file: std::path::PathBuf::new(),
                data_dir: std::path::PathBuf::new(),
                library_path: None,
            }
        }
        let bili = info("动态推送", "bilibili");
        let petpet = info("Petpet 表情包", "petpet");
        assert!(plugin_matches(&bili, ""), "没填关键字时一律放行");
        assert!(plugin_matches(&bili, "bilibili"), "id 命中也算");
        assert!(plugin_matches(&bili, "BILI"), "大小写不该影响");
        assert!(plugin_matches(&bili, "动态"), "中文名里也能搜");
        assert!(!plugin_matches(&bili, "petpet"));
        assert!(plugin_matches(&petpet, "表情"));
    }

    /// 「启用的群」那一列的文案：OneBot 没连上、或这个群是预添加的（还没拉群列表）时，
    /// 只能显群号。此时不能留那个分隔符——看着像群名被吞了，而不是"这台机器不认得它"。
    #[test]
    fn a_group_column_shows_only_the_number_when_the_name_is_unknown() {
        assert_eq!(group_display(20001, "老番茄的群"), "20001　老番茄的群");
        assert_eq!(group_display(20001, ""), "20001");
        // 群名要问 OneBot：没连接、或这个群不在它报的列表里（预添加的那种）都是空串
        let groups: Vec<admin::GroupInfo> = Vec::new();
        assert_eq!(group_name(&groups, 20001), "");
    }

    /// 「启用的群」那一列画在 260 宽的左栏里：群名很长时 egui 要自己折行，
    /// 光测字符串拼法测不出「群号被挤没」这一类只在版面上才看得见的问题。
    #[test]
    fn a_long_group_name_still_shows_the_number_inside_the_narrow_panel() {
        let line = group_display(20001, "一个很长很长很长的小电视订阅群名");
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(260.0, 400.0));
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut on = true;
                    let _ = ui.checkbox(&mut on, line.as_str());
                });
            },
        );
        let laid: String = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::epaint::Shape::Text(shape) => Some(shape.galley.text().to_string()),
                _ => None,
            })
            .collect();
        assert!(laid.contains("20001"), "群号被挤掉了：{laid:?}");
        assert!(laid.contains("小电视订阅群名"), "长群名整列消失：{laid:?}");
    }
}
