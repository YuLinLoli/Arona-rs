use super::preferences::ThemePref;
use eframe::egui;

fn accent_rgb(dark: bool) -> (u8, u8, u8) {
    if dark { (96, 196, 240) } else { (0, 128, 186) }
}

/// 主强调色：黑夜用亮天蓝，白天用深蓝，两者在各自背景上都有足够对比度
pub(super) fn accent(dark: bool) -> egui::Color32 {
    let (r, g, b) = accent_rgb(dark);
    egui::Color32::from_rgb(r, g, b)
}

/// 半透明强调色（选中底、淡色块）
fn accent_alpha(dark: bool, alpha: u8) -> egui::Color32 {
    let (r, g, b) = accent_rgb(dark);
    egui::Color32::from_rgba_unmultiplied(r, g, b, alpha)
}

/// `Stroke::new` 的宽度参数是 `impl Into<f32>`，直接写字面量会让 rustc 在数值类型上兜底报警，
/// 这个包装把宽度钉成 f32。
pub(super) fn line(width: f32, color: egui::Color32) -> egui::Stroke {
    egui::Stroke::new(width, color)
}

/// 把 egui 自带的黑/白主题改成 Arona 配色：蓝灰底 + 圆角 + 统一的间距节奏。
///
/// 只覆盖颜色与圆角，不动 `Visuals::dark()/light()` 的其它行为（如 striped、
/// text_cursor），这样深浅两套都跟着官方主题走，将来升级 egui 不容易跑偏。
pub(super) fn apply_palette(ctx: &egui::Context, dark: bool) {
    let mut visuals = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };

    // 背景：深色用带一点蓝的深灰，浅色用接近白的蓝白
    let (panel, card, field, faint, stroke) = if dark {
        (
            egui::Color32::from_rgb(17, 21, 27),
            egui::Color32::from_rgb(26, 32, 41),
            egui::Color32::from_rgb(12, 15, 20),
            egui::Color32::from_rgb(23, 28, 35),
            egui::Color32::from_rgb(48, 57, 71),
        )
    } else {
        (
            egui::Color32::from_rgb(243, 247, 251),
            egui::Color32::from_rgb(255, 255, 255),
            egui::Color32::from_rgb(252, 253, 255),
            egui::Color32::from_rgb(237, 243, 250),
            egui::Color32::from_rgb(206, 217, 229),
        )
    };
    visuals.panel_fill = panel;
    visuals.window_fill = card;
    visuals.extreme_bg_color = field;
    visuals.code_bg_color = field;
    visuals.faint_bg_color = faint;
    visuals.hyperlink_color = accent(dark);
    visuals.window_stroke = line(1.0, stroke);
    visuals.window_shadow = egui::Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: egui::Color32::from_black_alpha(if dark { 120 } else { 40 }),
    };
    visuals.popup_shadow = visuals.window_shadow;
    visuals.window_corner_radius = egui::CornerRadius::same(10);
    visuals.menu_corner_radius = egui::CornerRadius::same(8);
    visuals.selection.bg_fill = accent_alpha(dark, if dark { 58 } else { 42 });
    visuals.selection.stroke = line(1.0, accent(dark));

    let widgets = &mut visuals.widgets;
    for state in [
        &mut widgets.noninteractive,
        &mut widgets.inactive,
        &mut widgets.hovered,
        &mut widgets.active,
        &mut widgets.open,
    ] {
        // 复选框只有 interact_size.y（14pt）见方，圆角再大就被拉成圆形，看着像单选框
        state.corner_radius = egui::CornerRadius::same(5);
    }
    let text = if dark {
        egui::Color32::from_rgb(226, 234, 244)
    } else {
        egui::Color32::from_rgb(28, 38, 50)
    };
    widgets.noninteractive.bg_fill = card;
    widgets.noninteractive.fg_stroke = line(1.0, text);
    widgets.inactive.bg_fill = card;
    widgets.inactive.weak_bg_fill = if dark {
        egui::Color32::from_rgb(37, 45, 57)
    } else {
        egui::Color32::from_rgb(237, 243, 250)
    };
    widgets.inactive.bg_stroke = line(1.0, stroke);
    // 勾号（复选框）和单选点都用 fg_stroke 画，1pt 在 14pt 的小方框里几乎看不清；
    // 这里只加宽度不改颜色，文字取的是同一条 stroke 的 color，不受影响。
    widgets.inactive.fg_stroke = line(1.75, text);
    widgets.hovered.bg_fill = accent_alpha(dark, if dark { 46 } else { 30 });
    widgets.hovered.weak_bg_fill = if dark {
        egui::Color32::from_rgb(46, 60, 78)
    } else {
        egui::Color32::from_rgb(222, 236, 248)
    };
    widgets.hovered.bg_stroke = line(1.0, accent(dark));
    widgets.hovered.fg_stroke = line(1.75, text);
    // 注意：egui 的 `Visuals::strong_text_color()` 取的就是 `widgets.active.fg_stroke.color`，
    // 这里若填「压在强调色上的反色」，全程序所有 `RichText::strong()` 文字都会跟着变深色。
    widgets.active.bg_fill = accent_alpha(dark, if dark { 96 } else { 56 });
    widgets.active.weak_bg_fill = accent_alpha(dark, if dark { 96 } else { 56 });
    widgets.active.bg_stroke = line(1.0, accent(dark));
    widgets.active.fg_stroke = line(1.75, text);
    widgets.open.fg_stroke = line(1.75, text);
    widgets.open.bg_stroke = line(1.0, accent(dark));

    ctx.style_mut(|style| {
        style.visuals = visuals;
        style.spacing.item_spacing = egui::vec2(10.0, 7.0);
        style.spacing.button_padding = egui::vec2(11.0, 6.0);
        style.spacing.window_margin = egui::Margin::symmetric(14, 12);
        style.spacing.menu_margin = egui::Margin::symmetric(10, 8);
        style.spacing.indent = 18.0;
        for (name, size) in [
            (egui::TextStyle::Small, 12.0),
            (egui::TextStyle::Body, 14.0),
            (egui::TextStyle::Button, 14.0),
            (egui::TextStyle::Heading, 22.0),
            (egui::TextStyle::Monospace, 13.0),
        ] {
            if let Some(font) = style.text_styles.get_mut(&name) {
                font.size = size;
            }
        }
    });
}

