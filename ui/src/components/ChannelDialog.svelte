<script lang="ts">
  import { onDestroy } from 'svelte';
  import type { Channel } from '../lib/ipc';
  import Modal from './Modal.svelte';
  import { backend } from '../lib/backend';
  import { ChannelRequest } from '../lib/channel-request';
  import { MAX_CHANNEL_USERS } from '../lib/ipc';
  import { app, FLAG_CONTAINER } from '../lib/state.svelte';

  // 新建、重命名、限员和删除共用同一套提交和结果显示。

  let {
    mode,
    parentId = 0,
    parentName = '',
    channel = null,
    childCount = 0,
    memberCount = 0,
    fallbackFocus,
    onclose,
  }: {
    mode: 'create' | 'rename' | 'limit' | 'delete';
    parentId?: number;
    parentName?: string;
    channel?: Channel | null;
    childCount?: number;
    memberCount?: number;
    fallbackFocus?: () => HTMLElement | undefined;
    onclose: () => void;
  } = $props();

  const MAX_NAME = 32;
  const request = new ChannelRequest();

  /**
   * 输入框的初始值只在**打开那一刻**算一次。
   *
   * 打开之后不再跟着 props 走：用户正在改的名字不该被新来的频道快照覆盖掉。
   * 放进函数里也是这个意思——这些 props 不是响应式依赖。
   */
  function initialName(): string {
    return mode === 'rename' ? (channel?.name ?? '') : '';
  }

  function initialLimit(): string {
    return mode === 'limit' ? String(channel?.max_users ?? 0) : '0';
  }

  let name = $state(initialName());
  let asContainer = $state(false);
  let limit = $state(initialLimit());

  let pending = $state(false);
  let failure = $state('');

  const trimmed = $derived(name.trim());
  const nameError = $derived(
    mode !== 'create' && mode !== 'rename'
      ? ''
      : trimmed.length === 0
        ? '名字不能为空'
        : trimmed.length > MAX_NAME
          ? `名字最多 ${MAX_NAME} 个字`
          : '',
  );
  const limitValue = $derived(limit.trim() === '' ? NaN : Number(limit));
  const limitError = $derived(
    mode === 'limit' && (!Number.isInteger(limitValue) || limitValue < 0 || limitValue > MAX_CHANNEL_USERS)
      ? `请填 0 到 ${MAX_CHANNEL_USERS} 之间的整数`
      : '',
  );
  const current = $derived(app.channels.find((item) => item.id === channel?.id));
  const unchanged = $derived(
    mode === 'rename' ? trimmed === current?.name : mode === 'limit' ? limitValue === current?.max_users : false,
  );
  const blockedByMembers = $derived(mode === 'delete' && memberCount > 0);
  const canSubmit = $derived(
    !pending && !blockedByMembers && !nameError && !limitError && !unchanged,
  );

  const title = $derived(
    mode === 'create'
      ? parentId === 0
        ? '新建频道'
        : `在「${parentName}」下新建子频道`
      : mode === 'rename'
        ? '重命名频道'
        : mode === 'limit'
          ? '人数上限'
          : '删除频道',
  );

  const goLabel = $derived(pending ? '处理中…' : mode === 'delete' ? '删除' : '确定');
  const successLabel = $derived({ create: '频道已创建', rename: '频道已重命名', limit: '人数上限已更新', delete: '频道已删除' }[mode]);

  function resultMessage(error: string): string {
    return error === '等待频道编辑结果超时' ? `${error}，操作结果未知` : error;
  }

  function detach(): void {
    const success = successLabel;
    request.detach((error) => app.notify(error === undefined ? success : resultMessage(error)));
  }

  function dismiss(): void {
    detach();
    onclose();
  }

  onDestroy(detach);

  function submit(): void {
    if (!canSubmit) return;
    const channelId = channel?.id;
    if (mode !== 'create' && channelId === undefined) return;

    const submitted = { mode, channelId, parentId, name: trimmed, asContainer, maxUsers: limitValue };
    failure = '';
    pending = true;
    request.start(
      () => {
        switch (submitted.mode) {
          case 'create':
            return backend.createChannel(submitted.parentId, submitted.name, submitted.asContainer ? FLAG_CONTAINER : 0, 0);
          case 'rename':
            return backend.updateChannel(submitted.channelId!, { name: submitted.name });
          case 'limit':
            return backend.updateChannel(submitted.channelId!, { maxUsers: submitted.maxUsers });
          case 'delete':
            return backend.deleteChannel(submitted.channelId!);
        }
      },
      (error) => {
        pending = false;
        if (error === undefined) dismiss();
        else failure = resultMessage(error);
      },
    );
  }
</script>

<Modal {title} {fallbackFocus} selectInitialText={mode === 'rename'} onclose={dismiss}>

  {#if mode === 'create' || mode === 'rename'}
    <label class="dlg-f">
      名字
      <input
        class="dlg-inp"
        data-initial-focus
        disabled={pending}
        bind:value={name}
        spellcheck="false"
        placeholder="比如 大厅"
        onkeydown={(event) => {
          if (event.key === 'Enter') submit();
        }}
      />
    </label>
    {#if nameError}
      <div class="dlg-err">{nameError}</div>
    {:else if unchanged}
      <div class="dlg-hint">名字没有变化。</div>
    {/if}
    {#if mode === 'create'}
      <label class="dlg-chk">
        <input type="checkbox" bind:checked={asContainer} disabled={pending} />
        建成分组（不可加入，只用来聚合频道）
      </label>
    {/if}
  {:else if mode === 'limit'}
    <label class="dlg-f">
      人数上限
      <input
        class="dlg-inp"
        type="number"
        min="0"
        max={MAX_CHANNEL_USERS}
        step="1"
        data-initial-focus
        disabled={pending}
        value={limit}
        oninput={(event) => (limit = event.currentTarget.value)}
        onkeydown={(event) => {
          if (event.key === 'Enter') submit();
        }}
      />
    </label>
    <div class="dlg-hint">0 = 用服务器默认（{app.defaultChannelUsers} 人）。</div>
    {#if limitError}
      <div class="dlg-err">{limitError}</div>
    {:else if unchanged}
      <div class="dlg-hint">人数上限没有变化。</div>
    {/if}
  {:else}
    <div class="dlg-body">
      确定删除 <b>{channel?.name ?? ''}</b>？
    </div>
    {#if childCount > 0}
      <div class="dlg-hint">会连同 {childCount} 个子频道一起删除。</div>
    {/if}
    {#if blockedByMembers}
      <div class="dlg-err">频道里还有 {memberCount} 个人，先把这 {memberCount} 个人移到别的频道。</div>
    {/if}
    <div class="dlg-hint">删除之后没法撤销。</div>
  {/if}

  {#if failure}
    <div class="dlg-err" role="alert">{failure}</div>
  {/if}
  {#if pending}
    <div class="dlg-hint" role="status">关闭后仍会继续处理，结果将另行提示。</div>
  {/if}

  <div class="dlg-acts">
    <button class="btn" type="button" data-initial-focus={mode === 'delete' ? '' : undefined} onclick={dismiss}>
      {pending ? '关闭' : '取消'}
    </button>
    <button
      class="btn-primary dlg-go"
      class:danger={mode === 'delete'}
      type="button"
      disabled={!canSubmit}
      onclick={submit}
    >
      {goLabel}
    </button>
  </div>
</Modal>
