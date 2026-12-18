use super::style::{card_row, error_color, section_title};
use super::{AronaGui, Request};
use crate::admin;
use crate::config::onebot::ConnectionType;
use eframe::egui;

impl AronaGui {
    pub(super) fn load_onebot(&mut self) {
        if !self.loading_onebot {
            self.loading_onebot = self.send(Request::ReadOneBot);
        }
    }

    fn save_onebot(&mut self) {
        let Some(config) = self.onebot.clone() else {
            return;
        };
        self.saving_onebot = self.send(Request::SaveOneBot(config));
    }

    pub(super) fn connections(&mut self, ui: &mut egui::Ui) {
        let dark = ui.visuals().dark_mode;
        if self.loading_onebot || self.saving_onebot || self.saving_direct {
            ui.disable();
        }
        ui.horizontal_wrapped(|ui| {
            if ui.button("读取 onebot.yml").clicked() {
                self.load_onebot();
            }
            if ui
                .add_enabled(
                    self.onebot.is_some(),
                    egui::Button::new(
                        egui::RichText::new("保存并热重载").color(egui::Color32::WHITE),
                    )
                    .fill(egui::Color32::from_rgb(47, 105, 210)),
                )
                .clicked()
            {
                self.save_onebot();
            }
            ui.weak(if self.loading_onebot {
                "正在读取连接配置…"
            } else if self.saving_onebot {
                "正在重载连接…"
            } else if self.onebot != self.saved_onebot {
                "有未保存的改动"
            } else {
                "保存后重新连接 OneBot，机器人核心保持运行。"
            });
        });
        if let Some(err) = self.onebot_error.clone() {
            ui.colored_label(error_color(dark), err);
        }
        let Some(config) = self.onebot.as_ref() else {
            self.empty_state(
                ui,
                "还没有读取配置",
                "点上方「读取 onebot.yml」载入连接列表",
            );
            return;
        };
        let list = admin::connection_list(config);
        let mut direct_file = config.send_image_as_file;
        ui.add_space(6.0);
        card_row(ui, dark, |ui| {
            section_title(ui, "连接列表");
            ui.add(
                egui::Label::new(
                    egui::RichText::new("同一类型可以添加多个连接")
                        .size(12.0)
                        .weak(),
                )
                .selectable(false),
            );
            ui.add_space(4.0);
            let mut toggle: Option<(String, bool)> = None;
            let mut remove: Option<String> = None;
            let mut focus: Option<String> = None;
            if list.is_empty() {
                ui.weak("还没有任何连接，用下方「添加连接」新建一个。");
            }
            let width = ui.available_width();
            egui::Grid::new("connection_grid")
                .num_columns(6)
                .striped(true)
                .spacing([12.0, 4.0])
                .show(ui, |ui| {
                    ui.strong("键名");
                    ui.strong("类型");
                    ui.strong("地址");
                    ui.strong("启用");
                    ui.strong("编辑");
                    ui.strong("删除");
                    ui.end_row();
                    for info in &list {
                        ui.scope(|ui| {
                            ui.set_max_width(width * 0.18);
                            ui.add(egui::Label::new(&info.key).truncate())
                                .on_hover_text(&info.key);
                        });
                        ui.label(&info.type_name).on_hover_text(&info.type_key);
                        ui.scope(|ui| {
                            ui.set_max_width(width * 0.33);
                            ui.add(egui::Label::new(&info.address).truncate())
                                .on_hover_text(&info.address);
                        });
                        let mut enable = info.enable;
                        // 勾本身在小尺寸下几乎看不清，状态直接写成文字
                        let state_text = if enable { "已启用" } else { "未启用" };
                        if ui.checkbox(&mut enable, state_text).changed() {
                            toggle = Some((info.key.clone(), enable));
                        }
                        if ui.button("编辑").clicked() {
                            focus = Some(info.key.clone());
                        }
                        if ui.button("删除").clicked() {
                            remove = Some(info.key.clone());
                        }
                        ui.end_row();
                    }
                });
            if let Some((key, enable)) = toggle
                && let Some(config) = self.onebot.as_mut()
                && let Some(conn) = config.connections.get_mut(&key)
            {
                conn.enable = enable;
            }
            if let Some(key) = remove {
                if let Some(config) = self.onebot.as_mut() {
                    admin::remove_connection(config, &key);
                }
                if self.expanded.as_deref() == Some(key.as_str()) {
                    self.expanded = None;
                }
                self.note(Ok(format!("已删除连接 {key}，点「保存并热重载」生效")));
            }
            if let Some(key) = focus {
                self.expanded = Some(key);
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("添加连接:");
                egui::ComboBox::from_id_salt("new_connection_type")
                    .selected_text(self.new_type.display_name())
                    .show_ui(ui, |ui| {
                        for conn_type in ConnectionType::all() {
                            ui.selectable_value(
                                &mut self.new_type,
                                conn_type,
                                conn_type.display_name(),
                            );
                        }
                    });
                if ui.button("添加").clicked()
                    && let Some(config) = self.onebot.as_mut()
                {
                    let key = admin::add_connection(config, self.new_type);
                    self.expanded = Some(key.clone());
                    self.note(Ok(format!("已添加连接 {key}，点「保存并热重载」生效")));
                }
            });
        });
        ui.add_space(10.0);
        // 图片发送方式存在 onebot.yml（与连接配置同一个文件），勾选后立即写盘并热生效
        card_row(ui, dark, |ui| {
            section_title(ui, "发送设置");
            ui.add(
                egui::Label::new(
                    egui::RichText::new("勾选后立即生效并写入 onebot.yml，无需点「保存并热重载」")
                        .size(12.0)
                        .weak(),
                )
                .selectable(false),
            );
            ui.add_space(4.0);
            // 显示值取当前读到的 onebot.yml（与页面其它控件一致，点「读取 onebot.yml」后同步刷新）
            if ui
                .checkbox(
                    &mut direct_file,
                    "本地图片以 file:// 路径直传（大图发送更快，原图上传不压缩）",
                )
                .changed()
            {
                self.saving_direct = self.send(Request::DirectImage(direct_file));
            }
            ui.weak("仅当 OneBot 实现(如 NapCat)与机器人同机部署、能访问相同磁盘时开启；跨机器/容器部署开启会导致图片发不出去");
        });
        ui.add_space(10.0);
        card_row(ui, dark, |ui| {
            section_title(ui, "编辑连接");
            ui.add_space(2.0);
            let Some(config) = self.onebot.as_mut() else {
                return;
            };
            for (key, conn) in &mut config.connections {
                let resolved = conn.resolve_type(key).ok();
                let header = format!(
                    "{key} · {}",
                    resolved
                        .map(|kind| kind.display_name())
                        .unwrap_or("未知类型")
                );
                let is_open = self.expanded.as_deref() == Some(key.as_str());
                if is_open {
                    self.expanded = None;
                }
                egui::CollapsingHeader::new(header)
                    .id_salt(("connection_editor", &key))
                    .default_open(false)
                    .open(is_open.then_some(true))
                    .show(ui, |ui| {
                        egui::Grid::new(format!("conn_edit_{key}"))
                            .num_columns(2)
                            .spacing([12.0, 6.0])
                            .show(ui, |ui| {
                                ui.label("连接类型");
                                let mut conn_type = resolved;
                                egui::ComboBox::from_id_salt(format!("conn_type_{key}"))
                                    .selected_text(
                                        conn_type
                                            .map(|kind| kind.display_name())
                                            .unwrap_or("未知类型"),
                                    )
                                    .show_ui(ui, |ui| {
                                        for candidate in ConnectionType::all() {
                                            ui.selectable_value(
                                                &mut conn_type,
                                                Some(candidate),
                                                candidate.display_name(),
                                            );
                                        }
                                    });
                                if conn_type != resolved
                                    && let Some(kind) = conn_type
                                {
                                    conn.connection_type = kind.key().to_string();
                                }
                                ui.end_row();

                                ui.label("启用");
                                ui.checkbox(&mut conn.enable, "");
                                ui.end_row();

                                ui.label("host（反向监听地址）");
                                ui.text_edit_singleline(&mut conn.host);
                                ui.end_row();

                                ui.label("port（反向监听端口）");
                                int_edit(
                                    ui,
                                    egui::Id::new(("conn_port", key.as_str())),
                                    &mut conn.port,
                                    "1-65535",
                                    140.0,
                                    i64::from(u16::MAX),
                                );
                                ui.end_row();

                                ui.label("url（正向连接地址）");
                                ui.text_edit_singleline(&mut conn.url);
                                ui.end_row();

                                ui.label("path（反向路径）");
                                ui.text_edit_singleline(&mut conn.path);
                                ui.end_row();

                                ui.label("token");
                                ui.add(egui::TextEdit::singleline(&mut conn.token).password(true));
                                ui.end_row();

                                ui.label("心跳间隔(ms)");
                                int_edit(
                                    ui,
                                    egui::Id::new(("conn_heartbeat", key.as_str())),
                                    &mut conn.heartbeat_interval,
                                    "例如 30000",
                                    140.0,
                                    i64::MAX,
                                );
                                ui.end_row();

                                ui.label("重连间隔(ms)");
                                int_edit(
                                    ui,
                                    egui::Id::new(("conn_reconnect", key.as_str())),
                                    &mut conn.reconnect_interval,
                                    "例如 5000",
                                    140.0,
                                    i64::MAX,
                                );
                                ui.end_row();
                            });
                    });
            }
        });
        ui.add_space(10.0);
        card_row(ui, dark, |ui| {
            section_title(ui, "机器人信息");
            ui.add_space(2.0);
            if let Some(config) = self.onebot.as_mut() {
                egui::Grid::new("bot_info")
                    .num_columns(2)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("机器人 QQ (self_id)");
                        int_edit(
                            ui,
                            egui::Id::new("bot_self_id"),
                            &mut config.self_id,
                            "纯数字，例如 123456789",
                            220.0,
                            i64::MAX,
                        );
                        ui.end_row();
                        ui.label("昵称");
                        ui.text_edit_singleline(&mut config.nickname);
                        ui.end_row();
                    });
            }
            ui.weak(format!("配置文件: {}", self.state.onebot_path.display()));
        });
    }
}

