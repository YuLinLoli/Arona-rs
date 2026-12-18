use super::preferences::{CloseAction, save_theme};
use super::style::{accent, bar_frame, card_row, error_color, ok_color, secondary, theme_combo};
use super::{AronaGui, Tab, memory};
use eframe::egui::{
    self, Align2, Color32 as Color, FontId, Rect, RichText, Stroke, Ui, pos2, vec2,
};

const TABS: [(Tab, &str); 6] = [
    (Tab::Overview, "运行总览"),
    (Tab::Groups, "群管理"),
    (Tab::Plugins, "插件管理"),
    (Tab::Connections, "OneBot 连接"),
    (Tab::Logs, "实时日志"),
    (Tab::About, "关于与设置"),
];

fn glyph(ui: &Ui, center: egui::Pos2, tab: Tab, color: Color) {
    let paint = ui.painter();
    let stroke = Stroke::new(1.65_f32, color);
    let p = |x, y| center + vec2(x, y);
    let line = |a, b| {
        paint.line_segment([a, b], stroke);
    };
    let outline = |rect| {
        paint.rect_stroke(rect, 2.0, stroke, egui::StrokeKind::Middle);
    };
    match tab {
        Tab::Overview => {
            for x in [-5.0, 5.0] {
                for y in [-5.0, 5.0] {
                    outline(Rect::from_center_size(p(x, y), vec2(6.2, 6.2)));
                }
            }
        }
        Tab::Groups => {
            paint.circle_stroke(p(-2.0, -4.0), 3.6, stroke);
            paint.add(egui::epaint::CubicBezierShape::from_points_stroke(
                [p(-9.0, 7.0), p(-9.0, -1.0), p(5.0, -1.0), p(5.0, 7.0)],
                false,
                Color::TRANSPARENT,
                stroke,
            ));
            paint.add(egui::epaint::CubicBezierShape::from_points_stroke(
                [p(4.0, -7.0), p(9.0, -7.0), p(9.0, -1.0), p(4.0, -1.0)],
                false,
                Color::TRANSPARENT,
                stroke,
            ));
            line(p(6.0, 2.0), p(9.0, 6.0));
        }
        Tab::Plugins => {
            for x in [-5.0, 5.0] {
                for y in [-5.0, 5.0] {
                    if x > 0.0 && y < 0.0 {
                        paint.add(egui::Shape::closed_line(
                            vec![p(5.0, -9.5), p(9.5, -5.0), p(5.0, -0.5), p(0.5, -5.0)],
                            stroke,
                        ));
                    } else {
                        outline(Rect::from_center_size(p(x, y), vec2(6.0, 6.0)));
                    }
                }
            }
        }
        Tab::Connections => {
            for x in [-4.0, 4.0] {
                line(p(x, -9.0), p(x, -4.0));
            }
            outline(Rect::from_min_max(p(-7.0, -4.0), p(7.0, 4.0)));
            line(p(0.0, 4.0), p(0.0, 9.0));
        }
        Tab::Logs => {
            outline(Rect::from_center_size(center, vec2(19.0, 15.0)));
            line(p(-5.0, -3.0), p(-2.0, 0.0));
            line(p(-2.0, 0.0), p(-5.0, 3.0));
            line(p(0.0, 3.0), p(5.0, 3.0));
        }
        Tab::About => {
            paint.circle_stroke(center, 8.5, stroke);
            paint.circle_filled(p(0.0, -3.5), 1.2, color);
            line(p(0.0, 0.0), p(0.0, 4.5));
        }
    }
}

fn nav_button(ui: &mut Ui, tab: Tab, label: &str, selected: bool, compact: bool) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), 43.0), egui::Sense::click());
    let paint = ui.painter();
    let color = if selected {
        Color::WHITE
    } else {
        Color::from_rgb(186, 204, 229)
    };
    if selected || response.hovered() || response.has_focus() {
        paint.rect_filled(
            rect,
            9,
            if selected {
                Color::from_rgb(47, 105, 210)
            } else {
                Color::from_white_alpha(18)
            },
        );
    }
    let center = if compact {
        rect.center()
    } else {
        pos2(rect.left() + 23.0, rect.center().y)
    };
    glyph(ui, center, tab, color);
    if !compact {
        paint.text(
            center + vec2(24.0, 0.0),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(15.0),
            color,
        );
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, selected, label)
    });
    response
        .on_hover_text(label)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

