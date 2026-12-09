use super::style::{error_color, line, section_title, warn_color};
use super::{AronaGui, open_logs_dir};
use eframe::egui;

impl AronaGui {
    pub(super) fn logs(&mut self, ui: &mut egui::Ui) {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(500));
        // 只在日志缓冲有新内容时重新取快照，避免每帧克隆
        let version = crate::runtime::log::live_version();
        if version != self.log_version {
            self.log_version = version;
            self.log_lines = crate::runtime::log::live_lines();
        }

        ui.horizontal(|ui| {
            section_title(ui, "实时日志");
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!("{} 行", self.log_lines.len()))
                        .size(12.0)
                        .weak(),
                )
                .selectable(false),
            );
            ui.add_space(10.0);
            if ui.button("刷新").clicked() {
                self.log_version = crate::runtime::log::live_version();
                self.log_lines = crate::runtime::log::live_lines();
            }
            if ui.button("清空").clicked() {
                crate::runtime::log::clear_live();
                self.log_version = crate::runtime::log::live_version();
                self.log_lines.clear();
            }
            ui.checkbox(&mut self.log_auto_scroll, "自动滚动");
            ui.checkbox(&mut self.log_errors_only, "只看告警/错误");
            ui.checkbox(&mut self.log_scope_all, "全部日志");
            let scoped = !self.log_scope_all;
            ui.add_enabled_ui(scoped, |ui| {
                ui.checkbox(&mut self.log_scope_chat, "仅聊天")
                    .on_hover_text(
                        "聊天收发与公告那一路印的行（带 V/Bot.<号>: 前缀），含机器人自己发出去的",
                    );
                ui.checkbox(&mut self.log_scope_plugin, "插件")
                    .on_hover_text("插件自己打的日志，加上框架替插件代发 HTTP 时印的那几条");
            });
            egui::ComboBox::from_id_salt("log_max")
                .selected_text(format!("最近 {} 行", self.log_max))
                .show_ui(ui, |ui| {
                    for n in [200usize, 500, 1000, 3000] {
                        ui.selectable_value(&mut self.log_max, n, format!("最近 {n} 行"));
                    }
                });
            if ui.button("打开日志目录").clicked() {
                open_logs_dir();
            }
        });
        ui.add_space(6.0);
        ui.add(
            egui::TextEdit::singleline(&mut self.log_filter)
                .hint_text("过滤关键字（匹配行内容，不区分大小写）")
                .desired_width(f32::INFINITY),
        );
        ui.add_space(2.0);

        let filter = self.log_filter.trim().to_lowercase();
        // 过滤词先折成 char 表，整帧就这一份小拷贝；逐行再拷一份全文是几百 MB 瞬时的主要来源
        let needle: Vec<char> = filter.chars().map(fold_char).collect();
        let errors_only = self.log_errors_only;
        let (scope_all, scope_chat, scope_plugin) = (
            self.log_scope_all,
            self.log_scope_chat,
            self.log_scope_plugin,
        );
        let auto_scroll = self.log_auto_scroll;
        let dark = ui.visuals().dark_mode;
        let start = self.log_lines.len().saturating_sub(self.log_max);
        let raw_empty = self.log_lines[start..].is_empty();
        let lines: Vec<&crate::runtime::log::LiveLine> = self.log_lines[start..]
            .iter()
            .filter(|line| log_line_kept(&line.text, scope_all, scope_chat, scope_plugin))
            .filter(|line| !errors_only || is_alert_line(line))
            .filter(|line| contains_ci(&line.text, &needle))
            .collect();
        let empty_hint = if raw_empty {
            "暂无日志（机器人启动后这里会实时刷新）"
        } else if !(scope_all || scope_chat || scope_plugin) {
            "三类都没勾：勾「全部日志」，或在「仅聊天」「插件」里至少勾一类"
        } else {
            "没有匹配的日志行"
        };
        // 日志区单独一块「终端」底色的圆角面板：和页面其它部分拉开层次，长时间阅读时不刺眼
        let visuals = ui.visuals().clone();
        egui::Frame::NONE
            .fill(visuals.extreme_bg_color)
            .stroke(line(1.0, visuals.widgets.inactive.bg_stroke.color))
            .corner_radius(egui::CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .stick_to_bottom(auto_scroll)
                    .show(ui, |ui| draw_log_lines(ui, &lines, dark, empty_hint));
            });
    }
}

