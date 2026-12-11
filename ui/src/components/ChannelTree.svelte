<script lang="ts">
  import type { Channel } from '../lib/ipc';
  import { backend } from '../lib/backend';
  import { ChannelRequest } from '../lib/channel-request';
  import { menu, type MenuItem } from '../lib/menu.svelte';
  import { app, FLAG_CONTAINER, PERM } from '../lib/state.svelte';
  import {
    applyPending,
    buildTree,
    channelEntryBlock,
    channelIsContainer,
    descendantCount,
    effectiveChannelCapacity,
    moveTarget,
    subtreeMembers,
    type DropTarget,
    type PendingMove,
    type TreeRow,
  } from '../lib/tree';
  import ChannelDialog from './ChannelDialog.svelte';

  const moveRequest = new ChannelRequest();
  let pendingMove = $state<PendingMove | null>(null);
  const treeChannels = $derived(applyPending(app.channels, pendingMove ? [pendingMove] : null));
  const rows = $derived(buildTree(treeChannels, app.collapsed));
  $effect(() => () => moveRequest.cancel());

  /** 打开着的对话框。四个动作共用一个组件，所以这里只记「哪一个 + 目标是谁」。 */
  type Dialog =
    | { kind: 'create'; parent: number; parentName: string }
    | { kind: 'rename'; channel: Channel }
    | { kind: 'limit'; channel: Channel }
    | { kind: 'delete'; channel: Channel };

  let dialog = $state<Dialog | null>(null);
  let addButton: HTMLButtonElement;
  const fallbackFocus = () => addButton;
  /** 正在拖的频道 id（`null` = 没在拖）。 */
  let dragging = $state<number | null>(null);
  /** 当前高亮的落点；`null` 表示鼠标下不是合法落点。 */
  let drop = $state<DropTarget | null>(null);
  /** 鼠标正压在非法落点上（用来把光标变成 not-allowed）。 */
  let refuse = $state(false);

  function speakingIn(channelId: number): boolean {
    return app.members.some((m) => m.channel_id === channelId && (app.meters.levels[m.user_id] ?? 0) > 0.25);
  }

  function entryBlock(channel: Channel): string {
    return channelEntryBlock(channel, app.defaultChannelUsers, app.selfChannel)
      || (app.phase === 'reconnecting' ? '正在重连' : '');
  }

  async function join(id: number): Promise<void> {
    const channel = app.channels.find((item) => item.id === id);
    const blocked = channel ? entryBlock(channel) : '频道已不存在';
    if (blocked) {
      app.notify(blocked);
      return;
    }
    // 重新点击当前频道可以覆盖刚刚发出的切换意图。
    try {
      await backend.joinChannel(id);
    } catch (error) {
      app.notify(String(error));
    }
  }

  /** 灰掉一项：**显示但不可点**，并说明要什么权限（ADR-0016 §6.4）。 */
  function gated(label: string, allowed: boolean, run: () => void, hint = '需要管理员权限'): MenuItem {
    return { label, enabled: allowed, hint: allowed ? undefined : hint, run };
  }

  function openCreate(parent: number): void {
    dialog = { kind: 'create', parent, parentName: app.channels.find((c) => c.id === parent)?.name ?? '' };
  }

  function channelMenu(event: MouseEvent, channel: Channel): void {
    event.preventDefault();
    event.stopPropagation();
    const isContainer = channelIsContainer(channel);
    const canCreate = app.can(PERM.CREATE_CHANNEL) && app.phase !== 'reconnecting';
    const canManage = app.can(PERM.MANAGE_CHANNEL) && app.phase !== 'reconnecting';
    const blocked = entryBlock(channel);
    const items: MenuItem[] = [
      {
        label: '加入频道',
        enabled: blocked === '',
        hint: blocked === '' ? undefined : blocked,
        run: () => void join(channel.id),
      },
      { separator: true, label: '' },
      gated('新建子频道…', canCreate, () => openCreate(channel.id)),
      gated('重命名…', canManage, () => (dialog = { kind: 'rename', channel })),
      gated(isContainer ? '取消分组' : '设为分组', canManage, () => {
        const flags = isContainer ? channel.flags & ~FLAG_CONTAINER : channel.flags | FLAG_CONTAINER;
        void backend.updateChannel(channel.id, { flags }).catch((error) => app.notify(String(error)));
      }),
      gated('人数上限…', canManage, () => (dialog = { kind: 'limit', channel })),
      { separator: true, label: '' },
      {
        ...gated('删除频道…', canManage, () => (dialog = { kind: 'delete', channel })),
        danger: true,
      },
    ];
    const trigger = (event.currentTarget as HTMLElement).querySelector<HTMLButtonElement>('.ch-primary');
    menu.show(event, items, trigger ?? undefined);
  }

  /** 「频道」区头：只有根级新建。区头的 `+` 按钮做同一件事。 */
  function headerMenu(event: MouseEvent): void {
    event.preventDefault();
    menu.show(event, [gated('新建频道…', app.can(PERM.CREATE_CHANNEL) && app.phase !== 'reconnecting', () => openCreate(0))], addButton);
  }

  // ------------------------------------------------------------ 拖拽

  /** 落点算成请求参数（`null` = 非法）。用 `treeChannels`：用户看到的是覆盖后的顺序。 */
  function resolve(target: DropTarget): { parent: number; position: number } | null {
    if (dragging === null) return null;
    return moveTarget(treeChannels, dragging, target);
  }

  /**
   * 行内的落点判定：上沿 30% 是「插到这一行前面」（间隙），其余是「成为它的子节点」。
   *
   * 用行内的位置而不是单独铺一层细窄的间隙元素：30px 高的行里，2px 的元素几乎点不中，
   * 而横线照样画在行的上沿，看起来还是「行与行之间」。
   */
  function targetOf(event: DragEvent, row: TreeRow): DropTarget {
    const element = event.currentTarget as HTMLElement;
    const rect = element.getBoundingClientRect();
    const ratio = rect.height > 0 ? (event.clientY - rect.top) / rect.height : 1;
    return ratio < 0.3 ? { kind: 'gap', id: row.channel.id } : { kind: 'body', id: row.channel.id };
  }

  function sameTarget(a: DropTarget | null, b: DropTarget | null): boolean {
    if (a === null || b === null) return a === b;
    if (a.kind !== b.kind) return false;
    if (a.kind === 'root' || b.kind === 'root') return true;
    return a.id === b.id;
  }

  /** dragover 每帧都来，状态没变就别写：否则整棵树每帧重渲染。 */
  function setDrop(next: DropTarget | null, denied: boolean): void {
    if (!sameTarget(drop, next)) drop = next;
    if (refuse !== denied) refuse = denied;
  }

  function onDragStart(event: DragEvent, id: number): void {
    if (pendingMove || !app.can(PERM.MANAGE_CHANNEL)) {
      event.preventDefault();
      return;
    }
    dragging = id;
    drop = null;
    refuse = false;
    if (event.dataTransfer) {
      event.dataTransfer.effectAllowed = 'move';
      // 内容用不到，但没写 data 的拖拽在部分浏览器里根本不会开始。
      event.dataTransfer.setData('text/plain', String(id));
    }
  }

  function onRowDragOver(event: DragEvent, row: TreeRow): void {
    if (dragging === null) return;
    event.preventDefault();
    event.stopPropagation();
    const target = targetOf(event, row);
    const legal = resolve(target) !== null;
    if (event.dataTransfer) event.dataTransfer.dropEffect = legal ? 'move' : 'none';
    setDrop(legal ? target : null, !legal);
  }

  /** 空白区 / 区头：成为根级，追加到末尾。 */
  function onRootDragOver(event: DragEvent): void {
    if (dragging === null) return;
    event.preventDefault();
    const legal = resolve({ kind: 'root' }) !== null;
    if (event.dataTransfer) event.dataTransfer.dropEffect = legal ? 'move' : 'none';
    setDrop(legal ? { kind: 'root' } : null, !legal);
  }

  function onDragLeave(event: DragEvent): void {
    // dragleave 在子元素之间移动时也会冒上来，只有真的离开整棵树才清掉高亮。
    const next = event.relatedTarget;
    if (next instanceof Node && (event.currentTarget as HTMLElement).contains(next)) return;
    drop = null;
    refuse = false;
  }

  function endDrag(): void {
    dragging = null;
    drop = null;
    refuse = false;
  }

  function onDrop(event: DragEvent, target: DropTarget): void {
    event.preventDefault();
    event.stopPropagation();
    const id = dragging;
    const move = id === null ? null : resolve(target);
    endDrag();
    if (id === null || !move || pendingMove) return;
    const { parent, position } = move;
    pendingMove = { channelId: id, parent, position };
    moveRequest.start(
      () => backend.moveChannel(id, parent, position),
      (error) => {
        pendingMove = null;
        if (error !== undefined) app.notify(error);
      },
    );
  }
