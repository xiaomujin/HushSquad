//! 客户端主循环：握手 → 绑定语音 → 进频道 → 10 ms 节奏的收发。
//!
//! # 为什么握手是顺序的、不是状态机
//!
//! `client-core` 是状态机（sans-io，可离线测），但**这个二进制**不需要把状态机摊平到事件循环里：
//! 启动只有五个「等一件事发生」的步骤，写成顺序代码比写成一堆 `select!` 分支容易看懂，
//! 也容易在出错时指出是哪一步。每一步都有超时。
//!
//! 握手之后才进事件循环：一条 TLS 读任务（读到的字节经通道送回）、一条 UDP、一个 10 ms 定时器。
//!
//! # 三条不变量
//!
//! 1. **epoch 永远是新的**：`Client` 在每条控制面消息上刷新频道快照，所以别人进出频道时
//!    我们发的包不会带着过期 epoch 被服务器丢掉（这是 e2e 里踩过的坑）；
//! 2. **语音包与音频帧同节奏**：一个 tick 最多取 2 帧，既跟上设备时钟，又不制造突发；
//! 3. **计数不许静默**：丢包、重放、解不开、环满、饿死、混音欠载，全部进统计行。

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::mpsc::channel;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use audio_core::receive::{IncomingPacket, PcmReceiver};
use audio_core::{GateConfig, TrackControl, TrackSettings, TxGate};
use client_core::{Client, ClientAction, ClientState, Incoming, Roster};
use protocol::ControlMessage;
use protocol::control::proto::control_message::Kind;
use protocol::encode_frame;
use tokio::io::{AsyncReadExt, AsyncWriteExt, WriteHalf};
use tokio::net::{TcpStream, UdpSocket};
use tokio_rustls::client::TlsStream;

#[path = "projection.rs"]
mod projection;
#[path = "app_audio.rs"]
mod stream_recovery;
#[path = "app_tx.rs"]
mod tx;

use projection::{channel_views, member_views};
use tx::{Source, TxPath};

use crate::Cancellation;
use crate::account_requests::AccountRequests;
use crate::audio::{Capture, CaptureDevice, LevelMeter, Playout};
use crate::channel_edit::PendingChannelEdits;
use crate::config::{Config, FRAME_MS};
use crate::control::{self, Trust};
use crate::host::{
    AudioView, Command, Host, LocalSettings, MetersView, NetView, Phase, PttState, StateView,
};
use crate::receive_track::ReceiveTrack;
use crate::recovery::Recovery;

/// 收发节奏。
const TICK: Duration = Duration::from_millis(FRAME_MS);
/// 握手每一步的超时。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// 最多同时听几个人（与混音器槽位一致）。
const PEER_SLOTS: usize = audio_core::MAX_TRACKS;
const _: () = assert!(PEER_SLOTS + 1 == protocol::MAX_CHANNEL_USERS as usize);
const LIST_PAGE_INTERVAL: Duration = Duration::from_millis(40);
/// RTT 样本上限（1 秒一个点 ⇒ 约 8.5 分钟）。
const RTT_WINDOW: usize = 512;
// 抖动缓冲的目标延迟区间由 `--jitter-min/--jitter-max` 给（见 config.rs）。
/// 连续多少帧低于静音门限才判定「没在说话」（DTX 用）。
const DTX_QUIET_FRAMES: u32 = 30;
/// 静音门限（约 −70 dBFS）。
const SILENCE_PEAK: f32 = 3.2e-4;
/// 门关着时每 200 ms 发一个静音标记，维持 UDP 映射并通知收听方。
const KEEPALIVE_FRAMES: u32 = 20;
/// 预缓冲最多攒几帧（上限，防止界面传进来一个离谱的值）。
///
/// 上限是 10 帧（100 ms）而不是「越多越好」：补发是**一次性突发**，全部挤进对方
/// 抖动缓冲的一瞬间。缓冲的目标延迟是 20 ms、上限 60 ms（`--jitter-min/max`），
/// 突发的上限必须落在「上限减去稳态深度」这点余量里，否则对方会把补发的音频裁掉，
/// 等于白补。默认 3 帧（30 ms）是实测能塞进去的最大值。
const PREROLL_MAX: usize = 10;
/// 一个 tick 最多取几帧上行（吸收设备时钟与定时器的差）。
const MAX_FRAMES_PER_TICK: usize = 2;
/// 每个说话人的入站包环深度。
const PACKET_RING: usize = 64;
/// 每个说话人的 PCM 环深度（帧）。它直接等于接收侧的额外延迟。
const PCM_FRAMES: usize = 4;
const CONTROL_BUF: usize = 8 * 1024;
const VOICE_BUF: usize = 1500;
const OUT_BUF: usize = protocol::MAX_ON_WIRE;
/// 定期清理尚未被控制面确认的语音轨。
const GC_INTERVAL: Duration = Duration::from_millis(250);
/// UDP 可能比成员事件先到，给控制面留一点时间。
const UNKNOWN_PEER_GRACE_MS: u64 = 1_000;
/// 控制面心跳间隔。
const PING_INTERVAL: Duration = Duration::from_secs(10);
/// 电平推送间隔（以 tick 计）。100 Hz / 2 = 20 Hz，与界面刷新率对齐。
const METERS_EVERY: u64 = 2;
/// 网络数字推送间隔。
const NET_INTERVAL: Duration = Duration::from_secs(5);
/// 最近这么多毫秒内收到过语音包就算「在说话」。
const SPEAKING_WINDOW_MS: u64 = 500;
/// 音量为 0 时使用的有限增益，并同时静音。
const MIN_GAIN_DB: f32 = -60.0;

fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// 自进程启动起的毫秒数（单调）。
#[must_use]
pub fn now_ms() -> u64 {
    u64::try_from(epoch().elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// 自进程启动起的微秒数（单调）。打点用它。
#[must_use]
pub fn now_us() -> u64 {
    u64::try_from(epoch().elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// 等服务器确认的换房请求。
struct PendingChannelJoin {
    channel_id: u32,
    request_id: u64,
}

/// 同时只发一条换房请求。期间只记用户最后选择的频道。
#[derive(Default)]
struct ChannelJoin {
    pending: Option<PendingChannelJoin>,
    queued: Option<u32>,
}

impl ChannelJoin {
    fn request(&mut self, target: u32, current: u32) -> Option<u32> {
        if let Some(pending) = &self.pending {
            self.queued = (target != pending.channel_id).then_some(target);
            None
        } else {
            (target != current).then_some(target)
        }
    }

    fn finish(&mut self, current: u32, actions: &[ClientAction]) -> bool {
        let Some(pending) = &self.pending else {
            return false;
        };
        let answered = actions.iter().any(|action| match action {
            ClientAction::JoinConfirmed {
                request_id,
                channel_id,
            } => *request_id == pending.request_id && *channel_id == pending.channel_id,
            ClientAction::ServerError {
                request_id,
                fatal: false,
                ..
            } => *request_id == pending.request_id,
            _ => false,
        });
        // 旧服务器没有显式确认，仍可用最终的频道镜像判定加入成功。
        if current != pending.channel_id && !answered {
            return false;
        }
        self.pending = None;
        true
    }
}

fn occupied_phase(channel: u32) -> Phase {
    if channel == 0 {
        Phase::Connected
    } else {
        Phase::InChannel
    }
}

/// 一个可覆盖的后续页槽位。给服务端的 50/s 控制限额留出交互请求余量。
#[derive(Default)]
struct ListPages {
    pending: Option<ControlMessage>,
    next_allowed: Option<Instant>,
}

impl ListPages {
    fn defer_continuations(&mut self, mut actions: Vec<ClientAction>) -> Vec<ClientAction> {
        actions.retain_mut(|action| {
            if let ClientAction::Send(message) = action
                && matches!(&message.kind, Some(Kind::ListUsersPage(page)) if page.after_user_id > 0)
            {
                self.pending = Some(std::mem::take(message));
                false
            } else {
                true
            }
        });
        actions
    }

    fn take_due(&mut self, now: Instant) -> Option<ControlMessage> {
        if self.next_allowed.is_none_or(|deadline| now >= deadline) {
            self.pending.take()
        } else {
            None
        }
    }

    fn mark_sent(&mut self, sent: Instant) {
        self.next_allowed = Some(sent + LIST_PAGE_INTERVAL);
    }
}

#[derive(Clone, Copy)]
enum PeerMembership {
    Confirmed,
    AwaitingRoster(u64),
}

impl PeerMembership {
    fn retain(&mut self, in_room: Option<bool>, now: u64) -> bool {
        match in_room {
            Some(true) => {
                *self = Self::Confirmed;
                true
            }
            Some(false) => false,
            None => matches!(*self, Self::AwaitingRoster(since)
                if now.saturating_sub(since) < UNKNOWN_PEER_GRACE_MS),
        }
    }
}

/// `None` 表示 UDP 可能先于对方的成员事件到达。
fn sender_in_room(roster: &Roster, sender_id: u32) -> Option<bool> {
    let channel = roster.my_channel();
    if channel == 0 {
        return Some(false);
    }
    roster
        .members()
        .values()
        .find(|member| member.sender_id == sender_id)
        .map(|member| member.channel_id == channel)
}

/// 一个正在说话（或说过话）的对方。
struct Peer {
    slot: u8,
    rx: ReceiveTrack,
    /// 没有扬声器时 PCM 没人取，由我们自己抽干，否则统计里的「环满丢弃」全是假的。
    drain: Option<PcmReceiver>,
    /// 这一路在混音器里的电平读数（没有扬声器时为 `None`）。
    meter: Option<LevelMeter>,
    track: Option<TrackControl>,
    membership: PeerMembership,
}

impl Peer {
    fn refresh_membership(
        &mut self,
        roster: &Roster,
        local: &LocalSettings,
        sender_id: u32,
        now: u64,
    ) -> bool {
        let was_unconfirmed = matches!(self.membership, PeerMembership::AwaitingRoster(_));
        if !self
            .membership
            .retain(sender_in_room(roster, sender_id), now)
        {
            return false;
        }
        if was_unconfirmed && matches!(self.membership, PeerMembership::Confirmed) {
            self.sync_track_settings(roster, local, sender_id);
        }
        true
    }

    fn sync_track_settings(&self, roster: &Roster, local: &LocalSettings, sender_id: u32) {
        if let Some(track) = &self.track {
            track.set_settings(peer_track_settings(roster, local, sender_id));
        }
    }
}

/// 一个说话人的汇总。
#[derive(Debug, Clone, Default)]
pub struct PeerSummary {
    /// 混音槽位。
    pub slot: u8,
    /// 进了抖动缓冲的包数。
    pub packets_in: u64,
    /// 解出来的帧数。
    pub frames_decoded: u64,
    /// 序列号空洞推断出的丢包数。
    pub packets_lost: u64,
    /// 抖动缓冲当前深度（毫秒）。
    pub buffered_ms: u32,
    /// 抖动缓冲的目标延迟（毫秒）。
    pub target_delay_ms: u32,
}

/// 一次会话的汇总。
///
/// 打印出来的是给人看的，这个结构体是给**测试与工具**看的：
/// 联调时可以断言「服务端确实转发了」「接收端确实解出来了」，而不是只靠肉眼看日志。
#[derive(Debug, Clone, Default)]
pub struct Summary {
    /// 会话时长（秒）。
    pub seconds: f64,
    /// 发出的语音包数。
    pub frames_out: u64,
    /// 发出的字节数（含 IP/UDP 之外的线格式开销）。
    pub bytes_out: u64,
    /// 收到的语音包数。
    pub frames_in: u64,
    /// 收到的字节数。
    pub bytes_in: u64,
    /// 解不开 / 重放的包数。
    pub recv_errors: u64,
    /// 发送失败次数。
    pub send_errors: u64,
    /// 序列号空洞丢包总数。
    pub packets_lost: u64,
    /// 语音面 RTT 的 p50（微秒）。
    pub rtt_p50_us: Option<u32>,
    /// 语音面 RTT 的 p95（微秒）。
    pub rtt_p95_us: Option<u32>,
    /// 每个说话人一条。
    pub peers: Vec<PeerSummary>,
    /// 采集：取到的帧数。
    pub capture_frames: u64,
    /// 采集：环里不足一帧的次数。
    pub capture_starved: u64,
    /// 采集：环满丢弃的样本数。
    pub capture_dropped_samples: u64,
    /// 混音：混过的帧数。
    pub mix_frames: u64,
    /// 混音：有轨取不到数据的帧数。
    pub mix_underruns: u64,
    /// 混音：软限幅之前的峰值。
    pub mix_peak: f32,
    /// 实际 tick 频率（Hz）。10 ms 节奏应该是 100 左右；明显偏低就是定时器粒度问题。
    pub tick_hz: f64,
    /// 发出去的打点包数。
    pub probes_sent: u64,
    /// 上行门控用的是哪种说话方式。
    pub voice: audio_core::VoiceMode,
    /// 被门控拦下（没发出去）的帧数。`voice = open` 时恒为 0。
    pub gated_frames: u64,
    /// 开门时补发预缓冲的次数。
    pub preroll_flushes: u64,
    /// 门关着时发出去的静默保活标记数。
    pub keepalives: u64,
}

/// 客户端状态。
pub struct App<'a> {
    cfg: Config,
    client: Client,
    source: Option<Source>,
    playout: Option<Playout>,
    input: Recovery<CaptureDevice>,
    output: Recovery<Playout>,
    audio: AudioView,
    /// 外壳的观察点。命令行模式下是 `None`，行为与没有它时完全一致。
    host: Option<&'a dyn Host>,
    local: Arc<LocalSettings>,
    ptt: PttState,
    applied_ptt: PttState,
    ptt_warmup: u32,
    /// 当前阶段。
    phase: Phase,
    /// 状态变了，下一个 tick 推给外壳。
    dirty: bool,
    /// 上一次推出去的状态（相等就不再推）。
    last_state: Option<StateView>,
    /// 上一次推网络数字的时刻。
    last_net_emit: Instant,
    /// 自上次推送以来的上行峰值。
    self_level: f32,
    /// 上行的编码、发送与记账。
    tx: TxPath,
    /// 上行门控（语音激活 / 按住说话 / 常开）。
    gate: TxGate,
    /// 开门前攒下的、还没发出去的帧（预缓冲）。
    preroll: VecDeque<audio_core::Frame>,
    /// 预缓冲最多攒几帧。
    preroll_limit: usize,
    /// 门关着连续多少帧了（保活标记的节拍器）。
    gate_quiet: u32,
    /// 上行处理链的算法延迟（毫秒）。
    chain_ms: f32,
    channel_join: ChannelJoin,
    channel_edits: PendingChannelEdits,
    account_requests: AccountRequests,
    list_pages: ListPages,
    /// 外壳要求断开。
    quit: bool,
    peers: BTreeMap<u32, Peer>,
    /// 混音命令队列满时先保留对应槽，下一 tick 重试清理。
    pending_track_removals: [bool; PEER_SLOTS],
    /// sender_id → 最后一次听到他语音的时刻（毫秒）。
    last_voice: BTreeMap<u32, u64>,
    frames_in: u64,
    bytes_in: u64,
    recv_errors: u64,
    /// 发出去的语音面打点包数。
    probes_sent: u64,
    dtx_quiet: u32,
    dtx_silent: bool,
    rtt_us: std::collections::VecDeque<u32>,
    started: Instant,
    last_stats: Instant,
    last_probe: Instant,
    last_ping: Instant,
    last_gc: Instant,
    /// 走过多少个 tick（用来算实际节奏）。
    ticks: u64,
    /// 上一次 tick 的时刻。用来量「循环有没有迟到」——采集环满丢样本只可能由它引起。
    last_tick: Instant,
    /// 相邻两次 tick 间隔超过 LATE_TICK_MS 的次数。
    late_ticks: u64,
    /// 最长的一次 tick 间隔（毫秒）。
    max_late_ms: u64,
}

/// 一个 tick 超过这个间隔就算「迟到」。10 ms 的节奏留 5 ms 余量。
const LATE_TICK_MS: u64 = 15;

/// 会话跑够这么久才显示 `pacing=`。估计的分辨率是 `1/Δticks`：5 分钟约 33 ppm。
const DRIFT_DISPLAY_AFTER: std::time::Duration = std::time::Duration::from_secs(300);
/// 跑一次完整会话：起音频、连服务器、进频道、收发，直到退出。
pub async fn run(cfg: Config) -> Result<Summary, String> {
    run_with(cfg, None).await
}

/// 与 [`run`] 相同，但多一个外壳观察点：状态推给它，指令从它那里拉。
///
/// 两种模式共用同一条实现（[`run_inner`]），所以「命令行能跑通」和「界面能跑通」
/// 不会变成两套行为。外壳那边拿到的是 [`StateView`] / [`MetersView`] / [`NetView`]。
pub async fn run_with(cfg: Config, host: Option<Box<dyn Host>>) -> Result<Summary, String> {
    run_with_cancellation(cfg, host, Cancellation::default()).await
}

/// 跑一次会话。取消信号也能中断 DNS、握手、认证与控制面等待。
pub async fn run_with_cancellation(
    cfg: Config,
    host: Option<Box<dyn Host>>,
    cancellation: Cancellation,
) -> Result<Summary, String> {
    let outcome = tokio::select! {
        biased;
        () = cancellation.cancelled() => Ok(Summary::default()),
        outcome = run_inner(cfg, host.as_deref(), &cancellation) => outcome,
    };
    let outcome = if cancellation.is_cancelled() {
        Ok(Summary::default())
    } else {
        outcome
    };
    // 失败也要让外壳知道「为什么」——否则界面上只会看到一个不动的「连接中」。
    match &outcome {
        Ok(_) => announce(host.as_deref(), Phase::Disconnected, None, None),
        Err(error) => announce(host.as_deref(), Phase::Error, Some(error.clone()), None),
    }
    outcome
}

/// 真正的会话流程。
async fn run_inner(
    mut cfg: Config,
    host: Option<&dyn Host>,
    cancellation: &Cancellation,
) -> Result<Summary, String> {
    cfg.server = crate::config::normalize_server_address(&cfg.server)?;
    if !cfg.is_anonymous() && cfg.user.trim().is_empty() {
        return Err("用户名不能为空".to_owned());
    }
    // 必须最先做：Windows 默认定时器粒度 15.6 ms，会把 10 ms 的收发节奏拉成 64 Hz（见 timer 模块）。
    let timer = crate::timer::TimerResolution::raise();
    if !cfg.quiet {
        println!(
            "定时器精度：{}",
            if timer.is_raised() {
                "1 ms"
            } else {
                "没能提升（节奏会偏慢，见 --stats 的 hz）"
            }
        );
    }

    announce(host, Phase::Authenticating, None, None);

    let local = Arc::new(std::sync::Mutex::new(crate::local::open(
        cfg.db.as_deref(),
    )?));
    let device_id = cancellation.while_active(|| {
        let guard = local.lock().expect("锁没中毒");
        if cfg.reset_trust {
            guard
                .forget(&cfg.server)
                .map_err(|e| format!("忘记信任和免密凭据失败：{e}"))?;
        }
        crate::local::resolve_device_id(&guard, cfg.device_id)
    })?;
    let anonymous = cfg.is_anonymous();
    let token = if !anonymous && cfg.password.is_empty() {
        local
            .lock()
            .expect("锁没中毒")
            .server_token(&cfg.server, &cfg.user)
            .map_err(|error| format!("读取免密凭据失败：{error}"))?
    } else {
        None
    };
    if !anonymous && token.is_none() && cfg.password.is_empty() {
        if !cfg.prompt_password {
            return Err("此服务器没有这个账号的免密凭据，请输入密码".to_owned());
        }
        cfg.password = prompt_password(&cfg.user)?;
        if cfg.password.is_empty() {
            return Err("请输入密码".to_owned());
        }
    }
    if cancellation.is_cancelled() {
        return Ok(Summary::default());
    }

    // 桌面端允许设备暂缺，进房后可换设备。CLI 仍对错误的启动参数立即报错。
    let (input_tx, input_events) = channel();
    let (output_tx, output_events) = channel();
    let mut input = Recovery::new(input_events);
    let mut output = Recovery::new(output_events);
    let mut audio = AudioView::default();
    let playout = if cfg.no_speaker {
        None
    } else {
        match Playout::start(cfg.speaker.as_deref(), output_tx) {
            Ok(playout) => Some(playout),
            Err(error) if host.is_some() => {
                audio.output_fault = Some(output.retry(Instant::now(), error));
                None
            }
            Err(error) => return Err(error),
        }
    };
    // --tone 优先于麦克风：它就是为了「没有声卡也能验证链路」而存在的。
    let source = if let Some(hz) = cfg.tone {
        Some(Source::Tone {
            tone: Box::new(crate::audio::Tone::new(hz)),
            codec: Box::new(audio_core::OpusCodec::with_defaults().map_err(|e| e.to_string())?),
        })
    } else if cfg.no_mic {
        None
    } else {
        match CaptureDevice::open(cfg.mic.as_deref(), input_tx) {
            Ok(device) => Some(Source::Capture(Box::new(Capture::from_device(
                device, &cfg.chain,
            )?))),
            Err(error) if host.is_some() => {
                audio.input_fault = Some(input.retry(Instant::now(), error));
                None
            }
            Err(error) => return Err(error),
        }
    };
    if !cfg.quiet {
        if let Some(playout) = &playout {
            let format = playout.format();
            println!(
                "扬声器：{} Hz / {} 声道 / {:?}",
                format.sample_rate, format.channels, format.sample_format
            );
        }
        match &source {
            Some(Source::Capture(capture)) => {
                let format = capture.format();
                println!(
                    "麦克风：{} Hz / {} 声道 / {:?}，处理链延迟 {:.1} ms",
                    format.sample_rate,
                    format.channels,
                    format.sample_format,
                    capture.chain_latency_ms()
                );
            }
            Some(Source::Tone { .. }) => {
                println!(
                    "音源：合成正弦 {} Hz（不开麦克风）",
                    cfg.tone.unwrap_or(0.0)
                );
            }
            None => println!("音源：无（只听）"),
        }
    }

    // ---- 2. 控制面 + TLS ----
    let trust = if cfg.insecure {
        Trust::Insecure
    } else if let Some(ca) = &cfg.ca {
        Trust::Ca(ca.clone())
    } else {
        Trust::Tofu {
            store: std::sync::Arc::clone(&local),
            host: cfg.server.clone(),
        }
    };
    // control_peer 是握手实际用到的地址，语音面地址为空时要复用它（见下面第 3 步）。
    let (mut control, control_peer) =
        control::connect_cancellable(&cfg.server, &trust, cfg.server_name(), cancellation)
            .await
            .map_err(|error| {
                if let control::ConnectError::CertificateChanged(change) = &error
                    && let Some(host) = host
                {
                    host.certificate_changed(change);
                    host.terminal_error("服务器证书已变化，请核对指纹后重连。");
                }
                error.to_string()
            })?;
    if cfg.insecure {
        eprintln!("警告：--insecure 已关闭证书校验。只在本机/内网联调用，中间人可以冒充服务器。");
    }

    let mut client = Client::new();
    let mut cbuf = vec![0u8; CONTROL_BUF];

    handshake_step("服务器问候", async {
        write_actions(&mut control, vec![client.hello()]).await?;
        pump_until(
            &mut control,
            &mut client,
            &mut cbuf,
            "ServerHello",
            host,
            |c| c.state() == ClientState::AwaitAuth,
        )
        .await
    })
    .await?;

    // 语音密钥：TLS 导出器 → HKDF。上下文是 session_id || voice_token，服务器算的是同一个。
    let exporter = control::exporter(&control, client.session_id(), client.voice_token())?;
    client.set_exporter(&exporter, client.key_epoch());

    // ---- 认证：匿名只要设备号，账号优先使用明确给出的密码 ----
    let password_login = !anonymous && token.is_none();
    let request = if anonymous {
        client.auth_device_token("", device_id.to_vec())
    } else if let Some(token) = token {
        client.auth_device_token(&cfg.user, token)
    } else {
        client.auth_password(&cfg.user, &cfg.password)
    };
    handshake_step("应用认证", async {
        write_actions(&mut control, vec![request]).await?;
        pump_until(
            &mut control,
            &mut client,
            &mut cbuf,
            "AuthResult",
            host,
            |c| matches!(c.state(), ClientState::Ready | ClientState::Closed),
        )
        .await?;
        if client.state() != ClientState::Ready {
            return Err("认证没通过".to_owned());
        }
        Ok(())
    })
    .await?;
    // 频道列表是独立的控制消息。
    handshake_step(
        "频道列表",
        pump_until(
            &mut control,
            &mut client,
            &mut cbuf,
            "频道列表",
            host,
            Client::has_channel_snapshot,
        ),
    )
    .await?;
    if !cfg.quiet {
        let who = client
            .roster()
            .myself()
            .map_or_else(|| cfg.user.clone(), |me| me.name.clone());
        println!(
            "已登录：{who}（会话 {}，语音标识 {}）",
            client.session_id(),
            client.sender_id()
        );
    }

    // ---- 3. 语音面绑定 ----
    // 协议里 voice_host 为空 = 「沿用你连控制面用的地址」。这里复用握手实际用到的那个 IP，
    // 而不是重新解析 --server 里的主机名：域名解析到多台机器时，重解析可能落到另一台，
    // 那台的会话表里没有我们，表现就是「控制面正常、语音 BindAck 超时」。
    // 服务器显式给了 voice_host（语音在另一台/另一 IP）时照旧用它。
    let voice_addr = {
        let (host, port) = client.voice_endpoint();
        if host.is_empty() {
            SocketAddr::new(control_peer.ip(), port)
        } else {
            tokio::time::timeout(control::DNS_TIMEOUT, resolve(host, port))
                .await
                .map_err(|_| "解析语音地址超时".to_owned())??
        }
    };
    let udp = handshake_step("语音绑定", async {
        // 默认的 IPv4 任意地址对应 IPv6 的任意地址。
        let bind = if voice_addr.is_ipv6() && cfg.bind == "0.0.0.0:0" {
            "[::]:0"
        } else {
            &cfg.bind
        };
        let udp = crate::voice::bind(bind, voice_addr).await?;
        send_bind(&udp, &client).await?;
        wait_bind_ack(&udp, &mut client, &mut control, &mut cbuf, host).await?;
        Ok(udp)
    })
    .await?;
    if !cfg.quiet {
        println!("语音面已绑定：{voice_addr}");
    }

    // ---- 4. 进频道 ----
    let local_settings = host.and_then(Host::local_settings).unwrap_or_default();
    if let Some(playout) = &playout {
        playout.mix().set_deafened(local_settings.deafened);
    }
    handshake_step("进入频道", async {
        if local_settings.muted || local_settings.deafened {
            write_actions(
                &mut control,
                vec![client.set_self_state(local_settings.muted, local_settings.deafened)],
            )
            .await?;
        }
        crate::connection::join_initial(&mut control, &mut client, &mut cbuf, &cfg.channel, host)
            .await
    })
    .await?;
    if password_login && let Some(token) = client.take_device_token() {
        cancellation.while_active(|| {
            let guard = local.lock().expect("锁没中毒");
            if let Err(error) = guard.set_server_token(&cfg.server, &cfg.user, &token)
                && let Some(host) = host
            {
                host.notice(&format!("保存免密凭据失败：{error}"));
            }
            Ok(())
        })?;
    }
    let local = local_settings;
    let channel_id = client.roster().my_channel();
    if !cfg.quiet && channel_id != 0 {
        let name = client
            .roster()
            .channels()
            .get(&channel_id)
            .map_or("?", |c| c.name.as_str());
        println!(
            "已进频道 {name}（id {channel_id}，epoch {}）",
            client.channel_epoch()
        );
    }

    // ---- 5. 事件循环 ----
    let capture = match &source {
        Some(Source::Capture(capture)) => Some(capture.as_ref()),
        _ => None,
    };
    let chain_ms = capture.map_or(0.0, Capture::chain_latency_ms);
    audio.input = capture.map(Capture::stream_view);
    audio.output = playout.as_ref().map(Playout::stream_view);
    audio.chain = capture.map(|capture| capture.chain_spec().to_owned());
    let gate = TxGate::new(GateConfig {
        mode: cfg.voice,
        threshold_db: cfg.vad_threshold_db,
        ..GateConfig::default()
    });
    let preroll_limit = usize::try_from(cfg.preroll_frames)
        .unwrap_or(PREROLL_MAX)
        .min(PREROLL_MAX);
    let mut app = App {
        cfg,
        client,
        source,
        playout,
        input,
        output,
        audio,
        host,
        local,
        ptt: PttState::default(),
        applied_ptt: PttState::default(),
        ptt_warmup: 0,
        phase: occupied_phase(channel_id),
        dirty: true,
        last_state: None,
        last_net_emit: Instant::now(),
        self_level: 0.0,
        tx: TxPath::default(),
        gate,
        preroll: VecDeque::with_capacity(preroll_limit),
        preroll_limit,
        gate_quiet: 0,
        chain_ms,
        channel_join: ChannelJoin::default(),
        channel_edits: PendingChannelEdits::default(),
        account_requests: AccountRequests::default(),
        list_pages: ListPages::default(),
        quit: false,
        peers: BTreeMap::new(),
        pending_track_removals: [false; PEER_SLOTS],
        last_voice: BTreeMap::new(),
        frames_in: 0,
        bytes_in: 0,
        recv_errors: 0,
        probes_sent: 0,
        dtx_quiet: 0,
        dtx_silent: false,
        rtt_us: std::collections::VecDeque::with_capacity(RTT_WINDOW),
        started: Instant::now(),
        last_stats: Instant::now(),
        last_probe: Instant::now(),
        last_ping: Instant::now(),
        last_gc: Instant::now(),
        ticks: 0,
        last_tick: Instant::now(),
        late_ticks: 0,
        max_late_ms: 0,
    };

    let outcome = app.drive(control, udp).await;
    app.report();
    // 报告打印给人看，`Summary` 交给测试与工具断言。失败时也要把汇总带出去，
    // 否则「跑挂了」这一条最有用的现场就没了。
    let summary = app.summary();
    outcome.map(|()| summary)
}
impl<'a> App<'a> {
    /// 事件循环。
    async fn drive(&mut self, control: TlsStream<TcpStream>, udp: UdpSocket) -> Result<(), String> {
        self.sync_echo();
        let (mut reader, mut writer) = tokio::io::split(control);
        // 握手期间也可以改隐私状态。先采样并应用，再处理首个媒体帧或公布会话已就绪。
        if let Some(settings) = self.host.and_then(Host::local_settings) {
            self.apply_local(settings, &mut writer).await?;
        }
        self.publish_state();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move {
            let mut buf = vec![0u8; CONTROL_BUF];
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            return;
                        }
                    }
                }
            }
        });

        let mut tick = tokio::time::interval(TICK);
        // 卡过一次之后不要「补」一串 tick：那会在瞬间灌进几十帧，听感是爆音。
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);
        let deadline = self.cfg.run_for.map(|d| Instant::now() + d);
        let mut rbuf = [0u8; VOICE_BUF];

        loop {
            tokio::select! {
                _ = tick.tick() => {
                    self.on_tick(&udp, &mut writer).await?;
                    if self.quit {
                        return Ok(());
                    }
                }
                message = rx.recv() => {
                    let Some(bytes) = message else {
                        return Err("服务器关闭了控制面连接".to_owned());
                    };
                    self.on_control(&bytes, &mut writer).await?;
                }
                received = udp.recv(&mut rbuf) => {
                    match received {
                        Ok(n) => self.on_datagram(&mut rbuf[..n]),
                        Err(e) => {
                            self.recv_errors += 1;
                            eprintln!("收语音包失败：{e}");
                        }
                    }
                }
                _ = &mut ctrl_c => {
                    if !self.cfg.quiet {
                        println!("收到 Ctrl-C，退出");
                    }
                    return Ok(());
                }
            }
            if let Some(deadline) = deadline
                && Instant::now() >= deadline
            {
                if !self.cfg.quiet {
                    println!("--run-for 到期，退出");
                }
                return Ok(());
            }
        }
    }

    /// 10 ms 一次：上行取帧发包、下行推进抖动缓冲、定期打点/心跳/统计。
    async fn on_tick(
        &mut self,
        udp: &UdpSocket,
        writer: &mut WriteHalf<TlsStream<TcpStream>>,
    ) -> Result<(), String> {
        self.ticks += 1;
        // 量一下「上一 tick 到这一 tick 隔了多久」。采集环满丢样本只可能由它引起：
        // 环里有 16 帧（160 ms）余量，只有循环卡住才会溢出。
        let now = Instant::now();
        let gap_ms =
            u64::try_from(now.duration_since(self.last_tick).as_millis()).unwrap_or(u64::MAX);
        self.last_tick = now;
        if gap_ms > LATE_TICK_MS {
            self.late_ticks += 1;
            self.max_late_ms = self.max_late_ms.max(gap_ms);
        }
        if let Some(playout) = &self.playout {
            playout.mix().reclaim_retired();
        }
        self.retry_track_removals();
        // 指令先执行：静音要在这一 tick 的发包上就生效，不能等到下一个 10 ms。
        self.drain_commands(writer).await?;
        if self.quit {
            return Ok(());
        }
        if let Some(settings) = self.host.and_then(Host::local_settings) {
            self.apply_local(settings, writer).await?;
        }
        if let Some(message) = self.list_pages.take_due(Instant::now()) {
            write_actions(writer, vec![ClientAction::Send(message)]).await?;
            self.list_pages.mark_sent(Instant::now());
        }
        self.on_stream_events(now);
        self.sync_echo();
        self.sample_ptt();
        self.send_voice(udp);
        for peer in self.peers.values_mut() {
            peer.rx.path.tick();
            if let Some(drain) = peer.drain.as_mut() {
                let mut frame: audio_core::Frame = [0.0; audio_core::FRAME_SAMPLES];
                let _ = drain.pull_frame(&mut frame);
            }
        }

        if let Some(interval) = self.cfg.probe_interval
            && self.client.roster().my_channel() != 0
            && self.last_probe.elapsed() >= interval
        {
            self.last_probe = Instant::now();
            self.send_probe(udp);
        }
        if self.last_ping.elapsed() >= PING_INTERVAL {
            self.last_ping = Instant::now();
            let ping = self.client.ping(now_us());
            write_actions(writer, vec![ping]).await?;
        }
        if self.last_gc.elapsed() >= GC_INTERVAL {
            self.last_gc = Instant::now();
            self.collect_peers(false);
        }
        if let Some(interval) = self.cfg.stats_interval
            && self.last_stats.elapsed() >= interval
        {
            self.last_stats = Instant::now();
            if !self.cfg.quiet {
                println!("{}", self.stats_line());
            }
        }
        // 推给外壳。三种节奏各不相同，见 host.rs 的表。
        if self.ticks.is_multiple_of(METERS_EVERY) {
            self.publish_meters();
        }
        if self.dirty {
            self.publish_state();
        }
        if self.last_net_emit.elapsed() >= NET_INTERVAL {
            self.last_net_emit = Instant::now();
            self.publish_net();
        }
        Ok(())
    }

    /// 控制面消息：全部交给 `client-core`，然后把它的动作执行掉。
    async fn on_control(
        &mut self,
        bytes: &[u8],
        writer: &mut WriteHalf<TlsStream<TcpStream>>,
    ) -> Result<(), String> {
        let previous_channel = self.client.roster().my_channel();
        let actions = self
            .client
            .on_bytes(bytes)
            .map_err(|e| format!("控制面分帧失败：{e}"))?;
        let current = self.client.roster().my_channel();
        // 成员/频道有任何变化都重推一次状态（`Client` 已经更新过镜像了）。
        if actions
            .iter()
            .any(|action| matches!(action, ClientAction::RosterChanged))
        {
            self.collect_peers(current != previous_channel);
            self.dirty = true;
        }
        // 账号列表是一次性答复，频道编辑回执交给等待该请求的调用。
        for action in &actions {
            if matches!(action, ClientAction::ChannelEditConfirmed { .. }) && self.dirty {
                self.publish_state();
            }
            if self.channel_edits.resolve(action) {
                continue;
            }
            if self.account_requests.resolve(action, self.host) {
                continue;
            }
            // 非致命的服务器错误（拒绝了一次操作）：界面上要看得见，否则用户只会觉得
            // 「点了没反应」。致命的那些由 `write_actions` 转成会话结束。
            if let ClientAction::ServerError {
                message,
                fatal: false,
                ..
            } = action
                && let Some(host) = self.host
            {
                host.notice(message);
            }
        }
        for action in &actions {
            report_terminal_error(self.host, action);
        }
        let finished = self.channel_join.finish(current, &actions);
        let actions = self.list_pages.defer_continuations(actions);
        write_actions(writer, actions).await?;
        if finished || (previous_channel != current && self.channel_join.pending.is_none()) {
            self.phase = occupied_phase(current);
            self.dirty = true;
        }
        if finished && let Some(channel_id) = self.channel_join.queued.take() {
            self.request_channel_join(channel_id, writer).await?;
        }
        Ok(())
    }

    async fn request_channel_join(
        &mut self,
        target: u32,
        writer: &mut WriteHalf<TlsStream<TcpStream>>,
    ) -> Result<(), String> {
        let Some(channel_id) = self
            .channel_join
            .request(target, self.client.roster().my_channel())
        else {
            return Ok(());
        };
        let action = self.client.join_channel(channel_id);
        let ClientAction::Send(message) = &action else {
            unreachable!("JoinChannel 总会生成一条控制面请求");
        };
        self.channel_join.pending = Some(PendingChannelJoin {
            channel_id,
            request_id: message.request_id,
        });
        self.phase = Phase::Joining;
        self.dirty = true;
        write_actions(writer, vec![action]).await
    }

    /// 一个入站语音包。
    fn on_datagram(&mut self, buf: &mut [u8]) {
        self.bytes_in += buf.len() as u64;
        match self.client.receive(buf) {
            Ok(Incoming::Voice {
                sender_id,
                seq,
                timestamp,
                payload,
            }) => {
                self.frames_in += 1;
                let packet = IncomingPacket::new(sender_id, seq as u16, timestamp, payload);
                self.route(sender_id, packet);
            }
            Ok(Incoming::Silence { sender_id, seq }) => {
                // 旧发送端的保活包占用序号，用它补齐统计窗口。
                if let Some(peer) = self.peers.get_mut(&sender_id) {
                    peer.rx.path.note_keepalive(seq as u16);
                }
                self.last_voice.remove(&sender_id);
            }
            Ok(Incoming::BindAck { server_time_ms, .. }) => {
                self.client.note_server_time(server_time_ms, now_ms());
            }
            Ok(Incoming::ProbeAck { ts_us }) => {
                let rtt = now_us().saturating_sub(ts_us);
                if self.rtt_us.len() >= RTT_WINDOW {
                    self.rtt_us.pop_front();
                }
                self.rtt_us
                    .push_back(u32::try_from(rtt).unwrap_or(u32::MAX));
            }
            Err(e) => {
                self.recv_errors += 1;
                if self.recv_errors <= 3 {
                    eprintln!("丢掉一个语音包：{e}");
                }
            }
        }
    }

    /// 把包投给这个说话人的接收路径（第一次见他就建一条）。
    fn route(&mut self, sender_id: u32, packet: IncomingPacket) {
        if !self.peers.contains_key(&sender_id) {
            let now = now_ms();
            let membership = match sender_in_room(self.client.roster(), sender_id) {
                Some(false) => return,
                Some(true) => PeerMembership::Confirmed,
                None => PeerMembership::AwaitingRoster(now),
            };
            let Some(slot) = (0..PEER_SLOTS).find(|&slot| {
                !self.pending_track_removals[slot]
                    && self
                        .peers
                        .values()
                        .all(|peer| usize::from(peer.slot) != slot)
            }) else {
                return;
            };
            let Ok((mut rx, pcm)) = ReceiveTrack::new(sender_id, PACKET_RING, PCM_FRAMES) else {
                return;
            };
            rx.path
                .set_delay_limits(self.cfg.jitter_min_ms, self.cfg.jitter_max_ms);
            if self.cfg.no_drift {
                rx.path.set_drift_config(audio_core::DriftConfig {
                    enabled: false,
                    ..audio_core::DriftConfig::default()
                });
            }
            // 有扬声器就把 PCM 交给混音器（外面包一层电平表，界面要「每个人多大声」）；
            // 没有就自己抽干，别让环满污染统计。
            let mut peer = Peer {
                slot: slot as u8,
                rx,
                drain: Some(pcm),
                meter: None,
                track: None,
                membership,
            };
            if let Some(playout) = &self.playout
                && peer
                    .attach_output(playout.mix(), self.client.roster(), &self.local, sender_id)
                    .is_err()
            {
                return;
            }
            self.peers.insert(sender_id, peer);
        }
        if let Some(peer) = self.peers.get_mut(&sender_id) {
            peer.rx.send(packet);
            self.last_voice.insert(sender_id, now_ms());
        }
    }

    /// 清理已离开本频道的轨，换房时清空上一间的接收路径。
    fn collect_peers(&mut self, changed_room: bool) {
        let now = now_ms();
        let roster = self.client.roster();
        let mut stale = Vec::new();
        for (&sender_id, peer) in &mut self.peers {
            if changed_room || !peer.refresh_membership(roster, &self.local, sender_id, now) {
                stale.push(sender_id);
            }
        }
        for sender_id in stale {
            self.last_voice.remove(&sender_id);
            if let Some(peer) = self.peers.remove(&sender_id)
                && let Some(playout) = &self.playout
            {
                let slot = usize::from(peer.slot);
                self.pending_track_removals[slot] = playout.mix().remove_track(slot).is_err();
            }
        }
        if changed_room {
            self.last_voice.clear();
        } else {
            self.last_voice
                .retain(|_, at| now.saturating_sub(*at) <= SPEAKING_WINDOW_MS);
        }
    }

    fn retry_track_removals(&mut self) {
        if let Some(playout) = &self.playout {
            for (slot, pending) in self.pending_track_removals.iter_mut().enumerate() {
                if *pending && playout.mix().remove_track(slot).is_ok() {
                    *pending = false;
                }
            }
        }
    }

    /// 把外壳发来的指令执行掉。每个 tick 一次，所以指令延迟上限就是一个 tick（10 ms）。
    async fn drain_commands(
        &mut self,
        writer: &mut WriteHalf<TlsStream<TcpStream>>,
    ) -> Result<(), String> {
        while let Some(command) = self.host.and_then(|host| host.command()) {
            match command {
                Command::SetEchoCancellation(enabled) => self.cfg.echo_cancellation = enabled,
                Command::SetAudioDevice { input, selector } => {
                    self.select_device(input, selector);
                }
                Command::SetMute(_) | Command::SetDeafen(_) | Command::SetUser { .. } => {
                    let mut settings = Arc::clone(&self.local);
                    Arc::make_mut(&mut settings).apply(&command);
                    self.apply_local(settings, writer).await?;
                }
                Command::SetVoice {
                    mode,
                    threshold_db,
                    preroll_frames,
                } => {
                    if self.gate.config().mode != mode {
                        self.ptt.set_held(false);
                        self.applied_ptt.held = false;
                        self.ptt_warmup = 0;
                        self.preroll.clear();
                    }
                    self.gate.set_mode(mode);
                    self.gate.set_threshold_db(f32::from(threshold_db));
                    self.preroll_limit = usize::try_from(preroll_frames)
                        .unwrap_or(PREROLL_MAX)
                        .min(PREROLL_MAX);
                    while self.preroll.len() > self.preroll_limit {
                        self.preroll.pop_front();
                    }
                    self.gate_quiet = 0;
                    self.dirty = true;
                }
                Command::SetPtt(held) => {
                    if self.gate.config().mode == audio_core::VoiceMode::Ptt {
                        self.ptt.set_held(held);
                    }
                }
                Command::JoinChannel(channel_id) => {
                    self.request_channel_join(channel_id, writer).await?;
                }
                Command::MoveUser {
                    user_id,
                    channel_id,
                } => {
                    let action = self.client.move_user(user_id, channel_id);
                    write_actions(writer, vec![action]).await?;
                }
                Command::SetUserState {
                    user_id,
                    server_mute,
                    server_deaf,
                } => {
                    let action = self
                        .client
                        .set_user_state(user_id, server_mute, server_deaf);
                    write_actions(writer, vec![action]).await?;
                }
                Command::KickUser { user_id, reason } => {
                    let action = self.client.kick_user(user_id, &reason);
                    write_actions(writer, vec![action]).await?;
                }
                Command::ListUsers { reply } => {
                    if let Some(action) = self.account_requests.list(&mut self.client, reply) {
                        self.list_pages.pending = None;
                        write_actions(writer, vec![action]).await?;
                        self.list_pages.mark_sent(Instant::now());
                    }
                }
                Command::SetUserPerms {
                    user_id,
                    perms,
                    reply,
                } => {
                    if let Some(action) = self.account_requests.set_permissions(
                        &mut self.client,
                        user_id,
                        perms,
                        reply,
                    ) {
                        write_actions(writer, vec![action]).await?;
                    }
                }
                Command::ChannelEdit { edit, reply } => {
                    if let Some(action) = self.channel_edits.submit(&mut self.client, edit, reply) {
                        write_actions(writer, vec![action]).await?;
                    }
                }
                Command::Disconnect => {
                    self.quit = true;
                    break;
                }
            }
        }
        Ok(())
    }

    async fn apply_local(
        &mut self,
        settings: Arc<LocalSettings>,
        writer: &mut WriteHalf<TlsStream<TcpStream>>,
    ) -> Result<(), String> {
        if Arc::ptr_eq(&self.local, &settings) {
            return Ok(());
        }
        if *self.local == *settings {
            self.local = settings;
            return Ok(());
        }
        let own_state_changed =
            self.local.muted != settings.muted || self.local.deafened != settings.deafened;
        if self.local.muted != settings.muted {
            self.preroll.clear();
            if settings.muted {
                self.gate.reset();
                self.gate_quiet = 0;
            }
        }
        if self.local.deafened != settings.deafened
            && let Some(playout) = &self.playout
        {
            playout.mix().set_deafened(settings.deafened);
        }
        let mixer_changed = self.local.users != settings.users;
        self.local = settings;
        if mixer_changed {
            self.sync_mixer();
        }
        self.dirty = true;
        if own_state_changed {
            let action = self
                .client
                .set_self_state(self.local.muted, self.local.deafened);
            write_actions(writer, vec![action]).await?;
        }
        Ok(())
    }

    /// 每个音源一次接收完整的本机偏好快照。
    fn sync_mixer(&self) {
        let roster = self.client.roster();
        for (&sender_id, peer) in &self.peers {
            peer.sync_track_settings(roster, &self.local, sender_id);
        }
    }

    /// 20 Hz 电平推送。
    fn publish_meters(&mut self) {
        // 先把要清零的量取出来，再借 `host`（否则 `&mut self` 与 `&self.host` 打架）。
        let self_level = std::mem::take(&mut self.self_level);
        let tx = std::mem::take(&mut self.tx.since_emit);
        let Some(host) = self.host else {
            return;
        };
        let now = now_ms();
        let roster = self.client.roster();
        let mut levels: BTreeMap<u32, f32> = BTreeMap::new();
        if self_level > 0.0 {
            levels.insert(roster.self_user_id(), self_level.min(1.0));
        }
        let mut talking = false;
        for (&sender_id, peer) in &self.peers {
            let Some(member) = roster
                .members()
                .values()
                .find(|member| member.sender_id == sender_id)
            else {
                continue;
            };
            if let Some(meter) = &peer.meter {
                let level = meter.take();
                if level > 0.0 {
                    levels.insert(member.user_id, level.min(1.0));
                }
            }
            if self
                .last_voice
                .get(&sender_id)
                .is_some_and(|at| now.saturating_sub(*at) <= SPEAKING_WINDOW_MS)
            {
                talking = true;
            }
        }
        host.meters(&MetersView {
            talking,
            self_level,
            tx,
            gate: self.gate.is_open(),
            vad: self.gate.vad(),
            frames_sent: self.tx.frames_out,
            chain_ms: self.chain_ms,
            levels,
        });
    }

    /// 状态推送：只有变了才推。
    fn publish_state(&mut self) {
        let state = self.state_now();
        self.dirty = false;
        if self.last_state.as_ref() == Some(&state) {
            return;
        }
        if let Some(host) = self.host {
            host.state(&state);
        }
        self.last_state = Some(state);
    }

    /// 当前接收轨的入站包和 PCM 环满丢弃数，分别以包和样本计。
    fn receive_drops(&self) -> (u64, u64) {
        self.peers
            .values()
            .fold((0, 0), |(packets, samples), peer| {
                let stats = peer.rx.path.stats();
                (
                    packets + stats.packets_dropped_full,
                    samples + stats.samples_dropped_full,
                )
            })
    }

    /// 5 s 一次的网络数字。
    fn publish_net(&self) {
        let Some(host) = self.host else {
            return;
        };
        let mut jitter_ms = 0;
        let mut jitter_target_ms = 0;
        let mut loss = 0;
        for peer in self.peers.values() {
            jitter_ms = jitter_ms.max(peer.rx.path.buffered_ms());
            jitter_target_ms = jitter_target_ms.max(peer.rx.path.target_delay_ms());
            loss += peer.rx.path.stats().packets_lost;
        }
        let underruns = self.playout.as_ref().map_or(0, |playout| {
            playout
                .counters()
                .underruns
                .load(std::sync::atomic::Ordering::Relaxed)
        });
        let seconds = self.started.elapsed().as_secs_f64().max(0.001);
        let to_ms = |us: Option<u32>| us.map_or(0.0, |us| us as f32 / 1000.0);
        let (ring_drops, pcm_dropped_samples) = self.receive_drops();
        host.net(&NetView {
            jitter_ms,
            jitter_target_ms,
            jitter_max_ms: self.cfg.jitter_max_ms,
            loss,
            ring_drops,
            pcm_dropped_samples,
            rtt_p50_ms: to_ms(percentile(&self.rtt_us, 0.5)),
            rtt_p95_ms: to_ms(percentile(&self.rtt_us, 0.95)),
            underruns,
            kbps: (self.tx.bytes_out as f64 * 8.0 / 1000.0 / seconds) as f32,
            tick_hz: (self.ticks as f64 / seconds) as f32,
        });
    }

    /// 当前状态的快照。
    fn state_now(&self) -> StateView {
        let roster = self.client.roster();
        StateView {
            phase: self.phase,
            // 错误不走这里：会话循环一退出，`run_with` 就用 `announce` 推一条带原因的
            // `Phase::Error`（那时 `App` 已经没了）。放在这里只会是一个永远为 `None` 的字段。
            error: None,
            self_user_id: roster.self_user_id(),
            self_channel: roster.my_channel(),
            perms: roster.self_perms(),
            muted: self.local.muted,
            deafened: self.local.deafened,
            audio: self.audio.clone(),
            default_channel_users: self.client.max_channel_users(),
            channels: channel_views(&self.client),
            members: member_views(&self.client, &self.local, &self.last_voice, now_ms()),
        }
    }

    /// 一行统计，键值对，方便直接 grep / 贴进报告。
    fn stats_line(&self) -> String {
        let mut lost = 0_u64;
        let mut jitter = 0_u32;
        let mut target = 0_u32;
        let mut slip = 0_u64;
        // 对端**发包节奏**相对我们 tick 节奏的偏差（`Δ序号 / Δtick − 1`）。
        //
        // 注意它量的是「节奏」，不是「晶振」：同一台机器上两个进程用的是同一块时钟，本机回环
        // 实测却是 −1000 ppm（C-52，原因还没查清）。所以这里叫 `pacing` 不叫 `drift`，
        // 而且分辨率是 `1/Δticks`（5 分钟 ≈ 33 ppm），前 5 分钟不显示——那是在显示量化噪声。
        let settled = self.started.elapsed() >= DRIFT_DISPLAY_AFTER;
        let mut pacing_ppm = 0.0_f32;
        for peer in self.peers.values() {
            let stats = peer.rx.path.stats();
            lost += stats.packets_lost;
            jitter = jitter.max(peer.rx.path.buffered_ms());
            target = target.max(peer.rx.path.target_delay_ms());
            let drift = peer.rx.path.drift_stats();
            slip += drift.excised_samples + drift.inserted_samples;
            if let Some(estimate) = peer.rx.path.drift_estimate()
                && settled
            {
                let ppm = estimate * 1e6;
                if ppm.abs() > pacing_ppm.abs() {
                    pacing_ppm = ppm;
                }
            }
        }
        let (mix_under, mix_clipped, mix_peak) =
            self.playout.as_ref().map_or((0, 0, 0.0), |playout| {
                let counters = playout.counters();
                (
                    counters
                        .underruns
                        .load(std::sync::atomic::Ordering::Relaxed),
                    counters.clipped.load(std::sync::atomic::Ordering::Relaxed),
                    counters.peak(),
                )
            });
        format!(
            "[stats] t={}s out={}f/{}B in={}f/{}B lost={lost} jitter={jitter}ms \
             target={target}ms slip={slip} pacing={} mix_under={mix_under} \
             clip={mix_clipped} peak={mix_peak:.3} rtt={} speaking={} gate={}/{} gated={}",
            self.started.elapsed().as_secs(),
            self.tx.frames_out,
            self.tx.bytes_out,
            self.frames_in,
            self.bytes_in,
            if settled {
                format!("{pacing_ppm:+.0}ppm")
            } else {
                "--".to_owned()
            },
            self.describe_rtt(),
            self.speaking(),
            if self.gate.is_open() { "open" } else { "shut" },
            self.cfg.voice.as_str(),
            self.tx.gated,
        )
    }

    /// 谁在说话（最近 500 ms 有语音包的人）。
    fn speaking(&self) -> String {
        let roster = self.client.roster();
        let names: Vec<&str> = self
            .last_voice
            .keys()
            .filter_map(|sender_id| roster.name_of_sender(*sender_id))
            .collect();
        if names.is_empty() {
            "-".to_owned()
        } else {
            names.join("+")
        }
    }

    fn describe_rtt(&self) -> String {
        let Some(p50) = percentile(&self.rtt_us, 0.5) else {
            return "-".to_owned();
        };
        let p95 = percentile(&self.rtt_us, 0.95).unwrap_or(p50);
        format!(
            "{:.1}/{:.1}ms",
            f64::from(p50) / 1000.0,
            f64::from(p95) / 1000.0
        )
    }

    /// 把这一次会话的数字收成一份结构体（`report` 与测试都从这里取）。
    fn summary(&self) -> Summary {
        let peers: Vec<PeerSummary> = self
            .peers
            .values()
            .map(|peer| {
                let stats = peer.rx.path.stats();
                PeerSummary {
                    slot: peer.slot,
                    packets_in: stats.packets_in,
                    frames_decoded: stats.frames_decoded,
                    packets_lost: stats.packets_lost,
                    buffered_ms: peer.rx.path.buffered_ms(),
                    target_delay_ms: peer.rx.path.target_delay_ms(),
                }
            })
            .collect();
        let (capture_frames, capture_starved, capture_dropped_samples) = match &self.source {
            Some(Source::Capture(capture)) => {
                let (frames, starved, dropped, _peak) = capture.stats();
                (frames, starved, dropped)
            }
            _ => (0, 0, 0),
        };
        let (mix_frames, mix_underruns, mix_peak) =
            self.playout.as_ref().map_or((0, 0, 0.0), |playout| {
                let counters = playout.counters();
                (
                    counters.frames.load(std::sync::atomic::Ordering::Relaxed),
                    counters
                        .underruns
                        .load(std::sync::atomic::Ordering::Relaxed),
                    counters.peak(),
                )
            });
        Summary {
            seconds: self.started.elapsed().as_secs_f64(),
            frames_out: self.tx.frames_out,
            bytes_out: self.tx.bytes_out,
            frames_in: self.frames_in,
            bytes_in: self.bytes_in,
            recv_errors: self.recv_errors,
            send_errors: self.tx.send_errors,
            packets_lost: peers.iter().map(|peer| peer.packets_lost).sum(),
            rtt_p50_us: percentile(&self.rtt_us, 0.5),
            rtt_p95_us: percentile(&self.rtt_us, 0.95),
            peers,
            capture_frames,
            capture_starved,
            capture_dropped_samples,
            mix_frames,
            mix_underruns,
            mix_peak,
            probes_sent: self.probes_sent,
            voice: self.cfg.voice,
            gated_frames: self.tx.gated,
            preroll_flushes: self.tx.preroll_flushes,
            keepalives: self.tx.keepalives,
            tick_hz: {
                let seconds = self.started.elapsed().as_secs_f64();
                if seconds > 0.0 {
                    self.ticks as f64 / seconds
                } else {
                    0.0
                }
            },
        }
    }

    /// 退出汇总。
    fn report(&self) {
        let seconds = self.started.elapsed().as_secs_f64().max(0.001);
        println!("\n===== HushSquad 客户端汇总 =====");
        println!(
            "时长 {:.1} s；上行 {} 帧 / {:.1} kB / {:.1} kbps；下行 {} 帧 / {:.1} kB / {:.1} kbps",
            seconds,
            self.tx.frames_out,
            self.tx.bytes_out as f64 / 1000.0,
            self.tx.bytes_out as f64 * 8.0 / 1000.0 / seconds,
            self.frames_in,
            self.bytes_in as f64 / 1000.0,
            self.bytes_in as f64 * 8.0 / 1000.0 / seconds,
        );
        println!(
            "上行门控 {}：拦下 {} 帧，补发预缓冲 {} 次，静默保活 {} 个",
            self.cfg.voice.as_str(),
            self.tx.gated,
            self.tx.preroll_flushes,
            self.tx.keepalives,
        );
        println!(
            "收发节奏 {:.1} Hz（10 ms 节奏应当接近 100）；迟到 {} 次，最长 {} ms",
            self.summary().tick_hz,
            self.late_ticks,
            self.max_late_ms
        );
        let (ring_drops, pcm_dropped_samples) = self.receive_drops();
        println!(
            "网络缺包估计 {} 个，入站包环丢弃 {ring_drops} 包，PCM 环丢弃 {pcm_dropped_samples} 样本。\
             解不开或重放 {} 个，发送失败 {} 次",
            self.peers
                .values()
                .map(|peer| peer.rx.path.stats().packets_lost)
                .sum::<u64>(),
            self.recv_errors,
            self.tx.send_errors,
        );
        if self.rtt_us.is_empty() {
            println!("语音面 RTT：没有样本（--probe-interval 0？）");
        } else {
            for (label, q) in [("p50", 0.5), ("p95", 0.95), ("p99", 0.99)] {
                if let Some(value) = percentile(&self.rtt_us, q) {
                    println!("语音面 RTT {label} = {:.1} ms", f64::from(value) / 1000.0);
                }
            }
        }
        for peer in self.peers.values() {
            let stats = peer.rx.path.stats();
            println!(
                "  speaker {}：收 {} 包，解 {} 帧，丢 {} 包，拒 {} 包，缓冲 {} ms（目标 {} ms）",
                peer.slot,
                stats.packets_in,
                stats.frames_decoded,
                stats.packets_lost,
                stats.packets_rejected,
                peer.rx.path.buffered_ms(),
                peer.rx.path.target_delay_ms(),
            );
        }
        if let Some(Source::Capture(capture)) = &self.source {
            let (frames, starved, dropped, peak) = capture.stats();
            println!(
                "采集：取 {frames} 帧，饿死 {starved} 次，环满丢 {dropped} 样本，峰值 {peak:.3}"
            );
        }
        if let Some(playout) = &self.playout {
            let counters = playout.counters();
            println!(
                "混音：{} 帧，欠载 {} 帧，软限幅 {} 样本，峰值 {:.3}",
                counters.frames.load(std::sync::atomic::Ordering::Relaxed),
                counters
                    .underruns
                    .load(std::sync::atomic::Ordering::Relaxed),
                counters.clipped.load(std::sync::atomic::Ordering::Relaxed),
                counters.peak(),
            );
        }
    }
}
fn peer_track_settings(roster: &Roster, local: &LocalSettings, sender_id: u32) -> TrackSettings {
    let channel = roster.my_channel();
    let Some(member) = roster.members().values().find(|member| {
        channel != 0 && member.sender_id == sender_id && member.channel_id == channel
    }) else {
        // UDP 可能先到。等控制面确认账号后才能应用它的本机播放设置。
        return TrackSettings {
            muted: true,
            ..TrackSettings::default()
        };
    };
    let prefs = local
        .users
        .get(&member.user_id)
        .copied()
        .unwrap_or_default();
    let gain_db = if prefs.volume == 0 {
        MIN_GAIN_DB
    } else {
        20.0 * (f32::from(prefs.volume) / 100.0).log10()
    };
    TrackSettings {
        gain_db,
        muted: prefs.mute || prefs.volume == 0,
        solo: prefs.solo,
    }
}

