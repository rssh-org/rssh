<script lang="ts">
    import type {IBuffer, IMarker} from "@xterm/xterm";
    import {onMount} from "svelte";
    import {setupSoftKeyboardInset} from "../soft-keyboard-inset.ts";
    import {detectPrompt} from "../terminal/prompt.ts";
    import {toast} from "../stores/toast.svelte.ts";
    import {t} from "../i18n/index.svelte.ts";
    import * as app from "../stores/app.svelte.ts";
    import * as layout from "../stores/layout.svelte.ts";
    import {findTerminalMatches, locateTerminalMatch, visibleSearchMarks, type SearchSource, type TerminalMatch} from "../terminal/search.ts";

    let {source, tabId, frame, query = $bindable(""), onClose}: {
        source?: SearchSource;
        tabId: string;
        frame: HTMLElement;
        query?: string;
        onClose: () => void;
    } = $props();

    const pageSize = 8;
    const id = $props.id();
    let input: HTMLInputElement;
    let list: HTMLDivElement;
    let matches = $state.raw<TerminalMatch[]>([]);
    let active = $state(0);
    let located = $state(-1);
    let markAll = $state(false);
    let viewportY = $state(0);
    let pulse = $state(0);
    let anchor: IMarker | undefined;
    let unfolded = $derived(markAll ? matches.filter(m => m.foldedBlockId === undefined) : []);
    let marks = $derived.by(() => {
        const current = matches[located];
        if (!source || (!current && !unfolded.length)) return;
        return visibleSearchMarks(source.term, markAll ? unfolded : [current], viewportY, current);
    });
    let page = $derived(Math.floor(active / pageSize));
    let pageStart = $derived(page * pageSize);
    let pages = $derived(Math.ceil(matches.length / pageSize));
    let label = $derived(app.tabs().find(tab => tab.id === tabId)?.label);
    let pending = 0;
    let scrollFrame = 0;

    export function focus() {
        input.focus({preventScroll: true});
    }

    onMount(() => {
        // On narrow panes the list occupies the top of the screen. Keep
        // the prompt visible until an explicit jump chooses another row.
        const term = source?.term;
        if (term) {
            const buf = term.buffer.active;
            const cursor = buf.baseY + buf.cursorY - buf.viewportY;
            if (cursor < term.rows) frame.scrollTop = (cursor + 1) * frame.scrollHeight / term.rows - frame.clientHeight;
        }
        const cleanup = setupSoftKeyboardInset(frame.parentElement!, input);
        return () => {
            cleanup();
            frame.scrollLeft = frame.scrollTop = 0;
        };
    });

    function commandLabel(line: string) {
        const prompt = detectPrompt(line);
        return prompt ? line.slice(prompt.end).trimStart() || line : line;
    }

    // The screen is exactly the cell grid for both WebGL and DOM renderers.
    // Its children follow frame panning and font changes without pixel offsets.
    function mountMarks(node: HTMLElement) {
        source?.term.element?.querySelector(".xterm-screen")?.appendChild(node);
        return {destroy: () => node.remove()};
    }

    function clearHit() {
        cancelAnimationFrame(scrollFrame);
        anchor?.dispose();
        anchor = undefined;
        located = -1;
    }

    // Reflow can remove the row containing the hit. Anchor the beginning
    // of the logical line and keep the match's offset within it.
    function lineStart(buf: IBuffer, row: number) {
        while (row > 0 && buf.getLine(row)?.isWrapped) row--;
        return row;
    }

    function refresh() {
        clearTimeout(pending);
        pending = 0;
        if (!source) return;
        const previous = matches[located];
        matches = findTerminalMatches(source, query);
        const buf = source.term.buffer.active;
        viewportY = buf.viewportY;
        if (previous) {
            const row = anchor?.line ?? lineStart(buf, previous.row);
            const index = matches.findIndex(m => !m.foldedBlockId && m.blockId === previous.blockId &&
                m.index === previous.index && m.row >= row && lineStart(buf, m.row) === row);
            if (index < 0) clearHit();
            else {
                if (active === located) active = index;
                located = index;
            }
        }
        active = Math.min(active, Math.max(0, matches.length - 1));
    }

    // FoldStore splices rows without an xterm write. Never use a previous
    // scan for navigation while the coalesced update is still pending.
    function invalidate() {
        if (!pending) pending = window.setTimeout(refresh, 60);
    }

    $effect(() => {
        const current = source;
        const value = query;
        active = 0;
        matches = current ? findTerminalMatches(current, value) : [];
        if (!current || !value) return;
        const {term, tracker, folds} = current;
        viewportY = term.buffer.active.viewportY;
        const subscriptions = [
            term.onWriteParsed(invalidate), term.onResize(invalidate),
            term.onScroll(() => { viewportY = term.buffer.active.viewportY; }),
            term.buffer.onBufferChange(() => { clearHit(); refresh(); }),
            tracker.onChange(invalidate), folds.onChange(invalidate),
        ];
        return () => {
            subscriptions.forEach(s => s.dispose());
            clearTimeout(pending);
            pending = 0;
            clearHit();
        };
    });

    $effect(() => {
        active;
        list.querySelector<HTMLElement>('[aria-current="true"]')?.scrollIntoView({block: "nearest"});
    });

    function locate(index: number) {
        if (!source) return;
        if (pending) {
            const clicked = matches[index];
            refresh();
            const current = matches[index];
            if (!current || current.text !== clicked.text || current.index !== clicked.index ||
                current.blockId !== clicked.blockId) return;
        }
        const hit = matches[index];
        if (!hit) return;
        const {term} = source;
        clearHit();
        const range = locateTerminalMatch(source, hit);
        if (range === "selection") {
            toast.info(t("terminal.search.selection_conflict"));
            return;
        }
        if (hit.foldedBlockId) refresh();
        if (!range) {
            toast.info(t("terminal.search.out_of_range"));
            return;
        }
        const {row, col, size} = range;
        // Restoring saved rows may also have trimmed earlier matches.
        if (hit.foldedBlockId) {
            index = matches.findIndex(m => !m.foldedBlockId && m.row === row && m.start === hit.start);
            if (index < 0) return;
        }
        active = index;
        const buf = term.buffer.active;
        if (buf.type === "normal") anchor = term.registerMarker(lineStart(buf, row) - buf.baseY - buf.cursorY);
        located = active;
        pulse++;
        focus();

        // xterm updates the scroll height of a restored fold on its next render.
        scrollFrame = requestAnimationFrame(() => {
            if (located < 0) return;
            const y = matches[located].row;
            term.scrollToLine(Math.max(0, y - Math.floor(term.rows / 2)));
            viewportY = term.buffer.active.viewportY;
            const screen = term.element?.querySelector(".xterm-screen")?.getBoundingClientRect();
            if (!screen) return;
            const x = (col + Math.min(size, term.cols - col) / 2) * screen.width / term.cols;
            const top = (y - term.buffer.active.viewportY + 0.5) * screen.height / term.rows;
            frame.scrollLeft = Math.max(0, x - frame.clientWidth / 2);
            frame.scrollTop = Math.max(0, top - frame.clientHeight / 2);
        });
    }

    function move(step: number) {
        if (pending) refresh();
        if (matches.length) active = (active + step + matches.length) % matches.length;
    }

    function next(step: number) {
        move(step);
        locate(active);
    }

    function handleKey(event: KeyboardEvent) {
        if (event.isComposing) return;
        if (event.key === "Escape") {
            event.preventDefault();
            event.stopPropagation();
            onClose();
            return;
        }
        if (event.target !== input) return;
        if (event.key === "ArrowUp") move(-1);
        else if (event.key === "ArrowDown") move(1);
        else if (event.key === "Enter") next(event.shiftKey ? -1 : active === located ? 1 : 0);
        else return;
        event.preventDefault();
    }
