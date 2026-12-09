use super::style::{card_row, error_color, section_title, warn_color};
use super::{AronaGui, Msg};
use crate::admin;
use eframe::egui;

impl AronaGui {
    pub(super) fn fetch_groups(&mut self, ctx: &egui::Context) {
        self.loading_groups = true;
        self.groups_error = None;
        self.spawn(ctx, async { Msg::Groups(admin::group_list().await) });
    }

    fn fetch_members(&mut self, group_id: i64, ctx: &egui::Context) {
        self.loading_members = true;
        self.members_error = None;
        self.members_for = Some(group_id);
        self.members.clear();
        self.member_request = self.member_request.wrapping_add(1);
        let request = self.member_request;
        self.spawn(ctx, async move {
            Msg::Members(group_id, request, admin::group_members(group_id).await)
        });
    }

    pub(super) fn group_list(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let dark = ui.visuals().dark_mode;
        section_title(ui, "群列表");
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button("刷新群列表").clicked() {
                self.fetch_groups(ctx);
            }
            if ui.button("刷新成员").clicked() {
                if let Some(group_id) = self.selected {
                    self.fetch_members(group_id, ctx);
                }
            }
        });
        ui.add_space(2.0);
        ui.add(
            egui::TextEdit::singleline(&mut self.group_filter)
                .hint_text("搜索群名或群号")
                .desired_width(f32::INFINITY),
        );
        if self.loading_groups {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("正在获取群列表...");
            });
        }
        if let Some(err) = self.groups_error.clone() {
            ui.colored_label(error_color(dark), err);
        }
        ui.add_space(4.0);
        let filter = self.group_filter.trim().to_lowercase();
        let groups = self.groups.clone();
        let matched = groups
            .iter()
            .filter(|info| {
                filter.is_empty()
                    || info.name.to_lowercase().contains(&filter)
                    || info.group_id.to_string().contains(&filter)
            })
            .count();
        ui.add(
            egui::Label::new(
                egui::RichText::new(if filter.is_empty() {
                    format!("共 {} 个群", groups.len())
                } else {
                    format!("匹配 {matched} / {} 个群", groups.len())
                })
                .size(12.0)
                .weak(),
            )
            .selectable(false),
        );
        ui.separator();
        let mut clicked: Option<i64> = None;
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 5.0;
                if groups.is_empty() {
                    ui.weak("暂无群（连接 OneBot 后点「刷新群列表」）");
                }
                for info in &groups {
                    if !filter.is_empty()
                        && !info.name.to_lowercase().contains(&filter)
                        && !info.group_id.to_string().contains(&filter)
                    {
                        continue;
                    }
                    let mark = if info.enabled { "●" } else { "○" };
                    let tag = if info.disabled_count > 0 || info.blacklist_count > 0 {
                        format!("　关{}项/黑{}人", info.disabled_count, info.blacklist_count)
                    } else {
                        String::new()
                    };
                    // 插件登记的条目（"这个群订了谁"）。只搬运不解释：标题与文字都是插件给的。
                    // 列表里最多三行、每行最多三个名字，全量到右边的详情卡片去看。
                    let shown = shown_preview(&admin::peer_rows(info.group_id));
                    let label = egui::RichText::new(format!(
                        "{mark} {}\n　{} · {} 人{tag}{shown}",
                        info.name, info.group_id, info.member_count
                    ))
                    .size(13.5);
                    if ui
                        .selectable_label(self.selected == Some(info.group_id), label)
                        .clicked()
                    {
                        clicked = Some(info.group_id);
                    }
                }
            });
        if let Some(group_id) = clicked {
            self.selected = Some(group_id);
            self.members.clear();
            self.members_for = None;
            self.fetch_members(group_id, ctx);
        }
    }

    // ==================== 群详情 ====================

    pub(super) fn group_detail(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let Some(group_id) = self.selected else {
            self.empty_state(
                ui,
                "还没有选择群",
                "在左侧点一个群，就能配置成员黑名单；插件与功能的开关请到「插件管理」页按插件改",
            );
            return;
        };
        let info = self
            .groups
            .iter()
            .find(|item| item.group_id == group_id)
            .cloned();
        let name = info
            .as_ref()
            .map(|item| item.name.clone())
            .unwrap_or_else(|| group_id.to_string());
        let dark = ui.visuals().dark_mode;
        ui.add(
            egui::Label::new(egui::RichText::new(name.as_str()).strong().size(20.0))
                .selectable(false),
        );
        ui.add(
            egui::Label::new(
                egui::RichText::new(format!("群号 {group_id}"))
                    .size(12.0)
                    .weak(),
            )
            .selectable(false),
        );
        ui.add_space(8.0);
        card_row(ui, dark, |ui| {
            ui.horizontal(|ui| {
                let mut enabled = info.as_ref().map(|item| item.enabled).unwrap_or(true);
                if ui.checkbox(&mut enabled, "机器人在此群启用").changed() {
                    self.note(admin::set_group_enabled(group_id, enabled));
                    self.fetch_groups(ctx);
                }
                if info.as_ref().map(|item| item.all_groups).unwrap_or(false) {
                    ui.weak("(arona.yml 的 groups 为空: 默认响应所有群)");
                }
                if let Some(item) = &info {
                    if item.local_only {
                        ui.colored_label(warn_color(dark), "(不在 OneBot 群列表中)");
                    }
                }
            });
        });
        // 功能开关与插件开关都改到「插件管理」页编辑了（那一页按插件管它的功能与启用群）。
        // 这里只报状态并指路：编辑口留一处，两处都能改同一份名单迟早互相打脸。
        let off_features = info.as_ref().map(|item| item.disabled_count).unwrap_or(0);
        let off_plugins = admin::group_disabled_plugins(group_id).len();
        if off_features > 0 || off_plugins > 0 {
            ui.add_space(10.0);
            card_row(ui, dark, |ui| {
                section_title(ui, "本群的例外");
                ui.weak(format!(
                    "这个群单独关掉了 {off_features} 项功能、{off_plugins} 个插件。\n\
                     要改请到「插件管理」页选中那家插件：功能在「功能开关」里展开本群，\
                     插件本身在「启用的群」里勾回本群。"
                ));
            });
        }
        ui.add_space(10.0);
        card_row(ui, dark, |ui| {
            ui.horizontal(|ui| {
                section_title(ui, "群成员黑名单");
                if ui.button("获取群成员").clicked() {
                    self.fetch_members(group_id, ctx);
                }
                ui.checkbox(&mut self.only_blacklisted, "只看黑名单");
                if self.loading_members {
                    ui.spinner();
                }
                if let Some(count) = self
                    .members_for
                    .filter(|id| *id == group_id)
                    .map(|_| self.members.len())
                {
                    ui.weak(format!("共 {count} 人"));
                }
            });
            ui.add(
                egui::TextEdit::singleline(&mut self.member_filter)
                    .hint_text("搜索 QQ / 昵称")
                    .desired_width(320.0),
            );
            if let Some(err) = self.members_error.clone() {
                ui.colored_label(error_color(dark), err);
            }
            ui.horizontal(|ui| {
                ui.weak(format!("配置文件: {}", admin::arona_file()));
                if ui.button("清空该群的设置").clicked() {
                    self.note(admin::clear_group_setting(group_id));
                    self.fetch_groups(ctx);
                }
            });
            let filter = self.member_filter.trim().to_lowercase();
            let only_blacklisted = self.only_blacklisted;
            let indices: Vec<usize> = self
                .members
                .iter()
                .enumerate()
                .filter(|(_, member)| {
                    if only_blacklisted && !member.blacklisted && !member.global_blacklisted {
                        return false;
                    }
                    if filter.is_empty() {
                        return true;
                    }
                    member.user_id.to_string().contains(&filter)
                        || member.nickname.to_lowercase().contains(&filter)
                        || member.card.to_lowercase().contains(&filter)
                })
                .map(|(index, _)| index)
                .collect();
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    egui::Grid::new("member_grid")
                        .num_columns(5)
                        .striped(true)
                        .spacing([14.0, 4.0])
                        .show(ui, |ui| {
                            ui.strong("QQ");
                            ui.strong("昵称 / 群名片");
                            ui.strong("角色");
                            ui.strong("本群拉黑");
                            ui.strong("全局拉黑");
                            ui.end_row();
                            for index in indices {
                                let (
                                    user_id,
                                    nickname,
                                    card,
                                    role,
                                    level,
                                    mut group_black,
                                    mut global_black,
                                    is_manager,
                                ) = {
                                    let member = &self.members[index];
                                    (
                                        member.user_id,
                                        member.nickname.clone(),
                                        member.card.clone(),
                                        member.role.clone(),
                                        member.level.clone(),
                                        member.blacklisted,
                                        member.global_blacklisted,
                                        member.is_manager,
                                    )
                                };
                                ui.label(user_id.to_string());
                                let display = if card.is_empty() {
                                    nickname
                                } else {
                                    format!("{nickname}（{card}）")
                                };
                                ui.label(display);
                                let role_text = format!(
                                    "{}{}{}",
                                    admin::role_name(&role),
                                    if level.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" Lv{level}")
                                    },
                                    if is_manager {
                                        " / 机器人管理员"
                                    } else {
                                        ""
                                    }
                                );
                                ui.label(role_text);
                                if ui.checkbox(&mut group_black, "").changed() {
                                    let result =
                                        admin::set_group_blacklist(group_id, user_id, group_black);
                                    if result.is_ok() {
                                        self.members[index].blacklisted = group_black;
                                    }
                                    self.note(result);
                                }
                                if ui.checkbox(&mut global_black, "").changed() {
                                    let result = admin::set_global_blacklist(user_id, global_black);
                                    if result.is_ok() {
                                        self.members[index].global_blacklisted = global_black;
                                    }
                                    self.note(result);
                                }
                                ui.end_row();
                            }
                        });
                });
        });
    }
}

