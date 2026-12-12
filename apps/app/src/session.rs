//! 会话线程：把 `hushsquad_client::run_with` 放在后台线程上跑，状态经
//! Tauri 的 [`Channel`] 推给前端，指令从同一份状态里拉。
//!
//! # 为什么是独立线程 + current_thread 运行时
//!
//! 客户端只有一条事件循环，网络与音频都不需要第二个线程（音频回调由 cpal 自己起），
//! 顺带免了把 opus 句柄跨线程搬 —— 这与 `apps/client/src/main.rs` 的取舍完全一致。
//! Tauri 的主线程要跑窗口消息循环，所以这里必须是**另一个**线程，而不是 `spawn` 到
//! 某个已有的运行时上。
//!
//! # 三条流共用一个 `Channel<T>`
//!
//! 前端只订阅一次，按 `kind` 分派（`state` / `meters` / `net`）。用三条通道的话，
//! 前端要管三份生命周期，而它们的生命周期其实完全一样。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use hushsquad_client::Cancellation;

use hushsquad_client::config::Config;
use hushsquad_client::host::{
    AccountView, Command, Host, LocalSettings, MetersView, NetView, Phase, PttState, StateView,
};
use serde::Serialize;
use tauri::Manager as _;
use tauri::ipc::Channel;

/// 指令队列上限。界面上连点几下也就几条；攒到 64 条说明消费端已经卡住了，
/// 这时丢最旧的比无限增长好（静音这种指令只需要最后一条）。
const COMMAND_QUEUE: usize = 64;

/// 会话线程与外壳之间的观察点：**除了推给前端的事件**，还要留下「跑过哪些阶段」和
/// 「最后在哪个频道」。断线重连（B2）只靠它判断该不该重连、重连之后回哪个频道。
#[derive(Debug, Default)]
pub struct Watcher {
    /// 会话线程退出了吗。
    finished: AtomicBool,
    /// 这条会话曾经完成启动吗。认证和语音绑定通过、停在大厅也算一次成功。
    reached: AtomicBool,
    /// 上一次确认的状态是否在频道里，换房请求在途不改变此值。
    in_room: AtomicBool,
    /// 最后确认的频道 id（0 = 尚未加入频道）。
    channel: AtomicU32,
    /// 最后一个阶段，只用于诊断。
    phase: AtomicU8,
    terminal_error: Mutex<Option<String>>,
}

impl Watcher {
    /// 会话线程退出了吗。
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// 这条会话曾经完成启动吗。
    #[must_use]
    pub fn reached_session(&self) -> bool {
        self.reached.load(Ordering::Acquire)
    }

    /// 明确的服务器终态，不应启动自动重连。
    pub fn terminal_error(&self) -> Option<String> {
        self.terminal_error
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// 最后所在的频道 id。
    #[must_use]
    pub fn channel(&self) -> Option<u32> {
        match self.channel.load(Ordering::Acquire) {
            0 => None,
            id => Some(id),
        }
    }
}

/// 阶段编码成 `u8`：只为了存进原子量，不参与任何判断。
fn phase_code(phase: Phase) -> u8 {
    match phase {
        Phase::Disconnected => 0,
        Phase::Authenticating => 1,
        Phase::Connected => 2,
        Phase::Joining => 3,
        Phase::InChannel => 4,
        Phase::Reconnecting => 5,
        Phase::Error => 6,
    }
}

/// 推给前端的一条消息。前端按 `kind` 分派。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// 低频状态（阶段 / 频道 / 成员 / 自己的静音闭听）。
    State(Box<StateView>),
    /// 20 Hz 电平。
    Meters(MetersView),
    /// 5 s 网络数字。
    Net(NetView),
    /// 账号列表（管理面板请求之后来一次）。
    ///
    /// **必须是结构体变体**：`#[serde(tag = "kind")]` 的内部标记无法序列化
    /// 「新类型变体里装一个序列」——那种写法会在发送时返回 Err，而调用方是
    /// `let _ = channel.send(..)`，于是消息**静默消失**（这个坑踩过一次）。
    Accounts {
        /// 全部账号（含离线的）。
        accounts: Vec<AccountView>,
    },
    /// 已提交的单个账号权限变更。
    AccountPermissions {
        /// 发生变化的账号。
        user_id: u32,
        /// 服务端实际提交的权限。
        perms: u64,
    },
    /// 连接被证书变更阻止。
    CertificateChanged(hushsquad_client::control::CertificateChange),
    /// 一条非致命提示（服务器拒绝了一次操作 / 请求超时）。
    ///
    /// 与 `phase = error` 分开：那条表示会话没了，这条表示「这件事没做成，还能继续用」。
    Notice {
        /// 给用户看的一句话。
        message: String,
    },
    /// 只有阶段、没有快照（断线重连时用）。
    ///
    /// 会话线程自己只会在「跑完 / 跑挂」时说一次话，而重连期间**没有会话**——
    /// 没有快照可推，但界面必须知道「正在重连」。所以单独一条。
    Phase {
        /// 阶段。
        phase: Phase,
        /// 只有 `error` 阶段才有。
        error: Option<String>,
    },
}

