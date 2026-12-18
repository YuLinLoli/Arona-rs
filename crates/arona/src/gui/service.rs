use super::ipc::{Launch, Reply, Request, Snapshot, read_frame, write_frame};
use crate::admin;
use crate::config::plugin_config;
use crate::framework::Framework;
use crate::runtime::{log, memory, paths};
use std::process::{ChildStdin, ChildStdout};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicIsize, Ordering},
};
use std::time::Instant;
use tokio::sync::mpsc;

#[derive(Default)]
pub(super) struct Session {
    pub window: AtomicIsize,
    pub ready: AtomicBool,
    pub quit: AtomicBool,
    pub hiding: AtomicBool,
    pub resume: std::sync::Mutex<Option<super::Tab>>,
    pub changing_plugin: AtomicBool,
    pub broken: AtomicBool,
}

struct Service {
    session: Arc<Session>,
    started: Instant,
    memory: memory::Sampler,
    replies: mpsc::Sender<Reply>,
    runtime: tokio::runtime::Handle,
    include_views: bool,
    config_modified: Option<std::time::SystemTime>,
}

pub(super) fn serve(
    mut input: ChildStdout,
    mut output: ChildStdin,
    launch: Launch,
    runtime: tokio::runtime::Handle,
    started: Instant,
) -> Arc<Session> {
    let session = Arc::new(Session::default());
    let (replies, mut outgoing) = mpsc::channel::<Reply>(8);
    let writer = session.clone();
    let include_views = matches!(launch.tab, super::Tab::Groups | super::Tab::Plugins);
    std::thread::spawn(move || {
        if write_frame(&mut output, &launch).is_err() {
            writer.broken.store(true, Ordering::Release);
            return;
        }
        while let Some(reply) = outgoing.blocking_recv() {
            if write_frame(&mut output, &reply).is_err() {
                writer.broken.store(true, Ordering::Release);
                break;
            }
        }
    });
    let mut service = Service {
        session: session.clone(),
        started,
        runtime,
        replies,
        include_views,
        config_modified: None,
        memory: memory::Sampler::new(memory::SAMPLE_GAP),
    };
    std::thread::spawn(move || {
        let handle = service.runtime.clone();
        let _guard = handle.enter();
        while let Ok(request) = read_frame(&mut input) {
            if !service.handle(request) {
                break;
            }
        }
        service.session.broken.store(true, Ordering::Release);
    });
    session
}

impl Service {
    fn snapshot(&mut self) -> Reply {
        let host = Framework::global();
        let application = host.onebot().application();
        let mut state = Snapshot {
            ready: application.is_some(),
            pid: std::process::id(),
            uptime: self.started.elapsed().as_secs(),
            memory: self.memory.read(),
            config_path: admin::arona_file(),
            onebot_path: paths::onebot_file(),
            debug_address: crate::debug::listening_at(),
            ..Default::default()
        };
        if let Some(app) = application {
            let config = app.config();
            state.account = if config.self_id > 0 {
                format!("{} · {}", config.nickname, config.self_id)
            } else {
                config.nickname
            };
            state.connections = config
                .connections
                .iter()
                .map(|(key, endpoint)| {
                    let kind = endpoint
                        .resolve_type(key)
                        .map(|kind| kind.display_name())
                        .unwrap_or("未知类型");
                    (key.clone(), kind.to_owned(), endpoint.enable)
                })
                .collect();
            state.online = app.registry.online_count();
            state.plugins = admin::plugin_list_with();
            state.active = host.plugins().active_ids();
            state.config = host.settings().with_config(|config, modified| {
                if modified.is_some() && self.config_modified == modified {
                    return None;
                }
                self.config_modified = modified;
                Some(config.clone())
            });
            if self.include_views {
                state.views = host.views().snapshot();
            }
            state.jobs = host.jobs().list().len();
        }
        Reply::Snapshot(Box::new(state))
    }