/// 群列表里那几行"插件登记的条目"的预览：最多三行、每行最多三个名字，多出来的折成
/// `…共 N 项`。全量在右边的详情卡片里看——左侧列表是要滚的，一家插件订满几十个人时
/// 这里会把别的群挤出屏幕。
///
/// 单独抽成一个**纯函数**是因为：这段拼法一旦错行（漏了名字、把上限当成了总数），
/// 在真实面板上要人肉盯才知道，而它又是唯一决定"这个群看上去订了谁"的地方。
fn shown_preview(rows: &[(String, crate::views::ViewRow)]) -> String {
    const LINE_LIMIT: usize = 3;
    const ITEM_LIMIT: usize = 3;
    let mut out = String::new();
    for (_, row) in rows {
        if row.items.is_empty() {
            continue;
        }
        let head = row.items[..row.items.len().min(ITEM_LIMIT)].join("、");
        let more = if row.items.len() > ITEM_LIMIT {
            format!("…共 {} 项", row.items.len())
        } else {
            String::new()
        };
        out.push_str(&format!("\n　{}：{head}{more}", row.label));
        if out.matches('\n').count() >= LINE_LIMIT {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 群列表里的订阅条目预览：三行封顶、每行三个名字封顶，但截断的那一行要交代总数——
    /// 只印前三个而不说"共 5 项"，看的人会把这三个当成这个群订阅的全部。
    #[test]
    fn the_group_list_previews_three_rows_and_still_tells_the_total() {
        let row = |label: &str, n: usize| crate::views::ViewRow {
            label: label.to_string(),
            items: (1..=n).map(|i| format!("{label}{i}")).collect(),
        };
        let rows = vec![
            ("bilibili".to_string(), row("UP 主", 2)),
            ("bilibili".to_string(), row("番剧", 5)),
            ("bilibili".to_string(), row("直播", 0)),
            ("bilibili".to_string(), row("特别关注", 1)),
            ("bilibili".to_string(), row("第五行", 1)),
        ];
        let preview = shown_preview(&rows);
        assert_eq!(preview.matches('\n').count(), 3, "只该画三行: {preview}");
        assert!(
            preview.contains("UP 主：UP 主1、UP 主2"),
            "没截断的那行不该带尾巴: {preview}"
        );
        assert!(
            preview.contains("番剧3…共 5 项"),
            "截断了的要报总数: {preview}"
        );
        assert!(!preview.contains("直播"), "现在没东西的那一档不该占一行");
        assert!(
            !preview.contains("第五行"),
            "第四行该被三行上限挡住: {preview}"
        );
        assert_eq!(
            shown_preview(&[]),
            "",
            "没登记过就是空串，列表行不该多出空白"
        );
    }

    /// 预览确实排得进那块 300 宽的左侧面板：多行 label 在 egui 里要自己折行，
    /// 只测字符串拼法测不出"名字太长把面板撑爆/被裁掉"这一类只在版面上才看得见的问题。
    #[test]
    fn the_preview_survives_layout_inside_the_group_panel() {
        let rows = vec![(
            "bilibili".to_string(),
            crate::views::ViewRow {
                label: "UP 主".to_string(),
                items: vec![
                    "一个很长很长很长的小电视名字".to_string(),
                    "央视新闻".to_string(),
                ],
            },
        )];
        let text = format!("● 测试群\n　20001 · 12 人{}", shown_preview(&rows));
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(300.0, 240.0));
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ =
                        ui.selectable_label(false, egui::RichText::new(text.as_str()).size(13.5));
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
        assert!(
            laid.contains("一个很长很长很长的小电视名字") && laid.contains("央视新闻"),
            "订阅的名字必须真出现在版面上，一个字符都不能丢: {laid:?}"
        );
    }
}
