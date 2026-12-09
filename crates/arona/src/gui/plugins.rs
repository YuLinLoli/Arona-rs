use super::AronaGui;
use super::open_dir;
use super::style::{accent, card_row, section_title, warn_color};
use crate::admin;
use eframe::egui;

impl AronaGui {
    /// 「升级插件」按钮的落点：弹文件对话框 → 校验 + 换文件 → 请求重启。
    /// 成功时**排一个 2 秒后的自动关窗**（toast 来得及被看到），关窗放行后
    /// `gui::run` 的收尾代码据此拉起新进程；失败则留一条 toast 说清原因。
    ///
    /// 这里曾有一版只弹 toast 不关窗——而本应用是「点 × 收进托盘」的设计，
    /// 主循环永远不退出，重启标记就永远没人消费，表现为"升级后永远不重启"。
    fn upgrade_plugin(&mut self, ctx: &egui::Context, id: &str) {
        if let Some(path) = crate::runtime::dialog::pick_dll() {
            let result = crate::plugin::upgrade::upgrade_plugin(id, &path);
            self.finish_plugin_change(ctx, result, "插件已替换，正在重启框架…");
        }
    }

    /// 「安装插件」：选一个**尚未安装**的 dll，落到 `plugins/<id>/`，
    /// 重启后由目录扫描装载。成功后与升级同一套排期关窗重启。
    fn install_plugin(&mut self, ctx: &egui::Context) {
        if let Some(path) = crate::runtime::dialog::pick_dll() {
            let result = crate::plugin::upgrade::install_plugin(&path);
            self.finish_plugin_change(ctx, result, "插件已安装，正在重启框架…");
        }
    }