</script>

{#if marks}
    <div class="search-marks" aria-hidden="true" use:mountMarks>
        {#if marks.path}
            <svg viewBox="0 0 {marks.cols} {marks.rows}" preserveAspectRatio="none">
                <path d={marks.path} vector-effect="non-scaling-stroke" />
            </svg>
        {/if}
        {#key pulse}
            {#each marks.halos as ring}
                <span class="search-halo"
                      style:left={ring.col * 100 / marks.cols + "%"} style:top={ring.row * 100 / marks.rows + "%"}
                      style:width={ring.width * 100 / marks.cols + "%"} style:height={100 / marks.rows + "%"}></span>
            {/each}
        {/key}
    </div>
{/if}

<!-- svelte-ignore a11y_no_noninteractive_element_interactions (Escape also closes from panel buttons.) -->
<aside class="search-bar" class:compact={layout.compact()} aria-label={t("terminal.search.placeholder")}
       onfocusin={() => app.setActivePane(tabId)} onkeydown={handleKey}
       oncontextmenu={(event) => event.stopPropagation()}>
    <div class="controls">
        <div class="field">
            <svg viewBox="0 0 20 20" aria-hidden="true"><circle cx="8.5" cy="8.5" r="5.8"/><path d="m13 13 4.5 4.5"/></svg>
            <input bind:this={input} bind:value={query} autocomplete="off" autocapitalize="off" spellcheck="false"
                   aria-label={t("terminal.search.placeholder")} placeholder={t("terminal.search.placeholder")}
                   aria-describedby={id} />
            {#if query}
                <button aria-label={t("terminal.search.clear")} title={t("terminal.search.clear")} onclick={() => { query = ""; focus(); }}>
                    <svg viewBox="0 0 20 20" aria-hidden="true"><path d="m6 6 8 8M14 6l-8 8"/></svg>
                </button>
            {/if}
        </div>
        <button aria-label={t("terminal.search.prev")} title={t("terminal.search.prev")} disabled={!matches.length} onclick={() => next(-1)}>
            <svg viewBox="0 0 20 20" aria-hidden="true"><path d="m5 12 5-5 5 5"/></svg>
        </button>
        <button aria-label={t("terminal.search.next")} title={t("terminal.search.next")} disabled={!matches.length} onclick={() => next(1)}>
            <svg viewBox="0 0 20 20" aria-hidden="true"><path d="m5 8 5 5 5-5"/></svg>
        </button>
        <button aria-label={t("common.close")} title={t("common.close")} onclick={onClose}>
            <svg viewBox="0 0 20 20" aria-hidden="true"><path d="m5 5 10 10M15 5 5 15"/></svg>
        </button>
    </div>
    <div class="scope">
        <span>{label ? label + " · " : ""}{t("terminal.search.scope")}</span>
        <span {id} aria-live="polite">
            {#if query}{t("terminal.search.count", {n: matches.length ? (active + 1) + " / " + matches.length : 0})}{/if}
        </span>
        <button class="mark-all" aria-label={t("terminal.search.mark_all")} aria-pressed={markAll}
                onclick={() => { markAll = !markAll; focus(); }}>
            {t("terminal.search.mark_all")}
        </button>
    </div>
    <div class="results" bind:this={list}>
        {#each matches.slice(pageStart, pageStart + pageSize) as match, i}
            {@const n = pageStart + i}
            {@const end = match.index + query.length}
            {@const before = match.text.slice(Math.max(0, match.index - 32), match.index)}
            {@const after = match.text.slice(end, end + 48)}
            {@const isCommand = match.blockId && match.command === undefined}
            <button class="result" aria-current={active === n ? "true" : undefined} onclick={() => locate(n)}>
                <span class="caption">
                    <span>
                        {#if match.blockId}{t("terminal.search.block", {n: match.blockId})} · {/if}
                        {t(match.foldedBlockId ? "terminal.search.folded" : isCommand ? "terminal.search.command" : "terminal.search.output")}
                    </span>
                    <span class="action">{t(located === n ? "terminal.search.located" : match.foldedBlockId ? "terminal.search.expand" : "terminal.search.locate")}</span>
                </span>
                {#if match.command}<span class="command" title={match.command}>{commandLabel(match.command)}</span>{/if}
                <span class="excerpt">{match.index > before.length ? "…" : ""}{before}<mark>{match.text.slice(match.index, end)}</mark>{after}{match.text.length > end + after.length ? "…" : ""}</span>
            </button>
        {:else}
            {#if query}<div class="empty">{t("terminal.search.empty")}</div>{/if}
        {/each}
        {#if pages > 1}
            <div class="pages">
                <button disabled={!page} onclick={() => { active = pageStart - pageSize; focus(); }}>{t("terminal.search.prev_page")}</button>
                <span>{page + 1} / {pages}</span>
                <button disabled={page + 1 >= pages} onclick={() => { active = pageStart + pageSize; focus(); }}>{t("terminal.search.next_page")}</button>
            </div>
        {/if}
    </div>
    <div class="hint"><kbd>↑</kbd><kbd>↓</kbd> {t("terminal.search.choose")} <kbd>↵</kbd> {t("terminal.search.locate")}</div>
</aside>

<style>
    .search-marks {
        position: absolute;
        inset: 0;
        z-index: 4;
        pointer-events: none;
    }
    .search-marks svg {
        width: 100%;
        height: 100%;
        stroke: var(--warning);
        stroke-width: 1.5;
        opacity: 0.8;
        overflow: visible;
    }
    .search-halo {
        position: absolute;
        border-radius: 3px;
        color: var(--accent);
        box-shadow: 0 0 0 2px currentColor, 0 0 6px 1px currentColor;
    }
    @media (prefers-reduced-motion: no-preference) {
        .search-halo { animation: search-pulse 400ms ease-in-out 2; }
    }
    @keyframes search-pulse {
        50% { box-shadow: 0 0 0 3px currentColor, 0 0 14px 4px currentColor; }
    }
    .search-bar {
        display: flex;
        flex-direction: column;
        grid-area: 2 / 2;
        width: min(75cqw, clamp(310px, 38cqw, 420px));
        min-width: 0;
        min-height: 0;
        padding: 12px;
        gap: 9px;
        border-left: 1px solid var(--divider);
        background: var(--bg);
        color: var(--text-sub);
        font-size: 12px;
    }
    .controls, .field, .scope, .caption, .pages, .hint {
        display: flex;
        align-items: center;
        gap: 5px;
    }
    .controls { gap: 1px; flex-wrap: wrap; justify-content: flex-end; }
    .field {
        flex: 1 1 120px;
        min-width: 0;
        padding-left: 9px;
        border-radius: var(--radius-sm);
        background: var(--surface);
        border: 1px solid var(--divider);
    }
    .field:focus-within { border-color: var(--accent); }
    input {
        flex: 1;
        min-width: 0;
        height: 36px;
        font: 13px var(--term-font);
        padding: 0;
        color: var(--text);
        border: 0;
        box-shadow: none;
        outline: none;
        background: transparent;
    }
    svg {
        width: 17px;
        height: 17px;
        flex: none;
        fill: none;
        stroke: currentColor;
        stroke-width: 1.7;
        stroke-linecap: round;
        stroke-linejoin: round;
    }
    button {
        display: flex;
        align-items: center;
        justify-content: center;
        min-width: 30px;
        min-height: 34px;
        border: 0;
        border-radius: var(--radius-xs);
        color: inherit;
        background: transparent;
        font: inherit;
        cursor: pointer;
    }
    button:disabled { opacity: 0.45; cursor: default; }
    button:enabled:hover { color: var(--text); background: var(--accent-soft); }
    button:focus-visible { outline: 2px solid var(--accent); outline-offset: -2px; }
    .scope, .caption, .pages { justify-content: space-between; font-variant-numeric: tabular-nums; }
    .scope span:first-child, .command { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
    .scope span:nth-child(2) { flex: none; margin-left: auto; }
    .mark-all {
        flex: none;
        padding: 0 7px;
        min-height: 26px;
        border: 1px solid var(--divider);
    }
    .mark-all[aria-pressed="true"] {
        color: color-mix(in srgb, var(--accent) 60%, var(--text));
        border-color: var(--accent);
        background: var(--accent-soft);
    }
    .results { flex: 1; min-height: 0; overflow-y: auto; overscroll-behavior: contain; }
    .result {
        display: block;
        width: 100%;
        margin-bottom: 8px;
        padding: 9px 11px;
        text-align: left;
        overflow-wrap: anywhere;
        border-radius: var(--radius-sm);
        border: 1px solid var(--divider);
        background: var(--surface);
    }
    .result[aria-current] { border-color: var(--accent); background: var(--accent-soft); }
    .action, .pages button { color: color-mix(in srgb, var(--accent) 72%, var(--text)); }
    .caption { margin-bottom: 4px; }
    .command, .excerpt { display: block; font: 12px/1.6 var(--term-font); color: var(--text); }
    .command { font-weight: 600; }
    .excerpt { white-space: pre-wrap; }
    mark { color: var(--text); background: color-mix(in srgb, var(--warning) 50%, transparent); border-radius: 3px; }
    .empty { padding: 20px 0; text-align: center; }
    .hint { justify-content: center; }
    kbd { padding: 1px 4px; border: 1px solid var(--divider); border-radius: var(--radius-xs); }
    .compact {
        grid-area: 1 / 1;
        width: auto;
        height: min(50cqh, 275px);
        padding: 6px 9px;
        gap: 5px;
        border-left: 0;
        border-bottom: 1px solid var(--divider);
    }
    .compact .result { padding: 6px 9px; }
    .compact .hint { display: none; }
    @container (max-height: 290px) {
        .search-bar { padding: 4px 7px; gap: 3px; }
        .hint { display: none; }
    }
    @media (pointer: coarse) {
        button, .mark-all { min-height: 44px; min-width: 44px; }
        input { font-size: 16px; }
    }
</style>
