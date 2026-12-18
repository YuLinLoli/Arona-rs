use super::renderer::Backend;
use crate::admin;
use crate::config::arona::{AronaConfig, GroupMode};
use crate::config::onebot::OneBotConfig;
use crate::runtime::{config::Feature, log::LiveLine};
use crate::views::ViewRow;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

const MAX_FRAME: usize = 32 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) struct Launch {
    pub backend: Backend,
    pub tray: bool,
    pub tab: super::Tab,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct PanelFeature {
    pub key: String,
    pub name: String,
    pub description: String,
}

impl From<Feature> for PanelFeature {
    fn from(value: Feature) -> Self {
        Self {
            key: value.key.into(),
            name: value.name.into(),
            description: value.description.into(),
        }
    }
}

pub(super) type PluginInfo = admin::PluginInfo<PanelFeature>;

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Snapshot {
    pub ready: bool,
    pub pid: u32,
    pub uptime: u64,
    pub memory: Option<u64>,
    pub online: usize,
    pub connections: Vec<(String, String, bool)>,
    pub account: String,
    pub active: Vec<String>,
    pub plugins: Vec<PluginInfo>,
    /// 仅首次读取、配置变更和写入确认时包含完整的群配置。
    pub config: Option<AronaConfig>,
    pub config_path: String,
    pub onebot_path: PathBuf,
    pub debug_address: Option<std::net::SocketAddr>,
    pub views: Vec<(i64, String, Vec<ViewRow>)>,
    pub jobs: usize,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Request {
    Ready(isize),
    Hide(super::Tab),
    Quit,
    Refresh(bool),
    Groups(u64),
    Members(i64, u64),
    Fields(String),
    CheckFields(String, Option<SystemTime>),
    Logs(u64, usize),
    ClearLogs,
    ReadOneBot,
    SaveOneBot(OneBotConfig),
    DirectImage(bool),
    Debug(crate::debug::Settings),
    PluginChange(Option<String>, PathBuf),
    Mode(GroupMode),
    Group(i64, bool),
    ClearGroup(i64),
    Blacklist(Option<i64>, i64, bool),
    Plugin(String, bool),
    GroupPlugin(i64, String, bool),
    Feature(Option<i64>, String, bool),
    Field(String, String, serde_yaml::Value),
}

type Outcome<T> = Result<T, String>;

#[derive(Serialize, Deserialize)]
pub(super) enum Reply {
    Close,
    Snapshot(Box<Snapshot>),
    Groups(u64, Outcome<Vec<admin::GroupInfo>>),
    Members(i64, u64, Outcome<Vec<admin::MemberInfo>>),
    Fields(String, Option<SystemTime>, Outcome<Vec<admin::Field>>),
    Logs(u64, usize, Vec<LiveLine>),
    OneBot(Outcome<OneBotConfig>),
    SavedOneBot(Outcome<String>),
    DirectImage(bool, Outcome<String>),
    Note(Outcome<String>),
    PluginChange(Outcome<String>),
}

pub(super) fn write_frame(out: &mut impl Write, data: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(data)?;
    if bytes.len() > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "面板消息过大"));
    }
    out.write_all(&(bytes.len() as u32).to_le_bytes())?;
    out.write_all(&bytes)?;
    out.flush()
}

pub(super) fn read_frame<T: DeserializeOwned>(input: &mut impl Read) -> io::Result<T> {
    let mut size = [0; 4];
    input.read_exact(&mut size)?;
    let len = u32::from_le_bytes(size) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "面板消息过大"));
    }
    let mut bytes = vec![0; len];
    input.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

// 将管道移出标准输出，避免渲染库或诊断日志写入协议流。
#[cfg(windows)]
pub(super) fn panel_output() -> io::Result<std::fs::File> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{
        HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
    };
    use windows_sys::Win32::System::Console::*;
    unsafe {
        let handle = GetStdHandle(STD_OUTPUT_HANDLE);
        if handle.is_null()
            || handle == INVALID_HANDLE_VALUE
            || SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) == 0
            || SetHandleInformation(GetStdHandle(STD_INPUT_HANDLE), HANDLE_FLAG_INHERIT, 0) == 0
            || SetStdHandle(STD_OUTPUT_HANDLE, std::ptr::null_mut()) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(std::fs::File::from_raw_handle(handle))
    }
}

