//! 前端能调的命令 —— `ui/src/lib/ipc.ts` 里 `Backend` 接口在 Rust 这一侧的实现。
//!
//! # 命名
//!
//! 命令名是 snake_case（`join_channel`），参数名在 JS 侧用 camelCase（`channelId`），
//! 这是 Tauri 2 的默认约定。前端 `tauri-backend.ts` 是唯一对齐这两边的地方。
//!
//! # 哪些是真的、哪些还不是
//!
//! | 命令 | 状态 |
//! |------|------|
//! | `connect` / `disconnect` / `join_channel` | 真的（跑真客户端） |
//! | `set_self`（静音 / 闭听） | 真的（改混音器与上行） |
//! | `set_user`（音量 / 静音 / 独听） | 真的（改本地混音器那一路） |
//! | `set_voice`（语音激活 / 按住说话 / 常开） | 真的（上行门控，`audio_core::TxGate`） |
//! | `set_ptt`（按住 / 松开按键） | 真的（同上）。真机上由全局热键直接驱动，见 `ptt.rs` |
//! | `ptt_settings` / `set_ptt_key`（按键绑定） | 真的（全局热键 + 落进本地库） |
//! | `list_devices` | 真的（cpal 枚举 + 采样率区间） |
//! | `selftest` | **还没有**：返回一条明确的错误，不假装在测 |

use std::sync::{Arc, Mutex};

use hushsquad_client::VoiceMode;
use hushsquad_client::config::Config;
use hushsquad_client::host::{ChannelEdit, Command};
use serde::{Deserialize, Serialize};
use tauri::ipc::Channel;
use tauri::{AppHandle, State};

use crate::ptt::{self, KeyBinding};
use crate::session::{Event, PttInput, Session, SharedLocalSettings};
use crate::supervisor;

/// 全局状态：最多一条会话 + 上行设置。
///
/// 上行设置（说话方式、按键）放在这里而不是只放在会话里，是因为**热键注册与否由它们
/// 决定**：换到语音激活要立刻把键收回来，断线也要。会话对象随时可能被换掉（重连会
/// 新建一个），而这两个字段要跨会话存活。
#[derive(Clone)]
pub struct AppState {
    connection: Arc<Mutex<Connection>>,
    voice: Arc<Mutex<ActiveVoiceSettings>>,
    ptt: Arc<Mutex<KeyBinding>>,
    /// 串行化全局热键的注册、注销和换键，避免旧会话收尾与新会话注册互相覆盖。
    pub(crate) ptt_operation: Arc<Mutex<()>>,
    /// 键现在注册着吗。与 `ptt` 分开：键可以改，注册状态是运行时事实。
    pub(crate) ptt_registration: Arc<Mutex<Option<ptt::Registration>>>,
}

#[derive(Default)]
struct Connection {
    signals: Arc<supervisor::Signals>,
    session: Option<Session>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            connection: Arc::default(),
            voice: Arc::new(Mutex::new(ActiveVoiceSettings::from(&Config {
                voice: VoiceMode::Vad,
                ..Config::default()
            }))),
            ptt: Arc::new(Mutex::new(KeyBinding::default())),
            ptt_operation: Arc::default(),
            ptt_registration: Arc::default(),
        }
    }
}

impl AppState {
    /// 给正在跑的会话发一条指令。
    pub(crate) fn send(&self, command: Command) -> Result<(), String> {
        let guard = self
            .connection
            .lock()
            .map_err(|_| "会话状态锁中毒".to_owned())?;
        match guard.session.as_ref() {
            Some(session) if !session.is_finished() => {
                session.send(command);
                Ok(())
            }
            _ => Err("还没有连接".to_owned()),
        }
    }

    /// 当前会话的 PTT 输入，只有进频道之后才能注册全局热键。
    pub(crate) fn ptt_input(&self) -> Option<Arc<PttInput>> {
        let connection = self.connection.lock().ok()?;
        if connection.signals.stopping() {
            return None;
        }
        connection
            .session
            .as_ref()
            .filter(|session| session.is_in_channel())
            .map(Session::ptt_input)
    }