/// 画日志列表。
///
/// 每行合成一个 `LayoutJob`（`[时间]` 用弱色 + 正文按染色规则着色），折行交给 egui：
/// 续行与首行左对齐，时间戳永远和正文待在同一行。
/// 之前用 `horizontal_wrapped` 时，超长行（QQ 图片 URL）会被整条挤到下一行、
/// 续行直接顶到面板最左边，看起来就像日志左侧被切掉；再叠上贴边的滚动条与
/// 面板底边，就成了「左侧与下侧缺失」。
fn draw_log_lines(
    ui: &mut egui::Ui,
    lines: &[&crate::runtime::log::LiveLine],
    dark: bool,
    empty_hint: &str,
) {
    ui.spacing_mut().item_spacing.y = 2.0;
    // 左右留白：文字紧贴面板边缘 / 滚动条会被裁掉
    egui::Frame::NONE
        .inner_margin(egui::Margin::symmetric(6, 2))
        .show(ui, |ui| {
            if lines.is_empty() {
                ui.weak(empty_hint);
                return;
            }
            let body = ui
                .style()
                .text_styles
                .get(&egui::TextStyle::Body)
                .cloned()
                .unwrap_or_else(|| egui::FontId::proportional(14.0));
            let time_font = body.clone();
            let text_font = egui::FontId::monospace(body.size);
            let time_color = ui.visuals().weak_text_color();
            let max_width = ui.available_width().max(48.0);
            for line in lines {
                let mut job = egui::text::LayoutJob::default();
                if is_ascii_art_line(&line.text) {
                    // 启动横幅等等宽艺术字：禁止折行，否则列会被拆散
                    job.wrap.max_width = f32::INFINITY;
                } else {
                    job.wrap.max_width = max_width;
                    // 长 URL 里没有空格，必须允许任意位置断行，否则整行会溢出到面板外被裁掉
                    job.wrap.break_anywhere = true;
                }
                job.append(
                    &format!("[{}] ", line.time),
                    0.0,
                    egui::TextFormat {
                        font_id: time_font.clone(),
                        color: time_color,
                        ..Default::default()
                    },
                );
                job.append(
                    &display_body(&line.text),
                    0.0,
                    egui::TextFormat {
                        font_id: text_font.clone(),
                        color: log_line_color(&line.text, line.stderr, dark),
                        ..Default::default()
                    },
                );
                ui.add(egui::Label::new(job));
            }
            // 底部留一点空隙：滚到底时最后一行不会贴着面板底边被切掉一半
            ui.add_space(6.0);
        });
}

/// 是否为等宽艺术字行（启动横幅用的方框绘制/方块字符）：这类行在 GUI 里不能折行
fn is_ascii_art_line(text: &str) -> bool {
    text.chars().any(|c| matches!(c, '\u{2500}'..='\u{259F}'))
}

/// GUI 单行最多排多少**字符**。
///
/// 内存日志缓冲那边按 16 KiB 一行了断，但那一档是"不炸内存"而不是"能看"：面板把每一行都
/// 合成 `LayoutJob` 逐字排版，`ScrollArea` 又不虚拟化，于是"最近 3000 行"里只要掺着几条长行，
/// 一帧就要排几十 MB 的字形。日志行通常不到 240 字节，这里压到 600 字符只会切到那几条病态行，
/// 而完整内容本来就在按天日志文件里。
const DISPLAY_LINE_MAX: usize = 600;

/// 显示用的行正文：超长就在字符边界上切一刀并标出总长（不动缓冲里的原文）。
fn display_body(text: &str) -> std::borrow::Cow<'_, str> {
    if text.char_indices().nth(DISPLAY_LINE_MAX).is_none() {
        return std::borrow::Cow::Borrowed(text);
    }
    let cut = text
        .char_indices()
        .map(|(i, _)| i)
        .nth(DISPLAY_LINE_MAX)
        .unwrap_or(text.len());
    let total = text.chars().count();
    std::borrow::Cow::Owned(format!(
        "{}…<本行共 {total} 字符，完整内容见日志文件>",
        &text[..cut]
    ))
}

/// 大小写折叠（按单字符；个别一对多的映射匹配不上，日志过滤这一用途可以接受）
fn fold_char(ch: char) -> char {
    ch.to_lowercase().next().unwrap_or(ch)
}

