<script lang="ts">
  import { backend } from '../lib/backend';
  import type { CertificateChange } from '../lib/ipc';
  import { app } from '../lib/state.svelte';

  let { onsettings }: { onsettings: () => void } = $props();

  let busy = $state(false);
  let cancelling = $state(false);
  let attempt = 0;
  let failure = $state('');
  let info = $state('');
  /** 用账号登录（管理员必须有账号：匿名账号拿不到权限）。 */
  let account = $state(false);
  let user = $state('');
  let password = $state('');

  // 发出连接命令后，后台还需完成认证、绑定语音面和进频道。
  const connecting = $derived(
    busy || app.phase === 'authenticating',
  );

  async function connect(): Promise<void> {
    if (connecting || cancelling) return;
    if (account && !user.trim()) {
      failure = '用户名不能为空';
      return;
    }
    const current = ++attempt;
    busy = true;
    failure = '';
    info = '';
    try {
      await backend.connect({
        addr: app.addr,
        identity: account
          ? { kind: 'account', user: user.trim(), password }
          : { kind: 'anonymous' },
        // 信任策略由 Rust 侧的 TOFU 决定：第一次记住指纹，变了就拒绝。
        trust: { kind: 'remember', fingerprint: 'tofu' },
        // 语音设置跟着连接一起下去：界面一进来就是语音激活，不用等用户去设置页点一下。
        voice: app.voice,
        audio: app.audioSettings,
      });
      if (current === attempt) password = '';
    } catch (error) {
      if (current === attempt) failure = String(error);
    } finally {
      if (current === attempt) busy = false;
    }
  }

  async function cancel(): Promise<void> {
    if (cancelling) return;
    ++attempt;
    cancelling = true;
    failure = '';
    try {
      await backend.disconnect();
    } catch (error) {
      failure = String(error);
    } finally {
      busy = false;
      cancelling = false;
    }
  }

  let trustBusy = $state(false);
  let confirmedChange = $state<CertificateChange | null>(null);

  const fingerprint = (bytes: number[]): string => bytes.map((byte) => byte.toString(16).padStart(2, '0')).join(':');

  async function replaceCertificate(): Promise<void> {
    const change = app.certificateChange;
    if (!change || confirmedChange !== change || trustBusy) return;
    trustBusy = true;
    failure = '';
    info = '';
    try {
      await backend.replaceCertificate($state.snapshot(change));
      if (app.certificateChange !== change) return;
      app.addr = change.addr;
      app.certificateChange = null;
      app.error = undefined;
      confirmedChange = null;
      info = '已保存你核对的新指纹，可以重新连接。';
    } catch (error) {
      failure = String(error);
    } finally {
      trustBusy = false;
    }
  }

  async function forgetToken(): Promise<void> {
    if (connecting || cancelling || trustBusy || !user.trim()) return;
    const addr = app.addr;
    const name = user.trim();
    if (!window.confirm(`清除「${name}」在 ${addr} 的免密凭据？下次登录需要密码。`)) return;
    trustBusy = true;
    failure = '';
    info = '';
    try {
      const changed = await backend.forgetAccountToken(addr, name);
      info = changed ? '已清除该账号的免密凭据。' : '该账号没有保存免密凭据。';
    } catch (error) {
      failure = String(error);
    } finally {
      trustBusy = false;
    }
  }
</script>