    /// 当前说话方式。
    pub(crate) fn voice_mode(&self) -> VoiceMode {
        self.voice
            .lock()
            .map(|voice| voice.mode)
            .unwrap_or_default()
    }

    /// 活着的会话立即应用；退避期间的改动随下一次会话启动。
    fn set_voice(&self, settings: ActiveVoiceSettings) -> Result<(), String> {
        let mut voice = self.voice.lock().map_err(|_| "语音设置锁中毒".to_owned())?;
        let session = self
            .connection
            .lock()
            .map_err(|_| "会话状态锁中毒".to_owned())?;
        if let Some(session) = session
            .session
            .as_ref()
            .filter(|session| !session.is_finished())
        {
            if voice.mode != settings.mode {
                session.ptt_input().reset();
            }
            session.send(settings.command());
        }
        *voice = settings;
        Ok(())
    }

    /// 当前按键绑定（克隆：调用方拿去注册，不持有锁）。
    pub(crate) fn ptt_key(&self) -> KeyBinding {
        self.ptt
            .lock()
            .map(|binding| binding.clone())
            .unwrap_or_default()
    }

    pub(crate) fn set_ptt_key(&self, binding: KeyBinding) {
        if let Ok(mut slot) = self.ptt.lock() {
            *slot = binding;
        }
    }

    /// 重连时把最新语音设置应用到新会话。与 `set_voice` 使用同一个加锁顺序，
    /// 一次改动要么写进启动配置，要么发给新会话的命令队列。
    pub(crate) fn restart_session(
        &self,
        mut cfg: Config,
        events: Channel<Event>,
        app: AppHandle,
        signals: &Arc<supervisor::Signals>,
        local: SharedLocalSettings,
    ) -> Result<Option<Arc<crate::session::Watcher>>, String> {
        let voice = self.voice.lock().map_err(|_| "语音设置锁中毒".to_owned())?;
        let mut slot = self
            .connection
            .lock()
            .map_err(|_| "会话状态锁中毒".to_owned())?;
        if !Arc::ptr_eq(&slot.signals, signals) || signals.stopping() {
            return Ok(None);
        }
        voice.apply(&mut cfg);
        let session = Session::start(cfg, events, app, Arc::clone(signals), local)?;
        let watcher = session.watcher();
        slot.session = Some(session);
        Ok(Some(watcher))
    }
}

// ---------------------------------------------------------------- 连接

/// 前端发来的连接请求。
///
/// 注意 `trust` 字段前端会带上（`{kind:'remember', fingerprint}` / `{kind:'reject'}`），
/// 这里**故意不接**：v1 一律走 TOFU（第一次记住指纹，变了就拒绝），没有让用户
/// 手抄指纹的界面。未知字段 serde 默认忽略。
#[derive(Debug, Deserialize)]
pub struct ConnectRequest {
    /// `主机[:端口]`。
    pub addr: String,
    /// 身份。
    pub identity: Identity,
    /// 上行语音设置。界面一进来就是「语音激活」，所以这个值要跟着连接一起
    /// 下去——不能等用户去设置页点一下才开始门控。
    pub voice: Option<VoiceSettings>,
    /// 设备和处理档在打开流时生效。
    pub audio: Option<AudioSettings>,
}

#[derive(Debug, Deserialize)]
pub struct AudioSettings {
    mic: Option<String>,
    speaker: Option<String>,
    chain: Option<String>,
}

impl AudioSettings {
    fn apply(self, cfg: &mut Config) -> Result<(), String> {
        cfg.mic = self.mic.filter(|selector| !selector.is_empty());
        cfg.speaker = self.speaker.filter(|selector| !selector.is_empty());
        if let Some(chain) = self.chain {
            if !hushsquad_client::audio::available_chains().contains(&chain.as_str()) {
                return Err(format!("当前版本无法使用此处理档：{chain}"));
            }
            cfg.chain = chain;
        }
        Ok(())
    }
}