/// 握手期间把阶段推给外壳（还没有 `App` 的时候）。
fn announce(host: Option<&dyn Host>, phase: Phase, error: Option<String>, client: Option<&Client>) {
    let Some(host) = host else {
        return;
    };
    host.state(&StateView {
        phase,
        error,
        self_user_id: client.map_or(0, |client| client.roster().self_user_id()),
        self_channel: client.map_or(0, |client| client.roster().my_channel()),
        perms: client.map_or(0, |client| client.roster().self_perms()),
        muted: false,
        deafened: false,
        audio: AudioView::default(),
        default_channel_users: client
            .map_or(protocol::DEFAULT_CHANNEL_USERS, Client::max_channel_users),
        channels: client.map_or_else(Vec::new, channel_views),
        members: client.map_or_else(Vec::new, |client| {
            member_views(
                client,
                &LocalSettings::default(),
                &BTreeMap::new(),
                now_ms(),
            )
        }),
    });
}

/// 分位数（线性插值）。样本为空时返回 `None`。
fn percentile(samples: &std::collections::VecDeque<u32>, q: f64) -> Option<u32> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted: Vec<u32> = samples.iter().copied().collect();
    sorted.sort_unstable();
    let position = q * (sorted.len() - 1) as f64;
    let index = position.round() as usize;
    sorted.get(index.min(sorted.len() - 1)).copied()
}