#[cfg(not(windows))]
pub(super) fn panel_output() -> io::Result<io::Stdout> {
    Ok(io::stdout())
}

pub(super) struct Client {
    tx: SyncSender<Request>,
    pub rx: Receiver<Reply>,
    repaint: Arc<OnceLock<eframe::egui::Context>>,
}

impl Client {
    /// 先监听核心管道，再初始化图形驱动，以便驱动卡住时也能随核心退出。
    pub fn connect(mut output: impl Write + Send + 'static) -> Self {
        let repaint = Arc::new(OnceLock::<eframe::egui::Context>::new());
        let ctx = repaint.clone();
        let (tx, requests) = sync_channel::<Request>(32);
        let (replies, rx) = sync_channel::<Reply>(12);
        std::thread::spawn(move || {
            for request in requests {
                if write_frame(&mut output, &request).is_err() {
                    std::process::exit(1);
                }
            }
        });
        std::thread::spawn(move || {
            let mut input = io::stdin().lock();
            while let Ok(reply) = read_frame(&mut input) {
                if replies.send(reply).is_err() {
                    return;
                }
                if let Some(ctx) = ctx.get() {
                    ctx.request_repaint();
                }
            }
            std::process::exit(0);
        });
        Self { tx, rx, repaint }
    }

    pub fn attach(&self, ctx: &eframe::egui::Context) {
        let _ = self.repaint.set(ctx.clone());
    }

    pub fn send(&self, request: Request) -> Outcome<()> {
        self.tx
            .try_send(request)
            .map_err(|_| "核心正在处理其他请求，请稍后重试".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_close_waits_for_confirmation_and_core_ack() {
        use crate::gui::{AronaGui, CloseAction, CloseState, Tab};
        let (tx, requests) = sync_channel(2);
        let (replies, rx) = sync_channel(2);
        let client = Client {
            tx,
            rx,
            repaint: Default::default(),
        };
        let ctx = eframe::egui::Context::default();
        let mut panel = AronaGui::new(client, 0, true, Tab::Connections, "test");
        panel.saved_onebot = Some(OneBotConfig::default());
        panel.onebot = Some(OneBotConfig {
            nickname: "未保存".into(),
            ..Default::default()
        });
        panel.close(&ctx, CloseAction::Tray);
        panel.close(&ctx, CloseAction::Quit);
        assert!(panel.close_state == CloseState::Confirming);
        assert!(requests.try_recv().is_err());
        panel.close_confirmed(&ctx, CloseAction::Tray);
        panel.close(&ctx, CloseAction::Quit);
        assert!(panel.close_state == CloseState::WaitingForCore);
        assert!(matches!(
            requests.try_recv(),
            Ok(Request::Hide(Tab::Connections))
        ));
        assert!(requests.try_recv().is_err());
        replies.send(Reply::Close).unwrap();
        panel.drain(&ctx);
        assert!(panel.close_state == CloseState::Approved);
    }

    #[test]
    fn pipe_preserves_message_boundaries_and_rejects_invalid_lengths() {
        let mut buffer = Vec::new();
        write_frame(
            &mut buffer,
            &Request::Field("demo".into(), "greet".into(), "你好\n！".into()),
        )
        .unwrap();
        write_frame(&mut buffer, &Request::Quit).unwrap();
        let mut pipe = buffer.as_slice();
        assert!(
            matches!(read_frame(&mut pipe), Ok(Request::Field(_, _, value)) if value == "你好\n！")
        );
        assert!(matches!(read_frame(&mut pipe), Ok(Request::Quit)));
        assert!(read_frame::<Request>(&mut &[255u8; 4][..]).is_err());
        assert!(read_frame::<Request>(&mut &[5u8, 0, 0, 0, 1][..]).is_err());
    }
}
