<script lang="ts">
  import { untrack } from 'svelte';
  import ConnectScreen from './components/ConnectScreen.svelte';
  import ContextMenu from './components/ContextMenu.svelte';
  import RoomScreen from './components/RoomScreen.svelte';
  import SettingsScreen from './components/SettingsScreen.svelte';
  import { backend } from './lib/backend';
  import { DEFAULT_CHANNEL_USERS } from './lib/ipc';
  import { menu } from './lib/menu.svelte';
  import { app } from './lib/state.svelte';
  import { refreshPtt, resetSelfPrivacy } from './lib/voice-actions';

  function hasRoomSession(): boolean {
    return app.phase === 'connected' || app.phase === 'in_channel' || app.phase === 'joining';
  }

  // 后端事件 → 镜像。低频事件走这里；高频电平也在同一条流上（Tauri 侧是 Channel<T>）。
  backend.subscribe({
    onPhase(phase, error) {
      // 启动完成后，已连接的大厅和频道都可以替换重连横幅。
      const transient = phase === 'authenticating' || phase === 'joining';
      if (app.phase === 'reconnecting' && transient) return;
      app.phase = phase;
      app.error = error;
      if (phase === 'authenticating' || phase === 'disconnected') app.certificateChange = null;
      if (phase === 'authenticating' || phase === 'reconnecting' || phase === 'disconnected' || phase === 'error') {
        app.resetSessionDetails();
        menu.close();
      }
      // 主动断开或最终失败后离开房间。自动重连沿用上一条会话的本机状态。
      if (phase === 'authenticating' || phase === 'disconnected' || phase === 'error') {
        resetSelfPrivacy();
        app.pttRegistered = false;
      } else if (phase === 'in_channel' || phase === 'connected') {
        // 连上了才会注册按键：按住说话需要一条活着的会话。
        void refreshPtt();
      }
    },
    onChannels(channels, selfChannel, defaultChannelUsers) {
      app.channels = channels;
      app.selfChannel = selfChannel;
      app.defaultChannelUsers = defaultChannelUsers ?? DEFAULT_CHANNEL_USERS;
    },
    onMembers(members, selfUserId) {
      app.members = members;
      app.selfUserId = selfUserId;
    },
    onAudio(audio) {
      if (hasRoomSession()) app.audio = audio;
    },
    onMeters(meters) {
      if (hasRoomSession()) app.meters = meters;
    },
    onPerms(perms) {
      app.perms = perms;
    },
    onAccounts(accounts) {
      if (hasRoomSession()) app.accounts = accounts;
    },
    onAccountPermissions(userId, perms) {
      if (hasRoomSession() && app.accounts) {
        app.accounts = app.accounts.map((account) => account.user_id === userId ? { ...account, perms } : account);
      }
    },
    onNet(net) {
      if (hasRoomSession()) app.net = net;
    },
    onNotice(message) {
      // 频道编辑由对应的 IPC 完成，底部提示只显示独立通知。
      app.notify(message);
    },
    onCertificateChanged(change) {
      app.certificateChange = change;
    },
  });

  // 开发/评审用：?autoconnect=1&view=list&panel=1 直接把界面推进到房间状态。
  // 只影响浏览器里的 Mock，Tauri 侧不会读到这些参数。
  $effect(() => {
    if (!settingsLoaded) return;
    const q = new URLSearchParams(location.search);
    if (q.get('view') === 'list') app.view = 'list';
    if (q.get('panel') === '1') app.panelOpen = true;
    const collapse = q.get('collapse');
    if (collapse) app.collapsed = collapse.split(',').map(Number);
    if (q.get('autoconnect') === '1') {
      untrack(() => void backend.connect({
        addr: app.addr,
        identity: { kind: 'anonymous' },
        trust: { kind: 'remember', fingerprint: 'dev' },
        voice: app.voice,
        audio: app.audioSettings,
      }));
    }
  });
  const inRoom = $derived(hasRoomSession() || app.phase === 'reconnecting');
  let disconnecting = $state(false);

  function openAudioSettings(): void {
    menu.close();
    app.openSettings('audio');
  }

  async function disconnect(): Promise<void> {
    if (disconnecting) return;
    disconnecting = true;
    try {
      await backend.disconnect();
      app.settingsOpen = false;
    } catch (error) {
      app.notify(`断开失败：${error}`);
    } finally {
      disconnecting = false;
    }
  }

  // 按键说话（B1）：界面**不监听键盘**。
  //
  // 窗口没焦点时（人在游戏里）前端根本收不到 keydown，而那正是按住说话要解决的场景。
  // 所以按键的注册与「按下 / 松开」都在 Rust 侧（`apps/app/src/ptt.rs` 的全局热键），
  // 这里只把当前绑定的键读回来显示。顺带一提，原来那段「任何模式下 Space 都强制发送」
  // 的监听已经删掉——按键现在只属于按住说话，见 `audio_core::gate` 的模块文档。
  $effect(() => {
    void refreshPtt();
  });

  // ---------------------------------------------------------------- 设置落盘（B4）
  //
  const SETTING_KEYS = [
    'voice_mode', 'voice_threshold', 'view', 'addr', 'audio_mic', 'audio_speaker', 'audio_chain', 'audio_echo_cancellation',
  ] as const;
  let settingsLoaded = $state(false);
  let saveTimer: ReturnType<typeof setTimeout> | undefined;

  $effect(() => {
    void backend
      .loadSettings()
      .then((saved) => {
        const mode = saved.voice_mode;
        if (mode === 'vad' || mode === 'ptt' || mode === 'open') {
          app.voice = { ...app.voice, mode };
        }
        const threshold = Number(saved.voice_threshold);
        if (saved.voice_threshold && Number.isFinite(threshold)) {
          app.voice = { ...app.voice, threshold_db: threshold };
        }
        if (saved.view === 'grid' || saved.view === 'list') app.view = saved.view;
        if (saved.addr) app.addr = saved.addr;
        app.mic = saved.audio_mic || null;
        app.speaker = saved.audio_speaker || null;
        if (saved.audio_chain) app.chain = saved.audio_chain;
        app.echoCancellation = saved.audio_echo_cancellation === 'true';
      })
      .catch(() => {
        // 读不到就用默认值：一个存坏的库不该让界面起不来。
      })
      .finally(() => {
        settingsLoaded = true;
      });
  });

  // 变了就写回去。400 ms 防抖：灵敏度滑杆拖一下会连着改几十次。
  $effect(() => {
    const snapshot: Record<(typeof SETTING_KEYS)[number], string> = {
      voice_mode: app.voice.mode,
      voice_threshold: String(app.voice.threshold_db),
      view: app.view,
      addr: app.addr,
      audio_mic: app.mic ?? '',
      audio_speaker: app.speaker ?? '',
      audio_chain: app.chain,
      audio_echo_cancellation: String(app.echoCancellation),
    };
    if (!settingsLoaded) return;
    clearTimeout(saveTimer);
    saveTimer = setTimeout(() => {
      for (const key of SETTING_KEYS) {
        void backend.saveSetting(key, snapshot[key]).catch(() => {});
      }
    }, 400);
  });
</script>

<!-- 保留登录表单与错误提示，用户可以改完音频设置后接着连接。 -->
<div class="connect-screen" hidden={inRoom || app.settingsOpen}>
  {#if settingsLoaded}
    <ConnectScreen onsettings={openAudioSettings} />
  {/if}
</div>

{#if app.settingsOpen}
  <SettingsScreen
    onclose={() => (app.settingsOpen = false)}
    ondisconnect={inRoom ? disconnect : undefined}
    {disconnecting}
  />
{:else if inRoom}
  <RoomScreen onsettings={openAudioSettings} ondisconnect={disconnect} {disconnecting} />
{/if}

<ContextMenu />

{#if app.notice}
  <!-- 非致命提示：浮在底部中央，3 秒后自己消失（计时在 app.notify 里）。
       `role="status"` 让读屏软件念出来，但不用抢焦点。 -->
  <div class="toast" role="status">{app.notice}</div>
{/if}