/// 上行语音设置。字段名与 `ui/src/lib/ipc.ts` 的 `VoiceSettings` 一致。
#[derive(Debug, Clone, Deserialize)]
pub struct VoiceSettings {
    /// `vad` / `ptt` / `open`。
    pub mode: String,
    /// 能量门限（dBFS）。界面滑块给的是整数，这里仍按浮点收，免得 -37.5 直接反序列化失败。
    pub threshold_db: f32,
    /// 开门时补发几帧。
    pub preroll_frames: u32,
}

impl VoiceSettings {
    fn parse(self) -> Result<ActiveVoiceSettings, String> {
        Ok(ActiveVoiceSettings {
            mode: VoiceMode::parse(&self.mode)?,
            threshold_db: self.threshold_db.clamp(-90.0, 0.0).round() as i16,
            preroll_frames: self.preroll_frames.min(10),
        })
    }
}

#[derive(Clone, Copy)]
struct ActiveVoiceSettings {
    mode: VoiceMode,
    threshold_db: i16,
    preroll_frames: u32,
}

impl From<&Config> for ActiveVoiceSettings {
    fn from(cfg: &Config) -> Self {
        Self {
            mode: cfg.voice,
            threshold_db: cfg.vad_threshold_db.round() as i16,
            preroll_frames: cfg.preroll_frames,
        }
    }
}

impl ActiveVoiceSettings {
    fn apply(self, cfg: &mut Config) {
        cfg.voice = self.mode;
        cfg.vad_threshold_db = f32::from(self.threshold_db);
        cfg.preroll_frames = self.preroll_frames;
    }

    fn command(self) -> Command {
        Command::SetVoice {
            mode: self.mode,
            threshold_db: self.threshold_db,
            preroll_frames: self.preroll_frames,
        }
    }
}

/// 身份。
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Identity {
    /// 按设备号匿名登录。
    Anonymous,
    /// 账号 + 密码。
    Account {
        /// 用户名。
        user: String,
        /// 密码。
        password: String,
    },
}

impl ConnectRequest {
    /// 变成客户端的配置。
    fn into_config(self) -> Result<Config, String> {
        let addr = hushsquad_client::config::normalize_server_address(&self.addr)?;
        // 界面模式：不打印统计行、不打印设备清单（控制台是给开发者的），
        // 但保留 5 s 一次的打点 —— 网络面板的 RTT 就来自它。
        let mut cfg = Config {
            quiet: true,
            prompt_password: false,
            stats_interval: None,
            probe_interval: Some(std::time::Duration::from_secs(5)),
            // 产品默认是语音激活（命令行默认常开，见 config.rs 的说明）。
            voice: VoiceMode::Vad,
            ..Config::default()
        };
        if let Some(voice) = self.voice {
            voice.parse()?.apply(&mut cfg);
        }
        if let Some(audio) = self.audio {
            audio.apply(&mut cfg)?;
        }
        cfg.server = addr;
        match self.identity {
            Identity::Anonymous => cfg.anonymous = true,
            Identity::Account { user, password } => {
                let user = user.trim();
                if user.is_empty() {
                    return Err("用户名不能为空".to_owned());
                }
                cfg.user = user.to_owned();
                cfg.password = password;
            }
        }
        Ok(cfg)
    }
}