/// 卡片外框：内容分块用的圆角面板
fn card(dark: bool) -> egui::Frame {
    egui::Frame::NONE
        .fill(if dark {
            egui::Color32::from_rgb(26, 32, 41)
        } else {
            egui::Color32::WHITE
        })
        .stroke(line(
            1.0,
            if dark {
                egui::Color32::from_rgb(48, 57, 71)
            } else {
                egui::Color32::from_rgb(224, 232, 241)
            },
        ))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(12, 10))
}

/// 分节小标题
pub(super) fn section_title(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(egui::RichText::new(text).strong().size(15.0)).selectable(false));
}

/// 整行宽度的卡片：把一段内容包成一块圆角面板，用于把长页面切成可读的分块
pub(super) fn card_row<T>(
    ui: &mut egui::Ui,
    dark: bool,
    add: impl FnOnce(&mut egui::Ui) -> T,
) -> egui::InnerResponse<T> {
    card(dark).show(ui, |ui| {
        ui.set_width(ui.available_width());
        add(ui)
    })
}

/// 页签按钮：选中时用主色实心，未选中时只有一圈淡描边
pub(super) fn tab_button(ui: &mut egui::Ui, selected: bool, label: &str) -> bool {
    let visuals = ui.visuals().clone();
    let dark = visuals.dark_mode;
    let text = egui::RichText::new(label)
        .size(14.0)
        .strong()
        .color(if selected {
            if dark {
                egui::Color32::from_rgb(8, 14, 20)
            } else {
                egui::Color32::WHITE
            }
        } else {
            visuals.widgets.inactive.fg_stroke.color
        });
    ui.add(
        egui::Button::new(text)
            .min_size(egui::vec2(86.0, 30.0))
            .fill(if selected {
                accent(dark)
            } else {
                egui::Color32::TRANSPARENT
            })
            .stroke(line(
                if selected { 0.0 } else { 1.0 },
                if dark {
                    egui::Color32::from_rgb(48, 57, 71)
                } else {
                    egui::Color32::from_rgb(214, 224, 236)
                },
            ))
            .corner_radius(egui::CornerRadius::same(8)),
    )
    .clicked()
}

