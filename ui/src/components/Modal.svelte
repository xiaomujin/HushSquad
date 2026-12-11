<script lang="ts">
  import { onMount, type Snippet } from 'svelte';

  let { title, onclose, fallbackFocus, selectInitialText = false, children }: {
    title: string;
    onclose: () => void;
    fallbackFocus?: () => HTMLElement | undefined;
    selectInitialText?: boolean;
    children: Snippet;
  } = $props();

  let dialog: HTMLDialogElement;
  let pressedBackdrop = false;
  const focusable = 'button:not(:disabled), input:not(:disabled), select:not(:disabled), a[href], [tabindex="0"]';

  onMount(() => {
    const element = dialog;
    const trigger = document.activeElement;
    element.showModal();
    const initial = element.querySelector<HTMLElement>('[data-initial-focus]');
    initial?.focus();
    if (selectInitialText && initial instanceof HTMLInputElement) initial.select();

    return () => {
      element.close();
      const fallback = fallbackFocus?.();
      queueMicrotask(() => {
        if (document.querySelector('dialog[open]')) return;
        if (trigger instanceof HTMLElement && trigger !== document.body && trigger.isConnected && !trigger.matches(':disabled') && !trigger.closest('[inert]')) {
          trigger.focus();
        }
        if (document.activeElement === document.body && fallback?.isConnected) fallback.focus();
      });
    };
  });

  function trapTab(event: KeyboardEvent): void {
    if (event.key !== 'Tab') return;
    const controls = [...dialog.querySelectorAll<HTMLElement>(focusable)].filter((element) => element.getClientRects().length > 0);
    const first = controls[0];
    const last = controls.at(-1);
    const active = document.activeElement;
    if (!first || !last) {
      event.preventDefault();
    } else if (event.shiftKey && (active === first || !controls.some((element) => element === active))) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && active === last) {
      event.preventDefault();
      first.focus();
    }
  }

  function hitsBackdrop(event: PointerEvent): boolean {
    const bounds = dialog.getBoundingClientRect();
    return event.target === dialog && (event.clientX < bounds.left || event.clientX >= bounds.right
      || event.clientY < bounds.top || event.clientY >= bounds.bottom);
  }
</script>

<dialog
  class="dlg"
  aria-label={title}
  bind:this={dialog}
  oncancel={(event) => { event.preventDefault(); onclose(); }}
  onkeydown={trapTab}
  onpointerdown={(event) => (pressedBackdrop = hitsBackdrop(event))}
  onpointerup={(event) => {
    if (pressedBackdrop && hitsBackdrop(event)) onclose();
    pressedBackdrop = false;
  }}
>
  <div class="dlg-t">{title}</div>
  {@render children()}
</dialog>

<style>
  dialog.dlg {
    inset: 0;
    margin: auto;
    transform: none;
    color: var(--tx);
    width: min(100% - 32px, var(--dialog-width, 344px));
    max-height: calc(100dvh - 32px);
    height: fit-content;
    overflow: auto;
  }
  dialog.dlg:not([open]) { display: none; }
  dialog::backdrop { background: rgb(0 0 0 / 45%); }
</style>