/// 连服务器并进默认频道。握手在后台线程上做，进度经 `events` 推回来。
///
/// 已经有会话时先取消它，再启动新会话。
#[tauri::command]
pub async fn connect(
    app: AppHandle,
    state: State<'_, AppState>,
    request: ConnectRequest,
    events: Channel<Event>,
) -> Result<(), String> {
    let inner = state.inner().clone();
    let cfg = request.into_config()?;
    let cfg_for_watch = cfg.clone();
    let supervisor_events = events.clone();
    let signals = Arc::new(supervisor::Signals::default());
    let local = SharedLocalSettings::default();
    let watcher = {
        let mut voice = inner
            .voice
            .lock()
            .map_err(|_| "语音设置锁中毒".to_owned())?;
        let mut slot = inner
            .connection
            .lock()
            .map_err(|_| "会话状态锁中毒".to_owned())?;
        slot.signals.stop();
        if let Some(previous) = slot.session.take() {
            previous.stop();
        }
        *voice = ActiveVoiceSettings::from(&cfg);
        slot.signals = Arc::clone(&signals);
        let session = Session::start(
            cfg,
            events,
            app.clone(),
            Arc::clone(&signals),
            Arc::clone(&local),
        )?;
        let watcher = session.watcher();
        slot.session = Some(session);
        watcher
    };
    supervisor::watch(
        inner,
        cfg_for_watch,
        supervisor_events,
        watcher,
        signals,
        app,
        local,
    );
    Ok(())
}

/// 取消正在连接的会话，或者断开已经建立的会话。
#[tauri::command]
pub async fn disconnect(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let inner = state.inner();
    {
        let mut slot = inner
            .connection
            .lock()
            .map_err(|_| "会话状态锁中毒".to_owned())?;
        slot.signals.stop();
        if let Some(session) = slot.session.take() {
            session.stop();
        }
    }
    crate::ptt::sync_after_session_change(&app);
    Ok(())
}

/// 立刻重连，不等退避睡完。
#[tauri::command]
pub fn reconnect(state: State<'_, AppState>) -> Result<(), String> {
    let slot = state
        .connection
        .lock()
        .map_err(|_| "会话状态锁中毒".to_owned())?;
    slot.signals.request_retry();
    Ok(())
}

/// 换频道。
#[tauri::command]
pub fn join_channel(state: State<'_, AppState>, channel_id: u32) -> Result<(), String> {
    state.send(Command::JoinChannel(channel_id))
}

/// 自己静音 / 闭听。
#[tauri::command]
pub fn set_self(
    state: State<'_, AppState>,
    mute: Option<bool>,
    deafen: Option<bool>,
) -> Result<(), String> {
    if let Some(mute) = mute {
        state.send(Command::SetMute(mute))?;
    }
    if let Some(deafen) = deafen {
        state.send(Command::SetDeafen(deafen))?;
    }
    Ok(())
}

/// 调某个人：本机音量 / 静音 / 独听。
#[tauri::command]
pub fn set_user(
    state: State<'_, AppState>,
    user_id: u32,
    volume: Option<u16>,
    mute: Option<bool>,
    solo: Option<bool>,
) -> Result<(), String> {
    state.send(Command::SetUser {
        user_id,
        volume,
        mute,
        solo,
    })
}

/// 换说话方式与门限。
///
/// 顺带同步热键：换到按住说话要注册，换走要注销。注册失败（键被别人占了）会作为
/// 错误返回，界面把原因显示在设置页上——**不静默**，否则用户会以为按住说话坏了。
#[tauri::command]
pub async fn set_voice(
    app: AppHandle,
    state: State<'_, AppState>,
    mode: String,
    threshold_db: f32,
    preroll_frames: u32,
) -> Result<(), String> {
    let settings = VoiceSettings {
        mode,
        threshold_db,
        preroll_frames,
    };
    state.set_voice(settings.parse()?)?;
    ptt::sync(&app, state.inner())
}

/// 按住 / 松开。
///
/// 真机通常从全局热键采样。脚本也可通过同一注册代次写入按键状态。
#[tauri::command]
pub fn set_ptt(state: State<'_, AppState>, held: bool) -> Result<(), String> {
    ptt::set_held(state.inner(), held)
}

// ---------------------------------------------------------------- 按键说话（B1）

/// 当前的按键绑定与注册状态。
#[tauri::command]
pub fn ptt_settings(state: State<'_, AppState>) -> ptt::PttView {
    ptt::view(state.inner())
}

