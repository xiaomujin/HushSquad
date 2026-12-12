// IPC 契约：命令与事件的**唯一**定义处（ADR-0013 §决策 2）。
//
// 规则：
// - 前端不碰 PCM、不碰网络包、不算延迟账；这里出现的数字都是后端给的，原样显示。
// - 低频「状态变了」走事件；高频「数字在动」走流（Tauri 侧是 Channel<T>，浏览器侧是 MockBackend 的定时器）。
// - 将来用 ts-rs 从 Rust 结构体生成这些类型，两边就不会再手工对齐。

export type Phase =
  | 'disconnected'
  | 'authenticating'
  | 'connected'
  | 'joining'
  | 'in_channel'
  | 'reconnecting'
  | 'error';

export type View = 'grid' | 'list';

/** 频道。`parent = 0` 表示根；`flags & 8` 表示分组容器（不可加入）。 */
export interface Channel {
  id: number;
  parent: number;
  name: string;
  position: number;
  max_users: number;
  flags: number;
  /** 本频道人数（不含子树）。 */
  members: number;
}

export const FLAG_CONTAINER = 8;
export const DEFAULT_CHANNEL_USERS = 32;
export const MAX_CHANNEL_USERS = 33;

export interface Member {
  user_id: number;
  name: string;
  channel_id: number;
  /** 他自己静音了（服务器广播的，别人也看得见）。 */
  self_mute: boolean;
  /** 他自己闭听了。 */
  self_deaf: boolean;
  /** 本机把他静音了（只听不到他，他的上行照常）。 */
  mute: boolean;
  /** 独听（只听他）。 */
  solo: boolean;
  /** 服务器侧静音。 */
  server_mute: boolean;
  /** 0–200 的显示音量，100 = 原样。 */
  volume: number;
}

/**
 * 权限位（ADR-0016）。与 `server-core::perms` 一一对应。
 *
 * 界面**只**用它决定菜单显示什么；真正的校验在服务器，这里算错了最多多显示一个
 * 点了没反应的按钮，不会多给一分权限。
 */
export const PERM = {
  JOIN_CHANNEL: 1,
  MOVE_ANYONE: 2,
  KICK: 4,
  BAN: 8,
  CREATE_CHANNEL: 16,
  MANAGE_CHANNEL: 32,
  ADMIN: 64,
  MUTE_OTHERS: 128,
  OWNER: 256,
} as const;

/** 内置角色：位图的命名组合（与 `server-core::perms` 一致）。 */
export const ROLES: { id: string; label: string; perms: number }[] = [
  { id: 'owner', label: '服主', perms: 511 },
  { id: 'admin', label: '管理员', perms: 255 },
  { id: 'moderator', label: '协管', perms: 135 },
  { id: 'member', label: '成员', perms: 1 },
];

/** 位图 → 角色名；不在内置角色里时返回 null（界面显示「自定义」）。 */
export function roleOf(perms: number): { id: string; label: string; perms: number } | null {
  return ROLES.find((role) => role.perms === perms) ?? null;
}

/** 账号列表里的一行（管理面板用）。 */
export interface Account {
  user_id: number;
  name: string;
  perms: number;
  anonymous: boolean;
  online: boolean;
}

/** 10–20 Hz 合并推送。 */
export interface Meters {
  talking: boolean;
  self_level: number;
  tx: boolean;
  /**
   * 上行门控现在开着（这一帧会发）。
   *
   * `tx === false && gate === true` 是「包没发出去」，不是「你在静音」——
   * 界面必须靠这两个字段区分「没在说」和「说了但发不出去」。
   */
  gate?: boolean;
  /** 处理链给的 VAD 概率 0–1（`1` 表示这条链不提供 VAD）。设置页的灵敏度条靠它。 */
  vad?: number;
  frames_sent: number;
  /** 上行处理链的算法延迟（ms）。 */
  chain_ms: number;
  /** 每个 user_id 的瞬时电平 0–1。 */
  levels: Record<number, number>;
}

