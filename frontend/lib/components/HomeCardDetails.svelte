<script lang="ts">
  import { onMount } from "svelte";
  import { t } from "../i18n/index.svelte.ts";
  import { createScopedBackHandler } from "../stores/back.svelte.ts";
  import AppIcon from "./AppIcon.svelte";
  import type { AppIconName } from "./app-icon";

  const registerBack = createScopedBackHandler();
  let { id, anchor, touch, item, context, label, color, onClose, onEnter, onLeave }: {
    id: string;
    anchor: HTMLButtonElement;
    touch: boolean;
    item: { name: string; icon: AppIconName; details: () => [string, string][] };
    context: string;
    label: string;
    color?: string | null;
    onClose: () => void;
    onEnter: () => void;
    onLeave: (event: PointerEvent) => void;
  } = $props();

  let panel: HTMLDivElement;
  let content: HTMLDivElement;
  let aboveCard = $state(false);
  const gap = 10;
  const edge = 8;

  function place() {
    if (!anchor.isConnected) return onClose();
    const rect = anchor.getBoundingClientRect();
    const viewport = window.visualViewport;
    const x = viewport?.offsetLeft ?? 0;
    const y = viewport?.offsetTop ?? 0;
    const width = viewport?.width ?? window.innerWidth;
    const height = viewport?.height ?? window.innerHeight;
    panel.style.width = Math.min(340, width - edge * 2) + "px";
    const left = Math.max(x + edge, Math.min(rect.left, x + width - panel.offsetWidth - edge));
    const above = rect.top - y - gap - edge;
    const below = y + height - rect.bottom - gap - edge;
    const up = below < content.scrollHeight + 2 && above > below;
    aboveCard = up;
    panel.style.left = left + "px";
    panel.style.top = up ? "" : rect.bottom + gap + "px";
    panel.style.bottom = up ? window.innerHeight - rect.top + gap + "px" : "";
    panel.style.setProperty("--point", Math.max(16, Math.min(panel.offsetWidth - 26, rect.left - left + 24)) + "px");
    content.style.maxHeight = Math.max(0, up ? above : below) + "px";
  }

  function outside(event: Event) {
    if (event.target instanceof Node && !panel.contains(event.target) && !anchor.contains(event.target)) onClose();
  }

  function escape(event: KeyboardEvent) {
    if (event.key !== "Escape" || event.isComposing || event.defaultPrevented) return;
    // A passive preview must not consume Escape from a terminal in another pane.
    if (event.target instanceof Node && (anchor.contains(event.target) || panel.contains(event.target))) {
      event.preventDefault();
      event.stopPropagation();
    }
    onClose();
  }

  $effect(() => {
    // Discovery can reorder same-sized cards without triggering ResizeObserver.
    void item;
    place();
  });

  onMount(() => {
    // Only a long press takes over the system Back action. A mouse preview
    // must not prevent Enter or arrow navigation in the grid.
    const unregister = touch ? registerBack({ handle: onClose }) : undefined;
    const observer = new ResizeObserver(place);
    observer.observe(anchor);
    observer.observe(content);
    window.addEventListener("keydown", escape, true);
    window.visualViewport?.addEventListener("resize", place);
    return () => {
      observer.disconnect();
      unregister?.();
      window.removeEventListener("keydown", escape, true);
      window.visualViewport?.removeEventListener("resize", place);
    };
  });
</script>

<!-- Dismiss the previous preview before another card handles the same event. -->
<svelte:window onresize={place} onpointerdowncapture={outside} onfocuscapture={outside} />

<div bind:this={panel} {id} class="home-details surface-menu" class:above={aboveCard} role="tooltip"
  onpointerenter={onEnter} onpointerleave={onLeave}
  oncontextmenu={e => e.stopPropagation()}>
  <div class="content" bind:this={content} tabindex="-1">
    <div class="context">
      <AppIcon name={item.icon} size={16} />
      <span>{context}</span>
      <span class="label" style:color={color}>{label}</span>
    </div>
    <h3>{item.name}</h3>
    <dl>
      {#each item.details() as [field, value]}
        <dt>{field}</dt>
        <dd class:running={field === t("home.detail.status") && (value === "running" || value === "Running")}>{value}</dd>
      {/each}
    </dl>
  </div>
</div>

<style>
  .home-details {
    position: fixed;
    z-index: 500;
    color: var(--text);
    font-size: 12px;
    line-height: 1.5;
    overflow-wrap: anywhere;
    -webkit-user-select: text;
    user-select: text;
  }
  /* Bridge the gap so the pointer can reach selectable values at any speed. */
  .home-details::after { content: ""; position: absolute; inset: -11px 0 100%; }
  .home-details.above::after { inset: 100% 0 -11px; }
  .home-details::before {
    content: "";
    position: absolute;
    top: -6px;
    left: var(--point);
    width: 12px;
    height: 12px;
    background: var(--surface);
    transform: rotate(45deg);
    border: solid var(--divider);
    border-width: 1px 0 0 1px;
  }
  .home-details.above::before { top: auto; bottom: -6px; transform: rotate(225deg); }
  .content { padding: 15px 17px; overflow-y: auto; overscroll-behavior: contain; border-radius: inherit; }
  .context, .label { display: flex; gap: 6px; align-items: center; color: var(--text-sub); }
  .context { flex-wrap: wrap; }
  .label { margin-left: auto; font-weight: 600; }
  .label::before { content: ""; width: 4px; height: 12px; flex-shrink: 0; border-radius: 2px; background: currentColor; }
  h3 { font-size: 15px; line-height: 1.4; font-weight: 600; margin: 6px 0 11px; }
  dl {
    display: grid;
    grid-template-columns: fit-content(42%) minmax(0, 1fr);
    gap: 6px 16px;
    margin: 0;
    border-top: 1px solid var(--divider);
    padding-top: 11px;
  }
  dt { color: var(--text-sub); }
  dd { margin: 0; font: 12.5px/18px var(--term-font); white-space: pre-wrap; }
  .running { color: var(--success); }
</style>
