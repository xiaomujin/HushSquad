<script lang="ts">
  import { app } from '../lib/state.svelte';
  import { menu } from '../lib/menu.svelte';

  let panel = $state<HTMLElement>();
  const edge = 8;

  $effect(() => {
    const element = panel;
    if (!element || !menu.open) return;
    const { x, y } = menu;
    const place = () => {
      const { width, height } = element.getBoundingClientRect();
      element.style.left = `${Math.max(edge, Math.min(x, window.innerWidth - width - edge))}px`;
      element.style.top = `${Math.max(edge, Math.min(y, window.innerHeight - height - edge))}px`;
    };
    place();
    const observer = new ResizeObserver(place);
    observer.observe(element);
    window.addEventListener('resize', place);
    return () => {
      observer.disconnect();
      window.removeEventListener('resize', place);
    };
  });

  $effect(() => {
    if (!panel || !menu.open) return;
    (panel.querySelector<HTMLElement>('[role="menuitem"]:not([aria-disabled="true"])') ?? panel).focus({ preventScroll: true });
  });

  function onkey(event: KeyboardEvent): void {
    if (event.key === 'Escape') {
      event.preventDefault();
      event.stopPropagation();
      menu.close();
      return;
    }
    if (event.key === 'Tab') {
      menu.close();
      return;
    }
    if (!['ArrowDown', 'ArrowUp', 'Home', 'End'].includes(event.key)) return;
    const items = [...(panel?.querySelectorAll<HTMLButtonElement>('[role="menuitem"]') ?? [])];
    if (items.length === 0) return;
    event.preventDefault();
    const current = items.findIndex((item) => item === document.activeElement);
    let next: number;
    if (event.key === 'Home' || (current < 0 && event.key === 'ArrowDown')) next = 0;
    else if (event.key === 'End' || current < 0) next = items.length - 1;
    else next = (current + items.length + (event.key === 'ArrowDown' ? 1 : -1)) % items.length;
    items[next].focus();
  }
</script>

{#if menu.open}
  <button
    class="ctx-scrim"
    aria-label="关闭菜单"
    tabindex="-1"
    onclick={() => menu.close()}
    oncontextmenu={(event) => {
      event.preventDefault();
      menu.close();
    }}
  ></button>
  <div class="ctx" role="menu" aria-label="操作" tabindex="-1" bind:this={panel} onkeydown={onkey}>
    {#each menu.items as item, index (index)}
      {#if item.separator}
        <div class="ctx-sep" role="separator"></div>
      {:else}
        <button
          class="ctx-item"
          class:off={item.enabled === false}
          class:danger={item.danger}
          role="menuitem"
          tabindex="-1"
          aria-disabled={item.enabled === false}
          onclick={() => {
            if (item.enabled === false) return;
            menu.close();
            const run = item.run;
            if (run) void Promise.resolve().then(() => run()).catch((error) => app.notify(String(error)));
          }}
        >
          {item.label}
          {#if item.enabled === false && item.hint}
            <span class="ctx-hint">{item.hint}</span>
          {/if}
        </button>
      {/if}
    {/each}
  </div>
{/if}

<style>
  .ctx {
    max-inline-size: calc(100% - 16px);
    max-block-size: calc(100dvh - 16px);
    overflow-y: auto;
    overscroll-behavior: contain;
  }
  .ctx-item, .ctx-sep { flex: 0 0 auto; }
  .ctx-item { overflow-wrap: anywhere; }
  .ctx-item.off:hover { background: transparent; }
  .ctx-item:focus-visible { outline: 1px solid var(--drop); outline-offset: -1px; }
</style>