/// 不拷整行的子串检查：`line.text.to_lowercase()` 是**每帧一次全缓冲重抄**，
/// 几千行 × 每行十几 KB 就是面板发沉的那笔瞬时分配。
fn contains_ci(hay: &str, needle: &[char]) -> bool {
    if needle.is_empty() {
        return true;
    }
    let mut window: Vec<char> = Vec::with_capacity(needle.len());
    for ch in hay.chars().map(fold_char) {
        if window.len() == needle.len() {
            window.remove(0);
        }
        window.push(ch);
        if window.len() == needle.len() && window.iter().eq(needle.iter()) {
            return true;
        }
    }
    false
}

/// 常规文本色：黑夜模式纯白、白天模式纯黑（面板里没被特殊染色的文字都用它）
fn default_text_color(dark: bool) -> egui::Color32 {
    if dark {
        egui::Color32::WHITE
    } else {
        egui::Color32::BLACK
    }
}

/// 日志行颜色：普通行跟随外观（黑夜白色 / 白天黑色），
/// [Arona]/[OneBot] 绿色、[插件名] 淡紫、机器人发出的那条聊天亮粉、WARNING/ERROR 黄/红——
/// 这些特殊色只是按背景深浅调暗，保证在白色背景上同样看得清。
fn log_line_color(text: &str, stderr: bool, dark: bool) -> egui::Color32 {
    use crate::runtime::console::Color;
    match crate::runtime::console::color_for_line(text) {
        Some(Color::BrightGreen) => {
            if dark {
                egui::Color32::from_rgb(110, 220, 130)
            } else {
                egui::Color32::from_rgb(0, 120, 0)
            }
        }
        Some(Color::BrightMagenta) => plugin_color(dark),
        Some(Color::BrightPink) => outgoing_color(dark),
        Some(Color::BrightYellow) | Some(Color::Yellow) => warn_color(dark),
        None if stderr => error_color(dark),
        None => default_text_color(dark),
    }
}

/// 机器人发出去的那条聊天的亮粉：白底上压深一档，否则浅粉在白背景上几乎发白
fn outgoing_color(dark: bool) -> egui::Color32 {
    if dark {
        egui::Color32::from_rgb(255, 122, 190)
    } else {
        egui::Color32::from_rgb(206, 32, 132)
    }
}

/// 插件日志的淡紫：白底上压深一档，否则浅紫在白背景上几乎发灰
fn plugin_color(dark: bool) -> egui::Color32 {
    if dark {
        egui::Color32::from_rgb(197, 170, 240)
    } else {
        egui::Color32::from_rgb(112, 60, 176)
    }
}

/// 「全部日志 / 仅聊天 / 插件」三格的口径：`全部` 是父集，另两格各挑一类，同时勾就是两类的并。
/// 判据本身在 `runtime::console`——控制台染色与这里筛的是同一套行形，不另写一份。
fn log_line_kept(text: &str, all: bool, chat: bool, plugin: bool) -> bool {
    all || (chat && crate::runtime::console::is_chat_line(text))
        || (plugin && crate::runtime::console::is_plugin_line(text))
}

