// Tauri 壳里的真后端：把 `ui/src/lib/ipc.ts` 的 `Backend` 接口接到 Rust 上。
//
// 这里只做三件事：命令转发、事件分派、**字段改名**（Rust 用 `_ms` 后缀，界面不用）。
// 任何业务逻辑都不该长在这一层——它一长，就说明 Rust 侧漏了东西。

import { Channel, invoke } from '@tauri-apps/api/core';
import type {
  Account,
  AudioDevices,
  AudioStatus,
  Backend,
  Channel as ChannelInfo,
  ConnectRequest,
  Handlers,
  Member,
  Meters,
  Net,
  Phase,
  PttSettings,
  View,
  VoiceSettings,
} from './ipc';

// ---------------------------------------------------------------- 线上类型
//
// 对应 `apps/client/src/host.rs` 的 `StateView` / `MetersView` / `NetView`，
// 以及 `apps/app/src/session.rs` 的 `Event`（内部标记 `kind`）。

interface WireState {
  phase: Phase;
  error: string | null;
  self_user_id: number;
  self_channel: number;
  /** 权限位图（ADR-0016）。 */
  perms: number;
  muted: boolean;
  deafened: boolean;
  audio: AudioStatus;
  channels: ChannelInfo[];
  default_channel_users?: number | null;
  members: Member[];
}

interface WireNet {
  jitter_ms: number;
  jitter_target_ms: number;
  jitter_max_ms: number;
  loss: number;
  rtt_p50_ms: number;
  rtt_p95_ms: number;
  underruns: number;
  ring_drops: number;
  pcm_dropped_samples: number;
  kbps: number;
  tick_hz: number;
}

type WireEvent =
  | ({ kind: 'state' } & WireState)
  | ({ kind: 'meters' } & Meters)
  | ({ kind: 'net' } & WireNet)
  | { kind: 'accounts'; accounts: Account[] }
  | { kind: 'account_permissions'; user_id: number; perms: number }
  | { kind: 'notice'; message: string }
  | ({ kind: 'certificate_changed' } & import('./ipc').CertificateChange)
  | { kind: 'phase'; phase: Phase; error: string | null };

/** 真后端。 */
export class TauriBackend implements Backend {
  #handlers: Handlers | null = null;
  #events: Channel<WireEvent> | null = null;

