<script lang="ts">
  import { onDestroy } from 'svelte';
  import { backend } from '../lib/backend';
  import { app, PERM } from '../lib/state.svelte';
  import { channelEntryBlock, channelIsContainer, channelPaths, effectiveChannelCapacity } from '../lib/tree';
  import Modal from './Modal.svelte';

  let { userId, name, fallbackFocus, onclose }: {
    userId: number;
    name: string;
    fallbackFocus: () => HTMLElement | undefined;
    onclose: () => void;
  } = $props();

  let query = $state('');
  let selection = $state<number>();
  let pending = $state(false);
  let failure = $state('');
  let attached = true;
  onDestroy(() => { attached = false; });

  const member = $derived(app.members.find((item) => item.user_id === userId));
  const unavailable = $derived(app.phase === 'reconnecting' ? '正在重连'
    : !member ? '该成员已离开服务器'
      : !app.can(PERM.MOVE_ANYONE) ? '需要「移动别人」权限' : '');
  const channelOptions = $derived(channelPaths(app.channels)
    .filter(({ channel }) => !channelIsContainer(channel) && channel.id !== member?.channel_id)
    .sort((a, b) => a.path.localeCompare(b.path)));
  const visibleOptions = $derived(channelOptions.filter(({ path }) => path.toLocaleLowerCase().includes(query.trim().toLocaleLowerCase())));

  function block(channel: (typeof app.channels)[number]): string {
    return unavailable || channelEntryBlock(channel, app.defaultChannelUsers, member?.channel_id ?? 0);
  }

  const target = $derived(visibleOptions.find(({ channel }) => channel.id === selection && !block(channel)));

  async function submit(): Promise<void> {
    if (!target || pending) return;
    const channelId = target.channel.id;
    pending = true;
    failure = '';
    try {
      await backend.moveUser(userId, channelId);
      // 该命令返回时请求已入队，实际移动结果由成员快照或服务器通知体现。
      app.notify('已提交成员移动请求');
      if (attached) onclose();
    } catch (error) {
      if (attached) failure = String(error);
      else app.notify(String(error));
    } finally {
      if (attached) pending = false;
    }
  }
</script>

<Modal title={`移动「${name}」到频道`} {fallbackFocus} onclose={onclose} --dialog-width="440px">
  <label class="dlg-f">
    搜索频道
    <input class="dlg-inp" type="search" data-initial-focus bind:value={query} disabled={pending} placeholder="输入频道名或分组名" />
  </label>
  {#if unavailable}
    <div class="dlg-err" role="status">{unavailable}</div>
  {:else if visibleOptions.length === 0}
    <div class="dlg-hint" role="status">{query.trim() ? '没有匹配的频道' : '没有其他可加入的频道'}</div>
  {:else}
    <div class="channel-options" role="radiogroup" aria-label="目标频道">
      {#each visibleOptions as { channel, path } (channel.id)}
        {@const blocked = block(channel)}
        <label class="channel-option" class:blocked={!!blocked}>
          <input type="radio" name="destination" bind:group={selection} value={channel.id} disabled={pending || !!blocked} />
          <span class="channel-path">{path}</span>
          <span class="channel-capacity">{blocked || `${channel.members}/${effectiveChannelCapacity(channel, app.defaultChannelUsers)}`}</span>
        </label>
      {/each}
    </div>
  {/if}
  {#if failure}<div class="dlg-err" role="alert">{failure}</div>{/if}
  <div class="dlg-acts">
    <button type="button" class="btn" onclick={onclose}>{pending ? '关闭' : '取消'}</button>
    <button type="button" class="btn-primary dlg-go" disabled={!target || pending} onclick={() => void submit()}>
      {pending ? '提交中…' : '移动'}
    </button>
  </div>
</Modal>

<style>
  .channel-options {
    max-block-size: min(50dvh, 300px);
    overflow-y: auto;
    overscroll-behavior: contain;
  }
  .channel-option {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 7px 6px;
    border-radius: 5px;
    cursor: pointer;
  }
  .channel-option:focus-within { outline: 1px solid var(--drop); outline-offset: -1px; }
  .channel-option:hover:not(.blocked) { background: var(--surf3); }
  .channel-option.blocked { color: var(--tx3); cursor: not-allowed; }
  .channel-path { overflow-wrap: anywhere; }
  .channel-capacity { margin-left: auto; flex: 0 0 auto; color: var(--tx2); font-size: 11px; }
</style>
