<script lang="ts">
    import {onDestroy, onMount, untrack} from "svelte";
    import {SvelteSet} from "svelte/reactivity";
    import {Terminal, type IDisposable} from "@xterm/xterm";
    import {FitAddon} from "@xterm/addon-fit";
    import TerminalSearch from "./TerminalSearch.svelte";
    import type {SearchSource} from "../terminal/search.ts";
    import {Unicode11Addon} from "@xterm/addon-unicode11";
    import {ImageAddon} from "@xterm/addon-image";
    import {invoke} from "@tauri-apps/api/core";
    import {listen, type UnlistenFn} from "@tauri-apps/api/event";
    import type {ConnectorSpec, HighlightRule, TelnetProfile} from "../stores/app.svelte.ts";
    import * as app from "../stores/app.svelte.ts";
    import {createScopedBackHandler} from "../stores/back.svelte.ts";
    import { terminalPolicy } from "../stores/runtime.svelte.ts";
    import { isIOS } from "../platform.ts";
    import { supportsTouch, isTouchContextMenu } from "../input.ts";
    import * as syncStatus from "../stores/sync.svelte.ts";
    import * as ai from "../ai/store.svelte.ts";
    import * as theme from "../themes/store.svelte.ts";
    import {loadTerminalWaveColor, terminalWaveTheme} from "../terminal/environment-wave.ts";
    import EnvironmentWave from "./EnvironmentWave.svelte";
    import TerminalKeybar from "./TerminalKeybar.svelte";
    import {registerRsshOscHandlers} from "../osc/handler.ts";
    import {registerClipboardOscHandler} from "../osc/clipboard.ts";
    import {createCommandBlockTracker, type CommandBlock, type CommandBlockTracker} from "../terminal/command-blocks.ts";
    import {readViewportSnapshot, readViewportText} from "../terminal/viewport-snapshot.ts";
    import {trackReportExcerpts} from "../terminal/report-excerpt.ts";
    import {addToReport} from "../terminal/add-to-report.ts";
    import {createFoldStore, type FoldStore} from "../terminal/folds.ts";
    import {
        TERMINAL_SCROLLBACK_LINES,
        commandBlockFoldCacheLines,
        BACKLOG_DROP_TRIGGER_BYTES,
        BACKLOG_INDICATOR_BYTES,
        BACKLOG_QUIESCENCE_MS,
    } from "../terminal/limits.ts";
    import {createPaintScheduler, type PaintScheduler} from "../terminal/paint-scheduler.ts";
    import {createOutputFeeder, formatBacklogBytes, type OutputFeeder} from "../terminal/output-feeder.ts";
    import {resetTerminalConnection} from "../terminal/connection-reset.ts";
    import {decodeStreamChunk} from "../terminal/stream-decode.ts";
    import {terminalRowHeight} from "../terminal/row-height.ts";

    import {
        extractBlockTextForAi,
        formatBlockClipboardText,
        formatFoldLabel,
        snapshotBlockTextsForCopy,
        visibleBlockEndLine,
    } from "../terminal/block-content.ts";
    import {setupTouchScroll} from "../terminal/touch-scroll.ts";
    import {setupTerminalSoftKeyboard} from "../terminal/soft-keyboard.ts";
    import {registerBracketedPasteProvider, unregisterBracketedPasteProvider} from "../terminal/bracketed-paste.ts";
    import {registerAlternateScreenProvider, unregisterAlternateScreenProvider} from "../terminal/alternate-screen.ts";
    import {setupXtermIme229Workaround} from "../terminal/xterm-ime-229-workaround.ts";
    import {setupXtermNativeTouch} from "../terminal/xterm-native-touch.ts";
    import {WebglAddon, disposeWebglAddon} from "../terminal/webgl-addon.ts";
    import {createReservedSessionAttempt} from "../terminal/reserved-session-attempt.ts";
    import {sessionCleanupScope} from "../stores/session-cleanup.svelte.ts";
    import {renderBlocksToBlob} from "../terminal/block-to-image.ts";
    import {inputNewline, normalizeIncoming, bytesToHex, parseHexInput, parseLoginScript, remapEditingKeys, normalizeOutgoing, type LoginStep} from "../terminal/serial-transforms.ts";
    import {compileHighlightRules, type CompiledHighlightRule} from "../terminal/highlight.ts";
    import {HighlightDecorator} from "../terminal/highlight-decorations.ts";
    import {t, errMsg} from "../i18n/index.svelte.ts";
    import {readText as readClipboard, writeText as writeClipboard} from "../clipboard.ts";
    import {toast} from "../stores/toast.svelte.ts";
    import {ACTIONS, matchBinding, optionArrowWordMotion, type ActionId} from "../keyboard/keymap.ts";
    import * as keymap from "../stores/keymap.svelte.ts";
    import BlockContextMenu, {type MenuItem} from "./BlockContextMenu.svelte";

    let hlRules = $state<HighlightRule[]>([]);
    let hlCompiled = $state<CompiledHighlightRule[]>([]);
    let hlEverLoaded = false;
    let highlightDecorator: HighlightDecorator | undefined;

    function buildCompiledRules(rules: HighlightRule[]) {
        hlCompiled = compileHighlightRules(rules);
    }

    // React to HighlightManager edits. The store's `highlightsRevision`
    // counter is bumped on add/remove/reset; we then re-read the rules
    // and recompile. `hlEverLoaded` skips the very first run — the initial
    // load happens in onMount so the effect would otherwise double-load.
    // This must sit at script top-level (not inside the async onMount)
    // because $effect added after an `await` is not tracked by Svelte 5.
    $effect(() => {
        app.highlightsRevision();
        syncStatus.configurationRevision();
        if (!hlEverLoaded) return;
        void (async () => {
            try {
                hlRules = await app.loadHighlights();
                buildCompiledRules(hlRules);
            } catch { /* DB read failure is non-fatal — old rules stay */ }
        })();
    });

    // Push compiled rules to the decoration layer whenever they change. The
    // decorator repaints the visible buffer, so an edit re-highlights existing
    // scrollback too — something the old write-time byte rewrite could never do.
    // Read hlCompiled UNCONDITIONALLY first: `decorator?.setRules(hlCompiled)`
    // short-circuits the whole expression (incl. the argument) while the
    // decorator is still undefined on first run, so hlCompiled would never be
    // tracked and the effect would never re-fire when rules load.
    $effect(() => {
        const rules = hlCompiled;
        highlightDecorator?.setRules(rules);
    });

    let {tabId, tabType, meta = {}}: {
        tabId: string;
        tabType: app.TerminalTabType;
        meta: Record<string, string>;
    } = $props();

    let waveColor = $state<string | null>(null);
    let baseTermTheme = $state(theme.currentTermTheme());

    $effect(() => {
        const colors = terminalWaveTheme(baseTermTheme, true);
        if (terminal) terminal.options.theme = colors;
    });

    let containerEl: HTMLDivElement;
    let paneEl: HTMLDivElement; // the .term-outer root — soft-keyboard inset target
    let searchPanel = $state<ReturnType<typeof TerminalSearch>>();
    let terminalFrame = $state<HTMLDivElement>();
    let searchSource = $state.raw<SearchSource>();

    type AuthPromptData = { name?: string; instructions?: string; prompts: { prompt: string; echo: boolean }[] };
    const promptDescriptionId = $props.id();
    let sshPrompt: { input: IDisposable; cancel: () => Promise<void> } | undefined;
    let promptUi = $state<{ pasteId: string; echo: boolean; description: string }>();
    let discardedComposition = $state.raw<Element | null>(null);
    const hideAnswer = $derived(promptUi?.echo === false || !!discardedComposition);

    function clearSshPromptUi() {
        // A timeout can end the question while the IME still owns the input.
        // xterm draws the preedit in a separate element and may update it again.
        if (promptUi?.echo === false) {
            const view = containerEl.querySelector(".composition-view");
            if (view?.classList.contains("active")) discardedComposition = view;
            if (view) view.textContent = "";
        }
        if (sshPrompt && terminal.textarea) terminal.textarea.value = "";
        sshPrompt?.input.dispose();
        sshPrompt = undefined;
        promptUi = undefined;
    }

    function finishDiscardedComposition() {
        if (!discardedComposition) return;
        discardedComposition.textContent = "";
        if (terminal.textarea) terminal.textarea.value = "";
        // xterm also flushes synchronously before the next regular keydown.
        if (!discardedComposition.classList.contains("active")) discardedComposition = null;
    }

    // Server-supplied questions are plain text. Never let them drive xterm's
    // escape sequence handlers or generate input while we wait for a password.
    function promptText(text: string): string {
        return text.replace(/[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f]/g, "").replace(/\r\n?|\n/g, "\r\n");
    }

    /** Only the pending SSH attempt owns terminal input. A keyboard-interactive
     * request takes one reply for the whole round, even with zero questions. */
    async function beginTerminalPrompt(
        sid: string,
        { name, instructions, prompts }: AuthPromptData,
        submit: (responses: string[]) => Promise<void>,
        cancel: () => Promise<void>,
    ) {
        // Direct prompt writes must not overtake queued SSH handshake logs.
        if (outputFeeder?.pendingBytes()) await outputFeeder.flush();
        if (!acceptsSessionEvent(sid) || !reservedSessionAttempt.isPending()) return;
        clearSshPromptUi();
        terminal.write("\r\n");
        const header = [name ?? "", instructions ?? ""].filter(Boolean).map(promptText);
        for (const text of header) terminal.write(text + "\r\n");

        const responses: string[] = [];
        const buffer: string[] = [];
        let echoReady = false;
        function failed(error: unknown) {
            if (!acceptsSessionEvent(sid) || !reservedSessionAttempt.isPending()) return;
            reservedSessionAttempt.cancel();
            announceDisconnected(errMsg(error));
        }

        function nextQuestion() {
            const question = prompts[responses.length];
            if (!question) {
                submit(responses).catch(failed);
                return;
            }
            const text = promptText(question.prompt);
            promptUi = {
                pasteId: crypto.randomUUID(),
                echo: question.echo,
                description: [...header, text].join("\n"),
            };
            const input = terminal.onData(onData);
            sshPrompt = { input, cancel };
            echoReady = false;
            terminal.write(text, () => {
                if (!question.echo || sshPrompt?.input !== input) return;
                // Restoring a pending wrap clamps the cursor to the last cell.
                // Finish the wrap before saving, then echo any early keystrokes.
                const wrap = terminal.buffer.active.cursorX >= terminal.cols ? "\r\n" : "";
                terminal.write(wrap + "\x1b7" + buffer.join(""));
                echoReady = true;
            });
        }

        function finishQuestion(cancelled: boolean) {
            if (prompts[responses.length].echo && !echoReady) terminal.write(buffer.join(""));
            clearSshPromptUi();
            if (cancelled) {
                terminal.write("^C\r\n");
                cancel().catch(failed);
                return;
            }
            terminal.write("\r\n");
            responses.push(buffer.join(""));
            buffer.length = 0;
            nextQuestion();
        }

        function onData(data: string) {
            if (discardedComposition) return finishDiscardedComposition();
            const keys = processInput(data);
            if (keys.startsWith("\x1b")) return; // Arrow, Delete and other xterm key sequences.
            for (const ch of keys) {
                if (ch === "\r" || ch === "\n") return finishQuestion(false);
                if (ch === "\x03") return finishQuestion(true);
                if (ch === "\x7f" || ch === "\b") {
                    if (buffer.pop() !== undefined && echoReady) terminal.write("\x1b8\x1b[J" + buffer.join(""));
                    continue;
                }
                if (/[\x00-\x1f\x80-\x9f]/.test(ch)) continue;
                buffer.push(ch);
                if (echoReady) terminal.write(ch);
            }
        }
        nextQuestion();
    }

    let terminal: Terminal;
    let fitAddon: FitAddon;
    let sessionId = $state<string | null>(null);
    let reportCapture: ReturnType<typeof trackReportExcerpts> | undefined;
    // `connectAndWire` crosses several awaits. The generation guards the whole
    // component flow; ReservedSessionAttempt owns the finer Pending/Ready state.
    let connectGeneration = 0;
    let destroyed = false;
    const terminalLifetime = new AbortController();
    let disconnected = $state(false);
    // `connectAndWire` crosses several awaits. The generation guards the whole
    // component flow; ReservedSessionAttempt owns the finer Pending/Ready state.
    let telnetRemoteEcho = $state(false);
    // Telnet scripts are fetched into component memory by profile id. They must
    // never enter tab meta, which is cloned through localStorage for a new
    // headless window.
    let telnetLoginScript = $state("");
    let showSearch = $state(false);
    let searchQuery = $state("");
    const registerBack = createScopedBackHandler();
    $effect(() => {
        if (!showSearch) return;
        // Search is local to its focused pane; sibling Home panes keep keyboard navigation.
        return registerBack({ enabled: () => showSearch && app.activePaneId() === tabId, handle: closeSearch });
    });

    // The native selection menu can outlive a question. Never reuse its
    // destination for a later answer, even in the same authentication round.
    const pasteTarget = $derived(disconnected ? undefined : promptUi?.pasteId ?? sessionId ?? undefined);
    $effect(() => {
        const id = pasteTarget;
        if (!id) return;
        const host = containerEl;
        const eventName = `terminal:paste:${id}`;
        const onPaste = (event: Event) => {
            if (!canPaste(id)) return;
            const { text, error, readClipboard: shouldRead } = (event as CustomEvent<{
                text?: string; error?: string; readClipboard?: boolean;
            }>).detail ?? {};
            if (typeof error === "string") {
                toast.error(t("error.window_clipboard_failed", { op: "read", err: error }));
            } else if (typeof text === "string") {
                pasteText(text);
            } else if (shouldRead === true) {
                void pasteClipboard();
            }
        };
        host.addEventListener(eventName, onPaste);
        return () => host.removeEventListener(eventName, onPaste);
    });

    // Command block overlay state. `paintTick` is a dumb counter we bump
    // whenever something that affects the overlay changes — scroll, render,
    // block list change. The $derived below recomputes svg rects from it.
    let blockTracker: CommandBlockTracker | undefined;
    let foldStore: FoldStore | undefined;
    let paintScheduler: PaintScheduler | undefined;
    let outputFeeder: OutputFeeder | undefined;
    let paintTick = $state(0);
    let isAltBuffer = $state(false);
    // Per-tab: when true the fold store stops auto-folding new output (see
    // shouldAutoFold below). Existing folds stay untouched; flip back to fold
    // future output again. Survives reconnect and tab switches; resets only
    // when the tab closes (this keyed component instance is destroyed).
    let autoFoldDisabled = $state(false);

    function schedulePaintTick() {
        paintScheduler?.schedule();
    }

    function fitTerminal() {
        if (destroyed || !terminal) return;
        // saved fold lines have the current column geometry. Expand them before
        // FitAddon calls terminal.resize(), then reapply the automatic limit to
        // the reflowed rows. This also runs while the alt buffer is active;
        // FoldStore itself is bound to the normal history buffer and defers the
        // re-fold until the normal buffer becomes active again.
        const proposed = fitAddon?.proposeDimensions();
        const dimensionsChanged = !!proposed
            && (proposed.cols !== terminal.cols || proposed.rows !== terminal.rows);
        if (dimensionsChanged) foldStore?.unfoldAll();
        fitAddon?.fit();
        if (dimensionsChanged) foldStore?.enforceAutoFold();
    }

    // Backlog badge: value written at most once per animation frame. The rAF
    // chain self-sustains while pending > 0 (drain progress) and stops on 0.
    let backlogBytes = $state(0);
    let backlogRaf: number | null = null;

    function scheduleBacklogUpdate() {
        if (backlogRaf !== null) return;
        backlogRaf = requestAnimationFrame(updateBacklog);
    }

    function updateBacklog() {
        backlogRaf = null;
        const pending = outputFeeder?.pendingBytes() ?? 0;
        if (pending !== backlogBytes) backlogBytes = pending;
        if (pending > 0) scheduleBacklogUpdate();
    }

    function writeRawOutput(raw: Uint8Array) {
        if (outputFeeder) {
            outputFeeder.push(raw);
            scheduleBacklogUpdate();
        } else {
            terminal.write(raw);
        }
    }

    /** Kernel-tty SIGINT semantics: with a big backlog pending, Ctrl+C must
     * stop the DISPLAY, not just kill the producer. Drop everything not yet
     * rendered, then discard stale bytes still in flight until the pipe goes
     * quiet — otherwise the webview event queue refills the screen anyway. */
    function maybeReleaseBacklog(text: string) {
        if (!outputFeeder) return;
        if (!text.includes("\x03")) return;
        if (outputFeeder.pendingBytes() <= BACKLOG_DROP_TRIGGER_BYTES) return;
        outputFeeder.dropPending();
        outputFeeder.armQuiescentDrop(BACKLOG_QUIESCENCE_MS);
    }

    // 右键菜单状态。null = 不显示。
    type CtxMenu = { x: number; y: number; items: MenuItem[] };
    let ctxMenu = $state<CtxMenu | null>(null);

    type BlockRect = {
        id: number;
        y: number;
        h: number;
        color: string;
        startLine: number;
        endLine: number;
        folded: boolean;
        foldCount: number; // 仅 folded=true 有效
    };

    const blockRects = $derived.by((): BlockRect[] => {
        paintTick; // dependency
        // selectedBlockIds 是 SvelteSet，下方 .has() 调用自带 reactivity
        if (!app.commandBlockBar()) return [];
        if (!terminal || !blockTracker || !containerEl || isAltBuffer) return [];
        const rowHeight = terminalRowHeight(terminal, containerEl);
        if (!rowHeight) return [];
        const buf = terminal.buffer.active;
        const viewportY = buf.viewportY;
        const rows = terminal.rows;
        // For an unfinished block, its tail is wherever the cursor currently
        // sits (absolute row = baseY + cursorY). This grows naturally as the
        // shell writes output and stops at the real last line — not at the
        // bottom of the viewport.
        const cursorAbs = buf.baseY + buf.cursorY;
        const out: BlockRect[] = [];
        for (const b of blockTracker.blocks) {
            if (b.start.isDisposed) continue;
            const fold = foldStore?.getFold(b.id);
            const folded = fold !== undefined;
            // Full fold leaves only the command row. An automatic prefix fold
            // keeps the newest output rows visible, so its bar still spans them.
            const startLine = b.start.line;
            const endLine = visibleBlockEndLine(b, cursorAbs, fold);
            const top = Math.max(startLine, viewportY);
            const bot = Math.min(endLine, viewportY + rows - 1);
            if (top > bot) continue;
            out.push({
                id: b.id,
                y: (top - viewportY) * rowHeight,
                h: (bot - top + 1) * rowHeight,
                color: b.color,
                startLine,
                endLine,
                folded,
                foldCount: fold?.count ?? 0,
            });
        }
        return out;
    });

    // Block 选中集合 — Finder 风格多选，halo 是它的视觉投影。
    //   单击          → 排他选中 + 顺带选中文本（让 Cmd+C 直接复制单块输出）
    //   Shift+click   → 锚点 .. 目标范围（清旧、填范围、anchor 不动、不动文本选区）
    //   Cmd/Ctrl+click → toggle 该块（anchor 移到此块、不动文本选区）
    //
    // 必须用 SvelteSet：原生 Set 在 $state 里 add/delete 不会让消费者
    // ($derived、模板表达式) 重算 —— Svelte 5 不给原生 Set 自动加代理。
    const selectedBlockIds = new SvelteSet<number>();

    // 染色：右键"染色"打开的块集合。会话级、非持久——块被 scrollback GC 掉，
    // 染色跟着消失（块本身就是临时的，给它造持久层是解决不存在的问题）。
    // 不变式：块 GC 时必须从这里剪枝，否则新块复用旧 id 会"鬼染色"。
    // 剪枝逻辑挂在 blockTracker.onChange，跟 selectedBlockIds 同一处。
    const coloredBlockIds = new SvelteSet<number>();
    let selectionAnchorId: number | null = null;

    // 自动染色：开关开着时，每个新块一出现就自动染（等价于自动右键"染色"）。
    // 块 id 单调递增、永不复用，用一个水位线整数记"已自动处理到哪"，保证每块只自动
    // 染一次——右键"取消染色"删掉的块 id 在水位线之下，不会被下一帧重新染回来。
    // 中途打开开关时，存量块（id > 水位线）也会被一并染上。
    let autoColoredHwm = 0;
    // blockListRevision 只在块集合真正增删时自增（见 blockTracker.onChange），不像
    // paintTick 每次滚动/渲染都跳 —— 否则开着自动染色时每帧都要空扫一遍所有块。
    let blockListRevision = $state(0);
    $effect(() => {
        blockListRevision; // 仅块集合变化时重算
        if (!app.autoColorBlocks() || !blockTracker) return;
        let maxId = autoColoredHwm;
        for (const b of blockTracker.blocks) {
            if (b.id > autoColoredHwm) coloredBlockIds.add(b.id);
            if (b.id > maxId) maxId = b.id;
        }
        autoColoredHwm = maxId;
    });

    function handleBlockClick(r: BlockRect, ev: MouseEvent) {
        if (ev.shiftKey) rangeSelectTo(r);
        else if (ev.metaKey || ev.ctrlKey) toggleSelect(r);
        else singleSelect(r);
    }

    function singleSelect(r: BlockRect) {
        selectedBlockIds.clear();
        selectedBlockIds.add(r.id);
        selectionAnchorId = r.id;
        // 顺带选中文本——单块复制是最高频场景，让 Cmd+C 直接走通
        terminal?.selectLines(r.startLine, r.endLine);
    }

    function toggleSelect(r: BlockRect) {
        if (selectedBlockIds.has(r.id)) selectedBlockIds.delete(r.id);
        else selectedBlockIds.add(r.id);
        selectionAnchorId = r.id;
    }

    function rangeSelectTo(r: BlockRect) {
        // 没 anchor 时退化为单击——Finder 同款行为
        if (selectionAnchorId === null || !blockTracker) {
            singleSelect(r);
            return;
        }
        const lo = Math.min(selectionAnchorId, r.id);
        const hi = Math.max(selectionAnchorId, r.id);
        selectedBlockIds.clear();
        for (const b of blockTracker.blocks) {
            if (b.id >= lo && b.id <= hi) selectedBlockIds.add(b.id);
        }
        // anchor 不动：shift 是"扩展"，不重置锚点
    }

    function clearBlockSelection() {
        if (selectedBlockIds.size > 0) selectedBlockIds.clear();
        selectionAnchorId = null;
    }

    function onWindowMouseDown(e: MouseEvent) {
        if (selectedBlockIds.size === 0) return;
        const t = e.target as Element | null;
        if (!t) return;
        // 点 bar 自身或菜单内部不清空——分别由 toggle / 菜单 action 处理。
        if (t.closest(".block-hit") || t.closest(".block-menu")) return;
        clearBlockSelection();
    }

    function onWindowKeyDown(e: KeyboardEvent) {
        if (e.key === "Escape" && selectedBlockIds.size > 0) {
            clearBlockSelection();
            // 不 preventDefault：Esc 仍要送到 shell（vim/less 等需要）。
        }
    }

    /** Finder 规则：右键对象 ∈ 已选集 → 作用于全部已选；否则 → 仅作用于该块。
     *  用于"复制"类操作。fold 仍是 per-block 动作，不走这条。 */
    function copyTargetBlocks(rightClickedId: number): CommandBlock[] {
        if (!blockTracker) return [];
        const ids = selectedBlockIds.has(rightClickedId)
            ? new Set(selectedBlockIds)
            : new Set([rightClickedId]);
        return blockTracker.blocks.filter((b) => ids.has(b.id));
    }

    async function copyBlocksAsText(blocks: CommandBlock[]) {
        if (!terminal || blocks.length === 0) return;
        // arboard (not navigator.clipboard) so this process — not WebKitGTK —
        // owns the X11 CLIPBOARD selection. Otherwise a later arboard-based
        // paste (clipboard_read) deadlocks on its own WebView and times out.
        try {
            const blockTexts = snapshotBlockTextsForCopy(terminal, blocks, foldStore);
            if (blockTexts.length === 0) return;
            const redaction = await app.loadCommandBlockRedaction(true);
            const text = formatBlockClipboardText(blockTexts, redaction);
            if (!text) return;
            await writeClipboard(text);
            clearBlockSelection();
        } catch (error) {
            toast.error(errMsg(error));
        }
    }

    function copyBlocksAsImage(blocks: CommandBlock[]) {
        if (!terminal || blocks.length === 0) return;
        // 特性检测：某些 WebView/旧浏览器没有 ClipboardItem 或 clipboard.write，
        // `new ClipboardItem(...)` 会同步 throw ReferenceError，那是发生在
        // .catch() 前的，会冒泡到 click handler 把 UI 搞炸。先 bail out。
        if (typeof ClipboardItem === "undefined" || !navigator.clipboard?.write) {
            toast.error(t("terminal.block.copy_image_unavailable"));
            return;
        }
        // 关键：clipboard.write 必须**同步**地在 click handler 里调用，
        // ClipboardItem 接受 Promise<Blob> 由浏览器自己等。中间任何 await
        // 都会让 user gesture 失效 → NotAllowedError。
        try {
            // Re-read the policy for each copy. This is infrequent, keeps sync
            // imports immediately visible, and fails closed if DB/regex loading
            // fails. ClipboardItem receives the promise while the user gesture
            // is still active, so the async read does not break clipboard access.
            const pngPromise = renderBlocksToBlob(
                terminal, blocks, { theme: baseTermTheme }, foldStore, () => app.loadCommandBlockRedaction(true),
            ).then((blob) => {
                if (!blob) throw new Error("render produced no blob");
                return blob;
            });
            navigator.clipboard
                .write([new ClipboardItem({ "image/png": pngPromise })])
                .then(() => clearBlockSelection())
                .catch((error) => toast.error(errMsg(error)));
        } catch (e) {
            // ClipboardItem 构造或 clipboard.write 调用本身的 sync throw 兜底
            toast.error(errMsg(e));
        }
    }

    /** 把目标块的内容塞进 AI 输入框（不发送）。打开面板 + prefill，用户过目再发。
     *  面板绑定 activeTabId，而右键的终端就是 activeTab，所以 tabId 必然对得上。 */
    function sendBlocksToAi(blocks: CommandBlock[]) {
        if (!terminal || blocks.length === 0) return;
        const text = extractBlockTextForAi(terminal, blocks, foldStore);
        if (!text) return;
        app.openAiPanel(tabId);
        ai.prefillInput(tabId, text);
        clearBlockSelection();
    }

    function openBlockMenu(r: BlockRect, e: MouseEvent) {
        // The block gutter sits outside xterm's touch-selection capture guard.
        if (isTouchContextMenu(e)) return;
        e.preventDefault();
        e.stopPropagation();
        if (!foldStore || !blockTracker) return;
        const folded = r.folded;
        // 折叠仅对"已关闭、有 body"的 block 可用。展开总是可用（能进菜单
        // 说明 fold 记录还在，对应 block.start 仍存活）。
        const block = blockTracker.blocks.find((b) => b.id === r.id);
        const canFold = !!block && !!block.end && !block.end.isDisposed
                          && block.start.line + 1 <= block.end.line;
        // Finder 规则确定"复制"目标。snapshot：菜单弹出那一刻的选区
        // 决定操作对象，后续 selectedBlockIds 变化不影响 onClick 闭包。
        const targets = copyTargetBlocks(r.id);
        const n = targets.length;
        const textLabel = n > 1
            ? t("terminal.block.menu.copy_text_n", { n })
            : t("terminal.block.menu.copy_text");
        const imageLabel = n > 1
            ? t("terminal.block.menu.copy_image_n", { n })
            : t("terminal.block.menu.copy_image");
        // 染色是 per-block 状态 toggle（像 fold），不走 Finder 多选——标签随右键块的染色态翻转。
        const colored = coloredBlockIds.has(r.id);
        // Sending blocks requires local API-key or subscription credentials.
        const aiConfigured = ai.hasCredentials(ai.settings());
        const sendAiLabel = n > 1
            ? t("terminal.block.menu.send_ai_n", { n })
            : t("terminal.block.menu.send_ai");
        ctxMenu = {
            x: e.clientX,
            y: e.clientY,
            items: [
                {
                    label: t(folded ? "terminal.block.menu.unfold" : "terminal.block.menu.fold"),
                    disabled: !folded && !canFold,
                    action: () => {
                        if (folded) foldStore!.unfold(r.id);
                        else foldStore!.fold(r.id);
                    },
                },
                {
                    label: t(colored ? "terminal.block.menu.uncolor" : "terminal.block.menu.color"),
                    action: () => {
                        // SvelteSet 的 add/delete 会让模板里的 .has(r.id) 重算 → 染色层即时增删。
                        if (coloredBlockIds.has(r.id)) coloredBlockIds.delete(r.id);
                        else coloredBlockIds.add(r.id);
                    },
                },
                {
                    label: textLabel,
                    disabled: n === 0,
                    action: () => copyBlocksAsText(targets),
                },
                {
                    label: imageLabel,
                    disabled: n === 0,
                    action: () => copyBlocksAsImage(targets),
                },
                {
                    label: sendAiLabel,
                    disabled: n === 0 || !aiConfigured,
                    action: () => sendBlocksToAi(targets),
                },
                {
                    label: t(autoFoldDisabled
                        ? "terminal.block.menu.enable_auto_fold"
                        : "terminal.block.menu.disable_auto_fold"),
                    action: () => { autoFoldDisabled = !autoFoldDisabled; },
                },
            ],
        };
    }

    // Listener tracking — disposed on cleanup/reconnect
    let dataDisposable: IDisposable | undefined;
    let resizeDisposable: IDisposable | undefined;
    let reconnectDisposable: IDisposable | undefined;
    let resizeObs: ResizeObserver;
    let ime229WorkaroundCleanup: (() => void) | undefined;
    let nativeTouchCleanup: (() => void) | undefined;
    let softKeyboard = $state.raw<ReturnType<typeof setupTerminalSoftKeyboard>>();
    let softKeyboardRequested = $state(false);
    let touchScrollCleanup: (() => void) | undefined;

    const isLocal = $derived(tabType === "local");
    const isPtyConnector = $derived(tabType === "docker_exec" || tabType === "kubectl_exec" || tabType === "aws_ssm");
    const isSsh = $derived(tabType === "ssh");
    // Transport table — the per-tab byte-stream IPC contract lives in DATA, not in
    // branches. Adding a transport is one more row, zero code change.
    // resize:null means the transport has no rows/cols (serial) → callers skip it.
    const TRANSPORT: Record<app.TerminalTabType, {
        write: string; resize: string | null; data: string; close: string; closeCmd: string;
    }> = {
        ssh:    { write: "ssh_write",    resize: "ssh_resize",    data: "ssh:data",    close: "ssh:close",    closeCmd: "ssh_disconnect" },
        local:  { write: "pty_write",    resize: "pty_resize",    data: "pty:data",    close: "pty:close",    closeCmd: "pty_close" },
        docker_exec:  { write: "pty_write", resize: "pty_resize", data: "pty:data", close: "pty:close", closeCmd: "pty_close" },
        kubectl_exec: { write: "pty_write", resize: "pty_resize", data: "pty:data", close: "pty:close", closeCmd: "pty_close" },
        aws_ssm:     { write: "pty_write", resize: "pty_resize", data: "pty:data", close: "pty:close", closeCmd: "pty_close" },
        aws_native:  { write: "aws_ssm_write", resize: "aws_ssm_resize", data: "ssm:data", close: "ssm:close", closeCmd: "aws_ssm_close" },
        serial: { write: "serial_write", resize: null,            data: "serial:data", close: "serial:close", closeCmd: "serial_close" },
        telnet: { write: "telnet_write", resize: "telnet_resize", data: "telnet:data", close: "telnet:close", closeCmd: "telnet_close" },
    };
    const writeCmd = $derived(TRANSPORT[tabType].write);
    const resizeCmd = $derived(TRANSPORT[tabType].resize);
    const dataEvent = $derived(TRANSPORT[tabType].data);
    const closeEvent = $derived(TRANSPORT[tabType].close);
    const closeCmd = $derived(TRANSPORT[tabType].closeCmd);

    // ── Stream (Tabby-style) input/output transforms, shared by serial and
    //    telnet. Driven by the saved profile's meta; null for ssh/local so those
    //    paths are untouched. Telnet profiles have no slow_send / hex-mode fields
    //    (UART-isms) — the defaults below keep those features off for telnet.
    //    Telnet's Enter default is crlf: RFC 854's NVT end-of-line. ──
    const streamOpts = $derived(tabType === "serial" || tabType === "telnet" ? {
        inputNewline: meta.input_newline || (tabType === "telnet" ? "crlf" : "cr"),
        outputNewline: meta.output_newline || "raw",
        localEcho: meta.local_echo === "true",
        echoMode: tabType === "telnet"
            ? (meta.echo_mode === "on" || meta.echo_mode === "off" || meta.echo_mode === "auto"
                ? meta.echo_mode
                : (meta.local_echo === "true" ? "on" : "off"))
            : null,
        backspace: meta.backspace || "del",
        slowSend: meta.slow_send === "true",
        inputMode: meta.input_mode || "normal",
        outputMode: meta.output_mode || "text",
        loginScript: tabType === "telnet" ? telnetLoginScript : (meta.login_script || ""),
    } : null);

    function streamInputNewline(): string {
        return inputNewline(streamOpts?.inputNewline ?? "cr");
    }
    function streamNormalizeOut(text: string): string {
        return normalizeIncoming(text, streamOpts?.outputNewline ?? "raw");
    }
    function streamLocalEchoEnabled(): boolean {
        if (tabType !== "telnet") return streamOpts?.localEcho ?? false;
        if (streamOpts?.echoMode === "on") return true;
        if (streamOpts?.echoMode === "off") return false;
        return !telnetRemoteEcho;
    }
    function announceDisconnected(reason?: string) {
        if (destroyed || disconnected) return;
        disconnected = true;
        clearSshPromptUi();
        // Stale flood must not keep flowing behind the disconnect banner.
        outputFeeder?.dropPending();
        if (reason) terminal.write(`\r\n\x1b[31m${reason}\x1b[0m\r\n`);
        terminal.write("\r\n\x1b[31m--- Disconnected ---\x1b[0m\r\n");
        terminal.write("\x1b[90mPress any key to reconnect.\x1b[0m\r\n");
        // An early Close can arrive before open/spawn publishes its Pending
        // handle. Wait for that attempt to settle before accepting another
        // reconnect; otherwise two attempts can race to overwrite sessionId.
        if (!reservedSessionAttempt.isPending()) setupReconnect();
    }
    function handleStreamWriteFailure(sid: string, error: unknown) {
        // A delayed rejection from an old session must not tear down a fresh
        // reconnect. The session identity is the boundary, not timing.
        if (destroyed || sessionId !== sid || disconnected) return;
        console.warn(`[${tabType}] write failed:`, error);
        sessionId = null;
        reservedSessionAttempt.cancel();
        announceDisconnected(`Write failed: ${errMsg(error)}`);
    }
    function streamSendBytes(bytes: number[]) {
        if (!sessionId || disconnected || !bytes.length) return;
        const sid = sessionId;
        if (!streamOpts?.slowSend) {
            invoke(writeCmd, { sessionId: sid, data: bytes }).catch((error) =>
                handleStreamWriteFailure(sid, error),
            );
            return;
        }
        // Slow devices / bootloaders: one byte at a time, ~5ms apart.
        let i = 0;
        const tick = () => {
            // Stop when finished, disconnected, OR the session was swapped out by a
            // fast reconnect — otherwise queued ticks keep writing to the stale sid.
            if (destroyed || i >= bytes.length || disconnected || sessionId !== sid) return;
            invoke(writeCmd, { sessionId: sid, data: [bytes[i]] }).catch((error) =>
                handleStreamWriteFailure(sid, error),
            );
            i += 1;
            setTimeout(tick, 5);
        };
        tick();
    }
    function streamSendText(text: string) {
        maybeReleaseBacklog(text);
        streamSendBytes(Array.from(new TextEncoder().encode(text)));
    }
    function streamEchoText(text: string) {
        if (streamLocalEchoEnabled()) {
            terminal.write(text.replace(/\r\n|\r|\n/g, "\r\n"));
        }
    }

    // Cap local input buffers (hex / line editor) so a pathological no-newline
    // paste can't grow them without bound; reset on (re)connect (connectAndWire).
    const SERIAL_INPUT_CAP = 8192;

    // Hex input mode: accumulate typed hex (echoed), flush bytes on Enter.
    let serialHexBuf = "";
    function serialHexInput(data: string) {
        for (const ch of data) {
            if (ch === "\r" || ch === "\n") {
                const bytes = parseHexInput(serialHexBuf);
                serialHexBuf = "";
                terminal.write("\r\n");
                streamSendBytes(bytes);
            } else if (ch === "\x7f" || ch === "\b") {
                if (serialHexBuf) { serialHexBuf = serialHexBuf.slice(0, -1); terminal.write("\b \b"); }
            } else if (/[0-9a-fA-F ]/.test(ch)) {
                if (serialHexBuf.length < SERIAL_INPUT_CAP) { serialHexBuf += ch; terminal.write(ch); }
            }
        }
    }

    // Line-editor mode: buffer + locally echo input, send the whole line on
    // Enter. For half-duplex / non-echoing devices. Mirrors serialHexInput.
    // Escape sequences (arrows / Fn keys) are dropped — no in-line cursor nav.
    let serialLineBuf = "";
    function serialLineInput(data: string) {
        if (data.charCodeAt(0) === 0x1b) return;
        for (const ch of data) {
            if (ch === "\r" || ch === "\n") {
                terminal.write("\r\n");
                streamSendText(serialLineBuf + streamInputNewline());
                serialLineBuf = "";
            } else if (ch === "\x7f" || ch === "\b") {
                if (serialLineBuf) { serialLineBuf = serialLineBuf.slice(0, -1); terminal.write("\b \b"); }
            } else if (ch >= " ") {
                if (serialLineBuf.length < SERIAL_INPUT_CAP) { serialLineBuf += ch; terminal.write(ch); }
            }
        }
    }

    function streamOnData(data: string) {
        // Local editors (hex / line) own their backspace and never emit the
        // device-backspace byte, so dispatch to them BEFORE the remap below.
        if (streamOpts?.inputMode === "hex") { serialHexInput(data); return; }
        if (streamOpts?.inputMode === "line") { serialLineInput(data); return; }
        // Remap the editing keys (Backspace 0x7f / Delete CSI 3~) to the
        // device's delete byte. del mode leaves both as-is (VT/readline peer);
        // bs/csi3 make BOTH keys emit the one byte the device knows, so Delete
        // deletes instead of echoing a stray `~`.
        data = remapEditingKeys(data, streamOpts?.backspace ?? "del");
        // Convert EVERY line break to the device EOL — handles the single Enter
        // key AND multi-char chunks (native paste / IME), which the old
        // `data === "\r"` check passed through raw. Echo with CRLF so multi-line
        // input renders correctly in xterm.
        data = normalizeOutgoing(data, streamOpts?.inputNewline ?? "cr");
        streamEchoText(data);
        streamSendText(data);
    }

    // ── Login script (expect / send), run on connect. ──
    let loginSteps: LoginStep[] = [];
    let loginStepIdx = 0;
    let loginBuf = "";
    let loginDecoder = new TextDecoder("utf-8");
    let loginScriptReady = false;
    let earlyLoginChunks: Uint8Array[] = [];
    let earlyLoginBytes = 0;
    const EARLY_LOGIN_CAP = 4096;
    function stageLoginScript(raw: Uint8Array) {
        if (loginScriptReady) {
            feedLoginScript(raw);
            return;
        }
        const chunk = raw.length > EARLY_LOGIN_CAP ? raw.slice(-EARLY_LOGIN_CAP) : raw.slice();
        earlyLoginChunks.push(chunk);
        earlyLoginBytes += chunk.length;
        let overflow = earlyLoginBytes - EARLY_LOGIN_CAP;
        while (overflow > 0 && earlyLoginChunks.length > 0) {
            const oldest = earlyLoginChunks[0];
            if (oldest.length <= overflow) {
                earlyLoginChunks.shift();
                earlyLoginBytes -= oldest.length;
                overflow -= oldest.length;
            } else {
                earlyLoginChunks[0] = oldest.slice(overflow);
                earlyLoginBytes -= overflow;
                overflow = 0;
            }
        }
    }
    function initLoginScript() {
        loginSteps = parseLoginScript(streamOpts?.loginScript ?? "");
        loginStepIdx = 0;
        loginBuf = "";
        loginDecoder = new TextDecoder("utf-8");
        loginScriptReady = true;
        runLoginSends();
        const staged = earlyLoginChunks;
        earlyLoginChunks = [];
        earlyLoginBytes = 0;
        for (const raw of staged) feedLoginScript(raw);
    }
    /** Fire consecutive `send` steps until the next `expect` (or the end). */
    function runLoginSends() {
        while (loginStepIdx < loginSteps.length && loginSteps[loginStepIdx].kind === "send") {
            streamSendText(loginSteps[loginStepIdx].text + streamInputNewline());
            loginStepIdx += 1;
        }
    }
    function feedLoginScript(raw: Uint8Array) {
        if (loginStepIdx >= loginSteps.length) return;
        const step = loginSteps[loginStepIdx];
        if (step.kind !== "expect") return;
        // Dedicated decoder (not the display one) so we don't corrupt its stream
        // state by decoding the same bytes twice. Cap the buffer.
        loginBuf = (loginBuf + loginDecoder.decode(raw, { stream: true })).slice(-4096);
        if (loginBuf.includes(step.text)) {
            loginBuf = "";
            loginStepIdx += 1;
            runLoginSends();
        }
    }

    /** Inject user text as input (snippet / broadcast, and the serial/telnet
     *  paste path). Stream transports: convert every line break to the device's
     *  configured EOL and honor slow-send. ssh/local: write raw — the PTY owns
     *  its own line discipline. Control sequences (arrows / Esc / Tab) must NOT
     *  come through here — they go raw via the registered terminal writer. */
    function sendText(text: string) {
        if (!text || disconnected || !sessionId) return;
        if (streamOpts) {
            const normalized = normalizeOutgoing(text, streamOpts.inputNewline);
            streamEchoText(normalized);
            streamSendText(normalized);
            return;
        }
        invoke(writeCmd, { sessionId, data: Array.from(new TextEncoder().encode(text)) })
            .catch((error) => toast.error(errMsg(error)));
    }

    function pasteText(text: string) {
        if (!text || disconnected) return;
        if (!sessionId) {
            if (sshPrompt) terminal.input(text);
            return;
        }
        // Serial/telnet have no bracketed paste and speak the device's EOL —
        // that's exactly sendText's job (newline transform + slow-send).
        if (streamOpts) { sendText(text); return; }
        // Collapse every line break to a single CR before sending: the PTY's
        // ICRNL turns each CR into one \n, so a raw CRLF would double (#98).
        // (xterm's prepareTextForTerminal does this; we bypass terminal.paste().)
        const normalized = text.replace(/\r?\n/g, "\r");
        const wrapped = terminal.modes.bracketedPasteMode
            ? `\x1b[200~${normalized}\x1b[201~` : normalized;
        invoke(writeCmd, { sessionId, data: Array.from(new TextEncoder().encode(wrapped)) })
            .catch((error) => toast.error(errMsg(error)));
    }

    async function copySelection(): Promise<boolean> {
        const sel = terminal.getSelection();
        if (!sel) return false;
        try {
            await writeClipboard(sel);
            return true;
        } catch (error) {
            toast.error(errMsg(error));
            return false;
        }
    }

    /** Copy-on-select: fires on a real left-button mouse release on the terminal
     *  host — covers drag, double- and triple-click. Bound to mouseup (NOT
     *  terminal.onSelectionChange) so programmatic selections never hit the
     *  clipboard: xterm fires onSelectionChange for selectLines()/selectAll()
     *  too, and the block bar is a sibling subtree whose clicks don't bubble
     *  here. The toggle is read live. */
    function onSelectMouseUp(e: MouseEvent) {
        if (e.button !== 0 || !app.copyOnSelect()) return;
        if (terminal.hasSelection()) copySelection();
    }

    /** Terminal-area right-click, per app.rightClickAction():
     *  - "menu": do nothing — let xterm's handler + the native system menu run
     *    (this is the default "current menu").
     *  - "paste": paste the clipboard.
     *  - "copyPaste": copy the selection (if any) and clear it, else paste.
     *
     *  Registered in CAPTURE phase on the host so it runs BEFORE xterm's own
     *  contextmenu handler (which is on a descendant, bubble phase). For the
     *  non-menu modes we stopPropagation so xterm's rightClickHandler never runs:
     *  on macOS it focuses the hidden <textarea> and selects a word, and that
     *  editable-field focus is what makes WKWebView pop the native menu even
     *  after preventDefault. Stopping it first lets preventDefault actually
     *  suppress the menu. */
    function onTerminalContextMenu(e: MouseEvent) {
        if (isTouchContextMenu(e)) {
            // xterm's rightClickHandler focuses/selects its hidden textarea,
            // which clears the native DOM selection and its touch handles.
            // Keep the browser's default long-press action, but stop xterm
            // from treating it as a mouse right-click.
            e.stopPropagation();
            return;
        }
        // Cmd on macOS, Ctrl elsewhere + right-click falls back to the native menu
        // even in paste/copyPaste modes — an opt-in escape hatch toggled in Shell
        // settings. Returns without preventDefault/stopPropagation so xterm's own
        // listener and the OS-native menu both run, identical to the "menu" path.
        const menuModifier = keymap.isMac ? e.metaKey : e.ctrlKey;
        const action = app.rightClickAction();
        if (action === "menu" || (menuModifier && app.ctrlRightClickMenu())) {
            reportCapture?.captureMenu(e);
            return;
        }
        e.preventDefault();
        e.stopPropagation();
        if (action === "copyPaste" && terminal.hasSelection()) {
            void copySelection().then((copied) => {
                if (copied) terminal.clearSelection();
            });
        } else {
            void pasteClipboard();
        }
    }

    function canPaste(id: string) {
        return !destroyed && pasteTarget === id && !app.settingsActive()
            && app.paneIdsForWorkspace(app.activeWorkspaceId()).includes(tabId);
    }

    async function pasteClipboard() {
        const id = pasteTarget;
        if (!id || !canPaste(id)) return;
        try {
            const text = await readClipboard();
            if (canPaste(id)) pasteText(text);
        } catch (error) {
            if (canPaste(id)) toast.error(errMsg(error));
        }
    }

    function openSearch() {
        if (destroyed) return;
        showSearch = true;
        requestAnimationFrame(() => {
            if (!destroyed && showSearch && app.activePaneId() === tabId
                && !app.settingsActive() && !app.snippetPickerOpen()) {
                searchPanel?.focus();
            }
        });
    }

    let _lastSearchN = 0;
    $effect(() => {
        const req = app.searchRequest();
        if (req && req.tabId === tabId && req.n !== _lastSearchN) {
            _lastSearchN = req.n;
            openSearch();
        }
    });

    function closeSearch() {
        showSearch = false;
        terminal?.focus();
    }

    // ─── Shared connect/wire helpers ───

    let decoder = new TextDecoder("utf-8");

    function acceptsSessionEvent(sid: string): boolean {
        return reservedSessionAttempt.accepts(sid);
    }

    /** Wire Tauri event listeners for session data + close.
     *
     * The frontend reserves the canonical session id before spawn, so listeners
     * exist before a fast child process or peer can produce its first byte. */
    async function createSessionEventSubscription(sid: string): Promise<UnlistenFn> {
        reportCapture?.startSession(sid);
        const listeners: UnlistenFn[] = [];
        try {
            listeners.push(await listen<string>(`${dataEvent}:${sid}`, (ev) => {
                if (!acceptsSessionEvent(sid)) return;
                const raw = decodeStreamChunk(ev.payload);
                if (streamOpts) {
                    stageLoginScript(raw);
                    if (streamOpts.outputMode === "hex") {
                        const hex = bytesToHex(raw);
                        if (outputFeeder) outputFeeder.push(hex); else terminal.write(hex);
                        scheduleBacklogUpdate();
                        return;
                    }
                    const text = streamNormalizeOut(decoder.decode(raw, { stream: true }));
                    if (outputFeeder) outputFeeder.push(text); else terminal.write(text);
                    scheduleBacklogUpdate();
                    return;
                }
                // Write the raw bytes untouched — keyword highlighting is a decoration
                // layer over the parsed grid (HighlightDecorator), not a byte rewrite.
                writeRawOutput(raw);
            }));
            if (isSsh) {
                // Every connection-scoped event uses the reserved session id.
                // A stable tab id cannot distinguish a queued event from the
                // previous attempt after reconnect (classic ABA).
                listeners.push(await listen<AuthPromptData>(`ssh:auth_prompt:${sid}`, (ev) => {
                    void beginTerminalPrompt(sid, ev.payload,
                        responses => invoke("ssh_auth_respond", { tabId: sid, responses }),
                        () => invoke("ssh_auth_cancel", { tabId: sid }));
                }));
                listeners.push(await listen<{ prompt: string }>(`ssh:passphrase_prompt:${sid}`, (ev) => {
                    void beginTerminalPrompt(sid, { prompts: [{ prompt: ev.payload.prompt, echo: false }] },
                        ([passphrase]) => invoke("ssh_passphrase_respond", { tabId: sid, passphrase }),
                        () => invoke("ssh_passphrase_cancel", { tabId: sid }));
                }));
                listeners.push(await listen<{ banner: string }>(`ssh:host_key_prompt:${sid}`, (ev) => {
                    void beginTerminalPrompt(sid, { prompts: [{ prompt: ev.payload.banner, echo: true }] },
                        ([answer]) => invoke("ssh_host_key_respond", { tabId: sid, answer }),
                        () => invoke("ssh_host_key_cancel", { tabId: sid }));
                }));
            }
            if (tabType === "aws_native") {
                listeners.push(await listen<string>(`ssm:error:${sid}`, (ev) => {
                    if (acceptsSessionEvent(sid)) toast.error(errMsg(ev.payload));
                }));
            }
            if (tabType === "telnet") {
                listeners.push(await listen<boolean>(`telnet:echo:${sid}`, (ev) => {
                    if (!acceptsSessionEvent(sid)) return;
                    telnetRemoteEcho = ev.payload;
                }));
            }
            listeners.push(await listen(`${closeEvent}:${sid}`, () => {
                if (!acceptsSessionEvent(sid)) return;
                // A queued close from the previous connection must not tear down a
                // freshly reconnected session.
                if (sessionId !== null && sessionId !== sid) return;
                // Close the registry entry immediately. This releases an
                // exclusive serial port and invalidates a Pending/Ready attempt
                // before reconnect can reserve its replacement.
                if (sessionId === sid) sessionId = null;
                reservedSessionAttempt.cancel();
                announceDisconnected();
            }));
        } catch (error) {
            listeners.forEach((unlisten) => unlisten());
            throw error;
        }
        return () => listeners.splice(0).forEach((unlisten) => unlisten());
    }

    const reservedSessionAttempt = createReservedSessionAttempt({
        // Serial handles are exclusive by native port identity, including when
        // a replacement pane has a new tab ID. Other transports stay tab-local.
        cleanup: untrack(() => sessionCleanupScope(
            tabType === "serial" ? `serial:${meta.port}` : `tab:${tabId}`,
            app.tabs().find(tab => tab.id === tabId)?.label || meta.host || meta.port || tabId,
        )),
        makeId: () => crypto.randomUUID(),
        wireEvents: createSessionEventSubscription,
        close: async (sid) => {
            const args = isSsh ? { sessionId: sid, tabId } : { sessionId: sid };
            await invoke(closeCmd, args);
        },
    });

    /** Register terminal input + resize handlers (disposes old ones first). */
    function wireSessionInput(sid: string) {
        dataDisposable?.dispose();
        resizeDisposable?.dispose();

        dataDisposable = terminal.onData((data: string) => {
            if (destroyed || disconnected || sessionId !== sid) return;
            if (discardedComposition) return finishDiscardedComposition();
            if (streamOpts) {
                maybeReleaseBacklog(data);
                streamOnData(data);
                return;
            }
            // processInput can synthesize \x03 (mobile keybar Ctrl + c), so
            // the release valve must see the transformed bytes, not the raw key.
            const processed = processInput(data);
            maybeReleaseBacklog(processed);
            invoke(writeCmd, { sessionId: sid, data: Array.from(new TextEncoder().encode(processed)) })
                .catch((error) => toast.error(errMsg(error)));
        });
        resizeDisposable = terminal.onResize(({ cols, rows }) => {
            if (!destroyed && !disconnected && sessionId === sid && resizeCmd) {
                invoke(resizeCmd, { sessionId: sid, cols, rows });
            }
        });
    }

    /** Full connect cycle: spawn session, wire events + input. */
    async function connectAndWire(): Promise<boolean> {
        if (destroyed) return false;
        const generation = ++connectGeneration;
        const isCurrent = () => !destroyed && connectGeneration === generation;
        // Input belongs to one Ready session. Release it before the next async
        // connect cycle so keystrokes cannot leak into the superseded handle.
        dataDisposable?.dispose();
        dataDisposable = undefined;
        resizeDisposable?.dispose();
        resizeDisposable = undefined;
        reservedSessionAttempt.cancel();
        clearSshPromptUi();
        disconnected = false;
        sessionId = null;
        serialHexBuf = "";
        serialLineBuf = "";
        telnetRemoteEcho = false;
        loginScriptReady = false;
        earlyLoginChunks = [];
        earlyLoginBytes = 0;
        decoder = new TextDecoder("utf-8");

        // A disconnected full-screen program cannot send DECRST anymore.
        // Restore terminal modes before wiring any bytes from its replacement.
        if (outputFeeder && !await resetTerminalConnection(terminal, outputFeeder, terminalLifetime.signal)) return false;
        if (!isCurrent()) return false;

        if (tabType === "serial") {
            try {
                const opened = await reservedSessionAttempt.open((reservedId) =>
                    invoke<string>("serial_open", {
                        sessionId: reservedId,
                        port: meta.port,
                        config: {
                            baud_rate: Number(meta.baud_rate) || 115200,
                            data_bits: Number(meta.data_bits) || 8,
                            parity: meta.parity || "none",
                            stop_bits: Number(meta.stop_bits) || 1,
                            flow_control: meta.flow_control || "none",
                            xany: meta.xany === "true",
                        },
                    }),
                );
                if (opened.kind === "cancelled") return false;
                sessionId = opened.sessionId;
                if (!isCurrent()) {
                    reservedSessionAttempt.cancel();
                    sessionId = null;
                    return false;
                }
            } catch (e: any) {
                if (!isCurrent()) return false;
                terminal.write(`\x1b[31m${errMsg(e)}\x1b[0m\r\n`);
                terminal.write("\x1b[90mPress any key to retry.\x1b[0m\r\n");
                disconnected = true;
                return false;
            }
            if (disconnected) {
                reservedSessionAttempt.cancel();
                return false;
            }
            initLoginScript();
        } else if (tabType === "telnet") {
            // One resolved port for both the banner and the connect — two
            // different fallback expressions would let the banner lie.
            const telnetPort = Number(meta.port) || 23;
            terminal.write(`\x1b[90mConnecting to ${meta.host}:${telnetPort} ...\x1b[0m\r\n`);
            try {
                if (meta.profileId) {
                    telnetLoginScript = "";
                    try {
                        const profile = await invoke<TelnetProfile>("get_telnet_profile", {
                            id: meta.profileId,
                        });
                        telnetLoginScript = profile.login_script;
                    } catch (error) {
                        // Deleting a saved profile must not kill an already-open
                        // terminal tab. Connect without automation and make the
                        // missing secret explicit instead of reusing stale memory.
                        terminal.write(`\x1b[33m${t("telnet.login_script_unavailable", { error: errMsg(error) })}\x1b[0m\r\n`);
                    }
                }
                if (!isCurrent()) return false;
                // cols/rows seed the NAWS activation reply (same as ssh_connect);
                // the post-connect fit/resize below corrects any later drift.
                const opened = await reservedSessionAttempt.open((reservedId) =>
                    invoke<string>("telnet_open", {
                        host: meta.host,
                        port: telnetPort,
                        cols: terminal.cols,
                        rows: terminal.rows,
                        sessionId: reservedId,
                        inputNewline: streamOpts?.inputNewline ?? "crlf",
                    }),
                );
                if (opened.kind === "cancelled") return false;
                sessionId = opened.sessionId;
                if (!isCurrent()) {
                    reservedSessionAttempt.cancel();
                    sessionId = null;
                    return false;
                }
            } catch (e: any) {
                if (!isCurrent()) {
                    return false;
                }
                // errMsg turns the __rssh_err__| protocol string into a full
                // localized sentence ("Telnet connect to {peer} failed: {err}");
                // a hardcoded prefix would just duplicate it in English.
                terminal.write(`\x1b[31m${errMsg(e)}\x1b[0m\r\n`);
                terminal.write("\x1b[90mPress any key to reconnect.\x1b[0m\r\n");
                disconnected = true;
                return false;
            }
            // A peer can close after emitting the close event but before the
            // open command returns its backend id. Dispose that returned handle;
            // otherwise the dead session remains in the backend map.
            if (disconnected) {
                reservedSessionAttempt.cancel();
                return false;
            }
            initLoginScript();
        } else if (isLocal || isPtyConnector || tabType === "aws_native") {
            try {
                const opened = await reservedSessionAttempt.open((reservedId) => {
                    if (tabType === "aws_native") {
                        const spec = JSON.parse(meta.connectorSpec || "{}") as Extract<ConnectorSpec, { type: "aws_native" }>;
                        return invoke<string>("aws_ssm_open", {
                            sourceId: spec.source_id, region: spec.region,
                            instanceId: spec.instance_id, accountId: spec.account_id,
                            cols: terminal.cols, rows: terminal.rows, sessionId: reservedId,
                        });
                    }
                    if (isPtyConnector) {
                        const spec = JSON.parse(meta.connectorSpec || "{}") as ConnectorSpec;
                        return invoke<string>("pty_spawn_connector", {
                            cols: terminal.cols, rows: terminal.rows, spec,
                            sessionId: reservedId,
                        });
                    }
                    return invoke<string>("pty_spawn", {
                        cols: terminal.cols, rows: terminal.rows,
                        sessionId: reservedId,
                    });
                });
                if (opened.kind === "cancelled") return false;
                sessionId = opened.sessionId;
                if (!isCurrent()) {
                    reservedSessionAttempt.cancel();
                    sessionId = null;
                    return false;
                }
            } catch (e: any) {
                if (!isCurrent()) {
                    return false;
                }
                terminal.write(`\x1b[31m${errMsg(e)}\x1b[0m\r\n`);
                disconnected = true;
                return false;
            }
            if (disconnected) {
                reservedSessionAttempt.cancel();
                return false;
            }
        } else {
            try {
                const opened = await reservedSessionAttempt.open((reservedId) => {
                    const args = {
                        logSessionId: tabId,
                        sessionId: reservedId,
                        cols: terminal.cols,
                        rows: terminal.rows,
                    };
                    if (meta.awsSshTarget) {
                        return invoke<string>("aws_ssh_connect", { ...args, target: JSON.parse(meta.awsSshTarget) });
                    }
                    return invoke<string>("ssh_connect", { ...args, profileId: meta.profileId });
                });
                if (opened.kind === "cancelled") return false;
                sessionId = opened.sessionId;
                if (!isCurrent()) {
                    reservedSessionAttempt.cancel();
                    sessionId = null;
                    return false;
                }
            } catch (e: any) {
                clearSshPromptUi();
                if (!isCurrent()) return false;
                terminal.write(`\x1b[31m${errMsg(e)}\x1b[0m\r\n`);
                terminal.write("\x1b[90mPress any key to reconnect.\x1b[0m\r\n");
                disconnected = true;
                return false;
            }
            clearSshPromptUi();
            if (disconnected) {
                reservedSessionAttempt.cancel();
                return false;
            }
        }

        if (!isCurrent()) {
            sessionId = null;
            reservedSessionAttempt.cancel();
            return false;
        }

        const readySessionId = sessionId!;
        wireSessionInput(readySessionId);

        // Sync initial size
        requestAnimationFrame(() => {
            if (!isCurrent() || disconnected || sessionId !== readySessionId) return;
            fitTerminal();
            if (resizeCmd) {
                invoke(resizeCmd, {
                    sessionId: readySessionId,
                    cols: terminal.cols,
                    rows: terminal.rows,
                });
            }
        });

        return true;
    }

    function processInput(data: string): string {
        const ctrl = app.ctrlActive();
        const alt = app.altActive();
        if (!ctrl && !alt) return data;
        if (ctrl && data.length === 1) {
            const code = data.toUpperCase().charCodeAt(0);
            if (code >= 65 && code <= 90) data = String.fromCharCode(code - 64);
        }
        if (alt) data = '\x1b' + data;
        app.clearModifiers();
        return data;
    }

    function writeControl(text: string) {
        maybeReleaseBacklog(text);
        if (sessionId && !disconnected) {
            if (streamOpts) {
                streamSendText(text);
            } else {
                invoke(writeCmd, {sessionId, data: Array.from(new TextEncoder().encode(text))})
                    .catch((error) => toast.error(errMsg(error)));
            }
        }
    }

    function sendControlArrow(dir: app.ArrowDir, mod: number) {
        if (!terminal) return;
        // DECCKM: bare arrows use SS3 in app-cursor mode, CSI otherwise.
        // Modified arrows always use CSI with params; SS3 has no param form.
        const appMode = terminal.modes.applicationCursorKeysMode;
        const seq = mod === 0
            ? (appMode ? `\x1bO${dir}` : `\x1b[${dir}`)
            : `\x1b[1;${mod}${dir}`;
        writeControl(seq);
    }

    function setupReconnect() {
        reconnectDisposable?.dispose();
        reconnectDisposable = terminal.onData((data) => {
            if (!disconnected) return;
            if (discardedComposition) return finishDiscardedComposition();
            if (!data) return;
            reconnectDisposable?.dispose();
            reconnectDisposable = undefined;
            reconnect();
        });
    }

    async function reconnect() {
        terminal.write("\r\n\x1b[36mReconnecting ...\x1b[0m\r\n");
        const generation = connectGeneration + 1;
        const ok = await connectAndWire();
        if (destroyed || connectGeneration !== generation) return;
        setupReconnect();
        if (!ok) {
            disconnected = true;
        }
    }

    let unsubscribeTheme: (() => void) | null = null;
    let unsubscribeFont: (() => void) | null = null;
    let unsubscribeGpu: (() => void) | null = null;
    // Current WebGL renderer addon, if any. Disposing it reverts xterm to
    // the DOM renderer; null means we are on the DOM renderer right now.
    let webglAddon: WebglAddon | null = null;

    function disposeWebgl(): void {
        const addon = webglAddon;
        webglAddon = null;
        disposeWebglAddon(addon);
    }

    onMount(async () => {
        const focusBeforeInit = document.activeElement;
        // Capture the accent once; configuration edits only affect new terminals.
        let color: string | null = null;
        try {
            color = await loadTerminalWaveColor(tabType, meta);
        } catch (error) {
            if (!destroyed) console.warn("[terminal] environment group lookup failed:", error);
        }
        if (destroyed) return;
        waveColor = color;
        baseTermTheme = theme.currentTermTheme();
        const policy = terminalPolicy();

        terminal = new Terminal({
            cursorBlink: true,
            scrollback: TERMINAL_SCROLLBACK_LINES,
            fontSize: theme.termFontSize(),
            fontFamily: theme.currentTermFontStack(),
            allowProposedApi: true,
            /*
            // When an app enables mouse tracking (zellij/tmux/vim), xterm hands
            // drags to that app instead of selecting text. Holding a modifier
            // forces local selection — Shift on Linux/Win (on by default),
            // Option/Alt on macOS but ONLY if this flag is set. Without it, Mac
            // users cannot select at all in mouse mode. Match iTerm2's Option-drag.
            macOptionClickForcesSelection: true,
            */
            // The wrapper paints the base color. Keep xterm transparent so tint
            // toggles never reset colors set by terminal applications via OSC.
            theme: terminalWaveTheme(baseTermTheme, true),
            // xterm requires this before open(); it may reduce rendering performance
            // even when no waves or block tints are visible.
            allowTransparency: true,
            // xterm 6 draws its own scrollbar at overviewRuler.width||14 (=14px),
            // out of reach of the global ::-webkit-scrollbar; pin it to the app's 6px.
            overviewRuler: { width: 6 },
        });
        // Listener fires immediately with current theme (already applied above)
        // and on every palette change. Keep the unsubscribe for onDestroy.
        unsubscribeTheme = theme.registerXtermThemeListener((t) => {
            baseTermTheme = t;
        });
        fitAddon = new FitAddon();
        terminal.loadAddon(fitAddon);
        terminal.loadAddon(new Unicode11Addon());
        // The host owns image budgets; changing layout never changes limits.
        terminal.loadAddon(new ImageAddon({
            sixelSupport: true,
            sixelScrolling: true,
            iipSupport: true,
            storageLimit: policy.imageStorageLimitMb,
            pixelLimit: policy.imagePixelLimit,
        }));
        terminal.open(containerEl);
        // Apply the user's renderer preference across hosts. The settings
        // action validates WebGL before enabling and swaps renderers in place.
        unsubscribeGpu = theme.registerXtermGpuListener(on => {
            if (!on) {
                disposeWebgl();
                return;
            }
            if (webglAddon) return;
            let addon: WebglAddon | undefined;
            try {
                addon = new WebglAddon();
                terminal.loadAddon(addon);
                webglAddon = addon;
            } catch (e) {
                // loadAddon registers the candidate before activation, which
                // can fail. Release it and let the settings action roll back.
                disposeWebglAddon(addon);
                throw e;
            }
        });
        ime229WorkaroundCleanup = setupXtermIme229Workaround({
            terminal,
            host: containerEl,
            enabled: keymap.isMac && !isIOS,
        });
        terminal.unicode.activeVersion = "11";
        // Flood control: all data-event writes go through the feeder (see
        // output-feeder.ts). Synthetic UI writes (prompts, banners) bypass it.
        outputFeeder = createOutputFeeder({
            write: (data, cb) => terminal.write(data, cb),
            maxPendingBytes: policy.outputBacklogLimitBytes,
        });
        // Keyword highlighting lives here: a decoration layer over the parsed
        // cell grid. The reactive $effect above feeds it the compiled rules.
        highlightDecorator = new HighlightDecorator(terminal);
        fitTerminal();

        // Resize for the whole pane lifetime, even if async setup or the
        // initial connection exits early.
        resizeObs = new ResizeObserver((entries) => {
            // Skip fitting when the container is hidden (display:none
            // collapses dimensions to zero) — fitting at 0×0 corrupts
            // xterm's column count and causes the narrow-tab bug.
            const { width, height } = entries[0].contentRect;
            if (width > 0 && height > 0) fitTerminal();
        });
        resizeObs.observe(containerEl);

        // Terminal font: the chosen family (prepended to the base stack) and
        // pixel size. Registered after open()+fit() because the immediate
        // callback refits, which needs fitAddon to exist. Both fields alter
        // cell metrics, so (unlike theme) we must refit after applying.
        unsubscribeFont = theme.registerXtermFontListener((font) => {
            if (!terminal) return;
            terminal.options.fontFamily = font.family;
            terminal.options.fontSize = font.size;
            fitTerminal();
        });

        const helper = terminal.textarea ?? containerEl.querySelector<HTMLTextAreaElement>(".xterm-helper-textarea");
        if (helper) {
            if (isSsh) {
                helper.setAttribute("aria-describedby", promptDescriptionId);
                // Run after xterm's deferred onData, even if the IME cancels with no data.
                helper.addEventListener("compositionend", () => {
                    if (discardedComposition) setTimeout(finishDiscardedComposition, 0);
                }, { signal: terminalLifetime.signal });
                // xterm reads the paste event itself. Prevent a second, native
                // insertion into the textarea that screen readers can inspect.
                helper.addEventListener("paste", event => {
                    if (hideAnswer && event.clipboardData) event.preventDefault();
                }, { capture: true, signal: terminalLifetime.signal });
            }
            softKeyboard = setupTerminalSoftKeyboard({
                helper, host: containerEl, pane: paneEl, touchAvailable: supportsTouch(),
                keybarAvailable: app.capabilities().terminalKeybar,
                nativeTouchInput: isIOS,
                onRequestedChange: (requested) => {
                    softKeyboardRequested = requested;
                    if (app.activeTabId() === tabId && !app.settingsActive()) {
                        app.setSoftKeyboardOpen(requested);
                    }
                },
            });
        }
        // The handler consumes touch events only; mouse/wheel input keeps xterm's path.
        touchScrollCleanup = setupTouchScroll(containerEl, terminal);
        nativeTouchCleanup = setupXtermNativeTouch({ terminal, host: containerEl, enabled: isIOS });

        // Metadata may resolve after activation; keep any focus the user moved meanwhile.
        if (app.activeTabId() === tabId && !app.settingsActive()
            && !showSearch && !app.snippetPickerOpen()
            && (document.activeElement === focusBeforeInit || document.activeElement === document.body)) {
            terminal.focus();
        }

        app.registerTerminalControls(tabId, {
            getSelection: () => terminal.getSelection(),
            paste: pasteClipboard,
            writeControl,
            sendArrow: sendControlArrow,
            sendText,
            focus: () => terminal.focus(),
            readViewport: () => readViewportSnapshot(terminal),
            readViewportText: (recentRows) => readViewportText(terminal, recentRows),
        });
        // Expose xterm's live bracketed-paste mode so the AI store can wrap
        // AI-driven pastes the same way xterm wraps manual ones. See
        // bracketed-paste.ts.
        registerBracketedPasteProvider(tabId, () => terminal?.modes.bracketedPasteMode ?? false);
        registerAlternateScreenProvider(tabId,
            () => terminal?.buffer.active.type === "alternate",
            outputFeeder);
        // Copy-on-select (left-button mouseup) + right-click action (capture
        // phase — required so preventDefault can suppress the native menu before
        // xterm/WebView handle the event). See onSelectMouseUp / onTerminalContextMenu.
        containerEl.addEventListener("mouseup", onSelectMouseUp);
        containerEl.addEventListener("contextmenu", onTerminalContextMenu, { capture: true });
        reportCapture = trackReportExcerpts(containerEl, terminal, tabId, () => {
            const tab = app.tabs().find(candidate => candidate.id === tabId);
            return tab ? app.tabLabel(tab) : tabId;
        }, keymap.isMac);

        // App-level terminal shortcuts (search / SFTP / snippet / copy / paste).
        // Bindings are user-customizable (lib/keyboard/keymap.ts); read live so a
        // rebind takes effect immediately. We intercept a matched combo before xterm
        // forwards it to the PTY; everything else passes through to the shell.
        function runTerminalShortcut(id: ActionId) {
            switch (id) {
                case "term.search": openSearch(); break;
                case "term.sftp": app.navigate("sftp"); break;
                case "term.snippet": app.openSnippetPicker(tabId); break;
                case "term.addToReport": {
                    const excerpt = reportCapture?.forShortcut();
                    if (excerpt) void addToReport(excerpt);
                    else toast.info(t("report.point_to_line"));
                    break;
                }
                case "term.paste": void pasteClipboard(); break;
                case "term.copy": void copySelection(); break;
            }
        }
        terminal.attachCustomKeyEventHandler((e: KeyboardEvent) => {
            if (e.type !== "keydown") return true;
            for (const a of ACTIONS) {
                if (a.surface !== "terminal") continue;
                if (!matchBinding(e, keymap.binding(a.id))) continue;
                // SFTP only applies to SSH sessions; other transports keep the key.
                if (a.id === "term.sftp" && !isSsh) continue;
                e.preventDefault();
                runTerminalShortcut(a.id);
                return false;
            }
            // macOS Option+←/→ word jump — xterm 6 dropped xterm 5's rewrite to
            // Meta-b/f (upstream #4538/#5389), so inject it ourselves. input()
            // feeds the same onData → PTY path as a real keystroke.
            const wordMotion = optionArrowWordMotion(e, keymap.isMac);
            if (wordMotion) { e.preventDefault(); terminal.input(wordMotion); return false; }
            return true;
        });

        // OSC 52: terminal apps (zellij/tmux/vim plugins) ask the host terminal
        // to write selected text into the desktop clipboard.
        if (tabType !== "serial") {
            registerClipboardOscHandler(terminal.parser, {
                writeText: (text) => writeClipboard(text).catch((error) => toast.error(errMsg(error))),
            });
        }

        // OSC 7337: rssh CLI → app integration（处理逻辑见 lib/osc/handler.ts）。
        // 仅本地 PTY 注册：open:/fwd: 引用的是本地保存的 profile，远程 SSH/serial
        // 主机发这个序列在语义上只可能是攻击 —— 让客户端无确认地连到任意已保存
        // profile 或开端口转发。xterm 解析器分不清本地字节与经数据流到达的远程
        // 字节，所以唯一干净的防线是根本不在远程终端上挂这个 handler。
        if (isLocal) {
            registerRsshOscHandlers(terminal.parser, {
                error: (msg) => terminal?.write(`\r\n\x1b[31m${msg}\x1b[0m\r\n`),
            });
        }

        // A tracker keeps one split strategy for its complete lifetime. Changing
        // the preference therefore affects new terminal panes without rewriting
        // existing markers, folds, selections, or colored blocks.
        const [commandBlockSplitMode, commandBlockMaxLines] = await Promise.all([
            app.loadCommandBlockSplitMode(),
            app.loadCommandBlockMaxLines(),
        ]);
        if (destroyed) return;
        blockTracker = createCommandBlockTracker(terminal, commandBlockSplitMode, {
            sessionId: () => disconnected || sshPrompt ? null : sessionId,
            record: app.recordRecentCommand,
        });
        blockTracker.onChange(() => {
            paintTick++;
            blockListRevision++;
            // 剪枝：被 GC 的块从所有引用它 id 的集合里清掉，anchor 失效也复位。
            if (!blockTracker) return;
            if (selectedBlockIds.size === 0 && coloredBlockIds.size === 0 && selectionAnchorId === null) return;
            const live = new Set(blockTracker.blocks.map(b => b.id));
            for (const id of selectedBlockIds) {
                if (!live.has(id)) selectedBlockIds.delete(id);
            }
            for (const id of coloredBlockIds) {
                if (!live.has(id)) coloredBlockIds.delete(id);
            }
            if (selectionAnchorId !== null && !live.has(selectionAnchorId)) {
                selectionAnchorId = null;
            }
        });

        // Fold store — splice-based fold/unfold with auto-cleanup on resize and
        // scrollback trim. See folds.ts for the invariant analysis.
        foldStore = createFoldStore(terminal, blockTracker, {
            maxVisibleLines: commandBlockMaxLines,
            maxCachedLines: commandBlockFoldCacheLines(commandBlockMaxLines),
            shouldAutoFold: () => app.commandBlockBar(),
            // Per-tab "disable auto-fold" suspends folding of NEW output only;
            // enforceAutoFold (resize/reflow) still restores existing folds.
            shouldFoldNewOutput: () => !autoFoldDisabled,
        });
        searchSource = {term: terminal, tracker: blockTracker, folds: foldStore};
        paintScheduler = createPaintScheduler({
            shouldPaint: () => app.commandBlockBar() && !isAltBuffer,
            paint: () => { paintTick++; },
        });
        foldStore.onChange(() => paintTick++);
        terminal.onScroll(schedulePaintTick);
        terminal.onRender(schedulePaintTick);
        terminal.buffer.onBufferChange((buf) => {
            isAltBuffer = buf.type === "alternate";
            if (!isAltBuffer) foldStore?.enforceAutoFold();
            paintTick++;
        });

        // Load highlight rules + the command-block-bar toggle. Awaiting
        // the toggle before `connectAndWire` runs avoids a first-frame
        // flash of the bar when the user has it disabled.
        try { hlRules = await app.loadHighlights(); buildCompiledRules(hlRules); } catch {}
        hlEverLoaded = true;
        await app.loadCommandBlockBar();
        await app.loadAutoColorBlocks();

        // Connect
        if (destroyed) return;
        const generation = connectGeneration + 1;
        const ok = await connectAndWire();
        if (destroyed || connectGeneration !== generation) return;
        if (!ok) disconnected = true;
        // Failed connections keep their terminal and use the same retry path.
        setupReconnect();

        terminal.onTitleChange((title) => {
            if (!title) return;
            if (isLocal) app.updateTabLabel(tabId, title);
            else app.setTerminalTitle(tabId, title);
        });

        // 块选中清空：点击非 .block-hit / 非 .block-menu 处 → 清空荧光。
        // Esc → 清空荧光（不 preventDefault，让 Esc 仍传到 shell）。
        window.addEventListener("mousedown", onWindowMouseDown);
        window.addEventListener("keydown", onWindowKeyDown);
    });

    // A missing session id is ambiguous during initial connect and reconnect.
    // Publish the pane's explicit lifecycle state for the split header.
    $effect(() => {
        const connectionStatus: app.TerminalConnectionStatus = disconnected
            ? "disconnected"
            : sessionId
                ? "connected"
                : "connecting";
        untrack(() => app.setTerminalConnectionStatus(tabId, connectionStatus));
    });

    // Register session in global registry for broadcast
    $effect(() => {
        if (sessionId && !disconnected) {
            const sid = sessionId;
            untrack(() => {
                app.registerSession({ tabId, sessionId: sid, type: tabType });
                // 若该 tab 有活跃 AI session 且绑的不是新 sid（== 重连后 target_id 换了），
                // rebind 到新 sid，让 AI actor 后续的 file_ops / SFTP 走新连接。
                // 首次连接 (sessionForTab 为 undefined) 直接 skip。
                // Telnet rebinds too: no file_ops/SFTP, but rebind refreshes the
                // store's cached target_id so post-reconnect internal commands
                // don't hit the dead session (telnet_not_found).
                const aiInfo = ai.sessionForTab(tabId);
                if (aiInfo && aiInfo.target_id !== sid && app.isAiCapableTabType(tabType) && tabType !== "serial") {
                    const lease = ai.captureSessionLease(tabId);
                    ai.rebindTarget(tabId, app.aiTargetKind(tabType), sid, lease).catch((e) =>
                        console.warn("[ai] rebind on reconnect:", e),
                    );
                }
            });
        } else {
            untrack(() => app.unregisterSession(tabId));
        }
    });

    // When the block-bar toggle flips, xterm's left padding changes — it
    // needs to refit so columns recompute. The refit triggers xterm's own
    // render, whose listener schedules a paint tick, so the overlay resyncs
    // without us writing paintTick here (writing it here would make this
    // effect self-dependent via `++`, causing an update loop).
    $effect(() => {
        const visible = app.commandBlockBar();
        if (!visible) foldStore?.unfoldAll();
        fitTerminal();
        if (visible) foldStore?.enforceAutoFold();
    });

    // Focus the terminal when it becomes active.
    // Double-rAF: the first frame lets the browser apply layout after
    // the pane switches from display:none → flex; the second frame
    // ensures the computed dimensions are stable before we fit.
    $effect(() => {
        if (app.activeTabId() === tabId && !app.settingsActive()) {
            requestAnimationFrame(() => requestAnimationFrame(fitTerminal));
            if (!paneEl?.querySelector(".search-bar")?.contains(document.activeElement)) terminal?.focus();
        }
    });

    // The controller becomes ready after async initialization. Registering it
    // must not refocus the terminal if the user has moved to another control.
    $effect(() => {
        if (app.activeTabId() === tabId && !app.settingsActive()) {
            // The keyboard button must control this pane's helper, never a
            // hidden pane that happened to mount later.
            if (softKeyboard) {
                app.registerSoftKeyboardToggle(softKeyboard.toggle);
                untrack(() => app.setSoftKeyboardOpen(softKeyboardRequested));
            }
        } else if (softKeyboard) {
            untrack(() => softKeyboard?.hide());
            app.unregisterSoftKeyboardToggle(softKeyboard.toggle);
        }
    });

    onDestroy(() => {
        const pendingPrompt = sshPrompt;
        destroyed = true;
        terminalLifetime.abort();
        connectGeneration += 1;
        disconnected = true;
        sessionId = null;
        reservedSessionAttempt.destroy();
        unsubscribeTheme?.();
        unsubscribeFont?.();
        unsubscribeGpu?.();
        disposeWebgl();
        window.removeEventListener("mousedown", onWindowMouseDown);
        window.removeEventListener("keydown", onWindowKeyDown);
        containerEl?.removeEventListener("mouseup", onSelectMouseUp);
        containerEl?.removeEventListener("contextmenu", onTerminalContextMenu, { capture: true });
        reportCapture?.dispose();
        dataDisposable?.dispose();
        dataDisposable = undefined;
        resizeDisposable?.dispose();
        resizeDisposable = undefined;
        reconnectDisposable?.dispose();
        // Release the pending waiter even if ssh_disconnect is still in flight.
        pendingPrompt?.cancel().catch(() => {});
        clearSshPromptUi();
        resizeObs?.disconnect();
        ime229WorkaroundCleanup?.();
        ime229WorkaroundCleanup = undefined;
        nativeTouchCleanup?.();
        if (softKeyboard) {
            app.unregisterSoftKeyboardToggle(softKeyboard.toggle);
            softKeyboard.dispose();
        }
        touchScrollCleanup?.();
        paintScheduler?.dispose();
        outputFeeder?.dispose();
        outputFeeder = undefined;
        if (backlogRaf !== null) cancelAnimationFrame(backlogRaf);
        backlogRaf = null;
        foldStore?.dispose();
        blockTracker?.dispose();
        app.unregisterTerminalControls(tabId);
        unregisterBracketedPasteProvider(tabId);
        unregisterAlternateScreenProvider(tabId);
        app.unregisterSession(tabId);
        app.clearTerminalConnectionStatus(tabId);
        highlightDecorator?.dispose();
        terminal?.dispose();
    });