/** 5 s 一次。 */
export interface Net {
  jitter_ms: number;
  jitter_target_ms: number;
  jitter_max_ms: number;
  /** 媒体序号推断出的网络丢包数。 */
  loss: number;
  rtt_p50: number;
  rtt_p95: number;
  /** 播放欠载帧数。 */
  underruns: number;
  /** 入站包环满时本地丢弃的包数。 */
  ring_drops?: number;
  /** PCM 环满时本地丢弃的样本数。 */
  pcm_dropped_samples?: number;
  kbps: number;
  /** 实际 tick 频率。10 ms 节奏应当接近 100；明显偏低就是定时器粒度问题。 */
  tick_hz?: number;
  /**
   * 软件预算逐项（ADR-0010：承诺口径只含这些）。
   *
   * 真后端**给不出**这一项：分解要跑一次自检，而自检还没接进会话。
   * 缺省时面板显示「未测量」，不拿 0 冒充。
   */
  budget?: { capture: number; chain: number; encode: number; network: number; jitter: number; playout: number };
  /** 设备段实测，单列，不进承诺值。同样来自自检。 */
  device?: { digital_loopback_ms: number; acoustic_loopback_ms: number };
}

export interface ConnectRequest {
  addr: string;
  identity: { kind: 'anonymous' } | { kind: 'account'; user: string; password: string };
  trust: { kind: 'remember'; fingerprint: string } | { kind: 'reject' };
  /** 上行语音设置。跟着连接一起下去，界面一进来就是语音激活。 */
  voice: VoiceSettings;
  audio?: AudioSettings;
}

/** 设备和回声消除可在会话中切换；处理档在下次手动连接时生效。 */
export interface AudioSettings {
  mic: string | null;
  speaker: string | null;
  chain: string;
  echo_cancellation: boolean;
}

export interface AudioStream {
  name: string;
  sample_rate: number;
  channels: number;
}

export interface AudioFault {
  kind: string;
  message: string;
}

export interface AudioStatus {
  input: AudioStream | null;
  output: AudioStream | null;
  chain: string | null;
  input_fault: AudioFault | null;
  output_fault: AudioFault | null;
  /** 实际运行状态；设备恢复期间可能与用户偏好不同。 */
  echo_cancellation: boolean;
  echo_error: string | null;
}

export interface AudioDevice {
  name: string;
  selector: string | null;
  is_default: boolean;
  rates: string;
  supports_48k: boolean;
}

export interface AudioDevices {
  inputs: AudioDevice[];
  outputs: AudioDevice[];
  available_chains: string[];
}

/**
 * 上行语音设置。
 *
 * `preroll_frames` 是**开门时补发**的帧数（1 帧 = 10 ms）。它不是「越多越好」：
 * 补发是一次性突发，全部挤进对方抖动缓冲的一瞬间，超过缓冲余量就会被裁掉。
 * 上限 10 帧，默认 3 帧（30 ms）—— 见 ADR-0015。
 */
export interface VoiceSettings {
  mode: 'vad' | 'ptt' | 'open';
  threshold_db: number;
  preroll_frames: number;
}

/**
 * 按键说话的设置（B1）。
 *
 * 按键是**按住说话**这个模式的输入设备：换到语音激活或常开，热键会被注销，
 * 按它什么都不会发生（门控也忽略它，见 `audio_core::gate`）。
 */
export interface PttSettings {
  /** 显示用的写法（`Ctrl+Shift+Space`）。 */
  key: string;
  /** 有没有修饰键。没有的话这个键会在**所有**程序里被抢走，界面上要红字提醒。 */
  has_modifier: boolean;
  /** 现在注册着吗（= 按住说话模式 + 已连接）。 */
  registered: boolean;
}

export interface SelfPrivacy {
  mute: boolean;
  deafen: boolean;
}

export interface CertificateChange {
  addr: string;
  known: number[];
  observed: number[];
}

export interface Handlers {
  onCertificateChanged?: (change: CertificateChange) => void;
  onPhase: (phase: Phase, error?: string) => void;
  onChannels: (channels: Channel[], selfChannel: number, defaultChannelUsers?: number) => void;
  onMembers: (members: Member[], selfUserId: number) => void;
  onAudio: (audio: AudioStatus) => void;
  onMeters: (meters: Meters) => void;
  /** 自己的权限位变了（认证时一次，管理员改动时再来）。 */
  onPerms: (perms: number) => void;
  /** 账号列表（管理面板请求之后来一次）。 */
  onAccounts: (accounts: Account[]) => void;
  onAccountPermissions?: (userId: number, perms: number) => void;
  onNet: (net: Net) => void;
  /**
   * 一条非致命提示（服务器拒绝了一次操作）。
   *
   * 它不是错误：连接还在、语音还在，只是这一次请求没被接受。所以界面上是
   * 一条几秒后自己消失的提示条，而不是错误页。
   */
  onNotice: (message: string) => void;
}