/// 一次主动连接的本机设置，在后台重连时复用，主动连服务器时新建。
pub type SharedLocalSettings = Arc<Mutex<Arc<LocalSettings>>>;

/// PTT 事件由一次热键注册持有，失效之后旧回调无法再更改当前状态。
#[derive(Default)]
pub struct PttInput(Mutex<PttInner>);

#[derive(Default)]
struct PttInner {
    generation: u64,
    state: PttState,
}

impl PttInput {
    pub fn reset(&self) -> u64 {
        let mut inner = self.0.lock().unwrap_or_else(|error| error.into_inner());
        inner.generation = inner.generation.wrapping_add(1);
        inner.state.set_held(false);
        inner.generation
    }

    pub fn is_current(&self, generation: u64) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .generation
            == generation
    }

    pub fn set_held(&self, generation: u64, held: bool) {
        let mut inner = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if inner.generation == generation {
            inner.state.set_held(held);
        }
    }

    fn snapshot(&self) -> PttState {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .state
    }
}

/// 会话与前端之间的桥：一个通道往外推，普通指令走队列，本机状态走快照。
///
/// 「线程跑完了吗」不在这里，在 [`Watcher`]：重连监督线程要在**没有 Session 对象**
/// 的情况下也能看这条会话死没死。
struct Bridge {
    events: Channel<Event>,
    commands: Mutex<PendingCommands>,
    local: SharedLocalSettings,
    ptt: Arc<PttInput>,
    cancellation: Cancellation,
}

/// 普通队列满时仍要保留每路最新选择。切回系统默认也是一条指令。
#[derive(Default)]
struct PendingCommands {
    queue: VecDeque<Command>,
    voice: Option<Command>,
    mic: Option<Command>,
    speaker: Option<Command>,
    echo_cancellation: Option<Command>,
}

impl PendingCommands {
    fn push(&mut self, command: Command) {
        match command {
            Command::SetVoice { .. } => self.voice = Some(command),
            Command::SetAudioDevice { input: true, .. } => self.mic = Some(command),
            Command::SetAudioDevice { input: false, .. } => self.speaker = Some(command),
            Command::SetEchoCancellation(_) => self.echo_cancellation = Some(command),
            _ => {
                if self.queue.len() >= COMMAND_QUEUE {
                    self.queue.pop_front();
                }
                self.queue.push_back(command);
            }
        }
    }

    fn pop(&mut self) -> Option<Command> {
        self.voice
            .take()
            .or_else(|| self.mic.take())
            .or_else(|| self.speaker.take())
            .or_else(|| self.echo_cancellation.take())
            .or_else(|| self.queue.pop_front())
    }
}

/// 新类型：`Host` 是外部 trait、`Arc` 是外部类型，直接 `impl Host for Arc<Bridge>`
/// 会撞孤儿规则。包一层本地类型最省事，也不影响别处共享 `Arc`。
struct HostRef {
    bridge: Arc<Bridge>,
    watcher: Arc<Watcher>,
    signals: Arc<crate::supervisor::Signals>,
    app: tauri::AppHandle,
}