    fn finish_plugin_change(
        &mut self,
        ctx: &egui::Context,
        result: Result<(), String>,
        success: &str,
    ) {
        let restart = result.is_ok();
        self.note(result.map(|()| success.to_string()));
        if restart {
            let panel = self.panel;
            self.spawn(ctx, async move {
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                panel.request_quit();
                super::Msg::Tray(super::tray::TrayAction::Quit)
            });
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
                self.plugins = admin::plugin_list();
            }
            // 装一个还没登记的新插件：选 dll → ABI 体检 → plugins/<id>/ → 重启加载
            if ui
                .add_enabled(
                    !crate::plugin::upgrade::restart_requested(),
                    egui::Button::new("安装插件"),
                )
                .clicked()
            {
                self.install_plugin(ui.ctx());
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
        let plugins = self.plugins.clone();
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
                for info in &plugins {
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
            section_title(ui, "插件详情");
            ui.add_space(8.0);
            ui.weak("从左边选一个插件：这里管它的功能开关、在哪些群启用，以及它在各群登记的条目。");
            return;
        };
        let Some(info) = self.plugins.iter().find(|plugin| plugin.id == id).cloned() else {
            section_title(ui, "插件详情");
            ui.weak("这个插件已经不在列表里了（刚被卸载或改过配置），点左边的「刷新」重取一份。");
            return;
        };
        // 群名只在连着 OneBot 时才拉得回来，读不到就只显群号（用户要的正是这个降级）
        let groups = self.groups.clone();
        self.plugin_overview(ui, dark, &info);
        self.plugin_features(ui, dark, &info, &groups);
        self.plugin_groups(ui, dark, &info, &groups);
        self.plugin_subscriptions(ui, dark, &info, &groups);
        ui.add_space(8.0);
        self.plugin_config_card(ui, dark, &info.id);
    }

    fn plugin_overview(&mut self, ui: &mut egui::Ui, dark: bool, info: &admin::PluginInfo) {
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
            // 功能清单最长，单独一行才跟着窗口宽度换行，塞进 Grid 会把列撑出面板
            egui::Grid::new(format!("plugin_{}_grid", info.id))
                .num_columns(2)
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
                            ui.label(
                                egui::RichText::new(path.display().to_string())
                                    .monospace()
                                    .size(12.0),
                            );
                            if ui
                                .add_enabled(
                                    !crate::plugin::upgrade::restart_requested(),
                                    egui::Button::new("升级插件"),
                                )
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
                        ui.label(
                            egui::RichText::new(info.config_file.display().to_string())
                                .monospace()
                                .size(12.0),
                        );
                        if ui.button("打开").clicked()
                            && let Some(dir) = info.config_file.parent()
                        {
                            open_dir(dir);
                        }
                    });
                    ui.end_row();
                    ui.weak("数据目录");
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(info.data_dir.display().to_string())
                                .monospace()
                                .size(12.0),
                        );
                        if ui.button("打开").clicked() {
                            open_dir(&info.data_dir);
                        }
                    });
                    ui.end_row();
                });
        });
        if let Some(enabled) = toggle {
            self.note(admin::set_plugin_enabled(&info.id, enabled));
            // 停用会 stop() 掉定时任务、启用会补 configure()+start()：重取列表才看得到
            self.plugins = admin::plugin_list();
        }
        if upgrade_clicked {
            self.upgrade_plugin(ui.ctx(), &info.id);
        }
    }

    fn plugin_features(
        &mut self,
        ui: &mut egui::Ui,
        dark: bool,
        info: &admin::PluginInfo,
        groups: &[admin::GroupInfo],
    ) {
        // ---- 功能：主开关在插件这一页，逐群那一层只能继续往下关 ----
        ui.add_space(8.0);
        let mut global_toggle: Option<(String, String, bool)> = None;
        let mut feature_group: Option<(i64, String, String, bool)> = None;
        card_row(ui, dark, |ui| {
            section_title(ui, "功能开关");
            ui.weak(
                "「全局启用」这一道对所有群**和私聊**生效；展开后那一列是「这个群有没有单独关掉它」。\n\
                 群那一层只能接着往下关，不能把这里关掉的功能在某个群里重新打开。",
            );
            ui.add_space(4.0);
            if info.features.is_empty() {
                ui.weak("这个插件没有登记功能开关（功能由各插件在登记阶段声明）。");
            }
            for feature in &info.features {
                let mut global = admin::feature_enabled_globally(feature.key);
                let off_groups = admin::feature_off_groups(feature.key);
                let id = ui.make_persistent_id(("plugin_feature_panel", &info.id, feature.key));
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
                        .on_hover_text(feature.description)
                        .changed()
                    {
                        global_toggle =
                            Some((feature.key.to_string(), feature.name.to_string(), global));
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
                            let rows = admin::plugin_group_rows(&info.id);
                            if rows.is_empty() {
                                ui.weak(
                                    "列不出群：arona.yml 的 groups 是空的，也还没写过分群设置。",
                                );
                            }
                            for row in rows {
                                let name = group_name(groups, row.group_id);
                                let mut enabled = !off_groups.contains(&row.group_id);
                                let label = group_display(row.group_id, &name);
                                if ui.checkbox(&mut enabled, label).changed() {
                                    feature_group = Some((
                                        row.group_id,
                                        feature.key.to_string(),
                                        feature.name.to_string(),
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
        if let Some((key, name, enabled)) = global_toggle {
            self.note(
                admin::set_feature_enabled_globally(&key, enabled).map(move |_| {
                    format!(
                        "功能 {name} 已{}（所有群与私聊一起）",
                        if enabled { "启用" } else { "停用" }
                    )
                }),
            );
        }
        if let Some((group_id, key, name, enabled)) = feature_group {
            self.note(
                admin::set_group_feature(group_id, &key, enabled).map(move |()| {
                    format!(
                        "功能 {name} 在群 {group_id} 已{}",
                        if enabled { "启用" } else { "停用" }
                    )
                }),
            );
        }
    }

    fn plugin_groups(
        &mut self,
        ui: &mut egui::Ui,
        dark: bool,
        info: &admin::PluginInfo,
        groups: &[admin::GroupInfo],
    ) {
        // ---- 启用的群：群号集合 = 授权名单 ∪ 写过例外的群 ----
        // 声明过不按群生效的插件（纯私聊那一类）这一整格都不画：摆了就是永远勾不动的复选框，
        // 而"勾不动"和"没作用"在界面上长得一模一样，用户只能猜
        if info.group_scoped {
            ui.add_space(8.0);
            let mut plugin_group: Option<(i64, bool)> = None;
            card_row(ui, dark, |ui| {
                section_title(ui, "启用的群");
                ui.weak(
                    "去掉勾 = 只在这个群里停用该插件（写 group_settings.<群>.disabled_plugins），\n\
                 它在别的群照常跑。私聊不看这一层，也不看群名单。",
                );
                ui.add_space(4.0);
                let rows = admin::plugin_group_rows(&info.id);
                if rows.is_empty() {
                    ui.weak(
                    "暂时列不出群：在下面填一个群号先加上（机器人还没在那个群也可以填，等它被拉进去就按这里的设置响应）。",
                );
                }
                for row in rows {
                    let name = group_name(groups, row.group_id);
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
                self.note(
                    admin::set_group_plugin_enabled(group_id, &info.id, enabled).map(move |()| {
                        format!(
                            "插件 {} 在群 {group_id} 已{}",
                            info.name,
                            if enabled { "启用" } else { "停用" }
                        )
                    }),
                );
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
                self.note(admin::set_group_enabled(group_id, true));
            } else if let Some(err) = invalid {
                self.note::<()>(Err(err));
            }
        } else {
            ui.add_space(8.0);
            ui.weak(
                "这个插件声明了自己不按群生效（只收私聊），所以这里没有「启用的群」那一格；\n\
                 要停它就停整体。",
            );
        }
    }

    fn plugin_subscriptions(
        &mut self,
        ui: &mut egui::Ui,
        dark: bool,
        info: &admin::PluginInfo,
        groups: &[admin::GroupInfo],
    ) {
        // ---- 订阅条目：字全是插件给的，框架这边只搬运 ----
        ui.add_space(8.0);
        card_row(ui, dark, |ui| {
            section_title(ui, "订阅条目");
            ui.weak("插件自己上报的条目（「这个群订了谁」），框架不认识也不解释这些字。");
            ui.add_space(4.0);
            let rows = admin::plugin_rows(&info.id);
            if rows.is_empty() {
                ui.weak("这个插件还没上报任何条目。");
            }
            for (group_id, row) in rows {
                let name = group_name(groups, group_id);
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
fn plugin_matches(info: &admin::PluginInfo, filter: &str) -> bool {
    let needle = filter.trim().to_lowercase();
    needle.is_empty()
        || info.name.to_lowercase().contains(&needle)
        || info.id.to_lowercase().contains(&needle)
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
        fn info(name: &str, id: &str) -> admin::PluginInfo {
            admin::PluginInfo {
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