/// 交互式问密码（不回显）。非交互时读一行，方便脚本里 echo pw | client。
fn prompt_password(user: &str) -> Result<String, String> {
    use std::io::{BufRead, IsTerminal};
    if std::io::stdin().is_terminal() {
        return rpassword::prompt_password(format!("{user} 的密码："))
            .map_err(|e| format!("读密码失败：{e}"));
    }
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| format!("读密码失败：{e}"))?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

/// 把动作变成字节写进控制面。
///
/// 泛型是因为握手阶段写的是整条 `TlsStream`，事件循环里写的是它的 `WriteHalf`。
pub(super) async fn write_actions<W>(
    writer: &mut W,
    actions: Vec<ClientAction>,
) -> Result<(), String>
where
    W: AsyncWriteExt + Unpin,
{
    for action in actions {
        match action {
            ClientAction::Send(message) => {
                let mut frame = Vec::new();
                encode_frame(&message, &mut frame)
                    .map_err(|e| format!("编码控制面消息失败：{e}"))?;
                writer
                    .write_all(&frame)
                    .await
                    .map_err(|e| format!("写控制面失败：{e}"))?;
            }
            ClientAction::ServerError {
                code,
                message,
                fatal,
                ..
            } => {
                eprintln!("服务器错误 {code}：{message}");
                if fatal {
                    return Err(format!("服务器拒绝了会话：{message}"));
                }
            }
            ClientAction::Closed => return Err("服务器关闭了会话".to_owned()),
            // 成员/频道变化：`Client` 自己已经更新过镜像，这里没有副作用要做。
            ClientAction::RosterChanged
            | ClientAction::JoinConfirmed { .. }
            | ClientAction::ChannelEditConfirmed { .. } => {}
            // 账号列表：`on_control` 已经推给外壳了，这一层只管 TLS。
            ClientAction::UserList { .. } | ClientAction::AccountPermsChanged { .. } => {}
            // 绑定由 `run` 显式做（它要发 UDP，而这里只碰 TLS）。
            ClientAction::BindVoice { .. } => {}
        }
    }
    Ok(())
}

