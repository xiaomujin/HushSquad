<script lang="ts">
  import { untrack } from 'svelte';
  import { SvelteMap, SvelteSet } from 'svelte/reactivity';
  import { backend } from '../lib/backend';
  import { PERM, ROLES, roleOf, type Account } from '../lib/ipc';
  import { app } from '../lib/state.svelte';

  const connected = $derived(app.phase === 'connected' || app.phase === 'joining' || app.phase === 'in_channel');
  const canAdmin = $derived(app.can(PERM.ADMIN));
  const canManage = $derived(connected && canAdmin);
  const assignable = ROLES.filter((role) => role.id !== 'owner');

  let listPending = $state(false);
  let listError = $state('');
  const pendingRoles = new SvelteSet<number>();
  const roleErrors = new SvelteMap<number, string>();
  let table = $state<HTMLTableElement>();
  let generation = 0;
  let scrolledTo = 0;

  function canGrant(perms: number): boolean {
    if (!Number.isSafeInteger(perms) || !Number.isSafeInteger(app.perms) || perms < 0 || app.perms < 0) return false;
    const requested = BigInt(perms);
    return (BigInt(app.perms) & requested) === requested;
  }

  function readOnlyReason(account: Account): string {
    if (account.perms & PERM.OWNER) return '服主位只能转移';
    if (account.user_id === app.selfUserId) return '请由其他管理员修改你的角色';
    if (!canGrant(account.perms)) return '目标账号有你未持有的权限';
    return '';
  }

  async function refresh(): Promise<void> {
    if (!canManage || listPending || pendingRoles.size > 0) return;
    const current = generation;
    listError = '';
    listPending = true;
    try {
      await backend.listUsers();
    } catch (error) {
      if (current === generation && canManage) listError = String(error);
    } finally {
      if (current === generation && canManage) listPending = false;
    }
  }

  async function changeRole(userId: number, select: HTMLSelectElement): Promise<void> {
    const selected = select.value;
    const account = app.accounts?.find((entry) => entry.user_id === userId);
    const role = assignable.find((option) => option.id === selected);
    if (account) select.value = roleOf(account.perms)?.id ?? '';
    if (!canManage || listPending || pendingRoles.has(userId) || !account || !role) return;
    if (readOnlyReason(account) || !canGrant(role.perms) || role.perms === account.perms) return;

    const current = generation;
    pendingRoles.add(userId);
    roleErrors.delete(userId);
    try {
      await backend.setUserPerms(userId, role.perms);
    } catch (error) {
      if (current === generation && canManage) roleErrors.set(userId, String(error));
    } finally {
      if (current === generation && canManage) pendingRoles.delete(userId);
    }
  }

  $effect(() => {
    if (!canManage) return;
    untrack(() => void refresh());
    return () => {
      generation += 1;
      listPending = false;
      listError = '';
      pendingRoles.clear();
      roleErrors.clear();
    };
  });

  $effect(() => {
    const userId = app.accountsFocus;
    if (!table || !userId || !app.accounts?.some((account) => account.user_id === userId)) {
      scrolledTo = 0;
      return;
    }
    if (scrolledTo === userId) return;
    const row = table.querySelector(`[data-user-id="${userId}"]`);
    if (row) {
      row.scrollIntoView({ block: 'nearest' });
      scrolledTo = userId;
    }
  });
</script>

<div class="set-main">
  <h2>服务器</h2>
  <section class="group" aria-labelledby="accounts-heading">
    <div class="accounts-head">
      <h3 id="accounts-heading" class="g-h">账号与角色</h3>
      {#if canManage}
        <button type="button" class="btn" disabled={listPending || pendingRoles.size > 0} onclick={() => void refresh()}>
          {listPending ? '正在读取…' : listError ? '重试' : '刷新列表'}
        </button>
      {/if}
    </div>

    {#if app.phase === 'reconnecting'}
      <div class="tiny" role="status">重连中，连接恢复后会重新读取账号列表。</div>
    {:else if !connected}
      <div class="tiny">连接服务器后可管理账号。</div>
    {:else if !canAdmin}
      <div class="tiny">需要管理员权限。</div>
    {:else}
      {#if listError}
        <div class="note warn" role="alert">读取账号列表失败。{listError}</div>
      {/if}
      {#if app.accounts === null}
        {#if !listError}
          <div class="tiny" role="status">正在读取账号列表…</div>
        {/if}
      {:else if app.accounts.length === 0}
        <div class="tiny" role="status">还没有账号。</div>
      {:else}
        <div class="accounts-table">
          <table class="acct" bind:this={table} aria-labelledby="accounts-heading" aria-busy={listPending}>
            <thead>
              <tr><th scope="col">用户名</th><th scope="col">状态</th><th scope="col">角色</th><th scope="col">权限位</th></tr>
            </thead>
            <tbody>
              {#each app.accounts as account (account.user_id)}
                {@const readOnly = readOnlyReason(account)}
                {@const role = roleOf(account.perms)}
                {@const pending = pendingRoles.has(account.user_id)}
                {@const error = roleErrors.get(account.user_id)}
                <tr class:focus={account.user_id === app.accountsFocus} data-user-id={account.user_id}>
                  <td>
                    {account.name}
                    {#if account.anonymous}<span class="badge">匿名</span>{/if}
                  </td>
                  <td class="mono">{account.online ? '● 在线' : '○ 离线'}</td>
                  <td>
                    {#if readOnly}
                      <span>{account.perms & PERM.OWNER ? '服主' : role?.label ?? '自定义'}</span>
                      <div class="tiny">{readOnly}</div>
                    {:else}
                      <select
                        aria-label={`${account.name}的角色`}
                        value={role?.id ?? ''}
                        disabled={listPending || pending}
                        onchange={(event) => void changeRole(account.user_id, event.currentTarget)}
                      >
                        {#if !role}<option value="" disabled>自定义</option>{/if}
                        {#each assignable as option (option.id)}
                          <option value={option.id} disabled={!canGrant(option.perms)}>{option.label}</option>
                        {/each}
                      </select>
                    {/if}
                    {#if pending}<div class="tiny" role="status">等待服务器确认…</div>{/if}
                    {#if error}<div class="note warn" role="alert">修改角色失败。{error}</div>{/if}
                  </td>
                  <td class="mono">{account.perms}</td>
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      {/if}
    {/if}
  </section>
</div>

<style>
  .accounts-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    max-width: 640px;
  }

  .accounts-table {
    overflow-x: auto;
  }

  td:first-child {
    overflow-wrap: anywhere;
  }

  td:nth-child(2), td:last-child {
    white-space: nowrap;
  }
</style>
