//! 会话的观察点：把「打印给人看」换成「推给外壳」。
//!
//! # 为什么是 trait，不是回调闭包
//!
//! 外壳（Tauri）要的是三样东西，节奏各不相同：
//!
//! | 推送 | 频率 | 内容 |
//! |------|------|------|
//! | [`Host::state`] | 变化时（< 1 Hz） | 阶段、频道树、成员、自己的静音/闭听 |
//! | [`Host::meters`] | 20 Hz | 电平、谁在说话、上行有没有在发 |
//! | [`Host::net`] | 0.2 Hz | 抖动、丢包、RTT、码率 |
//!
//! 一个「每次都给全量快照」的闭包做不到这种分频，而全量快照按 20 Hz 推会白白搬
//! 几十个字符串。所以拆成三个方法，变化检测留在 [`crate::app`] 里做。
//!
//! # 这里**没有** tauri 依赖
//!
//! 视图类型只依赖 `serde`（外壳拿它直接序列化给前端）。这样 `apps/client` 仍是
//! 一个可以单独跑、单独测的 crate，换成别的外壳（Web / 移动 / 无头）也不用改这里。

use std::{collections::BTreeMap, sync::Arc};

// 转出去：外壳（`apps/app`）要按名字构造 `Command::SetVoice`，不该为了一个枚举
// 再往依赖表里加 `audio-core`。说话方式的定义只有 `audio_core::gate` 一处。
pub use audio_core::VoiceMode;
use serde::Serialize;

/// 会话阶段。与 `ui/src/lib/ipc.ts` 的 `Phase` 一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// 还没连。
    #[default]
    Disconnected,
    /// TLS + 登录中。
    Authenticating,
    /// 登录成功、还没进频道。
    Connected,
    /// 正在进频道。
    Joining,
    /// 在频道里。
    InChannel,
    /// 断线重连（v1 还没有重连，留着占位）。
    Reconnecting,
    /// 出错了，`StateView::error` 里有原因。
    Error,
}

/// 频道树的一行。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChannelView {
    /// 频道 id。
    pub id: u32,
    /// 父频道；0 表示根。
    pub parent: u32,
    /// 名字。
    pub name: String,
    /// 同级排序。
    pub position: u32,
    /// 人数上限；0 表示服务器默认（32）。
    pub max_users: u32,
    /// 位标志：1=临时 2=需要密码 4=只允许监听 8=分组（不可加入）。
    pub flags: u64,
    /// 本频道人数（不含子树；子树合计由前端算）。
    pub members: u32,
}

/// 成员的一行。
///
/// 注意 `mute` / `solo` / `volume` 是**本机**对别人的设置（混音器上的增益/独听），
/// 不是服务器状态；`server_mute` 才是管理员给的。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemberView {
    /// 账号 id。
    pub user_id: u32,
    /// 显示名。
    pub name: String,
    /// 所在频道。
    pub channel_id: u32,
    /// 他自己静音了（他自己按的，服务器广播出来的；别人也看得见）。
    ///
    /// 与下面的 `mute` 是两件不同的事：`mute` 是「我这边不播他的声音」，
    /// 只有我看得见；`self_mute` 是「他不说话了」，谁都看得见。
    pub self_mute: bool,
    /// 他自己闭听了。
    pub self_deaf: bool,
    /// 本机把这个人静音了（只听不到他，他的上行照常）。
    pub mute: bool,
    /// 本机独听这个人。
    pub solo: bool,
    /// 被管理员静音。
    pub server_mute: bool,
    /// 显示音量 0–200，100 = 原样。
    pub volume: u16,
    /// 最近 500 ms 内有语音包。
    pub speaking: bool,
}

/// 本次会话实际打开的设备与格式。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AudioStreamView {
    /// 实际设备名。
    pub name: String,
    /// 实际采样率（Hz）。
    pub sample_rate: u32,
    /// 实际声道数。
    pub channels: u16,
}

/// 一路设备流失效的原因。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AudioFaultView {
    /// 音频后端给出的错误类别。
    pub kind: String,
    /// 完整错误描述。
    pub message: String,
}

impl AudioFaultView {
    /// 将需要重开流的事件转换成会话状态。
    #[must_use]
    pub fn from_event(event: &audio_io::StreamEvent) -> Option<Self> {
        match event {
            audio_io::StreamEvent::Fatal { kind, message } => Some(Self {
                kind: kind.clone(),
                message: message.clone(),
            }),
            audio_io::StreamEvent::Warning { .. } => None,
        }
    }
}

