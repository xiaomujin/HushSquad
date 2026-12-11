<script lang="ts">
  import { app } from '../lib/state.svelte';

  const budget = $derived(app.net?.budget);
  const device = $derived(app.net?.device);
  const jitter = $derived(app.net?.jitter_ms);
  const target = $derived(app.net?.jitter_target_ms);
  const limit = $derived(app.net?.jitter_max_ms);

  function metric(value: number | null | undefined, unit = '', decimals = 0): string {
    return value == null ? '—' : `${value.toFixed(decimals)}${unit ? ` ${unit}` : ''}`;
  }

  function rtt(value: number | undefined): string {
    // 原生会话在收到第一个 Pong 前将 RTT 报为 0。
    return value != null && value > 0 ? metric(value, 'ms', 1) : '—';
  }

  const rows = $derived(budget ? [
    { key: '采集缓冲', value: budget.capture, color: '#4a5b6b' },
    { key: '前处理', value: budget.chain, color: '#5c7f6f' },
    { key: '编码', value: budget.encode, color: '#7b93a8' },
    { key: '网络单程', value: budget.network, color: '#8aa4bb' },
    { key: '抖动缓冲', value: budget.jitter, color: '#5fe3a1' },
    { key: '播放缓冲', value: budget.playout, color: '#3fbd83' },
  ] : []);
  const total = $derived(rows.reduce((sum, row) => sum + row.value, 0));
</script>

<aside class="panel" aria-label="网络诊断">
  <div class="p-head">网络诊断</div>
  <div class="p-body">
    {#if budget}
      <div class="p-sum"><b>{total.toFixed(1)}</b><span>ms 软件合计</span></div>
      <div class="stack" aria-hidden="true">
        {#each rows as row (row.key)}
          <i style:width={`${(row.value / Math.max(total, 0.001)) * 100}%`} style:background={row.color}></i>
        {/each}
      </div>
      <div class="rows">
        {#each rows as row (row.key)}
          <div class="row">
            <span class="sw" style:background={row.color}></span>
            <span class="k">{row.key}</span>
            <span class="v">{metric(row.value, 'ms', 2)}</span>
          </div>
        {/each}
      </div>
    {:else}
      <div class="note">软件延迟分解未测量。</div>
    {/if}

    <div class="p-sec">实时</div>
    <div class="rows">
      <div class="row"><span class="k">抖动缓冲</span><span class="v">{metric(jitter, 'ms')}</span></div>
      {#if jitter != null && limit != null && limit > 0}
        <div class="gauge" aria-hidden="true">
          <span class="now" style:left={`${Math.min(100, (jitter / limit) * 100)}%`}></span>
        </div>
      {/if}
      <div class="row"><span class="k">目标缓冲 / 上限</span><span class="v">{metric(target, 'ms')} / {metric(limit, 'ms')}</span></div>
      <div class="row"><span class="k">丢包</span><span class="v">{metric(app.net?.loss, '个')}</span></div>
      <div class="row">
        <span class="k">RTT p50 / p95</span>
        <span class="v">{rtt(app.net?.rtt_p50)} / {rtt(app.net?.rtt_p95)}</span>
      </div>
      <div class="row"><span class="k">上行码率</span><span class="v">{metric(app.net?.kbps, 'kbps', 1)}</span></div>
      <div class="row"><span class="k">播放欠载</span><span class="v">{metric(app.net?.underruns, '帧')}</span></div>
      <div class="row">
        <span class="k">本地环满丢弃</span>
        <span class="v">{metric(app.net?.ring_drops, '包')} / {metric(app.net?.pcm_dropped_samples, '样本')}</span>
      </div>
      <div class="row"><span class="k">tick 频率</span><span class="v">{metric(app.net?.tick_hz, 'Hz')}</span></div>
    </div>

    <div class="p-sec">回环自检</div>
    <div class="rows">
      <div class="row"><span class="k">数字回环</span><span class="v">{metric(device?.digital_loopback_ms, 'ms', 1)}</span></div>
      <div class="row"><span class="k">声学回环</span><span class="v">{metric(device?.acoustic_loopback_ms, 'ms', 1)}</span></div>
    </div>
    <div class="note">当前版本不支持在客户端运行回环自检。</div>
  </div>
</aside>