/// 外观下拉（返回是否改了选择）
pub(super) fn theme_combo(ui: &mut egui::Ui, theme: &mut ThemePref) -> bool {
    let before = *theme;
    egui::ComboBox::from_id_salt("theme")
        .selected_text(theme.label())
        .width(104.0)
        .show_ui(ui, |ui| {
            for option in [ThemePref::System, ThemePref::Light, ThemePref::Dark] {
                ui.selectable_value(theme, option, option.label());
            }
        });
    *theme != before
}

/// 内容面板底框：沿用窗口底色，只统一留白
pub(super) fn pane_frame(ctx: &egui::Context) -> egui::Frame {
    egui::Frame::NONE
        .fill(ctx.style().visuals.panel_fill)
        .inner_margin(egui::Margin::symmetric(14, 10))
}

/// 纵向滚动区：`auto_shrink(false)` 让它始终占满可用高度，否则会被内容撑开、滚不起来
pub(super) fn scroll_y(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::ScrollArea::vertical()
        .auto_shrink([false; 2])
        .show(ui, add);
}

/// 顶栏/底栏底框：比内容区略亮一档，并带一条描边作分隔
pub(super) fn bar_frame(ctx: &egui::Context) -> egui::Frame {
    let visuals = ctx.style().visuals.clone();
    egui::Frame::NONE
        .fill(if visuals.dark_mode {
            egui::Color32::from_rgb(23, 29, 37)
        } else {
            egui::Color32::WHITE
        })
        .stroke(line(1.0, visuals.widgets.inactive.bg_stroke.color))
        .inner_margin(egui::Margin::symmetric(14, 9))
}

/// 错误/告警提示色：黑夜亮色系，白天换成深色系（浅色背景上亮色几乎看不清）
pub(super) fn error_color(dark: bool) -> egui::Color32 {
    if dark {
        egui::Color32::LIGHT_RED
    } else {
        egui::Color32::from_rgb(170, 0, 0)
    }
}

pub(super) fn ok_color(dark: bool) -> egui::Color32 {
    if dark {
        egui::Color32::LIGHT_GREEN
    } else {
        egui::Color32::from_rgb(0, 120, 0)
    }
}

pub(super) fn warn_color(dark: bool) -> egui::Color32 {
    if dark {
        egui::Color32::YELLOW
    } else {
        egui::Color32::from_rgb(150, 100, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 底栏必须排在中央面板之前：egui 里中央面板会吃满剩余高度，之后再补底栏，
    /// 底栏就会反过来盖在内容上（实时日志列表最底下几行会被切掉一半）。
    #[test]
    fn bottom_panel_does_not_overlap_central_content() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 480.0));
        let mut footer_top = f32::NAN;
        let mut content_bottom = f32::NAN;
        let _output = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::TopBottomPanel::top("header").show(ctx, |_ui| {});
                egui::TopBottomPanel::bottom("footer").show(ctx, |ui| {
                    footer_top = ui.max_rect().top();
                });
                egui::CentralPanel::default().show(ctx, |ui| {
                    content_bottom = ui.max_rect().bottom();
                });
            },
        );
        assert!(footer_top.is_finite() && content_bottom.is_finite());
        assert!(
            content_bottom <= footer_top,
            "中央面板底部({content_bottom}) 压到了底栏({footer_top})，日志底部会被底栏切掉"
        );
    }
}