<div class="connect">
  <div class="c-left">
    <svg width="46" height="46" viewBox="0 0 46 46" aria-hidden="true">
      <rect x="5" y="19" width="5" height="8" rx="2.5" fill="#2b6b4d" />
      <rect x="14" y="12" width="5" height="22" rx="2.5" fill="#5fe3a1" />
      <rect x="23" y="16" width="5" height="14" rx="2.5" fill="#5fe3a1" />
      <rect x="32" y="21" width="5" height="4" rx="2" fill="#2b6b4d" />
    </svg>
    <div>
      <div class="big">静队</div>
      <div class="sub">HUSHSQUAD · 小队语音</div>
    </div>
    <div class="pitch">只传你的声音，<br />不传你的房间。</div>
    <div class="hr"></div>
    <div class="facts">
      <div><i></i>10 ms 帧 · 软件预算 22.5 ms（本机实测）</div>
      <div><i></i>32 kbps 单声道 · ChaCha20-Poly1305</div>
      <div><i></i>每频道最多 32 人 · 按人音量与独听</div>
    </div>
    <div class="ver">v0.1.0 · Windows</div>
  </div>

  <div class="c-right">
    <div class="connect-head">
      <h2>连接到服务器</h2>
      <button class="btn" type="button" onclick={onsettings} disabled={connecting || cancelling}>音频设置</button>
    </div>

    <label class="f">服务器地址
      <div class="inp"><input bind:value={app.addr} spellcheck="false" /></div>
    </label>

    <label class="f">身份
      <div class="seg-ctl">
        <button class:on={!account} onclick={() => (account = false)}>匿名（这台设备）</button>
        <button class:on={account} onclick={() => (account = true)}>账号</button>
      </div>
    </label>

    {#if account}
      <label class="f">用户名
        <div class="inp"><input bind:value={user} spellcheck="false" autocomplete="username" /></div>
      </label>
      <label class="f">密码
        <div class="inp">
          <input
            type="password"
            bind:value={password}
            autocomplete="current-password"
            onkeydown={(event) => event.key === 'Enter' && connect()}
          />
        </div>
      </label>
      <div class="tiny" style="margin-top:-4px">
        账号由服务器管理员用 <span class="mono">hushsquad-server adduser</span> 创建。
        密码只走 TLS，服务器存的是 argon2id 哈希。首次登录成功后服务器会下发一个设备
        token，下次自动免密。
      </div>
    {:else}
      <div class="tiny" style="margin-top:-4px">
        按这台设备的设备号建号，不需要密码。权限最低（只能进频道）——
        要让别人能管频道，得让管理员给你分配角色。
      </div>
    {/if}

    {#if app.certificateChange && !connecting && !cancelling}
      {@const change = app.certificateChange}
      {#key change}
        <div class="cert" role="group" aria-label="服务器证书变化">
          <div class="h"><span class="dot warn"></span>{change.addr} 的证书已变化</div>
          <div class="tiny">请通过其他渠道向服务器管理员核对新指纹。</div>
          <div class="fp">旧指纹 {fingerprint(change.known)}</div>
          <div class="fp">新指纹 {fingerprint(change.observed)}</div>
          <label class="dlg-chk">
            <input type="checkbox" checked={confirmedChange === change} disabled={trustBusy}
              onchange={(event) => (confirmedChange = event.currentTarget.checked ? change : null)} />
            我已核对新指纹
          </label>
          <button class="btn" type="button" onclick={replaceCertificate} disabled={confirmedChange !== change || trustBusy}>保存新指纹</button>
        </div>
      {/key}
    {:else}
      <div class="tiny">首次连接时会记住服务器证书的指纹。之后如果指纹变化，连接会停止并提示你核对。</div>
    {/if}

    {#if app.phase === 'error' && app.error && !app.certificateChange && !failure}
      <div class="note warn" role="alert">{app.error}</div>
    {/if}
    {#if failure}
      <div class="note warn">{failure}</div>
    {/if}
    {#if info}
      <div class="note">{info}</div>
    {/if}

    {#if connecting || cancelling}
      <button class="btn-primary" onclick={cancel} disabled={cancelling}>
        {cancelling ? '正在取消…' : '取消连接'}
      </button>
    {:else}
      <button class="btn-primary" onclick={connect} disabled={trustBusy}>连接</button>
    {/if}

    {#if account}
      <div class="btns">
        <button class="btn" type="button" onclick={forgetToken} disabled={!user.trim() || connecting || cancelling || trustBusy}>
          清除此账号的免密凭据
        </button>
      </div>
    {/if}
  </div>
</div>