#[cfg(test)]
mod audio_tests {
    use super::AudioFaultView;
    use audio_io::StreamEvent;

    #[test]
    fn reports_fatal_stream_events_in_the_session_snapshot() {
        let warning = StreamEvent::Warning {
            kind: "xrun".to_owned(),
            message: "回调短时欠载".to_owned(),
        };
        assert_eq!(AudioFaultView::from_event(&warning), None);

        let fatal = StreamEvent::Fatal {
            kind: "stalled".to_owned(),
            message: "回调已停滞".to_owned(),
        };
        assert_eq!(
            AudioFaultView::from_event(&fatal),
            Some(AudioFaultView {
                kind: "stalled".to_owned(),
                message: "回调已停滞".to_owned(),
            })
        );
    }
}

/// 本次会话的音频状态。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct AudioView {
    /// 实际打开的麦克风。
    pub input: Option<AudioStreamView>,
    /// 实际打开的扬声器。
    pub output: Option<AudioStreamView>,
    /// 采集端实际启动的处理链。
    pub chain: Option<String>,
    /// 采集流故障。
    pub input_fault: Option<AudioFaultView>,
    /// 播放流故障。
    pub output_fault: Option<AudioFaultView>,
    /// 实际运行状态，等待设备时为 false。
    pub echo_cancellation: bool,
    /// 处理失败时保留原有上行路径，向外壳报告原因。
    pub echo_error: Option<String>,
}

/// 低频状态快照。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct StateView {
    /// 阶段。
    pub phase: Phase,
    /// 阶段是 `error` 时的原因。
    pub error: Option<String>,
    /// 自己的账号 id。
    pub self_user_id: u32,
    /// 自己在哪个频道。
    pub self_channel: u32,
    /// 自己的权限位图（ADR-0016）。界面**只**用它决定菜单显示什么；
    /// 真正的校验在服务器，这里存错了不会多给一分权限。
    pub perms: u64,
    /// 自己静音（不发上行）。
    pub muted: bool,
    /// 自己闭听（不听别人）。
    pub deafened: bool,
    /// 本次会话的设备、处理档与流故障。
    pub audio: AudioView,
    /// 未单独设置人数时，频道采用的服务器默认上限。
    pub default_channel_users: u32,
    /// 频道树（扁平表，前端按 `parent` 拼树）。
    pub channels: Vec<ChannelView>,
    /// 成员表。
    pub members: Vec<MemberView>,
}

/// 账号列表里的一行（管理面板用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AccountView {
    /// 账号 id。
    pub user_id: u32,
    /// 用户名。
    pub name: String,
    /// 权限位图。
    pub perms: u64,
    /// 是否是设备号匿名建出来的号。
    pub anonymous: bool,
    /// 现在有会话在线。
    pub online: bool,
}

/// 20 Hz 的电平/发送状态。
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct MetersView {
    /// 有人在说话。
    pub talking: bool,
    /// 自己上行电平 0–1。
    pub self_level: f32,
    /// 上一段（50 ms）里发过语音包。
    pub tx: bool,
    /// 上行门控现在开着（这一帧会发）。`tx == false && gate == true` 说明包发不出去，
    /// 不是「你在静音」——界面要靠这两个字段区分「没在说」和「说了但没发出去」。
    pub gate: bool,
    /// 处理链给的 VAD 概率（0–1；`1.0` 表示这条链不提供 VAD）。设置页的灵敏度就靠它。
    pub vad: f32,
    /// 累计发出的语音包数。
    pub frames_sent: u64,
    /// 上行处理链的算法延迟（ms）。
    pub chain_ms: f32,
    /// 每个 `user_id` 的瞬时电平 0–1。**只含本机真的量到的**：
    /// 自己和已经在混音器里的对方。没有键表示没量到，不是 0。
    pub levels: BTreeMap<u32, f32>,
}