/** 后端接口。Tauri 侧与浏览器侧的 Mock 实现同一份。 */
export interface Backend {
  connect(req: ConnectRequest): Promise<void>;
  disconnect(): Promise<void>;
  /**
   * 立刻重连，不等退避睡完。
   *
   * 只对「重连中」有意义：真正的重连由 Rust 侧的监督线程做（它会重起一条会话、
   * 回到原来的频道），这里只是把它的闹钟拨快。
   */
  reconnect(): Promise<void>;
  joinChannel(channelId: number): Promise<void>;
  /** 频道编辑的 Promise 在服务器操作完成后兑现，拒绝原因仅返回这次调用。 */
  createChannel(parentId: number, name: string, flags: number, maxUsers: number): Promise<void>;
  /** 改名 / 人数上限 / 标志位（需要 PERM.MANAGE_CHANNEL）。patch 里没给的项表示不改。 */
  updateChannel(channelId: number, patch: { name?: string; maxUsers?: number; flags?: number }): Promise<void>;
  /** 把频道移到 parentId 下的第 position 位（需要 PERM.MANAGE_CHANNEL）。 */
  moveChannel(channelId: number, parentId: number, position: number): Promise<void>;
  /** 删除频道（连同子树，需要 PERM.MANAGE_CHANNEL）。 */
  deleteChannel(channelId: number): Promise<void>;
  listDevices(): Promise<AudioDevices>;
  /** 只切换一路；null 持续跟随系统默认。实际结果通过 onAudio 更新。 */
  setAudioDevice(input: boolean, selector: string | null): Promise<void>;
  setEchoCancellation(enabled: boolean): Promise<void>;
  setVoice(settings: VoiceSettings): Promise<void>;
  /**
   * 按住 / 松开。
   *
   * 真机上按键**不经过这里**：窗口没焦点时前端收不到 keydown，所以全局热键在 Rust
   * 侧直接推指令（`apps/app/src/ptt.rs`）。这里留给浏览器 Mock 与脚本联调。
   */
  setPtt(held: boolean): Promise<void>;
  /** 按键说话的绑定与注册状态。 */
  pttSettings(): Promise<PttSettings>;
  /** 换一个按键，返回规范化之后的写法。认不出 / 被别的程序占了都会抛错。 */
  setPttKey(key: string): Promise<string>;
  beginPttCapture(): Promise<void>;
  finishPttCapture(key?: string): Promise<void>;
  /**
   * 读出本机全部设置（键值对）。
   *
   * 界面启动时读一次，缺的项用自己的默认值补——后端**不**替界面编默认值，
   * 否则两边各有一套默认值，迟早对不上。
   */
  loadSettings(): Promise<Record<string, string>>;
  /** 存一项设置。 */
  saveSetting(key: string, value: string): Promise<void>;
  setSelf(state: Partial<SelfPrivacy>): Promise<SelfPrivacy>;
  setUser(userId: number, patch: { volume?: number; mute?: boolean; solo?: boolean }): Promise<void>;
  setView(view: View): Promise<void>;
  /** 把别人移到另一个频道（需要 MOVE_ANYONE）。 */
  moveUser(userId: number, channelId: number): Promise<void>;
  /** 服务器静音 / 闭麦别人（需要 MUTE_OTHERS）。 */
  setUserState(userId: number, patch: { server_mute?: boolean; server_deaf?: boolean }): Promise<void>;
  /** 踢出服务器（需要 KICK）。 */
  kickUser(userId: number, reason: string): Promise<void>;
  /** 请求账号列表（需要 ADMIN），结果走 onAccounts。 */
  listUsers(): Promise<void>;
  /** 改某个账号的权限位（需要 ADMIN）。 */
  setUserPerms(userId: number, perms: number): Promise<void>;
  replaceCertificate(change: CertificateChange): Promise<void>;
  forgetAccountToken(addr: string, username: string): Promise<boolean>;
  selftest(kind: 'digital' | 'acoustic'): Promise<void>;
  subscribe(handlers: Handlers): () => void;
}