async fn handshake_step<T>(
    what: &str,
    operation: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::time::timeout(HANDSHAKE_TIMEOUT, operation)
        .await
        .map_err(|_| format!("等待{what}超时（{} 秒）", HANDSHAKE_TIMEOUT.as_secs()))?
}

pub(super) fn report_terminal_error(host: Option<&dyn Host>, action: &ClientAction) {
    use protocol::control::proto::ErrorCode;
    if let Some(host) = host
        && let ClientAction::ServerError {
            request_id,
            code,
            message,
            fatal: true,
        } = action
        && (*code == ErrorCode::Kicked as u32
            || (*code == ErrorCode::Conflict as u32 && *request_id == 0))
    {
        host.terminal_error(message);
    }
}

/// 反复读控制面直到 `ready` 成立。
async fn pump_until<F>(
    control: &mut TlsStream<TcpStream>,
    client: &mut Client,
    buf: &mut [u8],
    what: &str,
    host: Option<&dyn Host>,
    ready: F,
) -> Result<(), String>
where
    F: Fn(&Client) -> bool,
{
    loop {
        if ready(client) {
            return Ok(());
        }
        let n = control
            .read(buf)
            .await
            .map_err(|error| format!("读控制面失败：{error}"))?;
        if n == 0 {
            return Err(format!("等 {what} 时服务器关闭了连接"));
        }
        let actions = client
            .on_bytes(&buf[..n])
            .map_err(|e| format!("控制面分帧失败：{e}"))?;
        for action in actions {
            report_terminal_error(host, &action);
            match action {
                ClientAction::Send(message) => {
                    let mut frame = Vec::new();
                    encode_frame(&message, &mut frame)
                        .map_err(|e| format!("编码控制面消息失败：{e}"))?;
                    control
                        .write_all(&frame)
                        .await
                        .map_err(|e| format!("写控制面失败：{e}"))?;
                }
                ClientAction::ServerError {
                    code,
                    message,
                    fatal,
                    ..
                } => {
                    eprintln!("服务器错误 {code}：{message}");
                    if fatal {
                        return Err(format!("服务器拒绝了会话：{message}"));
                    }
                }
                ClientAction::Closed => return Err("服务器关闭了会话".to_owned()),
                ClientAction::RosterChanged
                | ClientAction::JoinConfirmed { .. }
                | ClientAction::ChannelEditConfirmed { .. }
                | ClientAction::BindVoice { .. }
                | ClientAction::UserList { .. }
                | ClientAction::AccountPermsChanged { .. } => {}
            }
        }
    }
}