/// 5 s 一次的网络数字。
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct NetView {
    /// 抖动缓冲当前深度（所有对方里最深的那个）。
    pub jitter_ms: u32,
    /// 抖动缓冲的目标延迟。
    pub jitter_target_ms: u32,
    /// 抖动缓冲的允许上限。
    pub jitter_max_ms: u32,
    /// 媒体序号推断的网络丢包数。
    pub loss: u64,
    /// 入站包环满时本地丢弃的包数。
    pub ring_drops: u64,
    /// PCM 环满时本地丢弃的样本数。
    pub pcm_dropped_samples: u64,
    /// 语音面 RTT 的 p50（ms）。
    pub rtt_p50_ms: f32,
    /// 语音面 RTT 的 p95（ms）。
    pub rtt_p95_ms: f32,
    /// 混音欠载帧数。
    pub underruns: u64,
    /// 上行码率（kbps）。
    pub kbps: f32,
    /// 实际 tick 频率（Hz），10 ms 节奏应当接近 100。
    pub tick_hz: f32,
}

/// 提交给服务器的频道编辑参数。
#[derive(Debug)]
pub enum ChannelEdit {
    /// 新建频道。
    Create {
        /// 父级 ID，0 表示根。
        parent_id: u32,
        /// 频道名。
        name: String,
        /// 频道标志。
        flags: u64,
        /// 人数上限，0 表示使用服务器默认值。
        max_users: u32,
    },
    /// 更新指定字段。
    Update {
        /// 频道 ID。
        channel_id: u32,
        /// 新名字。
        name: Option<String>,
        /// 新人数上限。
        max_users: Option<u32>,
        /// 新标志。
        flags: Option<u64>,
    },
    /// 移动频道。
    Move {
        /// 频道 ID。
        channel_id: u32,
        /// 目标父级 ID。
        parent_id: u32,
        /// 目标同级位置。
        position: u32,
    },
    /// 删除频道及其子树。
    Delete {
        /// 频道 ID。
        channel_id: u32,
    },
}

/// 外壳 → 会话的指令。
///
/// 会话每个 tick（10 ms）拉一次，所以指令延迟上限就是一个 tick。
#[derive(Debug)]
pub enum Command {
    /// 进某个频道。
    JoinChannel(u32),
    /// 自己静音 / 取消。
    SetMute(bool),
    /// 自己闭听 / 取消。
    SetDeafen(bool),
    /// 不重启音频设备，切换声学回声消除。
    SetEchoCancellation(bool),
    /// 切换一路音频设备，不影响另一路或网络会话。
    SetAudioDevice {
        /// `true` 为麦克风，`false` 为扬声器。
        input: bool,
        /// `None` 跟随系统默认；指定设备时保留其选择器。
        selector: Option<String>,
    },
    /// 换说话方式与门限（`threshold_db` 是 dBFS 的整数，界面滑块给的就是整数）。
    SetVoice {
        /// 语音激活 / 按住说话 / 常开。
        mode: VoiceMode,
        /// 能量门限（dBFS）。
        threshold_db: i16,
        /// 开门时补发几帧。
        preroll_frames: u32,
    },
    /// 按住 / 松开按键。
    ///
    /// **只有按住说话模式看它**：语音激活与常开下按住不会多发一个字节
    /// （`audio_core::gate` 的 `the_key_does_nothing_outside_ptt_mode`）。
    SetPtt(bool),
    /// 把别人移到另一个频道（需要 `MOVE_ANYONE`）。
    MoveUser {
        /// 账号 id。
        user_id: u32,
        /// 目标频道。
        channel_id: u32,
    },
    /// 改别人的服务器侧静音 / 闭麦（需要 `MUTE_OTHERS`）。
    SetUserState {
        /// 账号 id。
        user_id: u32,
        /// 服务器静音；`None` 表示不改。
        server_mute: Option<bool>,
        /// 服务器闭麦；`None` 表示不改。
        server_deaf: Option<bool>,
    },
    /// 踢出服务器（需要 `KICK`）。
    KickUser {
        /// 账号 id。
        user_id: u32,
        /// 给被踢的人看的原因。
        reason: String,
    },
    /// 请求账号列表（需要 `ADMIN`）。
    ListUsers {
        /// 查询结果，全量列表通过 Host 通知。
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    /// 改某个账号的权限位（需要 `ADMIN`）。
    SetUserPerms {
        /// 账号 id。
        user_id: u32,
        /// 新的权限位图。
        perms: u64,
        /// 这次服务端提交的结果。
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    /// 等待服务器确认的频道编辑。
    ChannelEdit {
        /// 提交时的完整操作。
        edit: ChannelEdit,
        /// 同一控制请求的结果。
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    /// 调某个人的本机音量 / 静音 / 独听。
    SetUser {
        /// 账号 id。
        user_id: u32,
        /// 显示音量 0–200。
        volume: Option<u16>,
        /// 本机静音。
        mute: Option<bool>,
        /// 本机独听。
        solo: Option<bool>,
    },
    /// 断开并退出会话循环。
    Disconnect,
}

/// 对一个成员的本机播放偏好。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalPrefs {
    /// 音量（0–200，100 为原样）。
    pub volume: u16,
    /// 本机静音。
    pub mute: bool,
    /// 本机独听。
    pub solo: bool,
}

impl Default for LocalPrefs {
    fn default() -> Self {
        Self {
            volume: 100,
            mute: false,
            solo: false,
        }
    }
}

/// 同一次用户连接的本机状态，跨传输会话重建保留。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalSettings {
    /// 自己静音。
    pub muted: bool,
    /// 自己闭听。
    pub deafened: bool,
    /// 按服务器账号 ID 记录的本机偏好。
    pub users: BTreeMap<u32, LocalPrefs>,
}

impl LocalSettings {
    /// 这条指令是否修改本机设置。
    #[must_use]
    pub const fn handles(command: &Command) -> bool {
        matches!(
            command,
            Command::SetMute(_) | Command::SetDeafen(_) | Command::SetUser { .. }
        )
    }