    fn handle(&mut self, request: Request) -> bool {
        let reply = match request {
            Request::Ready(window) => {
                self.session.window.store(window, Ordering::Release);
                self.session.ready.store(true, Ordering::Release);
                self.snapshot()
            }
            Request::Hide(tab) => {
                *self.session.resume.lock().unwrap() = Some(tab);
                self.session.hiding.store(true, Ordering::Release);
                Reply::Close
            }
            Request::Quit => {
                self.session.quit.store(true, Ordering::Release);
                return false;
            }
            Request::Refresh(views) => {
                self.include_views = views;
                self.snapshot()
            }
            Request::Groups(seq) => {
                let tx = self.replies.clone();
                self.runtime.spawn(async move {
                    let _ = tx.send(Reply::Groups(seq, admin::group_list().await)).await;
                });
                return true;
            }
            Request::Members(id, seq) => {
                let tx = self.replies.clone();
                self.runtime.spawn(async move {
                    let _ = tx
                        .send(Reply::Members(id, seq, admin::group_members(id).await))
                        .await;
                });
                return true;
            }
            Request::Logs(version, limit) => {
                let (version, count, lines) = log::live_since(version, limit);
                Reply::Logs(version, count, lines)
            }
            Request::ClearLogs => {
                log::clear_live();
                Reply::Logs(log::live_version(), 0, Vec::new())
            }
            Request::CheckFields(id, previous) => {
                if plugin_config::loaded_modified(&id) == previous {
                    return true;
                }
                return self.handle(Request::Fields(id));
            }
            Request::Fields(id) => {
                let stamp = plugin_config::loaded_modified(&id);
                let result = match Framework::global().configs().load_error(&id) {
                    Some(err) => Err(err),
                    None => Ok(admin::plugin_fields(&id)),
                };
                Reply::Fields(id, stamp, result)
            }
            Request::ReadOneBot => {
                Reply::OneBot(if crate::onebot::application::global().is_some() {
                    admin::load_onebot_config()
                } else {
                    Err("核心尚未就绪".into())
                })
            }
            _ if crate::onebot::application::global().is_none() => {
                Reply::Note(Err("核心尚未就绪".into()))
            }
            Request::PluginChange(id, path) => {
                self.session.changing_plugin.store(true, Ordering::Release);
                let result = match id {
                    Some(id) => crate::plugin::upgrade::upgrade_plugin(&id, &path),
                    None => crate::plugin::upgrade::install_plugin(&path),
                };
                self.session.changing_plugin.store(false, Ordering::Release);
                Reply::PluginChange(result.map(|_| "插件已更新，框架即将重启".into()))
            }
            Request::DirectImage(value) => {
                Reply::DirectImage(value, admin::set_send_image_as_file(value))
            }
            Request::SaveOneBot(config) => {
                Reply::SavedOneBot(self.runtime.block_on(admin::save_and_reload_wait(&config)))
            }
            Request::Debug(settings) => {
                Reply::Note(self.runtime.block_on(crate::debug::apply(&settings)))
            }
            Request::Field(id, path, value) => {
                let result = admin::set_plugin_field(&id, &path, value);
                if self.replies.blocking_send(Reply::Note(result)).is_err() {
                    return false;
                }
                return self.handle(Request::Fields(id));
            }
            Request::Mode(mode) => saved(Framework::global().settings().set_group_mode(mode)),
            Request::Group(id, on) => saved(admin::set_group_enabled(id, on)),
            Request::ClearGroup(id) => saved(admin::clear_group_setting(id)),
            Request::Blacklist(group, user, on) => saved(match group {
                Some(group) => admin::set_group_blacklist(group, user, on),
                None => admin::set_global_blacklist(user, on),
            }),
            Request::Plugin(id, on) => Reply::Note(admin::set_plugin_enabled(&id, on)),
            Request::GroupPlugin(group, id, on) => {
                saved(admin::set_group_plugin_enabled(group, &id, on))
            }
            Request::Feature(group, key, on) => match group {
                Some(group) => saved(admin::set_group_feature(group, &key, on)),
                None => Reply::Note(admin::set_feature_enabled_globally(&key, on)),
            },
        };
        let refresh = matches!(
            reply,
            Reply::Note(Ok(_)) | Reply::DirectImage(_, Ok(_)) | Reply::SavedOneBot(Ok(_))
        );
        if self.replies.blocking_send(reply).is_err() {
            return false;
        }
        if refresh {
            // 一次保存也可能落在相同的文件时间刻度内，主动写入后始终回传最终状态。
            self.config_modified = None;
            let state = self.snapshot();
            return self.replies.blocking_send(state).is_ok();
        }
        true
    }
}

fn saved(result: Result<(), String>) -> Reply {
    Reply::Note(result.map(|()| "已保存并生效".to_owned()))
}
