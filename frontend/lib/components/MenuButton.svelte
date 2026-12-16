<script module lang="ts">
    import type { Profile, Tab } from "../stores/app.svelte.ts";

    export type NavItem =
        | { kind: "tab"; tab: Tab }
        | { kind: "new-tab" }
        | { kind: "new-edit" }
        | { kind: "pin"; profile: Profile }
        | { kind: "pinned-menu" }
        | { kind: "pin-window" }
        | { kind: "downloads" }
        | { kind: "settings" };

    export function navItemKey(item: NavItem): string {
        if (item.kind === "tab") return `tab:${item.tab.id}`;
        if (item.kind === "pin") return `pin:${item.profile.id}`;
        return item.kind;
    }
</script>

<script lang="ts">
    import { t } from "../i18n/index.svelte.ts";
    import AppIcon from "./AppIcon.svelte";
    import { sidebarInitial, type AppIconName } from "./app-icon";

    type MenuIcon =
        | { kind: "initial"; text: string }
        | { kind: "svg"; name: AppIconName; filled?: boolean };

    // The layout toggle is a button, but never a Ctrl+Tab destination.
    type MenuItem = NavItem | { kind: "sidebar-toggle"; expanded: boolean; right: boolean };

    interface Props {
        item: MenuItem;
        active?: boolean;
        focused?: boolean;
        dragOver?: boolean;
        pinnedState?: boolean;
        groupColor?: string | null;
        showClose?: boolean;
        horizontal?: boolean;
        /** Vertical sidebar only: inline width override during Ctrl+Tab ripple
         *  (null → CSS :hover / .fill governs). Ignored in horizontal mode. */
        width?: number | null;
        /** Expanded sidebar or touch drawer: row fills the available width. */
        fill?: boolean;
        badge?: string | null;
        redDot?: boolean;
        onActivate: (e?: MouseEvent) => void;
        onClose?: () => void;
        onContextMenu?: (e: MouseEvent) => void;
        onDragStart?: (e: DragEvent) => void;
        onDragOver?: (e: DragEvent) => void;
        onDrop?: (e: DragEvent) => void;
        onDragEnd?: (e: DragEvent) => void;
    }

    let {
        item,
        active = false,
        focused = false,
        dragOver = false,
        pinnedState = false,
        groupColor = null,
        showClose = false,
        horizontal = false,
        width = null,
        fill = false,
        badge = null,
        redDot = false,
        onActivate,
        onClose,
        onContextMenu,
        onDragStart,
        onDragOver,
        onDrop,
        onDragEnd,
    }: Props = $props();

    function iconOf(i: MenuItem): MenuIcon {
        if (i.kind === "sidebar-toggle") {
            return { kind: "svg", name: i.right === i.expanded ? "chevrons-right" : "chevrons-left" };
        }
        if (i.kind === "new-tab") return { kind: "svg", name: "add" };
        if (i.kind === "new-edit") return { kind: "svg", name: "edit" };
        if (i.kind === "pin") return { kind: "initial", text: sidebarInitial(i.profile.name) };
        if (i.kind === "pinned-menu") return { kind: "svg", name: "star", filled: true };
        if (i.kind === "pin-window") return { kind: "svg", name: "pin" };
        if (i.kind === "downloads") return { kind: "svg", name: "transfer" };
        if (i.kind === "settings") return { kind: "svg", name: "settings" };
        if (i.tab.type === "home") return { kind: "svg", name: "home" };
        return { kind: "initial", text: sidebarInitial(i.tab.label) };
    }

    function labelOf(i: MenuItem): string {
        if (i.kind === "sidebar-toggle") return t(i.expanded ? "sidebar.collapse" : "sidebar.expand");
        if (i.kind === "tab") return i.tab.label;
        if (i.kind === "pin") return i.profile.name;
        if (i.kind === "new-tab") return t("tab.new_terminal");
        if (i.kind === "new-edit") return t("tab.new_edit");
        if (i.kind === "pinned-menu") return t("tab.pinned_menu");
        if (i.kind === "pin-window") return t("window.pin");
        if (i.kind === "downloads") return t("tab.downloads");
        return t("tab.settings");
    }

    let icon = $derived(iconOf(item));
    let label = $derived(labelOf(item));
    // Pin-on-top, when ON, uses the selected/active style (it *is* a toggle);
    // pinned profiles keep the warning tint because they're shortcuts, not state.
    let tinted = $derived(item.kind === "pin" || item.kind === "pinned-menu");
    let showActive = $derived(active || (item.kind === "pin-window" && pinnedState));
    let draggable = $derived(!!onDragStart);
    // In horizontal mode, static function entries show icon; content items
    // (tabs, pinned profiles) show the user-supplied label.
    let iconOnly = $derived(horizontal && item.kind !== "tab" && item.kind !== "pin");

    // Merge the two inline-style overrides into one string: the vertical ripple
    // width and the horizontal group-color accent never co-occur, but both ride
    // the same `style` attribute.
    let widthStyle = $derived(!horizontal && width != null ? `width: ${width}px;` : "");
    let accentStyle = $derived(
        horizontal && showActive && groupColor
            ? `--accent: ${groupColor}; --accent-soft: color-mix(in srgb, ${groupColor} 15%, transparent);`
            : ""
    );
    let styleAttr = $derived(`${widthStyle}${accentStyle}` || null);

    // During Ctrl+Tab cycling the row carries an inline ripple width. Use that
    // same signal to lift the row off the terminal (distinct surface + shadow)
    // so non-focused rows don't blend into the same-colored background.
    let rippling = $derived(!horizontal && width != null);