/// 数值输入框支持的整数类型（端口 u16、心跳/重连毫秒 u64、QQ 号 i64）
trait IntField: Copy {
    fn to_i64(self) -> i64;
    fn from_i64(value: i64) -> Self;
}

impl IntField for u16 {
    fn to_i64(self) -> i64 {
        i64::from(self)
    }
    fn from_i64(value: i64) -> Self {
        value as u16
    }
}

impl IntField for u64 {
    fn to_i64(self) -> i64 {
        self as i64
    }
    fn from_i64(value: i64) -> Self {
        value as u64
    }
}

impl IntField for i64 {
    fn to_i64(self) -> i64 {
        self
    }
    fn from_i64(value: i64) -> Self {
        value
    }
}

/// 整数输入框：只能手打数字。
///
/// 特意不用 `egui::DragValue`：鼠标扫过、按住轻轻一拖就会改数值（QQ 号这种长数字更是一拖
/// 就跳一大截），配置项被误改很难发现。这里用普通文本框，只保留数字；输入过程中还不合法
/// （空串、超长）就保持原值不动，没在编辑时则跟随配置显示（切换连接 / 重新读配置后同步）。
fn int_edit<T: IntField>(
    ui: &mut egui::Ui,
    id: egui::Id,
    value: &mut T,
    hint: &str,
    width: f32,
    max: i64,
) {
    let text_id = id.with("text");
    let mut text = ui
        .memory(|memory| memory.data.get_temp::<String>(text_id))
        .unwrap_or_else(|| value.to_i64().to_string());
    let response = ui.add(
        egui::TextEdit::singleline(&mut text)
            .id(text_id)
            .hint_text(hint)
            .desired_width(width),
    );
    if response.changed() {
        text.retain(|ch| ch.is_ascii_digit());
        if let Ok(parsed) = text.parse::<i64>() {
            *value = T::from_i64(parsed.clamp(0, max));
        }
    } else if !response.has_focus() {
        let current = value.to_i64().to_string();
        if text != current {
            text = current;
        }
    }
    ui.memory_mut(|memory| memory.data.insert_temp(text_id, text));
}