  async connect(req: ConnectRequest): Promise<void> {
    // 重新连接时先把上一条通道摘掉：旧会话已经停了，它的推送不该再进界面。
    if (this.#events) {
      this.#events.onmessage = () => {};
      this.#events = null;
    }
    this.#handlers?.onPhase('authenticating');
    const events = new Channel<WireEvent>();
    events.onmessage = (event) => {
      if (this.#events === events) this.#dispatch(event);
    };
    this.#events = events;
    try {
      // `trust` 不传：v1 的信任策略是 TOFU（第一次记住指纹、变了就拒绝），
      // 由 Rust 侧落盘，界面上还没有「手抄指纹」这一步。
      await invoke('connect', {
        request: { addr: req.addr, identity: req.identity, voice: req.voice, audio: req.audio },
        events,
      });
    } catch (error) {
      if (this.#events === events) this.#handlers?.onPhase('error', String(error));
      throw error;
    }
  }

  async disconnect(): Promise<void> {
    const events = this.#events;
    this.#events = null;
    try {
      await invoke('disconnect');
    } catch (error) {
      if (!this.#events) this.#events = events;
      throw error;
    }
    if (events) events.onmessage = () => {};
    if (!this.#events) this.#handlers?.onPhase('disconnected');
  }

  /** 重连期间那颗「立即重试」：让监督线程别再等退避，现在就连。 */
  async reconnect(): Promise<void> {
    await invoke('reconnect');
  }

  async joinChannel(channelId: number): Promise<void> {
    await invoke('join_channel', { channelId });
  }

  async createChannel(parentId: number, name: string, flags: number, maxUsers: number): Promise<void> {
    await invoke('create_channel', { parentId, name, flags, maxUsers });
  }

  /**
   * 只把**给了的**项传下去：Rust 侧是 `Option`，缺 key 才是 `None`。
   *
   * 传 `undefined` 会被 Tauri 序列化成 `null`，那在 Rust 里同样是 `None`——
   * 但显式省略更直白，也不依赖 IPC 层的 null 处理。
   */
  async updateChannel(
    channelId: number,
    patch: { name?: string; maxUsers?: number; flags?: number },
  ): Promise<void> {
    await invoke('update_channel', {
      channelId,
      ...(patch.name === undefined ? {} : { name: patch.name }),
      ...(patch.maxUsers === undefined ? {} : { maxUsers: patch.maxUsers }),
      ...(patch.flags === undefined ? {} : { flags: patch.flags }),
    });
  }

  async moveChannel(channelId: number, parentId: number, position: number): Promise<void> {
    await invoke('move_channel', { channelId, parentId, position });
  }

  async deleteChannel(channelId: number): Promise<void> {
    await invoke('delete_channel', { channelId });
  }

  async listDevices(): Promise<AudioDevices> {
    return invoke<AudioDevices>('list_devices');
  }

  async setAudioDevice(input: boolean, selector: string | null): Promise<void> {
    await invoke('set_audio_device', { input, selector });
  }

  async setEchoCancellation(enabled: boolean): Promise<void> {
    await invoke('set_echo_cancellation', { enabled });
  }

  /** 上行语音模式只改本机的发包时机；连接之前的设置跟着 connect 一起下去。 */
  async setVoice(settings: VoiceSettings): Promise<void> {
    await invoke('set_voice', {
      mode: settings.mode,
      thresholdDb: settings.threshold_db,
      prerollFrames: settings.preroll_frames,
    });
  }

  async setPtt(held: boolean): Promise<void> {
    await invoke('set_ptt', { held });
  }

  /**
   * 按键说话（B1）。
   *
   * 注册 / 注销全在 Rust 侧：按住说话模式下连上服务器就注册，换走或断线就注销。
   * 界面这边只能「读状态」和「换键」——它连 keydown 都收不到（窗口没焦点时）。
   */
  async pttSettings(): Promise<PttSettings> {
    return invoke<PttSettings>('ptt_settings');
  }

  async setPttKey(key: string): Promise<string> {
    return invoke<string>('set_ptt_key', { key });
  }

  async beginPttCapture(): Promise<void> {
    await invoke('begin_ptt_capture');
  }

  async finishPttCapture(key?: string): Promise<void> {
    await invoke('finish_ptt_capture', { key });
  }

  async loadSettings(): Promise<Record<string, string>> {
    return invoke<Record<string, string>>('load_settings');
  }

  async saveSetting(key: string, value: string): Promise<void> {
    await invoke('save_setting', { key, value });
  }

  async moveUser(userId: number, channelId: number): Promise<void> {
    await invoke('move_user', { userId, channelId });
  }

  async setUserState(
    userId: number,
    patch: { server_mute?: boolean; server_deaf?: boolean },
  ): Promise<void> {
    await invoke('set_user_state', {
      userId,
      serverMute: patch.server_mute,
      serverDeaf: patch.server_deaf,
    });
  }

  async kickUser(userId: number, reason: string): Promise<void> {
    await invoke('kick_user', { userId, reason });
  }

  async listUsers(): Promise<void> {
    await invoke('list_users');
  }

  async setUserPerms(userId: number, perms: number): Promise<void> {
    await invoke('set_user_perms', { userId, perms });
  }

  async setSelf(state: Partial<import('./ipc').SelfPrivacy>): Promise<import('./ipc').SelfPrivacy> {
    return invoke('set_self', state);
  }

  async setUser(
    userId: number,
    patch: { volume?: number; mute?: boolean; solo?: boolean },
  ): Promise<void> {
    await invoke('set_user', {
      userId,
      volume: patch.volume,
      mute: patch.mute,
      solo: patch.solo,
    });
  }

  /** 视图偏好是纯界面状态，不进 Rust。 */
  async setView(_view: View): Promise<void> {}

  async replaceCertificate(change: import('./ipc').CertificateChange): Promise<void> {
    await invoke('replace_certificate', { change });
  }

  async forgetAccountToken(addr: string, username: string): Promise<boolean> {
    return invoke('forget_account_token', { addr, username });
  }

  async selftest(kind: 'digital' | 'acoustic'): Promise<void> {
    // Rust 侧如实返回一条错误（自检链路还没拼进会话），由调用方显示出来。
    await invoke('selftest', { kind });
  }

  subscribe(handlers: Handlers): () => void {
    this.#handlers = handlers;
    return () => {
      this.#handlers = null;
    };
  }

  #dispatch(event: WireEvent): void {
    const handlers = this.#handlers;
    if (!handlers) return;
    switch (event.kind) {
      case 'state':
        handlers.onPhase(event.phase, event.error ?? undefined);
        handlers.onChannels(event.channels, event.self_channel, event.default_channel_users ?? undefined);
        handlers.onMembers(event.members, event.self_user_id);
        handlers.onAudio(event.audio);
        handlers.onPerms(event.perms);
        break;
      case 'meters':
        handlers.onMeters(event);
        break;
      case 'net':
        handlers.onNet(toNet(event));
        break;
      case 'accounts':
        handlers.onAccounts(event.accounts);
        break;
      case 'account_permissions':
        handlers.onAccountPermissions?.(event.user_id, event.perms);
        break;
      case 'certificate_changed':
        handlers.onCertificateChanged?.({ addr: event.addr, known: event.known, observed: event.observed });
        break;
      case 'notice':
        handlers.onNotice(event.message);
        break;
      case 'phase':
        // 重连期间没有快照可推（没有会话），所以只有阶段。
        handlers.onPhase(event.phase, event.error ?? undefined);
        break;
    }
  }
}

/** Rust 的 `NetView` → 界面的 `Net`（改名 + 舍入）。 */
function toNet(wire: WireNet): Net {
  return {
    jitter_ms: wire.jitter_ms,
    jitter_target_ms: wire.jitter_target_ms,
    jitter_max_ms: wire.jitter_max_ms,
    loss: wire.loss,
    rtt_p50: wire.rtt_p50_ms,
    rtt_p95: wire.rtt_p95_ms,
    underruns: wire.underruns,
    ring_drops: wire.ring_drops,
    pcm_dropped_samples: wire.pcm_dropped_samples,
    kbps: Math.round(wire.kbps * 10) / 10,
    tick_hz: wire.tick_hz,
  };
}