</script>

<div class="term-outer" bind:this={paneEl} style="--term-bg: {baseTermTheme.background}">
    <div class="term-area" class:searching={showSearch}>
        <div class="term-frame" bind:this={terminalFrame}>
            <div class="term-wrap" class:hide-composition={softKeyboardRequested || hideAnswer}
                 class:no-block-bar={!app.commandBlockBar()}>
                {#if waveColor}<EnvironmentWave color={waveColor} />{/if}
                <div class="xterm-host" class:hidden-answer={hideAnswer}
                     data-terminal-session={pasteTarget} bind:this={containerEl}></div>
                {#if isSsh}
                    <div id={promptDescriptionId} class="prompt-description" role="status" aria-live="polite" aria-atomic="true">
                        {#if promptUi && app.activePaneId() === tabId && !app.settingsActive()}
                            {#key promptUi.pasteId}<span>{promptUi.description}</span>{/key}
                        {/if}
                    </div>
                {/if}
                {#if backlogBytes > BACKLOG_INDICATOR_BYTES}
                    <div class="backlog-badge">
                        <span>{formatBacklogBytes(backlogBytes)}</span>
                        <span class="backlog-hint">{t("terminal.backlog.skip_hint")}</span>
                    </div>
                {/if}
                {#if app.commandBlockBar()}
                    <!-- 染色层：整行宽的半透明色块，用块自身的色条颜色。pointer-events:none
                         让点击/选中穿透到 xterm 与 .block-hit。坐标同 fold-label：block-bar
                         SVG 有 top:4px 偏移，这个 div 是 .term-wrap 子节点，要把那 4px 加回来。
                         排在 SVG 之前 → 色条画在染色之上，主条保持清晰。 -->
                    {#each blockRects as r (r.id)}
                        {#if coloredBlockIds.has(r.id)}
                            <div class="block-tint"
                                 style="top: calc({r.y}px + 4px); height: {r.h}px; background: {r.color};"></div>
                        {/if}
                    {/each}
                    <svg class="block-bar" aria-hidden="true">
                        {#if isAltBuffer}
                            <rect x="5" y="0" width="3" height="100%" rx="1.5" style="fill: var(--text-dim)" opacity="0.5" />
                        {:else}
                            {#each blockRects as r (r.id)}
                                {#if selectedBlockIds.has(r.id)}
                                    <!-- Halo：选中时画在主条之下，加宽加高、半透明。
                                         实体矩形——视觉信号不依赖 filter 是否生效，
                                         在 WKWebView/Tauri 等对 SVG filter 支持差的
                                         环境也能稳定显示。blur 是锦上添花，没了也行。 -->
                                    <rect class="block-halo"
                                          x="2" y={r.y - 2} width="9" height={r.h + 4} rx="3"
                                          fill={r.color} opacity="0.45" />
                                {/if}
                                {#if r.folded}
                                    <!-- 虚线 stroke 表示折叠态；fill 透明让背景透出 -->
                                    <rect x="5" y={r.y} width="3" height={r.h} rx="1.5"
                                          fill="none" stroke={r.color} stroke-width="1"
                                          stroke-dasharray="2,2" />
                                {:else}
                                    <rect x="5" y={r.y} width="3" height={r.h} rx="1.5" fill={r.color} />
                                {/if}
                                <rect class="block-hit" x="0" y={r.y} width="12" height={r.h}
                                      fill="transparent"
                                      onclick={(e) => handleBlockClick(r, e)}
                                      oncontextmenu={(e) => openBlockMenu(r, e)} />
                            {/each}
                        {/if}
                    </svg>
                    <!-- 折叠后的行数角标。pointer-events 关掉，不挡选中。
                         r.y 是 SVG 坐标系；SVG 自身有 top: 4px 的偏移，这个 div 是
                         .term-wrap 子节点，要把那 4px 加回来才能跟主条对齐。 -->
                    {#each blockRects as r (r.id)}
                        {#if r.folded}
                            <div class="fold-label" style="top: calc({r.y}px + 4px);">
                                {formatFoldLabel(r.foldCount)}
                            </div>
                        {/if}
                    {/each}
                {/if}
            </div>
        </div>
        {#if showSearch && terminalFrame}
            <TerminalSearch bind:this={searchPanel} bind:query={searchQuery} source={searchSource}
                            {tabId} frame={terminalFrame} onClose={closeSearch} />
        {/if}
    </div>
    {#if ctxMenu}
        <BlockContextMenu
            x={ctxMenu.x}
            y={ctxMenu.y}
            items={ctxMenu.items}
            onClose={() => (ctxMenu = null)}
        />
    {/if}
    <!-- Phone/tablet input controls remain available at every window width. -->
    {#if app.activeTabId() === tabId && app.capabilities().terminalKeybar}
        <TerminalKeybar />
    {/if}
</div>

<style>
    .term-outer {
        position: relative;
        min-height: 0;
        background: var(--term-bg);
        display: flex;
        flex-direction: column;
        width: 100%;
        height: 100%;
    }

    .term-area {
        display: grid;
        grid-template: auto minmax(0, 1fr) / minmax(0, 1fr) auto;
        flex: 1;
        min-height: 0;
    }
    .term-frame {
        grid-area: 2 / 1;
        min-width: 0;
        min-height: 0;
    }
    .term-wrap {
        background: var(--term-bg);
        width: 100%;
        height: 100%;
        position: relative;
    }
    /* Opening search must not trigger fitTerminal's unfoldAll/reflow. Keep
       the original grid and pan the frame to reveal the selected cells. */
    .searching { container-type: size; }
    .searching .term-frame { overflow: auto; scrollbar-width: thin; }
    .searching .term-wrap {
        width: 100cqw;
        height: 100cqh;
        overflow: clip;
    }

    /* The opaque wrapper preserves the terminal palette. Transparent xterm
       layers let the right-side accent sit behind glyphs without tinting them. */
    .term-wrap :global(.xterm-viewport) {
        background-color: transparent !important;
    }

    .xterm-host {
        width: 100%;
        height: 100%;
        /* Contain the whole xterm paint (canvases + its z-indexed decoration
           layers, incl. the GPU-composited WebGL canvas) in one stacking
           context. Without this the WebGL layer composites over sibling
           overlays unpredictably — the backlog badge was only visible while
           devtools was open. */
        position: relative;
        z-index: 1;
    }

    /* Widen left padding 4px → 12px to make room for the block bar.
       When the feature is off, restore the original symmetric 4px padding. */
    .term-wrap :global(.xterm) {
        height: 100%;
        padding: 4px 4px 4px 12px;
    }
    .term-wrap.no-block-bar :global(.xterm) {
        padding: 4px;
    }

    .prompt-description {
        position: absolute;
        width: 1px;
        height: 1px;
        overflow: hidden;
        clip-path: inset(50%);
    }

    /* WebKit exposes the helper's IME text to accessibility even when
       the visible composition overlay is hidden. */
    .xterm-host.hidden-answer :global(.xterm-helper-textarea) {
        -webkit-text-security: disc;
    }

    /* Never show IME preedit text for a hidden answer. An explicitly opened
       soft keyboard also provides its own candidate bar, so Sogou would
       otherwise flash duplicate text on backspace.
       MUST be visibility:hidden, NOT display:none: xterm sizes the hidden input
       textarea from this element's getBoundingClientRect() (updateComposition-
       Elements), so display:none zeroes that rect, collapses the textarea, and
       breaks IME input entirely (Sogou can't type). visibility:hidden keeps the
       layout box (real rect, input works) while hiding the paint. */
    .term-wrap.hide-composition :global(.composition-view) {
        visibility: hidden !important;
    }

    /* Overlay painted inside the enlarged left padding. SVG itself ignores
       pointer events so text selection still works; only the per-block
       hit-box rects opt back in for click-to-select. */
    .block-bar {
        z-index: 2;
        position: absolute;
        left: 0;
        top: 4px;
        width: 12px;
        height: calc(100% - 8px);
        pointer-events: none;
        overflow: visible;
    }
    .backlog-badge {
        position: absolute;
        top: 8px;
        right: 24px;          /* clear of fold labels and the block bar */
        display: flex;
        gap: 8px;
        align-items: baseline;
        font-size: 11px;
        padding: 2px 8px;
        color: var(--text-sub);
        background: var(--surface);
        border: 1px solid var(--divider);
        border-radius: 4px;
        pointer-events: none;
        white-space: nowrap;
        z-index: 6;
    }

    .backlog-hint {
        color: var(--text-dim);
    }

    /* 折叠角标：行末右侧贴一个灰字 "⋯ N lines"。
       pointer-events: none 让 xterm 选中、链接、滚动手势全部穿透。 */
    .fold-label {
        position: absolute;
        right: 8px;
        font-size: 11px;
        line-height: 1.4;
        padding: 0 6px;
        color: var(--text-dim);
        background: var(--surface);
        border-radius: 3px;
        pointer-events: none;
        white-space: nowrap;
        opacity: 0.85;
        z-index: 5;
    }

    .block-hit {
        pointer-events: auto;
        cursor: pointer;
    }

    /* Halo 光晕：实体半透明矩形，模糊柔化边缘。
       blur 在某些 WebView 上失效也无妨——半透明矩形本身就承载视觉信号。 */
    .block-halo {
        filter: blur(2px);
        pointer-events: none;
    }

    /* Paint tints below transparent xterm; glyphs keep their original colors. */
    .block-tint {
        z-index: 0;
        position: absolute;
        left: 0;
        right: 0;
        pointer-events: none;
        opacity: 0.15;
        border-radius: 2px;
    }
</style>