</script>

<button
    class="sb-item"
    class:active={showActive}
    class:focused
    class:drag-over={dragOver}
    class:pinned={tinted}
    class:horizontal
    class:icon-only={iconOnly}
    class:fill
    class:rippling
    draggable={draggable ? "true" : undefined}
    onmousedown={item.kind === "sidebar-toggle" ? (e) => e.preventDefault() : undefined}
    onclick={(e) => onActivate(e)}
    oncontextmenu={onContextMenu}
    ondragstart={onDragStart}
    ondragover={onDragOver}
    ondrop={onDrop}
    ondragend={onDragEnd}
    title={label}
    aria-expanded={item.kind === "sidebar-toggle" ? item.expanded : undefined}
    data-home-trigger={item.kind === "tab" && item.tab.type === "home" ? "true" : undefined}
    data-transfers-trigger={item.kind === "downloads" ? "true" : undefined}
    style={styleAttr}
>
    <span class="sb-icon-wrap">
        <span class="sb-icon" style={groupColor ? `background: ${groupColor}; color: white` : ''}>
            {#if icon.kind === "svg"}
                <AppIcon name={icon.name} size={14} filled={icon.filled} />
            {:else}
                {icon.text}
            {/if}
        </span>
        {#if badge}
            <span class="sb-badge">{badge}</span>
        {:else if redDot}
            <span class="sb-dot" aria-hidden="true"></span>
        {/if}
    </span>
    <span class="sb-label">{label}</span>
    {#if showClose && onClose}
        <span
            class="sb-close"
            role="button"
            tabindex="-1"
            onclick={(e) => { e.stopPropagation(); onClose?.(); }}
        >&times;</span>
    {/if}
</button>

<style>
    .sb-item {
        display: flex;
        align-items: center;
        gap: 8px;
        width: 100%;
        height: 30px;
        padding: 0 4px;
        border: none;
        border-radius: 6px;
        background: transparent;
        color: var(--text-sub);
        font-family: inherit;
        font-size: 13px;
        cursor: pointer;
        transition: all 0.15s;
        text-align: left;
        flex-shrink: 0;
    }

    /* ── Vertical sidebar (AppShell): 40px rail ↔ per-row expansion ──
       Each row owns its width. Hover = cliff (only this row grows). Ctrl+Tab
       sets an inline width (ripple) that overrides these. Expanded sidebars
       and drawers use .fill. overflow:hidden clips the label + close button beyond the
       collapsed 40px so they neither show nor catch clicks until the row
       expands. Placed BEFORE the generic :hover/.active rules so those win the
       equal-specificity background/color ties, while the width rules here keep
       their :not edge. */
    .sb-item:not(.horizontal) {
        width: 40px;
        padding: 0 9px;            /* centers the 22px icon in the 40px rail */
        overflow: hidden;
        pointer-events: auto;      /* opt back in; the overlay around us is none */
        background: var(--bg);     /* solid so cycle rows read over the terminal */
        box-shadow: 0 1px 2px rgba(0, 0, 0, 0.16);
        transition: width 400ms cubic-bezier(0.34, 1.56, 0.64, 1),
                    background 0.15s, color 0.15s;
    }
    .sb-item:not(.horizontal, .fill, [aria-expanded]):hover { width: 240px; }
    .sb-item:not(.horizontal).fill { width: 100%; }
    .sb-item[aria-expanded] .sb-icon {
        background: var(--accent-soft);
        color: var(--accent);
    }
    /* Ctrl+Tab ripple: lift rows off the same-colored terminal so the full
       expanded silhouette (including non-focused rows) is legible. */
    .sb-item:not(.horizontal).rippling {
        background: var(--surface);
        /*box-shadow: var(--raised);*/
    }
    /* Active row's accent tint, OPAQUE for the vertical sidebar. --accent-soft is
       accent@15% over transparent: fine at rest over the solid --bg rail, but once
       the row expands (hover / Ctrl+Tab ripple) and floats over the terminal, the
       transparent tint lets content bleed through. Mix the accent into --bg so the
       floating row is solid — visually identical at rest, opaque while floating. */
    .sb-item:not(.horizontal).active,
    .sb-item:not(.horizontal).rippling.active {
        background: color-mix(in srgb, var(--accent) 15%, var(--bg));
    }

    .sb-item:hover, .sb-item.focused {
        background: var(--surface);
        color: var(--text);
    }

    .sb-item.active {
        background: var(--accent-soft);
        color: var(--accent);
        font-weight: 600;
    }

    .sb-item.focused {
        outline: 1px solid var(--accent);
        outline-offset: -1px;
    }

    .sb-item.drag-over {
        border-top: 2px solid var(--accent);
    }

    .sb-item.pinned {
        color: var(--warning);
    }

    .sb-icon-wrap {
        position: relative;
        display: flex;
        flex-shrink: 0;
    }

    .sb-icon {
        width: 22px;
        height: 22px;
        display: flex;
        align-items: center;
        justify-content: center;
        flex-shrink: 0;
        font-family: var(--term-font);
        font-size: 12px;
        font-weight: 700;
        border-radius: 4px;
        background: var(--surface);
    }

    .sb-badge {
        position: absolute;
        top: -4px;
        right: -6px;
        min-width: 14px;
        height: 14px;
        padding: 0 3px;
        border-radius: 7px;
        background: var(--error);
        color: var(--white);
        font-size: 9px;
        font-weight: 700;
        line-height: 14px;
        text-align: center;
        box-shadow: 0 0 0 2px var(--bg);
        pointer-events: none;
    }

    .sb-dot {
        position: absolute;
        top: -2px;
        right: -2px;
        width: 8px;
        height: 8px;
        border-radius: 50%;
        background: var(--error);
        box-shadow: 0 0 0 2px var(--bg);
        pointer-events: none;
    }

    .sb-item.active .sb-icon {
        background: var(--accent);
        color: var(--bg);
    }

    .sb-label {
        flex: 1;
        overflow: hidden;
        text-overflow: ellipsis;
        white-space: nowrap;
        min-width: 0;
    }

    .sb-close {
        font-size: 14px;
        line-height: 1;
        opacity: 0;
        transition: opacity 0.1s;
        flex-shrink: 0;
        padding: 0 2px;
    }

    .sb-item:hover .sb-close {
        opacity: 0.4;
    }

    .sb-close:hover {
        opacity: 1 !important;
        color: var(--error);
    }

    /* ── Horizontal mode (StripBar): label-only + max-width + ellipsis ── */
    .sb-item.horizontal {
        width: auto;
        height: 32px;
        padding: 0 10px;
        background: var(--surface);
    }
    .sb-item.horizontal:hover,
    .sb-item.horizontal.focused {
        background: var(--divider);
    }
    .sb-item.horizontal .sb-icon { display: none; }
    .sb-item.horizontal .sb-label {
        flex: none;
        max-width: 140px;
    }
    /* Function entries: icon only, compact square-ish button */
    .sb-item.horizontal.icon-only {
        padding: 0 5px;
        gap: 0;
    }
    .sb-item.horizontal.icon-only .sb-icon { display: flex; }
    .sb-item.horizontal.icon-only .sb-label { display: none; }
    .sb-item.horizontal.drag-over {
        border-top: none;
        border-left: 2px solid var(--accent);
    }
</style>
