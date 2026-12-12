<script lang="ts">
  import { onDestroy, untrack } from 'svelte';
  import { backend } from '../lib/backend';
  import { audioChainLabel, audioFaultLabel } from '../lib/format';
  import type { AudioDevices, AudioStream } from '../lib/ipc';
  import AccountsPanel from './AccountsPanel.svelte';
  import { app, PERM } from '../lib/state.svelte';
  import { changePttCapture, refreshPtt, setEchoCancellation, setSelfPrivacy } from '../lib/voice-actions';

  let { onclose, ondisconnect, disconnecting }: {
    onclose: () => void;
    ondisconnect?: () => Promise<void>;
    disconnecting: boolean;
  } = $props();

  const canAdmin = $derived(app.can(PERM.ADMIN));

  type Tier = { id: string; name: string; desc: string; latency: string };
  const tiers: Tier[] = [
    { id: 'none', name: '直通', desc: '不做高通、降噪和自动增益。', latency: '0 ms' },
    { id: 'highpass,agc2', name: '高通 + AGC2', desc: '去掉低频隆隆声，把电平拉平。无降噪。', latency: '0 ms' },
    { id: 'highpass,rnn,agc2', name: '+ RNNoise', desc: '压键盘、风扇、椅擦。', latency: '10 ms' },
    { id: 'highpass,dfn3,agc2', name: '+ DFN3', desc: '质量档，跑在工作线程上。', latency: '30 + 20 ms' },
  ];

  let devices = $state<AudioDevices | null>(null);
  let deviceError = $state('');
  let scanningDevices = $state(false);
  let scanId = 0;
  const directions = $derived([
    { id: 'mic', label: '麦克风', list: devices?.inputs ?? [], stream: app.audio?.input, fault: app.audio?.input_fault },
    { id: 'speaker', label: '扬声器', list: devices?.outputs ?? [], stream: app.audio?.output, fault: app.audio?.output_fault },
  ] as const);
  let switching = $state({ mic: false, speaker: false });
  const echoStatus = $derived.by(() => {
    if (app.phase === 'reconnecting') return '重连后生效';
    if (!ondisconnect) return '连接后生效';
    if (app.echoPending) return '正在切换…';
    if (app.audio?.echo_error) return `回声消除不可用：${app.audio.echo_error}`;
    if (app.audio?.echo_cancellation) return '已生效';
    if (!app.echoCancellation) return '已关闭';
    if (app.phase === 'connected') return '进入频道后生效';
    return !app.audio?.input || !app.audio.output ? '等待音频设备' : '等待启用';
  });

  async function selectDevice(id: 'mic' | 'speaker', select: HTMLSelectElement): Promise<void> {
    const selector = select.value || null;
    switching[id] = true;
    try {
      if (ondisconnect) await backend.setAudioDevice(id === 'mic', selector);
      app[id] = selector;
    } catch (error) {
      select.value = app[id] ?? '';
      app.notify(`切换${id === 'mic' ? '麦克风' : '扬声器'}失败：${error}`);
    } finally {
      switching[id] = false;
    }
  }

  async function refreshDevices(): Promise<void> {
    const scan = ++scanId;
    scanningDevices = true;
    deviceError = '';
    try {
      const result = await backend.listDevices();
      if (scan === scanId) devices = result;
    } catch (error) {
      if (scan === scanId) deviceError = String(error);
    } finally {
      if (scan === scanId) scanningDevices = false;
    }
  }

  // 房间快照会反复替换 audio；只在选择或实际设备变化时重新枚举。
  const deviceKey = $derived(app.settingsTab === 'audio'
    ? JSON.stringify([app.mic, app.speaker, app.audio?.input?.name, app.audio?.output?.name]) : null);
  $effect(() => {
    if (deviceKey === null) return;
    let timer: ReturnType<typeof setTimeout>;
    function scheduleScan() {
      clearTimeout(timer);
      timer = setTimeout(() => void refreshDevices(), 150);
    }
    scheduleScan();
    navigator.mediaDevices?.addEventListener('devicechange', scheduleScan);
    return () => {
      clearTimeout(timer);
      navigator.mediaDevices?.removeEventListener('devicechange', scheduleScan);
    };
  });

  function describeStream(stream: AudioStream | null | undefined): string {
    return stream ? `${stream.name} · ${stream.sample_rate / 1000} kHz · ${stream.channels} 声道` : '未打开';
  }

  const modes = [
    { id: 'vad', label: '语音激活' },
    { id: 'ptt', label: '按住说话' },
    { id: 'open', label: '常开' },
  ] as const;

  // 设置立刻生效（会话每个 tick 拉一次指令，延迟上限 10 ms）。
  // 失败不吞掉：显示出来，否则用户会以为改了其实没改。
  let failure = $state('');

  async function push(): Promise<void> {
    try {
      await backend.setVoice(app.voice);
      failure = '';
      // 换模式会连带注册 / 注销全局按键，注册状态要跟着刷新。
      await refreshPtt();
    } catch (error) {
      failure = String(error);
    }
  }

  // ---------------------------------------------------------------- 按键说话（B1）
  //
  // 键的真身在 Rust 侧：它注册全局热键、落库、换模式时注销。这里只做两件事：
  // 显示当前的键、把用户按下的组合拼成插件认的写法交给它。
  let capturePhase = $state<'idle' | 'pausing' | 'capturing' | 'restoring'>('idle');
  let keyError = $state('');
  let capturedKey: { code: string; spec: string } | undefined;
  let destroyed = false;

  async function beginCapture(): Promise<void> {
    if (capturePhase !== 'idle') return;
    keyError = '';
    capturePhase = 'pausing';
    try {
      await changePttCapture(true);
      if (capturePhase !== 'pausing') return;
      app.pttRegistered = false;
      capturePhase = 'capturing';
    } catch (error) {
      if (capturePhase !== 'pausing') return;
      keyError = String(error);
      capturePhase = 'idle';
      await refreshPtt();
    }
  }

  async function finishCapture(key?: string): Promise<void> {
    if (capturePhase === 'idle' || capturePhase === 'restoring') return;
    capturedKey = undefined;
    capturePhase = 'restoring';
    try {
      await changePttCapture(false, key);
    } catch (error) {
      if (destroyed || app.settingsTab !== 'audio') app.notify(`恢复全局按键失败：${error}`);
      else keyError = String(error);
    } finally {
      await refreshPtt();
      capturePhase = 'idle';
    }
  }

  onDestroy(() => {
    destroyed = true;
    void finishCapture();
  });

  $effect(() => {
    if (app.settingsTab !== 'audio') untrack(() => void finishCapture());
  });

  /**
   * 把一次 keydown 拼成插件认的组合写法。
   *
   * 用 `event.code`（物理键位）而不是 `key`：`key` 会随输入法、Shift、键盘布局变，
   * 而全局热键是按物理键注册的。修饰键单独按下时返回 `null`，等真正的主键。
   */
  function specOf(event: KeyboardEvent): string | null {
    if (/^(Control|Shift|Alt|Meta)(Left|Right)$/.test(event.code)) return null;
    const parts: string[] = [];
    if (event.ctrlKey) parts.push('Ctrl');
    if (event.altKey) parts.push('Alt');
    if (event.shiftKey) parts.push('Shift');
    if (event.metaKey) parts.push('Super');
    parts.push(event.code);
    return parts.join('+');
  }

  function onCaptureKey(event: KeyboardEvent): void {
    if (capturePhase !== 'pausing' && capturePhase !== 'capturing') return;
    event.preventDefault();
    event.stopPropagation();
    if (event.code === 'Escape') {
      void finishCapture();
      return;
    }
    if (capturePhase !== 'capturing' || event.repeat || capturedKey || event.isComposing) return;
    const spec = specOf(event);
    if (spec !== null) capturedKey = { code: event.code, spec };
  }

  function onCaptureRelease(event: KeyboardEvent): void {
    if (capturePhase !== 'capturing') return;
    event.preventDefault();
    event.stopPropagation();
    // 等主键松开再注册，避免这次录键本身变成「按住说话」。
    if (capturedKey?.code === event.code) void finishCapture(capturedKey.spec);
  }

  function setMode(mode: 'vad' | 'ptt' | 'open'): void {
    app.voice = { ...app.voice, mode };
    void push();
  }

  function setThreshold(value: number): void {
    app.voice = { ...app.voice, threshold_db: value };
    void push();
  }

  // 处理链给的 VAD 概率（0–1）。`1` 也可能表示「这条链没有 VAD」，
  // 所以这里只把它当**参考**显示，不当成「一定在说话」。
  const vad = $derived(app.meters.vad ?? 0);
  const gate = $derived(app.meters.gate ?? false);
  const transmitStatus = $derived(
    app.phase === 'reconnecting' ? '重连中 · 未发送'
      : app.audio?.input_fault ? `麦克风${audioFaultLabel(app.audio.input_fault)} · 未发送`
        : !app.canSetSelfPrivacy ? '未连接'
          : app.selfMute ? '已静音 · 未发送'
            : app.meters.tx ? '正在发送'
              : '未发送',
  );