/// 是否属于告警/错误（「只看告警/错误」过滤用）
fn is_alert_line(line: &crate::runtime::log::LiveLine) -> bool {
    use crate::runtime::console::Color;
    if line.stderr || line.text.contains("ERROR") || line.text.contains("WARNING") {
        return true;
    }
    matches!(
        crate::runtime::console::color_for_line(&line.text),
        Some(Color::BrightYellow) | Some(Color::Yellow)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 日志配色：普通行跟随外观（黑夜白 / 白天黑），特殊色不退化并且按背景深浅分档
    #[test]
    fn log_line_color_follows_theme() {
        assert_eq!(
            log_line_color("普通日志", false, true),
            egui::Color32::WHITE,
            "黑夜模式下普通日志行必须是白色"
        );
        assert_eq!(
            log_line_color("普通日志", false, false),
            egui::Color32::BLACK,
            "白天模式下普通日志行必须是黑色"
        );

        // stderr 的普通行按错误色处理，不能变成默认黑/白
        assert_ne!(log_line_color("普通错误", true, true), egui::Color32::WHITE);
        assert_ne!(
            log_line_color("普通错误", true, false),
            egui::Color32::BLACK
        );

        // 特殊色：[Arona]/[OneBot] 绿色，不受“默认色”影响
        let green_dark = log_line_color("[Arona] 启动", false, true);
        let green_light = log_line_color("[Arona] 启动", false, false);
        assert_ne!(green_dark, egui::Color32::WHITE);
        assert_ne!(green_light, egui::Color32::BLACK);

        // WARNING 走黄色，两种外观下也不同
        let warn_dark = log_line_color("WARNING: 磁盘已满", false, true);
        let warn_light = log_line_color("WARNING: 磁盘已满", false, false);
        assert_ne!(warn_dark, warn_light);

        // 深色背景上的特殊色更亮，浅色背景上的更深（保证白底也看得清）
        let sum = |c: egui::Color32| c.r() as u32 + c.g() as u32 + c.b() as u32;
        assert!(sum(green_dark) > sum(green_light));
        assert!(sum(warn_dark) > sum(warn_light));
    }

    /// 「全部日志 / 仅聊天 / 插件」三格的口径。全部是父集；另两格同勾取并；都不勾什么都不给
    /// （这时面板上那句提示由 `empty_hint` 说清楚，不留一块看不出原因的空白）。
    #[test]
    fn the_three_log_scope_checkboxes_keep_what_they_say() {
        let incoming = "V/Bot.100: [测试群(1)] 某人(2) -> 早";
        let outgoing = "2026-10-17 10:35:27 V/Bot.100: Group(1) <- 卡片[arona:image,url=x]";
        let proxy = "[Arona] [HTTP] 插件请求代发 https://x";
        let framework = "[Arona] 管理面板启动中";

        assert!(log_line_kept(framework, true, false, false));
        assert!(!log_line_kept(framework, false, false, false));
        assert!(log_line_kept(incoming, false, true, false));
        assert!(log_line_kept(outgoing, false, true, false));
        assert!(!log_line_kept(proxy, false, true, false));
        assert!(log_line_kept(proxy, false, false, true));
        assert!(!log_line_kept(framework, false, true, true));
        assert!(
            log_line_kept(incoming, false, true, true) && log_line_kept(proxy, false, true, true)
        );

        // 机器人发出去的那条得是亮粉，而且不能和普通行/插件行撞成同一个色
        assert_eq!(log_line_color(outgoing, false, true), outgoing_color(true));
        assert_eq!(
            log_line_color(outgoing, false, false),
            outgoing_color(false)
        );
        assert_ne!(
            log_line_color(outgoing, false, true),
            log_line_color(framework, false, true)
        );
    }

    /// 「只看告警/错误」这一档不该把机器人发出去的消息算进去：
    /// 那一行原来印成普通黄，与告警同档，改亮粉之后这条才站得住
    #[test]
    fn an_outgoing_chat_line_is_not_an_alert() {
        let outgoing = crate::runtime::log::LiveLine {
            time: "10:35:27".to_string(),
            text: "2026-10-17 10:35:27 V/Bot.1493074321: Group(993871966) <- 「11-2」共 1 张图片"
                .to_string(),
            stderr: false,
        };
        assert!(
            !is_alert_line(&outgoing),
            "机器人发的那条不该进「只看告警/错误」"
        );
    }

    /// 实时日志的渲染：超长行（QQ 图片 URL 里没有空格）必须整行折行、不丢字，
    /// 也不能溢出面板。之前用 `horizontal_wrapped` 时，超长行会被整条挤到下一行、
    /// 续行直接顶到面板最左边，看起来就像日志左侧被切掉了一块。
    #[test]
    fn log_lines_wrap_inside_panel_without_losing_text() {
        let text = format!(
            "V/Bot.1493074321: [测试群(993871966)] 岚凛凛(739549669) -> &image,url=https://multimedia.nt.qq.com.cn/download?{}",
            "A".repeat(400)
        );
        let line = crate::runtime::log::LiveLine {
            time: "11:30:03".to_string(),
            text: text.clone(),
            stderr: false,
        };
        let lines = [&line];

        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(420.0, 320.0));
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    draw_log_lines(ui, &lines, true, "没有匹配的日志行")
                });
            },
        );

        let mut galleys = Vec::new();
        for clipped in &output.shapes {
            if let egui::epaint::Shape::Text(shape) = &clipped.shape {
                galleys.push(shape.galley.clone());
            }
        }
        // 时间戳和正文必须在同一个文本块里（老实现里时间戳会被单独挤成一行）
        assert_eq!(galleys.len(), 1, "一行日志只该产生一个文本块");
        let galley = &galleys[0];
        assert!(galley.size().y > 8.0, "字体没加载，这条测试就没有意义");
        assert!(galley.rows.len() > 1, "超长 URL 必须折行");
        assert!(!galley.elided, "折行不能截断内容");
        assert_eq!(
            galley.text(),
            format!("[11:30:03] {text}"),
            "折行后不能丢字"
        );
        // 整块文字必须留在面板里
        assert!(
            galley.rect.min.x >= 0.0,
            "文字不能溢到面板左边: {:?}",
            galley.rect
        );
        assert!(
            galley.rect.max.x <= screen.width() - 8.0,
            "文字不能溢出面板右边: {:?}",
            galley.rect
        );
        // 第一行必须是「[时间] 正文……」开头：时间戳不能被挤到单独一行去
        let first_row: String = galley
            .text()
            .chars()
            .take(galley.rows[0].glyphs.len())
            .collect();
        assert!(
            first_row.starts_with("[11:30:03] V/Bot.1493074321: "),
            "首行内容不对: {first_row}"
        );
        // 折行续行不许缩进/外凸：每一行都从同一列开始
        let left = galley.rows[0].rect.min.x;
        for row in &galley.rows {
            assert!(
                (row.rect.min.x - left).abs() < 0.5,
                "折行续行没有和首行左对齐: {:?}",
                row.rect
            );
        }
    }

    /// 显示层那把闸：病态长行只画开头一截并指路日志文件，缓冲里的原文一个字都不动。
    #[test]
    fn the_log_view_cuts_absurdly_long_lines_only_on_screen() {
        let plain = "V/Bot.1493074321: [测试群(993871966)] 收到一条消息";
        assert_eq!(display_body(plain), plain, "没超限的行不该被动");

        let text = "图".repeat(DISPLAY_LINE_MAX + 2_400);
        let shown = display_body(&text);
        assert!(
            shown.contains("完整内容见日志文件"),
            "截断之后要指路完整内容在哪: {}",
            shown.chars().take(40).collect::<String>()
        );
        assert_eq!(
            shown.chars().next().unwrap(),
            '图',
            "截断从行首切，开头必须还在"
        );
        assert!(
            shown.chars().count() < DISPLAY_LINE_MAX + 40,
            "显示用的长度必须有界，实得 {}",
            shown.chars().count()
        );

        // 接线：画出来的那一块确实走显示层截断，而缓冲仍是全文
        let line = crate::runtime::log::LiveLine {
            time: "11:30:03".to_string(),
            text,
            stderr: false,
        };
        let lines = [&line];
        let ctx = egui::Context::default();
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 600.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    draw_log_lines(ui, &lines, true, "没有匹配的日志行")
                });
            },
        );
        let drawn: String = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::epaint::Shape::Text(shape) => Some(shape.galley.text().to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        assert!(
            drawn.contains("完整内容见日志文件"),
            "渲染没走显示层截断，画出了 {} 字符",
            drawn.chars().count()
        );
        assert_eq!(
            line.text.chars().count(),
            DISPLAY_LINE_MAX + 2_400,
            "截断只许发生在显示侧，缓冲不能被动"
        );
    }

    /// 过滤改成就地比对：行为不能变（大小写、中文、匹配点在行中间、空串、超长过滤词）。
    #[test]
    fn the_log_filter_matches_without_recopying_each_line() {
        let hay = "V/Bot: [arona:IMAGE,url=https://multimedia.nt.qq.com.cn/download?A=1] 岚凛凛";
        let needle = |text: &str| -> Vec<char> { text.chars().map(fold_char).collect() };
        assert!(contains_ci(hay, &needle("image")), "正文大写、过滤词小写");
        assert!(
            contains_ci(hay, &needle("url=https")),
            "匹配点在行中间，且两边大小写不同"
        );
        assert!(contains_ci(hay, &needle("岚凛")), "中文照样能匹配");
        assert!(
            contains_ci(hay, &needle("download?A=1] 岚")),
            "跨过边界也要命中"
        );
        assert!(contains_ci(hay, &needle("A")), "单字符");
        assert!(
            contains_ci(hay, &needle(hay)),
            "过滤词与整行等长时就是整行本身"
        );
        assert!(contains_ci(hay, &[]), "空过滤词等于不过滤");
        assert!(!contains_ci(hay, &needle("没有这个串")));
        assert!(
            !contains_ci("短", &needle("短的多的过滤词")),
            "过滤词比正文长不可能命中"
        );
    }
}