/// 换一个按键，返回规范化之后的写法。
///
/// 三步都可能失败，且失败点不同，所以错误文案要分清楚：认不出组合 / 键被别的程序
/// 占了 / 存不下来。中间那步失败会把旧键装回去，不留一个「看起来改了其实没改」的状态。
#[tauri::command]
pub async fn set_ptt_key(
    app: AppHandle,
    state: State<'_, AppState>,
    key: String,
) -> Result<String, String> {
    let inner = state.inner().clone();
    let binding = KeyBinding::parse(&key)?;
    let _guard = inner
        .ptt_operation
        .lock()
        .map_err(|_| "全局热键状态锁中毒".to_owned())?;
    let previous = inner.ptt_key();
    ptt::unregister_locked(&app, &inner)?;
    inner.set_ptt_key(binding.clone());
    if let Err(error) = ptt::sync_locked(&app, &inner) {
        inner.set_ptt_key(previous);
        let _ = ptt::sync_locked(&app, &inner);
        return Err(error);
    }
    ptt::save(&binding)
        .map_err(|error| format!("按键已经生效，但{error}（下次启动会回到默认）"))?;
    Ok(binding.display().to_owned())
}

// ---------------------------------------------------------------- 设置落盘（B4）

/// 读出本机全部设置。界面启动时读一次。
///
/// 键值对而不是一个结构体：偏好的项会一项一项长出来，每加一项就改一次两边结构体，
/// 迟早对不上。缺的项由界面用自己的默认值补——这里**不**替它编默认值。
#[tauri::command]
pub fn load_settings() -> Result<std::collections::BTreeMap<String, String>, String> {
    let store = hushsquad_client::local::open(None)?;
    let rows = store
        .settings()
        .map_err(|error| format!("读设置失败：{error}"))?;
    Ok(rows.into_iter().collect())
}

/// 存一项设置。
#[tauri::command]
pub fn save_setting(key: String, value: String) -> Result<(), String> {
    let store = hushsquad_client::local::open(None)?;
    store
        .set_setting(&key, &value)
        .map_err(|error| format!("存设置失败：{error}"))
}

// ---------------------------------------------------------------- 管理（ADR-0016）

/// 把别人移到另一个频道（需要 `MOVE_ANYONE`）。
#[tauri::command]
pub fn move_user(state: State<'_, AppState>, user_id: u32, channel_id: u32) -> Result<(), String> {
    state.send(Command::MoveUser {
        user_id,
        channel_id,
    })
}

/// 服务器静音 / 闭麦别人（需要 `MUTE_OTHERS`）。
#[tauri::command]
pub fn set_user_state(
    state: State<'_, AppState>,
    user_id: u32,
    server_mute: Option<bool>,
    server_deaf: Option<bool>,
) -> Result<(), String> {
    state.send(Command::SetUserState {
        user_id,
        server_mute,
        server_deaf,
    })
}

/// 踢出服务器（需要 `KICK`）。
#[tauri::command]
pub fn kick_user(state: State<'_, AppState>, user_id: u32, reason: String) -> Result<(), String> {
    state.send(Command::KickUser { user_id, reason })
}

/// 请求账号列表（需要 `ADMIN`）。结果走 `Event::Accounts`，不走返回值。
#[tauri::command]
pub fn list_users(state: State<'_, AppState>) -> Result<(), String> {
    state.send(Command::ListUsers)
}

/// 改某个账号的权限位（需要 `ADMIN`）。
///
/// 服务器会再校验一遍「授予的位必须是自己的子集」，所以这里不做二次判断——
/// 两处判断迟早会不一致，而**服务器那次才算数**。
#[tauri::command]
pub fn set_user_perms(state: State<'_, AppState>, user_id: u32, perms: u64) -> Result<(), String> {
    state.send(Command::SetUserPerms { user_id, perms })
}

// ---------------------------------------------------------------- 频道结构（P7-2）