</script>

<svelte:window onkeydown={onCaptureKey} onkeyup={onCaptureRelease} onblur={() => void finishCapture()} />

<div class="settings">
  <header class="top">
    <div class="brand">
      <span class="nm">静队</span><span class="en">设置</span>
    </div>
    <div class="top-right">
      <span class="chip mono">0.1.0</span>
      {#if app.canSetSelfPrivacy}
        <button class="act" type="button" class:on={app.selfMute} aria-pressed={app.selfMute}
          onclick={() => void setSelfPrivacy({ mute: !app.selfMute })} disabled={app.selfPrivacyPending}>
          {app.selfMute ? '取消静音' : '静音'}
        </button>
        <button class="act" type="button" class:on={app.deafen} aria-pressed={app.deafen}
          onclick={() => void setSelfPrivacy({ deafen: !app.deafen })} disabled={app.selfPrivacyPending}>
          {app.deafen ? '取消闭听' : '闭听'}
        </button>
      {/if}
      {#if ondisconnect}
        <button class="btn" type="button" onclick={ondisconnect} disabled={disconnecting}>
          {disconnecting ? '正在断开…' : '断开'}
        </button>
      {/if}
      <button class="icon-btn" title="返回" onclick={onclose}>✕</button>
    </div>
  </header>

  <div class="set-body">
    <nav class="set-nav">
      <button class="it" class:on={app.settingsTab === 'audio'} onclick={() => (app.settingsTab = 'audio')}>音频</button>
      <button class="it" disabled>网络</button>
      <button
        class="it"
        class:on={app.settingsTab === 'server'}
        class:off={!canAdmin}
        title={canAdmin ? '' : '需要管理员权限'}
        disabled={!canAdmin}
        onclick={() => (app.settingsTab = 'server')}
      >
        服务器
      </button>
      <button class="it" disabled>关于</button>
    </nav>

    {#if app.settingsTab === 'server'}
      <AccountsPanel />
    {:else}
      <div class="set-main">
      <h2>音频</h2>

      <div class="group">
        <div class="g-h">设备</div>
        {#each directions as direction (direction.id)}
          {@const selector = app[direction.id]}
          {@const systemDefault = direction.list.find((device) => device.is_default)}
          <div class="field">
            <label class="lb" for={direction.id}>{direction.label}</label>
            <select
              class="sel"
              id={direction.id}
              value={selector ?? ''}
              disabled={switching[direction.id] || disconnecting || app.phase === 'authenticating'}
              onchange={(event) => void selectDevice(direction.id, event.currentTarget)}
            >
              <option value="">系统默认{systemDefault ? ` · ${systemDefault.name}` : ''}</option>
              {#if selector && !direction.list.some((device) => device.selector === selector)}
                <option value={selector} disabled>{devices ? '已选设备当前不可用' : '已选设备'}</option>
              {/if}
              {#each direction.list as device}
                <option value={device.selector ?? ''} disabled={!device.selector || !device.supports_48k}>
                  {device.name}（{device.rates}）{device.supports_48k ? '' : ' · 无可用的 48 kHz 配置'}
                </option>
              {/each}
            </select>
          </div>
          <div class="field">
            <span class="lb"></span>
            <div class="tiny">
              {#if direction.fault}
                <div class="warn" role="status">{direction.label}{audioFaultLabel(direction.fault)}：{direction.fault.message}</div>
              {:else}
                本次会话：{describeStream(direction.stream)}
                {#if devices && !scanningDevices && !deviceError && selector && !direction.list.some((device) => device.selector === selector && device.supports_48k)}
                  <div class="warn" role="status">已选设备不可用。请选择系统默认或其他可用设备。</div>
                {/if}
              {/if}
            </div>
          </div>
        {/each}
        <div class="field">
          <span class="lb"></span>
          <button class="btn" onclick={() => void refreshDevices()} disabled={scanningDevices}>
            {scanningDevices ? '正在扫描…' : '刷新设备'}
          </button>
          {#if deviceError}<span class="tiny warn" role="alert">枚举设备失败：{deviceError}</span>{/if}
        </div>
        <div class="tiny">
          设备需支持 48 kHz。{app.phase === 'reconnecting' ? '重连后使用所选设备。' : ondisconnect ? '更换设备立即生效。' : ''}
        </div>
      </div>

      <div class="group">
        <div class="g-h">回声消除</div>
        <div class="field">
          <label class="lb" for="echo-cancellation">启用回声消除</label>
          <div class="echo-control">
            <button id="echo-cancellation" class="echo-switch" type="button" role="switch"
              aria-checked={app.echoCancellation} aria-describedby="echo-status"
              aria-label="启用回声消除" title="启用回声消除"
              disabled={app.echoPending || disconnecting || app.phase === 'authenticating'}
              onclick={() => void setEchoCancellation(!app.echoCancellation)}></button>
            <span class="tiny" id="echo-status" role="status" class:echo-error={!!app.audio?.echo_error}>{echoStatus}</span>
          </div>
        </div>
        <div class="tiny">外放时建议开启，使用耳机时建议关闭。{app.audio?.echo_cancellation ? '额外算法延迟约 9 ms。' : ''}</div>
      </div>

      <div class="group">
        <div class="g-h">处理档（上行）</div>
        <div class="cards">
          {#each tiers as t (t.id)}
            {@const available = devices?.available_chains.includes(t.id) ?? false}
            <button class="card" class:on={app.chain === t.id} disabled={!available} onclick={() => (app.chain = t.id)}>
              <div class="t">{t.name}{#if devices && !available}<span class="badge">当前版本不可用</span>{/if}</div>
              <div class="d">{t.desc}</div>
              <div class="m"><span><em>算法延迟</em>{t.latency}</span></div>
            </button>
          {/each}
        </div>
        <div class="tiny">本次会话处理档：{audioChainLabel(app.audio)}。处理档在下次手动连接时生效。</div>
      </div>

      <div class="group">
        <div class="g-h">说话方式</div>
        <div class="field">
          <span class="lb">方式</span>
          <div class="seg-ctl" style="max-width:460px">
            {#each modes as m (m.id)}
              <button class:on={app.voice.mode === m.id} onclick={() => setMode(m.id)}>{m.label}</button>
            {/each}
          </div>
        </div>
        <div class="field">
          <span class="lb"></span>
          <div class="tiny" style="max-width:620px">
            <b style="color:var(--tx2)">语音激活</b>：检测到你在说话才发，静默时每 200 ms 只发一个保活标记；开门时补发前 30 ms，不吃爆破音的起头。
            <b style="color:var(--tx2)">常开</b>：一直发，对方能听到键盘、风扇、呼吸——只适合安静房间加耳麦。
            <b style="color:var(--tx2)">按住说话</b>：最可控，但对局里手忙。按住你设的键才发，松手当帧就停。
          </div>
        </div>
        <div class="field">
          <span class="lb">按键</span>
          <div style="display:flex;align-items:center;gap:10px;flex-wrap:wrap">
            <button
              class="btn"
              class:on={capturePhase === 'capturing'}
              onclick={() => void beginCapture()}
              disabled={capturePhase !== 'idle'}
            >
              {capturePhase === 'pausing' ? '正在暂停全局按键…'
                : capturePhase === 'capturing' ? '按下并松开组合键…'
                  : capturePhase === 'restoring' ? '正在恢复全局按键…'
                    : app.pttKey}
            </button>
            <span class="chip" class:live={capturePhase === 'idle' && app.pttRegistered}>
              {capturePhase === 'capturing' ? '全局按键已暂停' : app.pttRegistered ? '已注册 · 任何窗口都有效' : '未注册'}
            </span>
            {#if capturePhase === 'capturing'}
              <span class="tiny">Esc 取消</span>
            {/if}
          </div>
        </div>
        <div class="field">
          <span class="lb"></span>
          <div class="tiny" style="max-width:620px">
            按键只属于<b style="color:var(--tx2)">按住说话</b>：换成语音激活或常开，这个键会被系统收回去，按它什么都不会发生。
            它是<b style="color:var(--tx2)">全局</b>热键——任何程序在前台都有效（人在游戏里也能说话），代价是那个组合在别处就没了：
            别用空格或单个字母，否则别处就打不出它。
          </div>
        </div>
        {#if !app.pttHasModifier}
          <div class="field">
            <span class="lb"></span>
            <div class="tiny" style="color:var(--warn)">
              ⚠「{app.pttKey}」没有修饰键：它在所有程序里都会被抢走。
            </div>
          </div>
        {/if}
        {#if keyError}
          <div class="field">
            <span class="lb"></span>
            <div class="tiny" style="color:var(--warn)">改键失败：{keyError}</div>
          </div>
        {/if}
        <div class="field">
          <span class="lb">灵敏度</span>
          <div style="display:flex;align-items:center;gap:12px">
            <input
              type="range"
              min="-60"
              max="-10"
              step="1"
              value={app.voice.threshold_db}
              oninput={(event) => setThreshold(Number(event.currentTarget.value))}
              style="width:280px"
            />
            <span class="mono" style="font-size:11px;color:var(--tx3)">门限 {app.voice.threshold_db} dBFS</span>
          </div>
        </div>
        <div class="field">
          <span class="lb">现在</span>
          <div style="display:flex;align-items:center;gap:12px">
            <div class="vad-bar" aria-label="VAD 概率">
              <i style="width:{Math.round(vad * 100)}%"></i>
            </div>
            <span class="mono" style="font-size:11px;color:var(--tx3)">VAD {vad.toFixed(2)}</span>
            <span class="chip">门控{gate && !app.audio?.input_fault ? '开启' : '关闭'}</span>
            <span class="chip" class:live={transmitStatus === '正在发送'}>{transmitStatus}</span>
          </div>
        </div>
        <div class="field">
          <span class="lb"></span>
          <div class="tiny" style="max-width:620px">
            判据是「电平过门限 <b style="color:var(--tx2)">且</b> VAD 概率过线」，所以风扇吹到门限也不会开门；
            处理链没有 VAD 时（直通档）自动退化成只看电平。静默期仍每 200 ms 发一个标记，
            否则对方会把这段静默算成几百个丢包。
          </div>
        </div>
        {#if failure}
          <div class="field">
            <span class="lb"></span>
            <div class="tiny" style="color:var(--warn)">改设置失败：{failure}</div>
          </div>
        {/if}
      </div>

      <div class="group">
        <div class="g-h">自检</div>
        <div class="field">
          <span class="lb">麦克风测试</span>
          <div style="display:flex;align-items:center;gap:12px">
            <button class="btn" disabled>录 5 秒并回放</button>
            <span class="tiny">未接入。设备的音量请看底部那条电平。</span>
          </div>
        </div>
        <div class="field">
          <span class="lb">延迟自检</span>
          <div style="display:flex;align-items:center;gap:14px">
            <span class="mono" style="font-size:11.5px;color:var(--tx3)">数字回环 未测量</span>
            <span class="mono" style="font-size:11.5px;color:var(--tx3)">声学回环 未测量</span>
            <button class="btn" disabled>重新测量</button>
          </div>
        </div>
        <div class="field">
          <span class="lb"></span>
          <div class="tiny" style="max-width:620px">
            测量代码在 <span class="mono">audio-io</span> 的 impulse 模块里，但「播一段、录回来、算延迟」
            这条往返还没拼进会话。所以这里显示未测量，不拿 0 或旧数字冒充。
          </div>
        </div>
      </div>

      <div class="banner">
        <span style="font-size:14px;line-height:1.2">⚠</span>
        <div><b>检测到蓝牙耳麦。</b>回传麦克风会切到 SCO，延迟与音质都会下降。要低延迟请用有线或 USB 耳机——蓝牙只保证「能用」。</div>
      </div>
      </div>
    {/if}
  </div>
</div>
