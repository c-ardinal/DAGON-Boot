<script lang="ts">
  // The phone tier's bottom bar (narrow.ts): the mode's actions over the mode toggle and the view toggle, at the
  // window's foot where a thumb reaches them. The header keeps one row because these are here.
  import { DEFINE, MODE, PHONE_NAV } from '../app/copy.ts';
  import { MODES, modeOff, modeOffWhy, pickMode, type Mode } from '../app/modeSwitch.ts';
  import { thumb } from '../app/motion.ts';
  import Icon from './Icon.svelte';
  import type { Snippet } from 'svelte';

  type View = 'graph' | 'table';

  interface Props {
    mode: Mode;
    onmode: (m: Mode) => void;
    modeLocked?: boolean;
    operateLocked?: boolean;
    onlocked?: () => void;
    /** 準備's view: グラフ or 表. */
    view: View;
    onview: (v: View) => void;
    /** The mode's main actions (the header's, which the phone's header leaves out). */
    actions?: Snippet<[Mode]>;
    /** The bar's height, for the room the page keeps under its content. */
    height?: number;
  }

  let { mode, onmode, modeLocked = false, operateLocked = false, onlocked, view, onview, actions, height = $bindable(0) }: Props = $props();
  const gate = $derived({ mode, modeLocked, operateLocked });
  const VIEWS = [
    ['table', DEFINE.table, 'table-2'],
    ['graph', DEFINE.graph, 'network'],
  ] as const;

  // A field focused by the keyboard scrolls in above the bar, never under it (WCAG 2.4.11): the CSS keeps that room while the bar is fixed.
  $effect(() => {
    const root = document.documentElement;
    root.style.setProperty('--h-bottom-bar', `${height}px`);
    return () => root.style.removeProperty('--h-bottom-bar');
  });
</script>

<!-- In the page's flow, as tall as the fixed bar: the page's last content scrolls up past it. -->
<div class="room" style:height="{height}px">
  <div class="bottom-bar" bind:offsetHeight={height}>
    {#if actions}<div class="acts">{@render actions(mode)}</div>{/if}
    <nav aria-label={PHONE_NAV.label}>
      <div class="modes segmented" use:thumb role="radiogroup" aria-label={MODE.label}>
        {#each MODES as [m, label] (m)}
          <button role="radio" aria-checked={mode === m} aria-disabled={modeOff(gate, m)} title={modeOffWhy(gate, m)} onclick={() => pickMode(gate, m, onmode, onlocked)}>{label}</button>
        {/each}
      </div>
      <!-- 書込 always shows the graph: the toggle is 準備's alone. -->
      {#if mode === 'define'}
        <div class="views segmented" use:thumb role="radiogroup" aria-label={PHONE_NAV.view}>
          {#each VIEWS as [v, label, icon] (v)}
            <button role="radio" aria-checked={view === v} onclick={() => onview(v)}><Icon name={icon} size="var(--i-s)" /><span>{label}</span></button>
          {/each}
        </div>
      {/if}
    </nav>
  </div>
</div>

<style>
  .room {
    flex: none;
  }
  .bottom-bar {
    position: fixed;
    z-index: var(--z-chrome);
    right: 0;
    bottom: 0;
    left: 0;
    display: grid;
    gap: var(--s-2);
    padding: var(--s-2) var(--m-edge) max(var(--s-2), env(safe-area-inset-bottom));
    box-shadow: inset 0 1px 0 var(--c-layer-2);
    background: var(--c-ink);
    white-space: nowrap;
  }
  @media (min-height: 480px) {
    :global(html) {
      scroll-padding-bottom: calc(var(--h-bottom-bar, 0px) + var(--s-2));
    }
  }
  /* A window too low for a bar that stays: it stands at the page's foot, reached by scrolling down (WCAG 1.4.10). */
  @media (max-height: 479px) {
    .bottom-bar {
      position: static;
    }
  }
  /* A window narrower than a row of them (320 px, or a zoomed one) wraps the actions and the toggles onto more rows, never off its side. */
  .acts {
    display: flex;
    flex-wrap: wrap;
    justify-content: flex-end;
    align-items: center;
    gap: var(--s-3);
    min-width: 0;
  }
  nav {
    display: flex;
    flex-wrap: wrap;
    justify-content: space-between;
    align-items: center;
    gap: var(--s-3);
    min-height: var(--h-header);
  }
  .segmented {
    display: flex;
    flex: none;
    padding: var(--p-toggle);
    border: 1px solid var(--c-line);
    border-radius: var(--r-full);
  }
  .segmented button {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: var(--s-2);
    min-width: var(--h-header);
    height: calc(var(--h-header) - 2 * var(--p-toggle) - 2px);
    padding: 0 var(--s-4);
    border: 0;
    border-radius: var(--r-full);
    background: none;
    color: var(--c-muted);
    font: 700 var(--t-small) / 1 var(--f-ja);
    cursor: pointer;
    transition:
      background-color var(--dur-quick) var(--ease-out),
      color var(--dur-quick) var(--ease-out);
  }
  .segmented button[aria-checked='true'] {
    color: var(--c-ink);
  }
  .segmented button[aria-disabled='true'] {
    opacity: 0.4;
    cursor: not-allowed;
  }
  .segmented button:focus-visible {
    outline: var(--st-w-focus) solid var(--c-paper);
    outline-offset: 2px;
  }
</style>