impl Host for HostRef {
    fn state(&self, state: &StateView) {
        if self.signals.stopping() {
            return;
        }
        // 观察点先更新：重连要用它，而推给前端的那份可能因为窗口关闭而失败。
        self.watcher
            .phase
            .store(phase_code(state.phase), Ordering::Release);
        let usable = matches!(state.phase, Phase::Connected | Phase::InChannel);
        let in_channel = state.phase == Phase::InChannel;
        if usable {
            self.watcher.reached.store(true, Ordering::Release);
        }
        if in_channel && state.self_channel != 0 {
            self.watcher
                .channel
                .store(state.self_channel, Ordering::Release);
        }
        // 换房请求尚未确认时保持当前按键状态，确认后的大厅或频道状态再同步。
        if usable && self.watcher.in_room.swap(in_channel, Ordering::AcqRel) != in_channel {
            let app_state = self.app.state::<crate::ipc::AppState>();
            if let Err(message) = crate::ptt::sync(&self.app, app_state.inner()) {
                self.notice(&message);
            }
        }
        // 只有启动完成后的快照才能替换重连期间保留的频道树。
        if state.phase == Phase::Error
            && (self.watcher.terminal_error().is_some() || self.watcher.reached_session())
        {
            return;
        }
        if self.signals.suppress_errors() && !usable {
            return;
        }
        // 前端窗口关了/正在导航时 `send` 会失败；这不是错误，丢掉就行。
        let _ = self
            .bridge
            .events
            .send(Event::State(Box::new(state.clone())));
    }

    fn meters(&self, meters: &MetersView) {
        if self.signals.stopping() {
            return;
        }
        let _ = self.bridge.events.send(Event::Meters(meters.clone()));
    }

    fn net(&self, net: &NetView) {
        if self.signals.stopping() {
            return;
        }
        let _ = self.bridge.events.send(Event::Net(net.clone()));
    }

    fn accounts(&self, accounts: &[AccountView]) {
        if self.signals.stopping() {
            return;
        }
        let _ = self.bridge.events.send(Event::Accounts {
            accounts: accounts.to_vec(),
        });
    }

    fn account_permissions(&self, user_id: u32, perms: u64) {
        if !self.signals.stopping() {
            let _ = self
                .bridge
                .events
                .send(Event::AccountPermissions { user_id, perms });
        }
    }

    fn notice(&self, message: &str) {
        if self.signals.stopping() {
            return;
        }
        let _ = self.bridge.events.send(Event::Notice {
            message: message.to_owned(),
        });
    }

    fn local_settings(&self) -> Option<Arc<LocalSettings>> {
        Some(
            self.bridge
                .local
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone(),
        )
    }

    fn ptt_state(&self) -> Option<PttState> {
        Some(self.bridge.ptt.snapshot())
    }

    fn certificate_changed(&self, change: &hushsquad_client::control::CertificateChange) {
        if !self.signals.stopping() {
            let _ = self
                .bridge
                .events
                .send(Event::CertificateChanged(change.clone()));
        }
    }

    fn terminal_error(&self, message: &str) {
        *self
            .watcher
            .terminal_error
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(message.to_owned());
    }

    fn command(&self) -> Option<Command> {
        self.bridge
            .commands
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pop()
    }
}

/// 一条正在跑的会话。
pub struct Session {
    bridge: Arc<Bridge>,
    watcher: Arc<Watcher>,
}