fn uptime(secs: u64) -> String {
    if secs >= 86400 {
        format!("{} 天 {} 小时", secs / 86400, secs / 3600 % 24)
    } else if secs >= 3600 {
        format!("{} 小时 {} 分", secs / 3600, secs / 60 % 60)
    } else {
        format!("{} 分 {} 秒", secs / 60, secs % 60)
    }
}

fn mem_label(value: Option<u64>) -> String {
    value
        .map(|v| {
            memory::format_working_set(v)
                .trim_start_matches("内存 ")
                .to_owned()
        })
        .unwrap_or_else(|| "—".into())
}

impl AronaGui {
    pub(super) fn navigation(&mut self, ctx: &egui::Context) {
        let compact = ctx.screen_rect().width() < 1080.0;
        let dark = ctx.style().visuals.dark_mode;
        let rail = egui::Frame::NONE
            .fill(Color::from_rgb(20, 34, 59))
            .inner_margin(egui::Margin::symmetric(12, 18));
        egui::SidePanel::left("navigation")
            .exact_width(if compact { 72.0 } else { 188.0 })
            .resizable(false)
            .frame(rail)
            .show(ctx, |ui| {
                let (rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 48.0), egui::Sense::hover());
                let center = pos2(rect.left() + 23.0, rect.center().y);
                if let Some(icon) = &self.icon {
                    egui::Image::from_texture(icon)
                        .corner_radius(13)
                        .paint_at(ui, Rect::from_center_size(center, vec2(40.0, 40.0)));
                }
                if !compact {
                    ui.painter().text(
                        center + vec2(32.0, -9.0),
                        Align2::LEFT_CENTER,
                        "Arona",
                        FontId::proportional(21.0),
                        Color::WHITE,
                    );
                    ui.painter().text(
                        center + vec2(33.0, 12.0),
                        Align2::LEFT_CENTER,
                        concat!("v", env!("CARGO_PKG_VERSION")),
                        FontId::monospace(11.5),
                        Color::from_rgb(140, 164, 197),
                    );
                }
                ui.add_space(23.0);
                for (tab, label) in TABS {
                    if tab == Tab::Logs {
                        ui.add_space(9.0);
                        let (line, _) = ui.allocate_exact_size(
                            vec2(ui.available_width(), 1.0),
                            egui::Sense::hover(),
                        );
                        ui.painter()
                            .rect_filled(line, 0, Color::from_white_alpha(30));
                        ui.add_space(9.0);
                    }
                    if nav_button(ui, tab, label, self.tab == tab, compact) {
                        self.switch(ctx, tab);
                    }
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                    if self.tray
                        && ui
                            .add_sized(
                                [ui.available_width(), 34.0],
                                egui::Button::new(
                                    RichText::new(if compact { "托盘" } else { "收进托盘" })
                                        .color(Color::WHITE),
                                )
                                .fill(Color::from_rgb(40, 59, 89))
                                .stroke(Stroke::NONE),
                            )
                            .on_hover_text("关闭面板进程，机器人继续运行")
                            .clicked()
                    {
                        self.close(ctx, CloseAction::Tray);
                    }
                    if !compact {
                        ui.add_space(5.0);
                        ui.label(
                            RichText::new(if self.state.ready {
                                format!("核心 PID  {}", self.state.pid)
                            } else {
                                "正在连接核心".into()
                            })
                            .size(12.0)
                            .color(Color::from_rgb(145, 169, 201)),
                        );
                    }
                });
            });
        egui::TopBottomPanel::top("page-title")
            .frame(bar_frame(ctx))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.set_height(38.0);
                    ui.add_space(4.0);
                    ui.heading(TABS[self.tab as usize].1);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme_combo(ui, &mut self.theme) {
                            save_theme(self.theme);
                        }
                        ui.separator();
                        ui.label(
                            RichText::new(format!(
                                "核心 {}   /   面板 {}",
                                mem_label(self.state.memory),
                                mem_label(self.mem.peek())
                            ))
                            .color(secondary(dark))
                            .size(12.5),
                        )
                        .on_hover_text("两个进程各自的专用工作集，每 5 秒采样一次");
                        ui.separator();
                        let online = self.state.online;
                        let (status, color) = if !self.state.ready {
                            ("正在启动".to_owned(), accent(dark))
                        } else if online == 0 {
                            ("OneBot 未连接".into(), secondary(dark))
                        } else {
                            (format!("{online} 个连接在线"), ok_color(dark))
                        };
                        ui.colored_label(color, status);
                        let (rect, _) =
                            ui.allocate_exact_size(vec2(8.0, 8.0), egui::Sense::hover());
                        ui.painter().circle_filled(rect.center(), 3.7, color);
                    });
                });
            });
        if let Some(toast) = &self.toast {
            egui::TopBottomPanel::bottom("feedback")
                .frame(bar_frame(ctx))
                .show(ctx, |ui| {
                    ui.colored_label(
                        if toast.error {
                            error_color(dark)
                        } else {
                            ok_color(dark)
                        },
                        &toast.text,
                    );
                });
        }
    }

    fn banner(&self, ui: &mut Ui) {
        let (rect, _) =
            ui.allocate_exact_size(vec2(ui.available_width(), 128.0), egui::Sense::hover());
        let p = ui.painter_at(rect);
        let mut mesh = egui::Mesh::default();
        let colors = [
            Color::from_rgb(35, 72, 144),
            Color::from_rgb(62, 133, 210),
            Color::from_rgb(69, 99, 178),
            Color::from_rgb(95, 170, 218),
        ];
        mesh.add_colored_rect(rect, Color::WHITE);
        for (v, color) in mesh.vertices.iter_mut().zip(colors) {
            v.color = color;
        }
        p.add(mesh);
        let center = rect.right_center() - vec2(112.0, 0.0);
        for radius in [47.0, 61.0, 83.0, 113.0, 151.0] {
            p.circle_stroke(
                center,
                radius,
                Stroke::new(1.0_f32, Color::from_white_alpha(51)),
            );
        }
        for (x, y, s) in [
            (-152.0, -18.0, 4.0),
            (-101.0, 26.0, 6.0),
            (-74.0, -32.0, 3.5),
            (78.0, 28.0, 4.0),
            (61.0, -40.0, 5.0),
        ] {
            let c = center + vec2(x, y);
            p.add(egui::Shape::convex_polygon(
                vec![
                    c + vec2(-s, 0.0),
                    c + vec2(0.0, s * 1.45),
                    c + vec2(s, 0.0),
                    c - vec2(0.0, s * 1.45),
                ],
                Color::from_white_alpha(185),
                Stroke::NONE,
            ));
        }
        if let Some(icon) = &self.icon {
            p.circle_filled(center, 44.5, Color::from_white_alpha(215));
            egui::Image::from_texture(icon)
                .corner_radius(42)
                .paint_at(ui, Rect::from_center_size(center, vec2(84.0, 84.0)));
        }
        let text = p.with_clip_rect(Rect::from_min_max(
            rect.min,
            pos2(center.x - 170.0, rect.bottom()),
        ));
        for (y, size, content) in [
            (24.0, 12.5, "ARONA   /   ONEBOT 11".into()),
            (
                60.0,
                26.0,
                if self.state.ready {
                    format!("{}  ·  核心运行中", self.state.account)
                } else {
                    "正在启动机器人…".into()
                },
            ),
            (
                99.0,
                13.5,
                format!(
                    "已运行 {}     /     {}",
                    uptime(self.state.uptime),
                    self.backend
                ),
            ),
        ] {
            text.text(
                rect.min + vec2(26.0, y),
                Align2::LEFT_CENTER,
                content,
                FontId::proportional(size),
                if size > 20.0 {
                    Color::WHITE
                } else {
                    Color::from_rgb(212, 233, 255)
                },
            );
        }
    }

    pub(super) fn overview(&mut self, ui: &mut Ui) {
        let dark = ui.visuals().dark_mode;
        self.banner(ui);
        ui.add_space(7.0);
        let enabled = self
            .state
            .connections
            .iter()
            .filter(|(_, _, on)| *on)
            .count();
        let connected_groups = self.groups.iter().filter(|g| !g.local_only).count();
        let mut go = None;
        ui.columns(4, |cols| {
            let metrics = [
                (
                    Tab::Connections,
                    "在线连接",
                    format!("{}", self.state.online),
                    format!("已启用 {enabled} 项"),
                    accent(dark),
                ),
                (
                    Tab::Plugins,
                    "运行插件",
                    self.state.active.len().to_string(),
                    format!("已加载 {} 个", self.state.plugins.len()),
                    if dark {
                        Color::from_rgb(184, 159, 255)
                    } else {
                        Color::from_rgb(115, 82, 196)
                    },
                ),
                (
                    Tab::Groups,
                    "已加入群",
                    if self.state.online == 0 || self.loading_groups || self.groups_error.is_some()
                    {
                        "—".into()
                    } else {
                        connected_groups.to_string()
                    },
                    match self.config.mode() {
                        crate::config::arona::GroupMode::All => "全部启用",
                        crate::config::arona::GroupMode::Whitelist => "白名单模式",
                        crate::config::arona::GroupMode::Blacklist => "黑名单模式",
                    }
                    .into(),
                    ok_color(dark),
                ),
                (
                    Tab::Logs,
                    "定时任务",
                    self.state.jobs.to_string(),
                    "查看运行日志".to_owned(),
                    if dark {
                        Color::from_rgb(255, 192, 118)
                    } else {
                        Color::from_rgb(193, 110, 28)
                    },
                ),
            ];
            for (col, (tab, title, value, caption, color)) in cols.iter_mut().zip(metrics) {
                let response = card_row(col, dark, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(title).size(14.0).strong());
                        let c = ui.max_rect().right_top() + vec2(-13.0, 11.0);
                        ui.painter()
                            .circle_filled(c, 15.0, color.gamma_multiply(0.11));
                        glyph(ui, c, tab, color);
                    });
                    ui.label(RichText::new(value).size(27.0).strong());
                    ui.label(RichText::new(caption).size(12.5).color(secondary(dark)));
                })
                .response;
                if response
                    .interact(egui::Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    go = Some(tab);
                }
            }
        });
        ui.add_space(7.0);
        ui.columns(2, |columns| {
            for (i, (title, tab)) in [("连接配置", Tab::Connections), ("插件状态", Tab::Plugins)]
                .into_iter()
                .enumerate()
            {
                card_row(&mut columns[i], dark, |ui| {
                    ui.set_min_height(173.0);
                    if heading(ui, title, "管理") {
                        go = Some(tab);
                    }
                    ui.separator();
                    if tab == Tab::Connections {
                        for (key, kind, on) in self.state.connections.iter().take(4) {
                            row(ui, key, kind, if *on { "已启用" } else { "已停用" }, *on);
                        }
                        if self.state.connections.is_empty() {
                            ui.weak("尚未配置 OneBot 连接");
                        }
                    } else if self.state.plugins.is_empty() {
                        ui.vertical_centered(|ui| {
                            ui.add_space(24.0);
                            ui.weak("尚未加载插件");
                            if ui.button("前往安装插件").clicked() {
                                go = Some(tab);
                            }
                        });
                    } else {
                        for plugin in self.state.plugins.iter().take(4) {
                            let active = self.state.active.contains(&plugin.id);
                            row(
                                ui,
                                &plugin.name,
                                &plugin.version,
                                if active {
                                    "运行中"
                                } else if plugin.enabled {
                                    "未运行"
                                } else {
                                    "已停用"
                                },
                                active,
                            );
                        }
                    }
                });
            }
        });
        ui.add_space(7.0);
        card_row(ui, dark, |ui| {
            if heading(ui, "最近日志", "查看全部") {
                go = Some(Tab::Logs);
            }
            ui.separator();
            if self.log_lines.is_empty() {
                ui.weak("暂无日志");
            }
            for item in self.log_lines.iter().rev().take(4) {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&item.time).monospace().color(secondary(dark)));
                    let mut text = RichText::new(&item.text).size(13.5);
                    if item.stderr {
                        text = text.color(error_color(dark));
                    }
                    ui.add(egui::Label::new(text).truncate())
                        .on_hover_text(&item.text);
                });
            }
        });
        if let Some(tab) = go {
            self.switch(ui.ctx(), tab);
        }
    }
}

fn heading(ui: &mut Ui, title: &str, link: &str) -> bool {
    ui.horizontal(|ui| {
        ui.label(RichText::new(title).strong().size(16.0));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.link(link).clicked()
        })
        .inner
    })
    .inner
}

fn row(ui: &mut Ui, title: &str, detail: &str, status: &str, active: bool) {
    ui.horizontal(|ui| {
        ui.set_height(23.0);
        let width = ui.available_width();
        let muted = secondary(ui.visuals().dark_mode);
        let title_width = width * 0.38;
        ui.allocate_ui(vec2(title_width, 22.0), |ui| {
            ui.set_width(title_width);
            ui.add(egui::Label::new(title).truncate())
                .on_hover_text(title);
        });
        ui.allocate_ui(vec2((width - title_width - 74.0).max(60.0), 22.0), |ui| {
            ui.add(egui::Label::new(RichText::new(detail).color(muted).size(12.0)).truncate())
                .on_hover_text(detail);
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let color = if active {
                ok_color(ui.visuals().dark_mode)
            } else {
                muted
            };
            ui.colored_label(color, status);
        });
    });
}