async fn submit_channel_edit(state: &AppState, edit: ChannelEdit) -> Result<(), String> {
    let (reply, result) = tokio::sync::oneshot::channel();
    state.send(Command::ChannelEdit { edit, reply })?;
    tokio::time::timeout(std::time::Duration::from_secs(5), result)
        .await
        .map_err(|_| "等待频道编辑结果超时".to_owned())?
        .map_err(|_| "会话结束，未收到频道编辑结果".to_owned())?
}

/// 新建频道（需要 `CREATE_CHANNEL`）。`max_users = 0` 表示用服务器默认。
#[tauri::command]
pub async fn create_channel(
    state: State<'_, AppState>,
    parent_id: u32,
    name: String,
    flags: u64,
    max_users: u32,
) -> Result<(), String> {
    submit_channel_edit(
        &state,
        ChannelEdit::Create {
            parent_id,
            name,
            flags,
            max_users,
        },
    )
    .await
}

/// 改名 / 人数上限 / 标志位（需要 `MANAGE_CHANNEL`）。`None` 表示不改这一项。
#[tauri::command]
pub async fn update_channel(
    state: State<'_, AppState>,
    channel_id: u32,
    name: Option<String>,
    max_users: Option<u32>,
    flags: Option<u64>,
) -> Result<(), String> {
    submit_channel_edit(
        &state,
        ChannelEdit::Update {
            channel_id,
            name,
            max_users,
            flags,
        },
    )
    .await
}

/// 把频道移到另一个父级的第 `position` 位（需要 `MANAGE_CHANNEL`）。
#[tauri::command]
pub async fn move_channel(
    state: State<'_, AppState>,
    channel_id: u32,
    parent_id: u32,
    position: u32,
) -> Result<(), String> {
    submit_channel_edit(
        &state,
        ChannelEdit::Move {
            channel_id,
            parent_id,
            position,
        },
    )
    .await
}

/// 删除频道（连同子树，需要 `MANAGE_CHANNEL`）。服务器会拒绝删「里面还有人的」。
#[tauri::command]
pub async fn delete_channel(state: State<'_, AppState>, channel_id: u32) -> Result<(), String> {
    submit_channel_edit(&state, ChannelEdit::Delete { channel_id }).await
}

// ---------------------------------------------------------------- 信任

/// 忘掉这台服务器记住的证书指纹与免密 token。
///
/// 用户看到「指纹变了」的报错时，这是唯一的出路 —— 命令行里是 `--reset-trust`，
/// 界面上不能没有对应的按钮，否则那个错误就是死胡同。
#[tauri::command]
pub fn forget_trust(addr: String) -> Result<(), String> {
    let store = hushsquad_client::local::open(None)?;
    let addr = hushsquad_client::config::normalize_server_address(&addr)?;
    store
        .forget(&addr)
        .map_err(|error| format!("忘掉指纹和免密凭据失败：{error}"))?;
    Ok(())
}

// ---------------------------------------------------------------- 设备

/// 一个音频设备。
#[derive(Debug, Serialize)]
pub struct Device {
    /// 设备名（cpal 给的名字，用户就是按它认设备的）。
    pub name: String,
    /// 精确选择设备的标识。
    pub selector: Option<String>,
    /// 是不是系统默认设备。
    pub is_default: bool,
    /// 支持的采样率（人读的一句话）。
    pub rates: String,
    /// 有可用的 48 kHz 语音配置。
    pub supports_48k: bool,
}

/// 输入 / 输出两组设备与本构建支持的处理档。
#[derive(Debug, Serialize)]
pub struct Devices {
    /// 输入（麦克风）。
    pub inputs: Vec<Device>,
    /// 输出（扬声器）。
    pub outputs: Vec<Device>,
    /// 可用处理档。
    pub available_chains: Vec<&'static str>,
}