impl Session {
    /// 起一条会话。立即返回：握手在后台线程上做，进度经 `events` 推出去。
    ///
    /// `app` 只用来在会话自己结束之后收尾（把全局按键注销掉）——会话可能是被服务器
    /// 关掉的，界面那边只会看到 `phase = error`，没人会记得来注销热键。
    pub fn start(
        cfg: Config,
        events: Channel<Event>,
        app: tauri::AppHandle,
        signals: Arc<crate::supervisor::Signals>,
        local: SharedLocalSettings,
    ) -> Result<Self, String> {
        let bridge = Arc::new(Bridge {
            events,
            commands: Mutex::default(),
            local,
            ptt: Arc::default(),
            cancellation: Cancellation::default(),
        });
        let watcher = Arc::new(Watcher::default());
        let host = Arc::clone(&bridge);
        let ptt = Arc::clone(&bridge.ptt);
        let watcher_for_host = Arc::clone(&watcher);
        let watcher_for_thread = Arc::clone(&watcher);
        let signals_for_host = Arc::clone(&signals);
        let cancellation = bridge.cancellation.clone();
        thread::Builder::new()
            .name("hushsquad-session".to_owned())
            .spawn(move || {
                let outcome = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| format!("起运行时失败：{error}"))
                    .and_then(|runtime| {
                        let result = runtime.block_on(hushsquad_client::run_with_cancellation(
                            cfg,
                            Some(Box::new(HostRef {
                                bridge: host,
                                watcher: watcher_for_host,
                                signals: signals_for_host,
                                app: app.clone(),
                            })),
                            cancellation,
                        ));
                        // 系统 DNS 通过阻塞线程执行。取消或超时后，运行时无需等待其返回。
                        runtime.shutdown_background();
                        result
                    });
                if let Err(error) = outcome {
                    // 界面上已经看到 `phase = error` 了；控制台这份是给开发者的。
                    eprintln!("会话结束：{error}");
                }
                ptt.reset();
                watcher_for_thread.finished.store(true, Ordering::Release);
                crate::ptt::sync_after_session_change(&app);
            })
            .map_err(|error| format!("起会话线程失败：{error}"))?;
        Ok(Self { bridge, watcher })
    }

    /// 这条会话的观察点（重连监督线程用）。
    #[must_use]
    pub fn watcher(&self) -> Arc<Watcher> {
        Arc::clone(&self.watcher)
    }

    /// 给会话发一条指令。会话每个 tick（10 ms）取一次。
    pub fn send(&self, command: Command) {
        if LocalSettings::handles(&command) {
            let mut local = self
                .bridge
                .local
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            Arc::make_mut(&mut local).apply(&command);
        } else {
            self.bridge
                .commands
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(command);
        }
    }

    pub fn ptt_input(&self) -> Arc<PttInput> {
        Arc::clone(&self.bridge.ptt)
    }

    /// 唤醒网络等待并释放本次 PTT，回收由会话线程负责。
    pub fn stop(self) {
        self.bridge.cancellation.cancel();
        self.bridge.ptt.reset();
    }

    /// 会话已成功进入频道，并且还没有退出。
    #[must_use]
    pub fn is_in_channel(&self) -> bool {
        self.watcher.in_room.load(Ordering::Acquire) && !self.watcher.is_finished()
    }

    /// 会话线程是否已经退出。
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.watcher.is_finished()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_queue_keeps_latest_device_per_direction() {
        let mut commands = PendingCommands::default();
        for (input, selector) in [(false, Some("old")), (true, Some("mic")), (false, None)] {
            commands.push(Command::SetAudioDevice {
                input,
                selector: selector.map(str::to_owned),
            });
        }
        for _ in 0..=COMMAND_QUEUE {
            commands.push(Command::JoinChannel(1));
        }
        assert!(matches!(
            commands.pop(),
            Some(Command::SetAudioDevice { input: true, selector: Some(id) }) if id == "mic"
        ));
        assert!(matches!(
            commands.pop(),
            Some(Command::SetAudioDevice {
                input: false,
                selector: None
            })
        ));
        assert!(matches!(commands.pop(), Some(Command::JoinChannel(1))));
    }

    #[test]
    fn full_queue_keeps_only_the_latest_echo_cancellation_setting() {
        let mut commands = PendingCommands::default();
        commands.push(Command::SetEchoCancellation(true));
        commands.push(Command::SetEchoCancellation(false));
        for _ in 0..=COMMAND_QUEUE {
            commands.push(Command::JoinChannel(1));
        }
        assert!(matches!(
            commands.pop(),
            Some(Command::SetEchoCancellation(false))
        ));
        assert!(matches!(commands.pop(), Some(Command::JoinChannel(1))));
    }

    #[test]
    fn replacing_a_binding_clears_hold_and_ignores_late_events() {
        let input = PttInput::default();
        let old = input.reset();
        input.set_held(old, true);
        assert!(input.snapshot().held);

        let new = input.reset();
        assert!(!input.snapshot().held);
        input.set_held(old, true);
        assert!(!input.snapshot().held);
        input.set_held(new, true);
        input.set_held(old, false);
        assert!(input.snapshot().held);
        input.set_held(new, false);
        assert!(!input.snapshot().held);
    }

    #[test]
    fn release_and_repress_between_ticks_updates_the_snapshot() {
        let input = PttInput::default();
        let generation = input.reset();
        input.set_held(generation, true);
        let previous = input.snapshot();
        input.set_held(generation, false);
        input.set_held(generation, true);
        assert!(input.snapshot().held);
        assert_ne!(input.snapshot().revision, previous.revision);
    }
}