// ---------------------------------------------------------------- Mock

const HALL = 1;
const DUO = 2;
const DUO_A = 3;
const DUO_B = 4;
const IDLE = 5;
const MUSIC = 6;

const GROUP_COMMON = 10;
const GROUP_IDLE = 11;
const GROUP_EVENT = 12;
const EVENT_FRIDAY = 13;

// 分组用 flags & 8（FLAG_CONTAINER）：不可加入，只用来聚合。
const CHANNELS: Channel[] = [
  { id: GROUP_COMMON, parent: 0, name: '常用', position: 0, max_users: 0, flags: FLAG_CONTAINER, members: 0 },
  { id: HALL, parent: GROUP_COMMON, name: '大厅', position: 0, max_users: 0, flags: 0, members: 3 },
  { id: DUO, parent: GROUP_COMMON, name: '团战', position: 1, max_users: 0, flags: 0, members: 3 },
  { id: DUO_A, parent: DUO, name: '一队', position: 0, max_users: 0, flags: 0, members: 2 },
  { id: DUO_B, parent: DUO, name: '二队', position: 1, max_users: 0, flags: 0, members: 1 },
  { id: GROUP_IDLE, parent: 0, name: '挂机区', position: 1, max_users: 0, flags: FLAG_CONTAINER, members: 0 },
  { id: IDLE, parent: GROUP_IDLE, name: '挂机', position: 0, max_users: 0, flags: 0, members: 1 },
  { id: MUSIC, parent: GROUP_IDLE, name: '听歌', position: 1, max_users: 0, flags: 0, members: 0 },
  { id: GROUP_EVENT, parent: 0, name: '活动', position: 2, max_users: 0, flags: FLAG_CONTAINER, members: 2 },
  { id: EVENT_FRIDAY, parent: GROUP_EVENT, name: '周五局', position: 0, max_users: 0, flags: 0, members: 2 },
];

const SELF = 1;

const mockDevices: AudioDevices = {
  inputs: [{ name: '演示麦克风', selector: 'mock:mic', is_default: true, rates: '48 kHz', supports_48k: true }],
  outputs: [
    { name: '演示扬声器', selector: 'mock:speaker', is_default: true, rates: '48 kHz', supports_48k: true },
    { name: '演示耳机', selector: 'mock:headset', is_default: false, rates: '48 kHz', supports_48k: true },
  ],
  available_chains: ['none', 'highpass,agc2', 'highpass,rnn,agc2'],
};

function mockStream(input: boolean, selector: string | null): AudioStream {
  const devices = input ? mockDevices.inputs : mockDevices.outputs;
  const device = devices.find((d) => selector === null ? d.is_default : d.selector === selector);
  if (!device) throw new Error('所选设备不可用');
  return { name: device.name, sample_rate: 48000, channels: input ? 1 : 2 };
}

/** 同级排序：与 `buildTree` 同一条规则（先 position，再名字）。 */
const byPosition = (a: Channel, b: Channel): number =>
  (a.position - b.position) || a.name.localeCompare(b.name);

/**
 * 浏览器里的假后端：让 `pnpm dev` 不开 Tauri 也能看界面、点交互。
 *
 * 它只模拟**契约**，不模拟音质；数字是为了让布局有真实密度，不是测量值。
 */