/// 列设备。不需要登录，进设置页时就能调。
#[tauri::command]
pub async fn list_devices() -> Result<Devices, String> {
    tokio::task::spawn_blocking(|| {
        let devices = audio_io::list_devices().map_err(|error| error.to_string())?;
        let collect = |list: Vec<audio_io::DeviceInfo>, input: bool| {
            list.into_iter()
                .map(|device| {
                    let query = device.selector.as_deref().or(Some(&device.name));
                    let rates = audio_io::rate_ranges(query, input).map_or_else(
                        |_| "采样率：读不出来".to_owned(),
                        |ranges| hushsquad_client::audio::describe_rates(&ranges),
                    );
                    let supports_48k = audio_io::supports_voice_rate(query, input).unwrap_or(false);
                    Device {
                        name: device.name,
                        selector: device.selector,
                        is_default: device.is_default,
                        rates,
                        supports_48k,
                    }
                })
                .collect()
        };
        Ok(Devices {
            inputs: collect(devices.inputs, true),
            outputs: collect(devices.outputs, false),
            available_chains: hushsquad_client::audio::available_chains(),
        })
    })
    .await
    .map_err(|error| error.to_string())?
}

// ---------------------------------------------------------------- 自检

/// 数字 / 声学回环自检。
///
/// 测量代码在 `audio_io::impulse`，但还没做成「会话里的一次往返」——
/// 所以这里如实报错，而不是转一圈假装测过了。
#[tauri::command]
pub fn selftest(kind: String) -> Result<(), String> {
    Err(format!(
        "自检（{kind}）还没接到会话上：测量代码在 audio-io 的 impulse 模块里，\
         但「播一段、录回来、算延迟」这条链路还没拼进客户端"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_account_requires_a_username_and_never_prompts_on_stdin() {
        let request = |user: &str| ConnectRequest {
            addr: " LOCALHOST ".to_owned(),
            identity: Identity::Account {
                user: user.to_owned(),
                password: String::new(),
            },
            voice: None,
            audio: None,
        };
        assert!(request(" ").into_config().is_err());
        let cfg = request("alice").into_config().unwrap();
        assert_eq!(cfg.server, "localhost:64738");
        assert_eq!(cfg.user, "alice");
        assert!(!cfg.is_anonymous());
        assert!(!cfg.prompt_password);
    }

    #[test]
    fn desktop_audio_selection_is_applied_on_connection() {
        let request = |audio| ConnectRequest {
            addr: "localhost".to_owned(),
            identity: Identity::Anonymous,
            voice: None,
            audio,
        };
        let defaults = request(None).into_config().unwrap();
        assert_eq!(defaults.mic, None);
        assert_eq!(defaults.speaker, None);
        assert_eq!(defaults.chain, "highpass,rnn,agc2");

        let selected = request(Some(AudioSettings {
            mic: Some("id:wasapi:selected-input".to_owned()),
            speaker: Some("id:wasapi:selected-output".to_owned()),
            chain: Some("none".to_owned()),
        }))
        .into_config()
        .unwrap();
        assert_eq!(selected.mic.as_deref(), Some("id:wasapi:selected-input"));
        assert_eq!(
            selected.speaker.as_deref(),
            Some("id:wasapi:selected-output")
        );
        assert_eq!(selected.chain, "none");
        assert!(
            request(Some(AudioSettings {
                mic: None,
                speaker: None,
                chain: Some("not-a-tier".to_owned()),
            }))
            .into_config()
            .is_err()
        );
    }

    #[test]
    fn reconnect_applies_voice_settings_changed_during_backoff() {
        let state = AppState::default();
        let mut original_config = Config {
            voice: VoiceMode::Open,
            ..Config::default()
        };
        let latest = VoiceSettings {
            mode: "ptt".to_owned(),
            threshold_db: -46.5,
            preroll_frames: 2,
        };
        state.set_voice(latest.parse().unwrap()).unwrap();

        state.voice.lock().unwrap().apply(&mut original_config);

        assert_eq!(original_config.voice, VoiceMode::Ptt);
        assert!((original_config.vad_threshold_db - (-47.0)).abs() < f32::EPSILON);
        assert_eq!(original_config.preroll_frames, 2);
    }
}