</script>

<div
  class="ctree"
  class:dragging={dragging !== null}
  class:refuse
  role="group"
  aria-label="频道列表"
  ondragover={onRootDragOver}
  ondrop={(event) => onDrop(event, { kind: 'root' })}
  ondragleave={onDragLeave}
>
  <div class="side-h tree-h" role="group" oncontextmenu={headerMenu}>
    <span>频道</span>
    <button class="tree-add" type="button" title="新建频道" aria-label="新建频道" bind:this={addButton}
      aria-disabled={!app.can(PERM.CREATE_CHANNEL) || app.phase === 'reconnecting'}
      onclick={() => {
        if (app.phase === 'reconnecting') app.notify('正在重连');
        else if (!app.can(PERM.CREATE_CHANNEL)) app.notify('需要「新建频道」权限');
        else openCreate(0);
      }}>+</button>
  </div>

  {#each rows as row (row.channel.id)}
    <div
      class="ch"
      class:on={row.channel.id === app.selfChannel}
      class:cat={row.isContainer}
      class:drop-body={drop?.kind === 'body' && drop.id === row.channel.id}
      class:drop-gap={drop?.kind === 'gap' && drop.id === row.channel.id}
      class:lifted={dragging === row.channel.id}
      style="--d:{row.depth}"
      role="group"
      draggable={app.can(PERM.MANAGE_CHANNEL) && app.phase !== 'reconnecting'}
      oncontextmenu={(event) => channelMenu(event, row.channel)}
      ondragstart={(event) => onDragStart(event, row.channel.id)}
      ondragover={(event) => onRowDragOver(event, row)}
      ondrop={(event) => onDrop(event, targetOf(event, row))}
      ondragend={endDrag}
    >
      {#if row.hasChildren}
        <button
          type="button"
          class="caret"
          class:down={!row.collapsed}
          class:right={row.collapsed}
          aria-label={`${row.collapsed ? '展开' : '收起'} ${row.channel.name}`}
          aria-expanded={!row.collapsed}
          onclick={() => app.toggleCollapsed(row.channel.id)}
        ></button>
      {:else}
        <span class="caret" aria-hidden="true"></span>
      {/if}
      {#snippet label()}
        {#if !row.isContainer}<span class="hash" aria-hidden="true">#</span>{/if}
        <span class="ch-name">{row.channel.name}</span>
        {#if speakingIn(row.channel.id) && !row.collapsed}
          <span class="spk" aria-hidden="true"><i style="height:4px"></i><i style="height:9px"></i><i style="height:6px"></i></span>
        {/if}
        {#if !row.isContainer}
          <span class="n">{row.channel.members}/{effectiveChannelCapacity(row.channel, app.defaultChannelUsers)}</span>
        {:else if row.collapsed && row.hasChildren}
          <span class="n">{row.subtreeMembers}</span>
        {/if}
      {/snippet}
      {#if row.isContainer && !row.hasChildren}
        <span class="ch-label">{@render label()}</span>
      {:else if row.isContainer}
        <button type="button" class="ch-primary" aria-expanded={!row.collapsed} onclick={() => app.toggleCollapsed(row.channel.id)}>
          {@render label()}
        </button>
      {:else}
        <button type="button" class="ch-primary" aria-current={row.channel.id === app.selfChannel ? 'true' : undefined}
          aria-disabled={entryBlock(row.channel) !== ''} title={entryBlock(row.channel) || row.channel.name}
          onclick={() => void join(row.channel.id)}>
          {@render label()}
        </button>
      {/if}
    </div>
  {/each}

  <!-- 根级末尾的落点提示：与行间隙是同一条横线，只是缩进为 0。 -->
  {#if drop?.kind === 'root'}
    <div class="ch-gap" style="--d:0"></div>
  {/if}
</div>

{#if dialog}
  {#if dialog.kind === 'create'}
    <ChannelDialog
      mode="create"
      parentId={dialog.parent}
      parentName={dialog.parentName}
      {fallbackFocus}
      onclose={() => (dialog = null)}
    />
  {:else if dialog.kind === 'delete'}
    <ChannelDialog
      mode="delete"
      channel={dialog.channel}
      childCount={descendantCount(app.channels, dialog.channel.id)}
      memberCount={subtreeMembers(app.channels, dialog.channel.id)}
      {fallbackFocus}
      onclose={() => (dialog = null)}
    />
  {:else}
    <ChannelDialog mode={dialog.kind} channel={dialog.channel} {fallbackFocus} onclose={() => (dialog = null)} />
  {/if}
{/if}

<style>
  .ch-primary, .ch-label {
    display: flex;
    align-items: center;
    gap: 6px;
    flex: 1 1 auto;
    min-width: 0;
    height: 100%;
    text-align: left;
    color: inherit;
    font: inherit;
  }
  .ch-primary { border: 0; background: transparent; cursor: pointer; }
  .ch-primary[aria-disabled="true"], .tree-add[aria-disabled="true"] { cursor: not-allowed; }
  .ch-primary:focus-visible, .caret:focus-visible, .tree-add:focus-visible {
    outline: 1px solid var(--drop);
    outline-offset: 1px;
  }
  .ch-name { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .n { flex: 0 0 auto; }
</style>
