use super::style::{accent, card_row, section_title};
use super::{AronaGui, Msg, open_dir, open_logs_dir};
use crate::runtime::paths;
use eframe::egui;

impl AronaGui {
    // ==================== 关于 ====================

    pub(super) fn about(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let dark = ui.visuals().dark_mode;
        if let Some(icon) = &self.icon {
            ui.add(
                egui::Image::from_texture(icon)
                    .max_size(egui::vec2(64.0, 64.0))
                    .sense(egui::Sense::hover()),
            );
            ui.add_space(6.0);
        }
        ui.add(
            egui::Label::new(
                egui::RichText::new(format!("Arona-rs v{}", env!("CARGO_PKG_VERSION")))
                    .strong()
                    .size(22.0)
                    .color(accent(dark)),
            )
            .selectable(false),
        );
        ui.label(
            "QQ 机器人框架（OneBot 11 独立模式）：连接、授权、命令分发、插件生命周期与聊天留档都在这里，\
             具体玩法由功能插件提供。",
        );
        ui.weak("原版 arona（Kotlin + Mirai 插件）的 Rust 重写版，完全剥离 Mirai / JVM。");
        ui.add_space(12.0);

        card_row(ui, dark, |ui| {
            section_title(ui, "项目地址");
            ui.hyperlink_to(
                "https://github.com/YuLinLoli/Arona-rs",
                "https://github.com/YuLinLoli/Arona-rs",
            );
            ui.hyperlink_to(
                "插件开发指南 PLUGIN_DEVELOPMENT.md",
                "https://github.com/YuLinLoli/Arona-rs/blob/main/PLUGIN_DEVELOPMENT.md",
            );
        });
        ui.add_space(10.0);

        card_row(ui, dark, |ui| {
            section_title(ui, "鸣谢");
            ui.label("框架脱胎于原版 arona，命令模型、事件与配置约定参考了它的实现：");
            ui.hyperlink_to("原版 arona（diyigemt）", "https://github.com/diyigemt");
            ui.label("插件契约与事件优先级对齐 Mirai：");
            ui.hyperlink_to("Mirai（事件 / 命令模型）", "https://github.com/mamoe/mirai");
            ui.label("协议层实现 OneBot 11 规范：");
            ui.hyperlink_to("OneBot 11", "https://github.com/botuniverse/onebot-11");
            ui.label("功能插件带来的玩法、数据与美术素材，版权归各自项目的作者所有。");
        });
        ui.add_space(10.0);

        card_row(ui, dark, |ui| {
            section_title(ui, "开源协议");
            ui.label("GNU Affero General Public License v3.0（AGPL-3.0-only）。");
            ui.label("本程序按「现状」提供，不附带任何担保；框架部分版权归 Arona-rs 作者所有。");
        });
        ui.add_space(10.0);

        card_row(ui, dark, |ui| {
            section_title(ui, "运行目录");
            ui.label(paths::root().display().to_string());
            ui.weak(
                "配置在 config\\（框架 arona.yml、onebot.yml 与各插件的 arona.yml），\
                 数据在 data\\<插件>\\，已装插件见 plugins\\<插件>\\。",
            );
            ui.horizontal(|ui| {
                if ui.button("打开运行目录").clicked() {
                    open_data_dir();
                }
                if ui.button("打开配置目录").clicked() {
                    open_dir(&paths::config_root());
                }
                if ui.button("打开日志目录").clicked() {
                    open_logs_dir();
                }
            });
        });
        ui.add_space(10.0);

        card_row(ui, dark, |ui| {
            section_title(ui, "调试接口");
            ui.label(
                "排障用的只读端点：插件状态、命令表、事件订阅、定时任务、以及每次 OneBot 动作的\
                 成败与耗时，都能从这里读成 JSON。默认关闭，只绑本机 127.0.0.1。",
            );
            ui.weak(
                "远程 Agent 靠这个端口读全部运行信息；「调试群」只用来确认「消息到底发出去没有」\
                 ——让机器人往那个群发一条带标记的测试消息，你和它各看一眼即可。",
            );
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.checkbox(&mut self.debug_enabled, "启用调试接口");
                ui.add_space(16.0);
                ui.checkbox(&mut self.debug_lan, "允许局域网访问")
                    .on_hover_text(
                        "勾上后绑 0.0.0.0，同网段的其他机器（比如远程 Agent）才能连进来。\
                         必须有令牌，且只建议在排障期间开。",
                    );
            });
            ui.horizontal(|ui| {
                ui.label("端口");
                ui.add(
                    egui::TextEdit::singleline(&mut self.debug_port)
                        .desired_width(64.0)
                        .hint_text("8787"),
                );
                ui.weak(if self.debug_lan {
                    "监听 0.0.0.0（局域网可访问）"
                } else {
                    "仅本机 127.0.0.1"
                });
            });
            ui.horizontal(|ui| {
                ui.label("调试群");
                ui.add(
                    egui::TextEdit::singleline(&mut self.debug_group)
                        .desired_width(140.0)
                        .hint_text("群号，可留空"),
                );
                ui.weak("发送自检的目标群");
            });
            ui.horizontal(|ui| {
                ui.label("令牌");
                ui.add(
                    egui::TextEdit::singleline(&mut self.debug_token)
                        .desired_width(330.0)
                        .hint_text("留空则自动生成"),
                );
                if ui.button("复制").clicked() {
                    ui.ctx().copy_text(self.debug_token.clone());
                }
            });

            // 当前是否在跑：读静态里的监听地址，一次 Mutex 读，每帧一次不心疼
            match crate::debug::listening_at() {
                Some(addr) => {
                    ui.colored_label(
                        egui::Color32::from_rgb(0x3D, 0xA5, 0x63),
                        format!("● 运行中：http://{addr}/debug/snapshot"),
                    );
                }
                None => {
                    ui.weak("○ 未启用");
                }
            }

            ui.horizontal(|ui| {
                if ui.button("确认生效").clicked() {
                    match self.debug_form() {
                        Ok(settings) => {
                            self.spawn(ctx, async move {
                                Msg::Note(crate::debug::apply(&settings).await)
                            });
                        }
                        Err(reason) => self.note::<()>(Err(reason)),
                    }
                }
                if ui.button("打开配置目录").clicked() {
                    open_dir(&paths::config_root());
                }
            });
            ui.weak(format!(
                "设置存 {}",
                crate::debug::settings_file().display()
            ));
        });
        ui.add_space(12.0);
        ui.weak("提示：右上角「外观」可切换白天 / 黑夜模式，选择会保存到 config\\gui.txt。");
    }

    /// 把「关于」页那三个输入框读成一份设置。
    ///
    /// 写错就当场说错在哪：悄悄按默认值跑的话，用户会以为改生效了，然后对着一个
    /// 没开的端口找半小时。令牌留空时这里生成并回填，保证界面上看到的就是文件里的。
    fn debug_form(&mut self) -> Result<crate::debug::Settings, String> {
        let port: u16 = self
            .debug_port
            .trim()
            .parse()
            .map_err(|_| format!("端口「{}」不是 1-65535 的数字", self.debug_port.trim()))?;
        if port == 0 {
            return Err("端口不能是 0".to_string());
        }
        let raw_group = self.debug_group.trim();
        let group: i64 = if raw_group.is_empty() {
            0
        } else {
            raw_group
                .parse()
                .map_err(|_| format!("群号「{raw_group}」不是数字"))?
        };
        if group < 0 {
            return Err("群号不能是负数".to_string());
        }
        if self.debug_token.trim().is_empty() {
            self.debug_token = format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            );
        }
        Ok(crate::debug::Settings {
            enabled: self.debug_enabled,
            port,
            lan: self.debug_lan,
            group,
            token: self.debug_token.trim().to_string(),
        })
    }
}

/// 用系统文件管理器打开运行目录（config / data / logs / plugins 都在这下面）
fn open_data_dir() {
    open_dir(&paths::root());
}