export class MockBackend implements Backend {
  #handlers: Handlers | null = null;
  // 频道表是**实例**的：管理动作要真的改它，而模块级的 CHANNELS 是只读的初始值。
  #channels: Channel[] = CHANNELS.map((c) => ({ ...c }));
  #nextId = 100;
  #accountPerms = new Map<number, number>();
  #selfChannel = 0;
  #members: Member[] = [];
  #levels: Record<number, number> = {};
  #meters: Meters = { talking: false, self_level: 0, tx: false, gate: false, vad: 0, frames_sent: 0, chain_ms: 10, levels: {} };
  #frames = 0;
  #sessionGeneration = 0;
  #timers: ReturnType<typeof setInterval>[] = [];
  #voice: VoiceSettings = { mode: 'vad', threshold_db: -38, preroll_frames: 3 };
  #audio: AudioStatus | null = null;
  #ptt = false;
  #pttCapturing = false;
  #sessionActive = false;
  #reconnecting = false;
  #selfPrivacy: SelfPrivacy = { mute: false, deafen: false };
  #pttKey = 'Ctrl+Shift+Space';
  /** Mock 的「本地库」：刷新就没了，但契约与真后端一致。 */
  #settings: Record<string, string> = {};
  // 单独存一份：`Net.budget` / `Net.device` 是可选字段，展开前得有个确定的类型。
  #budget = { capture: 0, chain: 0.08, encode: 0.14, network: 0.3, jitter: 14, playout: 8 };
  #device = { digital_loopback_ms: 34.3, acoustic_loopback_ms: 175.3 };
  #net: Net = {
    jitter_ms: 14,
    jitter_target_ms: 20,
    jitter_max_ms: 60,
    loss: 0,
    rtt_p50: 0.6,
    rtt_p95: 0.8,
    underruns: 0,
    ring_drops: 0,
    kbps: 32,
    tick_hz: 100,
    budget: this.#budget,
    device: this.#device,
  };

  async connect(req: ConnectRequest): Promise<void> {
    const generation = ++this.#sessionGeneration;
    this.#stop();
    this.#voice = req.voice;
    this.#sessionActive = false;
    this.#selfChannel = 0;
    this.#reconnecting = false;
    this.#ptt = false;
    this.#selfPrivacy = { mute: false, deafen: false };
    this.#handlers?.onPhase('authenticating');
    await sleep(280);
    if (generation !== this.#sessionGeneration) return;
    this.#sessionActive = true;
    this.#members = [
      { user_id: SELF, name: '小木', channel_id: HALL, self_mute: false, self_deaf: false, mute: false, solo: false, server_mute: false, volume: 100 },
      { user_id: 2, name: '老K', channel_id: HALL, self_mute: false, self_deaf: false, mute: false, solo: false, server_mute: false, volume: 100 },
      { user_id: 3, name: '阿岚', channel_id: HALL, self_mute: true, self_deaf: false, mute: true, solo: false, server_mute: false, volume: 80 },
    ];
    // Mock 里自己是服主：这样评审时能看见管理面板与右键菜单。
    this.#handlers?.onPerms(this.#accountPerms.get(SELF) ?? 511);
    this.#handlers?.onPhase('connected');
    this.#audio = {
      input: mockStream(true, req.audio?.mic ?? null),
      output: mockStream(false, req.audio?.speaker ?? null),
      chain: req.audio?.chain ?? 'highpass,rnn,agc2',
      echo_cancellation: req.audio?.echo_cancellation ?? false,
      echo_error: null,
      input_fault: null,
      output_fault: null,
    };
    this.#handlers?.onAudio(this.#audio);
    this.#handlers?.onChannels(this.#channels, 0);
    this.#handlers?.onMembers(this.#members, SELF);
    this.#handlers?.onNet(this.#net);
    this.#start();
    await this.joinChannel(HALL);
  }

  async disconnect(): Promise<void> {
    ++this.#sessionGeneration;
    this.#sessionActive = false;
    this.#reconnecting = false;
    this.#ptt = false;
    this.#stop();
    this.#handlers?.onPhase('disconnected');
  }

  async joinChannel(channelId: number): Promise<void> {
    const generation = this.#sessionGeneration;
    this.#handlers?.onPhase('joining');
    await sleep(120);
    if (generation !== this.#sessionGeneration) return;
    for (const m of this.#members) if (m.user_id === SELF) m.channel_id = channelId;
    this.#selfChannel = channelId;
    this.#handlers?.onPhase('in_channel');
    this.#handlers?.onChannels(this.#channels, channelId);
    this.#handlers?.onMembers(this.#members, SELF);
  }

  // 频道管理和真实后端一样通过调用的 Promise 返回结果。
  async createChannel(parentId: number, name: string, flags: number, maxUsers: number): Promise<void> {
    const trimmed = name.trim();
    if (!trimmed || trimmed.length > 32) throw new Error('频道名不能为空，且不超过 32 个字');
    if (parentId !== 0 && !this.#channels.some((c) => c.id === parentId)) throw new Error('父频道不存在');
    this.#validateChannelLimit(maxUsers);
    this.#checkSiblingName(parentId, trimmed);
    const channel: Channel = {
      id: this.#nextId++,
      parent: parentId,
      name: trimmed,
      // 追加到末尾：新频道出现在最后一行的位置，用户不用去找。
      position: this.#channels.filter((c) => c.parent === parentId).length,
      max_users: maxUsers,
      flags,
      members: 0,
    };
    this.#channels = [...this.#channels, channel];
    this.#pushChannels();
  }

  async updateChannel(
    channelId: number,
    patch: { name?: string; maxUsers?: number; flags?: number },
  ): Promise<void> {
    const channel = this.#channels.find((c) => c.id === channelId);
    if (!channel) throw new Error('频道不存在');
    const trimmed = patch.name?.trim();
    if (trimmed !== undefined) {
      if (!trimmed || trimmed.length > 32) throw new Error('频道名不能为空，且不超过 32 个字');
      this.#checkSiblingName(channel.parent, trimmed, channelId);
    }
    if (patch.maxUsers !== undefined) this.#validateChannelLimit(patch.maxUsers);
    if (patch.flags !== undefined && (patch.flags & FLAG_CONTAINER) && !(channel.flags & FLAG_CONTAINER) && channel.members > 0) {
      throw new Error('先把人移到别的频道再设成分组');
    }
    // 每次都给新对象：镜像靠「引用变了」才会重渲染，原地改字段是看不见的。
    this.#channels = this.#channels.map((c) => {
      if (c.id !== channelId) return c;
      return {
        ...c,
        name: trimmed ?? c.name,
        max_users: patch.maxUsers ?? c.max_users,
        flags: patch.flags ?? c.flags,
      };
    });
    this.#pushChannels();
  }

  async moveChannel(channelId: number, parentId: number, position: number): Promise<void> {
    const moved = this.#channels.find((c) => c.id === channelId);
    if (!moved) throw new Error('频道不存在');
    if (parentId !== 0 && !this.#channels.some((c) => c.id === parentId)) throw new Error('目标父频道不存在');
    if (parentId === channelId || this.#isDescendant(parentId, channelId)) {
      throw new Error('不能把频道挪进它自己的子树');
    }
    if (parentId !== moved.parent) this.#checkSiblingName(parentId, moved.name, channelId);
    // 先按服务器会看到的样子算出新顺序（去掉被拖者，再插到 position），
    // 然后整段重排 position——不然会和兄弟撞号，界面顺序取决于名字。
    const siblings = this.#channels.filter((c) => c.parent === parentId && c.id !== channelId).sort(byPosition);
    const at = Math.max(0, Math.min(Math.round(position), siblings.length));
    siblings.splice(at, 0, moved);
    const order = new Map<number, number>(siblings.map((c, index) => [c.id, index]));
    this.#channels = this.#channels.map((c) => {
      if (c.id === channelId) return { ...c, parent: parentId, position: order.get(c.id) ?? 0 };
      return order.has(c.id) ? { ...c, position: order.get(c.id) ?? c.position } : c;
    });
    this.#pushChannels();
  }

  async deleteChannel(channelId: number): Promise<void> {
    if (!this.#channels.some((c) => c.id === channelId)) throw new Error('频道不存在');
    // 连同子树：反复扫一遍，直到没有新的子孙被收进来（频道表很小，不值得建索引）。
    const doomed = new Set<number>([channelId]);
    for (let grew = true; grew; ) {
      grew = false;
      for (const c of this.#channels) {
        if (doomed.has(c.id) || !doomed.has(c.parent)) continue;
        doomed.add(c.id);
        grew = true;
      }
    }
    if (this.#channels.some((c) => doomed.has(c.id) && c.members > 0)) {
      throw new Error('先把频道及子频道内的人移到别的频道');
    }
    this.#channels = this.#channels.filter((c) => !doomed.has(c.id));
    this.#pushChannels();
  }

  #validateChannelLimit(maxUsers: number): void {
    if (!Number.isInteger(maxUsers) || maxUsers < 0 || maxUsers > MAX_CHANNEL_USERS) {
      throw new Error(`人数上限须为 0 到 ${MAX_CHANNEL_USERS} 之间的整数`);
    }
  }

  #checkSiblingName(parent: number, name: string, ignore?: number): void {
    const folded = name.toLowerCase();
    if (this.#channels.some((c) => c.parent === parent && c.id !== ignore && c.name.toLowerCase() === folded)) {
      throw new Error(`同级已经有叫「${name}」的频道了`);
    }
  }

  #pushChannels(): void {
    this.#handlers?.onChannels(this.#channels, this.#selfChannel);
  }

  /** `id` 是不是 `ancestor` 的子孙（含 `ancestor` 本身）。 */
  #isDescendant(id: number, ancestor: number): boolean {
    const seen = new Set<number>();
    let current = this.#channels.find((c) => c.id === id);
    while (current && !seen.has(current.id)) {
      if (current.id === ancestor) return true;
      seen.add(current.id);
      current = this.#channels.find((c) => c.id === current?.parent);
    }
    return false;
  }

  async listDevices(): Promise<AudioDevices> {
    return structuredClone(mockDevices);
  }

  async setAudioDevice(input: boolean, selector: string | null): Promise<void> {
    if (!this.#sessionActive || !this.#audio) throw new Error('还没有连接');
    this.#audio = { ...this.#audio, [input ? 'input' : 'output']: mockStream(input, selector) };
    if (!this.#reconnecting) this.#handlers?.onAudio(this.#audio);
  }

  async setEchoCancellation(enabled: boolean): Promise<void> {
    if (!this.#sessionActive || !this.#audio) throw new Error('还没有连接');
    this.#audio = { ...this.#audio, echo_cancellation: enabled, echo_error: null };
    if (!this.#reconnecting) this.#handlers?.onAudio(this.#audio);
  }

  async setVoice(settings: VoiceSettings): Promise<void> {
    this.#voice = settings;
  }

  async setPtt(held: boolean): Promise<void> {
    this.#ptt = held && this.#canUsePtt();
  }

  async reconnect(): Promise<void> {
    if (!this.#sessionActive) return;
    const generation = this.#sessionGeneration;
    this.#reconnecting = true;
    this.#ptt = false;
    this.#handlers?.onPhase('reconnecting');
    await sleep(600);
    if (generation !== this.#sessionGeneration) return;
    this.#reconnecting = false;
    this.#handlers?.onPhase('in_channel');
    if (this.#audio) this.#handlers?.onAudio(this.#audio);
  }

  #canUsePtt(): boolean {
    return this.#sessionActive && !!this.#selfChannel && !this.#reconnecting && !this.#pttCapturing && this.#voice.mode === 'ptt';
  }

  async pttSettings(): Promise<PttSettings> {
    return {
      key: this.#pttKey,
      has_modifier: this.#pttKey.includes('+'),
      registered: this.#canUsePtt(),
    };
  }

  async setPttKey(key: string): Promise<string> {
    this.#pttKey = key;
    return key;
  }

  async beginPttCapture(): Promise<void> {
    this.#pttCapturing = true;
    this.#ptt = false;
  }

  async finishPttCapture(key?: string): Promise<void> {
    if (!this.#pttCapturing) return;
    this.#pttCapturing = false;
    if (key !== undefined) await this.setPttKey(key);
  }

  async loadSettings(): Promise<Record<string, string>> {
    return { ...this.#settings };
  }

  async saveSetting(key: string, value: string): Promise<void> {
    this.#settings[key] = value;
  }

  async setSelf(state: Partial<SelfPrivacy>): Promise<SelfPrivacy> {
    if (!this.#sessionActive) throw new Error('还没有连接');
    this.#selfPrivacy = { ...this.#selfPrivacy, ...state };
    this.#members = this.#members.map((m) => m.user_id === SELF
      ? { ...m, self_mute: this.#selfPrivacy.mute, self_deaf: this.#selfPrivacy.deafen }
      : m);
    this.#handlers?.onMembers(this.#members, SELF);
    return { ...this.#selfPrivacy };
  }

  async setUser(userId: number, patch: { volume?: number; mute?: boolean; solo?: boolean }): Promise<void> {
    for (const m of this.#members) {
      if (m.user_id !== userId) continue;
      if (patch.volume !== undefined) m.volume = patch.volume;
      if (patch.mute !== undefined) m.mute = patch.mute;
      if (patch.solo !== undefined) m.solo = patch.solo;
    }
    this.#handlers?.onMembers(this.#members, SELF);
  }

  async setView(_view: View): Promise<void> {}

  // Mock 只模拟**契约**：这几个管理动作在浏览器里没有真服务器可打，
  // 所以只把本地那一份成员表改掉，让界面能看出「点下去有反应」。
  async moveUser(userId: number, channelId: number): Promise<void> {
    for (const m of this.#members) if (m.user_id === userId) m.channel_id = channelId;
    this.#handlers?.onMembers(this.#members, SELF);
  }

  async setUserState(userId: number, patch: { server_mute?: boolean; server_deaf?: boolean }): Promise<void> {
    for (const m of this.#members) {
      if (m.user_id === userId && patch.server_mute !== undefined) m.server_mute = patch.server_mute;
    }
    this.#handlers?.onMembers(this.#members, SELF);
  }

  async kickUser(userId: number, _reason: string): Promise<void> {
    this.#members = this.#members.filter((m) => m.user_id !== userId);
    this.#handlers?.onMembers(this.#members, SELF);
  }

  async listUsers(): Promise<void> {
    this.#handlers?.onAccounts(
      this.#members.map((m) => ({
        user_id: m.user_id,
        name: m.name,
        perms: this.#accountPerms.get(m.user_id) ?? (m.user_id === SELF ? 511 : 1),
        anonymous: false,
        online: true,
      })),
    );
  }

  async setUserPerms(userId: number, perms: number): Promise<void> {
    if (!this.#members.some((member) => member.user_id === userId)) throw new Error('没有这个账号');
    this.#accountPerms.set(userId, perms);
    this.#handlers?.onAccountPermissions?.(userId, perms);
    if (userId === SELF) this.#handlers?.onPerms(perms);
  }

  async replaceCertificate(_change: CertificateChange): Promise<void> {}

  async forgetAccountToken(_addr: string, _username: string): Promise<boolean> { return false; }

  async selftest(_kind: 'digital' | 'acoustic'): Promise<void> {}

  subscribe(handlers: Handlers): () => void {
    this.#handlers = handlers;
    return () => {
      this.#handlers = null;
    };
  }

  #start(): void {
    this.#stop();
    // 20 Hz：电平与 VAD。
    this.#timers.push(
      setInterval(() => {
        const t = performance.now() / 1000;
        // 老K 每 6 s 说 3 s；自己按 0.3 的节奏“说话”。
        const kai = t % 6 < 3;
        this.#levels[2] = kai ? 0.45 + 0.3 * Math.abs(Math.sin(t * 3.1)) : 0;
        this.#levels[3] = 0;
        const self = 0.18 + 0.1 * Math.abs(Math.sin(t * 1.7));
        this.#levels[SELF] = self;
        // 假的 VAD：把电平映射成 0–1，让设置页的灵敏度条在浏览器里也会动。
        // 它不模拟音质，只模拟**契约**——门控的判据和真后端是同一套。
        const vad = Math.min(1, self * 2.4);
        const loud = 20 * Math.log10(Math.max(self, 1e-6));
        // 与 `audio_core::TxGate` 同一条判据：按键**只**在按住说话里算数。
        const gate = !this.#selfPrivacy.mute && (
          this.#voice.mode === 'open' ||
          (this.#voice.mode === 'ptt' && this.#ptt) ||
          (this.#voice.mode === 'vad' && vad >= 0.5 && loud >= this.#voice.threshold_db)
        );
        this.#meters = {
          ...this.#meters,
          self_level: self,
          talking: kai,
          vad,
          gate,
          tx: gate && !this.#reconnecting,
          levels: this.#levels,
        };
        if (this.#meters.tx) this.#frames += 1;
        this.#meters.frames_sent = this.#frames;
        this.#handlers?.onMeters(this.#meters);
      }, 50),
    );
    // 1 Hz：网络数字轻微抖动，让面板看起来是活的。
    this.#timers.push(
      setInterval(() => {
        const jitter = 14 + Math.sin(performance.now() / 9000) * 1.5;
        this.#budget = { ...this.#budget, jitter: Math.round(jitter * 10) / 10 };
        this.#net = {
          ...this.#net,
          jitter_ms: this.#budget.jitter,
          budget: this.#budget,
        };
        this.#handlers?.onNet(this.#net);
      }, 1000),
    );
  }

  #stop(): void {
    for (const t of this.#timers) clearInterval(t);
    this.#timers = [];
  }
}

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}