/// 发 Bind（明文，唯一一个不需要密钥的包）。
async fn send_bind(udp: &UdpSocket, client: &Client) -> Result<(), String> {
    let mut buf = [0u8; 64];
    let n = client.bind_packet(&mut buf);
    udp.send(&buf[..n])
        .await
        .map_err(|e| format!("发 Bind 失败：{e}"))?;
    Ok(())
}

/// 等 BindAck：它是**加密**的，解不开就说明导出器/密钥派生两端不一致，直接失败。
async fn wait_bind_ack(
    udp: &UdpSocket,
    client: &mut Client,
    control: &mut TlsStream<TcpStream>,
    control_buf: &mut [u8],
    host: Option<&dyn Host>,
) -> Result<(), String> {
    let mut buf = [0u8; VOICE_BUF];
    loop {
        let n = tokio::select! {
            read = control.read(control_buf) => {
                let n = read.map_err(|error| format!("读控制面失败：{error}"))?;
                if n == 0 {
                    return Err("等 BindAck 时服务器关闭了控制面连接".to_owned());
                }
                let actions = client.on_bytes(&control_buf[..n])
                    .map_err(|error| format!("控制面分帧失败：{error}"))?;
                for action in &actions {
                    report_terminal_error(host, action);
                }
                write_actions(control, actions).await?;
                continue;
            }
            read = udp.recv(&mut buf) => read.map_err(|error| format!("收 BindAck 失败：{error}"))?,
        };
        match client.receive(&mut buf[..n]) {
            Ok(Incoming::BindAck { server_time_ms, .. }) => {
                client.note_server_time(server_time_ms, now_ms());
                return Ok(());
            }
            Ok(_) => continue,
            Err(e) => {
                return Err(format!(
                    "BindAck 解不开（{e}）：两端的语音密钥派生结果不一致"
                ));
            }
        }
    }
}