    /// 应用本机设置指令。
    pub fn apply(&mut self, command: &Command) {
        match *command {
            Command::SetMute(muted) => self.muted = muted,
            Command::SetDeafen(deafened) => self.deafened = deafened,
            Command::SetUser {
                user_id,
                volume,
                mute,
                solo,
            } => {
                let prefs = self.users.entry(user_id).or_default();
                if let Some(volume) = volume {
                    prefs.volume = volume.min(200);
                }
                if let Some(mute) = mute {
                    prefs.mute = mute;
                }
                if let Some(solo) = solo {
                    prefs.solo = solo;
                }
            }
            _ => {}
        }
    }
}

/// 一次按键采样，变化序号用于检测两个 tick 之间的松开再按下。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PttState {
    /// 最近一次按键变化或失效的序号。
    pub revision: u64,
    /// 此时按键是否按住。
    pub held: bool,
}

impl PttState {
    /// 记录按住或松开。
    pub fn set_held(&mut self, held: bool) {
        if self.held != held {
            self.held = held;
            self.revision = self.revision.wrapping_add(1);
        }
    }
}

/// 外壳实现这个 trait，接收会话的推送并给出指令。
///
/// # 纪律
///
/// - 三个推送方法都在**会话线程**上被调用，**不得阻塞**（写一个通道就返回）；
/// - [`Host::command`] 每个 tick 调一次，没指令要返回 `None`，不要在里面等。
pub trait Host: Send {
    /// 低频状态（变化时才调）。
    fn state(&self, state: &StateView);
    /// 20 Hz 电平。
    fn meters(&self, meters: &MetersView);
    /// 5 s 网络数字。
    fn net(&self, net: &NetView);
    /// 账号列表（只在管理面板请求之后来一次）。
    fn accounts(&self, accounts: &[AccountView]);
    /// 已提交的账号权限变更。
    fn account_permissions(&self, _user_id: u32, _perms: u64) {}
    /// 一条**非致命**的提示（服务器拒绝了一次操作、请求超时）。
    ///
    /// 与 `Phase::Error` 分开：`Error` 表示会话没了，这里表示「这件事没做成，但还能继续用」。
    /// 命令行外壳不实现它（错误已经打到 stderr 了）；图形外壳拿它弹一条提示。
    fn notice(&self, _message: &str) {}
    /// 桌面外壳可提供一份独立于普通指令队列的本机设置快照。
    fn local_settings(&self) -> Option<Arc<LocalSettings>> {
        None
    }
    /// 桌面外壳可提供不受普通队列溢出影响的按键采样。
    fn ptt_state(&self) -> Option<PttState> {
        None
    }
    /// 连接因服务器证书更换而终止。外壳可展示固定的地址和两份指纹。
    fn certificate_changed(&self, _change: &crate::control::CertificateChange) {}
    /// 服务器明确终止这次逻辑连接，因此外壳不应自动重连。
    fn terminal_error(&self, _message: &str) {}
    /// 取一条待执行指令。
    fn command(&self) -> Option<Command>;
}