/// 解析语音面地址（服务器可能给的是主机名）。
async fn resolve(host: &str, port: u16) -> Result<SocketAddr, String> {
    let mut addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("解析语音面地址 {host}:{port} 失败：{e}"))?;
    addrs
        .next()
        .ok_or_else(|| format!("语音面地址 {host}:{port} 解析不出结果"))
}

/// 一条控制面消息的类型名（日志用）。
#[must_use]
pub fn message_name(message: &ControlMessage) -> &'static str {
    message.kind_name()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::LocalPrefs;
    use protocol::control::proto::control_message::Kind;

    struct FixedSource;

    impl audio_core::TrackSource for FixedSource {
        fn pull_frame(&mut self, frame: &mut audio_core::Frame) -> bool {
            frame.fill(0.5);
            true
        }
    }

    #[test]
    fn a_new_mix_track_starts_with_its_restored_preference() {
        let mut client = Client::new();
        authenticate_test_client(&mut client);
        client.on_message(joined(0, 7, 1));
        client.on_message(joined(0, 8, 1));
        let mut local = LocalSettings::default();
        local.users.insert(
            8,
            LocalPrefs {
                mute: true,
                ..LocalPrefs::default()
            },
        );

        let (mut mixer, control) = audio_core::Mixer::new();
        control
            .add_track_with_settings(
                0,
                Box::new(FixedSource),
                peer_track_settings(client.roster(), &local, 108),
            )
            .unwrap();
        let mut output = [0.0; audio_core::FRAME_SAMPLES];
        let stats = mixer.mix(&mut output);
        assert_eq!(stats.tracks, 1);
        assert!(output.iter().all(|&sample| sample == 0.0));
    }

    #[test]
    fn speaker_replacement_reapplies_current_peer_preferences_on_the_first_frame() {
        let mut client = Client::new();
        authenticate_test_client(&mut client);
        client.on_message(joined(0, 7, 1));
        client.on_message(joined(0, 8, 1));
        let (rx, pcm) = ReceiveTrack::new(108, PACKET_RING, PCM_FRAMES).unwrap();
        let mut peer = Peer {
            slot: 0,
            rx,
            drain: Some(pcm),
            meter: None,
            track: None,
            membership: PeerMembership::Confirmed,
        };
        let mut local = LocalSettings::default();
        let mut frame = [0.0; audio_core::FRAME_SAMPLES];
        for (mute, volume, sounding) in [
            (false, 100, 1),
            (true, 100, 0),
            (false, 0, 0),
            (false, 50, 1),
        ] {
            local.users.insert(
                8,
                LocalPrefs {
                    mute,
                    volume,
                    solo: false,
                },
            );
            let (mut mixer, control) = audio_core::Mixer::new();
            peer.attach_output(&control, client.roster(), &local, 108)
                .unwrap();
            let stats = mixer.mix(&mut frame);
            assert_eq!(stats.tracks, 1);
            assert_eq!(stats.sounding, sounding);
            assert!(peer.meter.is_some() && peer.track.is_some() && peer.drain.is_none());
            peer.detach_output();
            assert!(peer.meter.is_none() && peer.track.is_none() && peer.drain.is_some());
        }
    }

    #[test]
    fn an_early_voice_track_stays_muted_until_roster_confirmation() {
        let mut client = Client::new();
        authenticate_test_client(&mut client);
        client.on_message(joined(0, 7, 1));
        let sender_id = 108;
        let mut local = LocalSettings::default();
        let (mut mixer, control) = audio_core::Mixer::new();
        let track = control
            .add_track_with_settings(
                0,
                Box::new(FixedSource),
                peer_track_settings(client.roster(), &local, sender_id),
            )
            .unwrap();
        let (rx, _) = ReceiveTrack::new(sender_id, PACKET_RING, PCM_FRAMES).unwrap();
        let mut peer = Peer {
            slot: 0,
            rx,
            drain: None,
            meter: None,
            track: Some(track),

            membership: PeerMembership::AwaitingRoster(0),
        };
        let mut output = [0.0; audio_core::FRAME_SAMPLES];
        assert_eq!(mixer.mix(&mut output).tracks, 1);
        assert!(output.iter().all(|&sample| sample == 0.0));

        local.users.insert(
            8,
            LocalPrefs {
                volume: 50,
                ..LocalPrefs::default()
            },
        );
        peer.sync_track_settings(client.roster(), &local, sender_id);
        assert!(peer.refresh_membership(client.roster(), &local, sender_id, 10));
        mixer.mix(&mut output);
        assert!(output.iter().all(|&sample| sample == 0.0));

        client.on_message(joined(0, 8, 1));
        assert!(peer.refresh_membership(client.roster(), &local, sender_id, 20));
        mixer.mix(&mut output);
        mixer.mix(&mut output);
        assert!(output.iter().all(|&sample| (sample - 0.25).abs() < 1e-6));
    }

    #[test]
    fn only_explicit_service_termination_blocks_desktop_reconnect() {
        #[derive(Default)]
        struct TerminalHost(std::sync::Mutex<Vec<String>>);

        impl Host for TerminalHost {
            fn state(&self, _state: &StateView) {}
            fn meters(&self, _meters: &MetersView) {}
            fn net(&self, _net: &NetView) {}
            fn accounts(&self, _accounts: &[crate::host::AccountView]) {}
            fn terminal_error(&self, message: &str) {
                self.0.lock().unwrap().push(message.to_owned());
            }
            fn command(&self) -> Option<Command> {
                None
            }
        }

        use protocol::control::proto::ErrorCode;
        let host = TerminalHost::default();
        for (code, request_id, fatal, message) in [
            (ErrorCode::Conflict, 77, false, "业务冲突"),
            (ErrorCode::Conflict, 9, true, "带关联编号的冲突"),
            (ErrorCode::Conflict, 0, true, "被新会话替换"),
            (ErrorCode::Kicked, 5, true, "被管理员踢出"),
        ] {
            report_terminal_error(
                Some(&host),
                &ClientAction::ServerError {
                    request_id,
                    code: code as u32,
                    message: message.to_owned(),
                    fatal,
                },
            );
        }
        assert_eq!(*host.0.lock().unwrap(), ["被新会话替换", "被管理员踢出"]);
    }

    #[test]
    fn percentiles_are_interpolated_and_empty_is_none() {
        assert_eq!(percentile(&std::collections::VecDeque::new(), 0.5), None);
        let mut samples = std::collections::VecDeque::new();
        for value in [10_u32, 20, 30, 40, 50] {
            samples.push_back(value);
        }
        assert_eq!(percentile(&samples, 0.5), Some(30));
        assert_eq!(percentile(&samples, 1.0), Some(50));
        assert_eq!(percentile(&samples, 0.0), Some(10));
    }

    #[test]
    fn account_pages_keep_only_the_latest_continuation_and_wait_for_the_deadline() {
        let page = |request_id, after_user_id| {
            ClientAction::Send(ControlMessage {
                protocol: protocol::PROTOCOL_VERSION,
                request_id,
                kind: Some(Kind::ListUsersPage(
                    protocol::control::proto::ListUsersPage { after_user_id },
                )),
            })
        };
        let mut pages = ListPages::default();
        let start = Instant::now();
        pages.mark_sent(start);
        assert_eq!(
            pages
                .defer_continuations(vec![page(1, 0), page(2, 9), page(3, 10)])
                .len(),
            1
        );
        assert!(pages.take_due(start + Duration::from_millis(39)).is_none());
        assert_eq!(
            pages
                .take_due(start + LIST_PAGE_INTERVAL)
                .unwrap()
                .request_id,
            3
        );
        assert!(pages.take_due(start + LIST_PAGE_INTERVAL).is_none());
    }

    #[test]
    fn clicking_back_during_a_join_waits_for_the_first_confirmation() {
        let mut join = ChannelJoin::default();
        assert_eq!(join.request(1, 1), None, "已在目标频道，无需发请求");
        assert_eq!(join.request(2, 1), Some(2));
        join.pending = Some(PendingChannelJoin {
            channel_id: 2,
            request_id: 3,
        });
        assert_eq!(join.request(1, 1), None, "先等服务器确认是否去了 2");
        assert!(!join.finish(1, &[]));
        assert!(join.finish(2, &[ClientAction::RosterChanged]));
        let target = join.queued.take().expect("记住回 1 的意图");
        assert_eq!(join.request(target, 2), Some(1));
    }

    #[test]
    fn only_the_pending_join_error_stops_waiting() {
        let mut join = ChannelJoin {
            pending: Some(PendingChannelJoin {
                channel_id: 2,
                request_id: 3,
            }),
            queued: None,
        };
        assert_eq!(join.request(1, 1), None);
        let mut client = Client::new();
        for (request_id, rejected) in [(4, false), (3, true)] {
            let error = ControlMessage {
                protocol: protocol::PROTOCOL_VERSION,
                request_id,
                kind: Some(Kind::Error(protocol::control::proto::Error {
                    code: protocol::control::proto::ErrorCode::ChannelFull as u32,
                    message: "频道已满".to_owned(),
                    fatal: false,
                })),
            };
            assert_eq!(join.finish(1, &client.on_message(error)), rejected);
        }
        let target = join.queued.take().expect("记住回 1 的意图");
        assert_eq!(join.request(target, 1), None, "失败后仍在 1，不必回去");
    }

    #[test]
    fn choosing_the_in_flight_target_again_discards_the_queued_channel() {
        let mut join = ChannelJoin {
            pending: Some(PendingChannelJoin {
                channel_id: 2,
                request_id: 3,
            }),
            queued: None,
        };
        assert_eq!(join.request(1, 1), None);
        assert_eq!(join.request(2, 1), None);
        assert!(join.finish(2, &[ClientAction::RosterChanged]));
        assert!(join.queued.is_none());
    }

    fn authenticate_test_client(client: &mut Client) {
        client.on_message(ControlMessage {
            protocol: protocol::PROTOCOL_VERSION,
            request_id: 1,
            kind: Some(Kind::AuthResult(protocol::control::proto::AuthResult {
                ok: true,
                user_id: 7,
                ..Default::default()
            })),
        });
    }

    fn joined(request_id: u64, user_id: u32, channel_id: u32) -> ControlMessage {
        ControlMessage {
            protocol: protocol::PROTOCOL_VERSION,
            request_id,
            kind: Some(Kind::UserJoined(protocol::control::proto::UserJoined {
                user: Some(protocol::control::proto::UserState {
                    user_id,
                    sender_id: user_id + 100,
                    channel_id,
                    ..Default::default()
                }),
            })),
        }
    }

    #[test]
    fn join_confirmation_survives_a_later_move_in_the_same_read() {
        let mut client = Client::new();
        authenticate_test_client(&mut client);
        client.on_message(joined(0, 7, 1));
        let mut join = ChannelJoin {
            pending: Some(PendingChannelJoin {
                channel_id: 2,
                request_id: 3,
            }),
            queued: None,
        };
        let unrelated = client.on_message(joined(3, 8, 2));
        assert!(!join.finish(client.roster().my_channel(), &unrelated));

        let mut chunk = Vec::new();
        encode_frame(&joined(3, 7, 2), &mut chunk).unwrap();
        encode_frame(&joined(0, 7, 4), &mut chunk).unwrap();
        let actions = client.on_bytes(&chunk).unwrap();
        assert_eq!(client.roster().my_channel(), 4);
        assert!(join.finish(client.roster().my_channel(), &actions));
    }

    #[test]
    fn audio_peers_expire_when_the_roster_moves_them_or_the_grace_ends() {
        let mut client = Client::new();
        authenticate_test_client(&mut client);
        client.on_message(joined(0, 7, 1));
        let sender = 108;
        let mut recognized = PeerMembership::AwaitingRoster(0);
        assert!(recognized.retain(sender_in_room(client.roster(), sender), 10));

        client.on_message(joined(0, 8, 1));
        assert!(recognized.retain(sender_in_room(client.roster(), sender), 20));
        client.on_message(joined(0, 8, 2));
        assert_eq!(sender_in_room(client.roster(), sender), Some(false));
        assert!(!recognized.retain(sender_in_room(client.roster(), sender), 30));
        assert!(!recognized.retain(None, 40), "掉线后直接回收已知成员");

        let mut unknown = PeerMembership::AwaitingRoster(0);
        assert!(!unknown.retain(None, UNKNOWN_PEER_GRACE_MS));
    }

    #[test]
    fn member_view_takes_self_mute_from_the_server_not_from_the_local_pref() {
        // 这两个布尔方向相反：`self_mute` 是「他自己静音了」（服务器广播的），
        // `mute` 是「我这边不播他的声音」（纯本机）。P7-2b 的 bug 就是把后者
        // 当成自己的状态读，于是按钮点了毫无反应。
        let mut client = Client::new();
        client.on_message(ControlMessage {
            protocol: protocol::PROTOCOL_VERSION,
            request_id: 0,
            kind: Some(Kind::UserUpdated(protocol::control::proto::UserUpdated {
                user: Some(protocol::control::proto::UserState {
                    user_id: 7,
                    sender_id: 3,
                    name: "小木".to_owned(),
                    channel_id: 1,
                    self_mute: true,
                    self_deaf: false,
                    ..Default::default()
                }),
            })),
        });
        let views = member_views(
            &client,
            &LocalSettings::default(),
            &std::collections::BTreeMap::new(),
            0,
        );
        let me = views
            .iter()
            .find(|v| v.user_id == 7)
            .expect("成员表里要有他");
        assert!(me.self_mute, "服务器说静音了，MemberView 必须照搬");
        assert!(!me.mute, "本机静音偏好是另一件事，这里从来没设过");
    }

    #[test]
    fn message_name_survives_for_logging() {
        let message = ControlMessage {
            protocol: protocol::PROTOCOL_VERSION,
            request_id: 0,
            kind: Some(Kind::Ping(protocol::control::proto::Ping { ts_us: 1 })),
        };
        assert_eq!(message_name(&message), "ping");
    }
}
