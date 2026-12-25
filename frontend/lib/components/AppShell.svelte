<script lang="ts">
    import {onMount, untrack} from "svelte";
    import {invoke} from "@tauri-apps/api/core";
    import {getCurrentWindow} from "@tauri-apps/api/window";
    import type {Profile, Tab, Group} from "../stores/app.svelte.ts";
    import * as app from "../stores/app.svelte.ts";
    import * as startupSettings from "../stores/startup.svelte.ts";
    import * as layout from "../stores/layout.svelte.ts";
    import * as back from "../stores/back.svelte.ts";
    import {connectSystemBack} from "../system-back.ts";
    import * as updates from "../stores/updates.svelte.ts";
    import * as syncStatus from "../stores/sync.svelte.ts";
    import * as serial from "../stores/serial.svelte.ts";
    import * as incidentReports from "../stores/incident-reports.svelte.ts";
    import {reportCaptureForEvent, type MenuReportCapture} from "../terminal/report-excerpt.ts";
    import {addToReport} from "../terminal/add-to-report.ts";
    import {environmentColor} from "../terminal/environment-wave.ts";
    import HomeScreen from "./HomeScreen.svelte";
    import TerminalSplitLayout from "./TerminalSplitLayout.svelte";
    import ForwardPane from "./ForwardPane.svelte";
    import SettingsLayout from "./SettingsLayout.svelte";
    import SftpBrowser from "./SftpBrowser.svelte";
    import DownloadsScreen from "./DownloadsScreen.svelte";
    import SnippetPicker from "./SnippetPicker.svelte";
    import Modal from "./Modal.svelte";
    import BackScope from "./BackScope.svelte";
    import * as transfers from "../stores/transfers.svelte.ts";
    import TabContextMenu, {type CtxMenuItem} from "./TabContextMenu.svelte";
    import MenuButton, {type NavItem, navItemKey} from "./MenuButton.svelte";
    import StripBar from "./StripBar.svelte";
    import { rippleWidth } from "./sidebar-ripple.ts";
    import * as ai from "../ai/store.svelte.ts";
    import * as mcp from "../mcp/store.svelte.ts";
    import PluginSide from "../plugins/PluginSide.svelte";
    import PluginStrip from "../plugins/PluginStrip.svelte";
    import SidePanel, { resizeHandle } from "./SidePanel.svelte";
    import * as plugins from "../plugins/store.svelte.ts";
    import { sideStacks, type PanelKind } from "../plugins/layout.ts";
    import {attachShortcuts, attachKeyup, digitTabIndex, type Shortcut} from "../keyboard/registry.ts";
    import {matchBinding, TAB_CYCLE} from "../keyboard/keymap.ts";
    import * as keymap from "../stores/keymap.svelte.ts";
    import {t, errMsg} from "../i18n/index.svelte.ts";
    import {toast} from "../stores/toast.svelte.ts";
    import {writeText as writeClipboard} from "../clipboard.ts";
    import {initializePrimarySessionWindow} from "./primary-session-window.ts";
    import {isTouchContextMenu} from "../input.ts";
    import {
        defaultPanelWidth,
        fitPanelWidths,
        fitPluginSideWidth,
        resizePanelWidth,
        type PanelFitPriority,
    } from "./panel-widths.ts";

    // Lazy pane components. EditPane (CodeMirror) and ChatPanel (marked/DOMPurify)
    // are heavy and not needed until the user opens an edit tab or an AI panel —
    // keeping them out of the startup chunk splits the single 1.7MB bundle.
    // Rejections are never cached, so reopening the tab retries the load.
    let editPaneLoader: Promise<typeof import("./EditPane.svelte")> | undefined;
    function loadEditPane() {
        editPaneLoader ??= import("./EditPane.svelte").catch((err) => {
            editPaneLoader = undefined;
            throw err;
        });
        return editPaneLoader;
    }

    let chatPanelLoader: Promise<typeof import("../ai/ChatPanel.svelte")> | undefined;
    function loadChatPanel() {
        chatPanelLoader ??= import("../ai/ChatPanel.svelte").catch((err) => {
            chatPanelLoader = undefined;
            throw err;
        });
        return chatPanelLoader;
    }

    let drawerOpen = $state(false);
    let focusIdx = $state(-1);
    let tabCycling = $state(false);
    let profiles = $state<Profile[]>([]);
    let groups = $state<Group[]>([]);
    type ReportMenu = { capture: MenuReportCapture | null; ready: boolean };
    let menuCtx = $state<{ x: number; y: number; tab: Tab; tabBar?: boolean; report?: ReportMenu } | null>(null);
    let pinnedMenu = $state<{ x: number; y: number } | null>(null);
    let pinned = $state(false);
    const bypassStartupReconcile = !!window.__rssh_clone || !!window.__rssh_ai_handoff;
    let resourcePanesAllowed = $state(bypassStartupReconcile);
    const startup = new AbortController();
    let startupError = $state("");
    let startupRunning = $state(false);
    async function initializeResources() {
        if (startupRunning || startup.signal.aborted) return;
        startupRunning = true;
        startupError = "";
        try {
            await initializePrimarySessionWindow({
                signal: startup.signal,
                reconcile: () => invoke("reconcile_sessions", { activeIds: [] }),
                allowResourcePanes: () => { resourcePanesAllowed = true; },
                runStartupAction: () => startupSettings.run(startup.signal),
            });
        } catch (error) {
            if (!startup.signal.aborted) startupError = errMsg(error);
        } finally {
            startupRunning = false;
        }
    }
    let navigationLoad = 0;
    function persistSessionSnapshot() {
        if (bypassStartupReconcile || !startupSettings.ready()) return;
        void startupSettings.persist(startupSettings.snapshot());
    }
    $effect(persistSessionSnapshot);

    async function refreshNavigationData() {
        const current = ++navigationLoad;
        try {
            const [nextProfiles, nextGroups] = await Promise.all([
                app.loadProfiles(),
                app.loadGroups(),
            ]);
            if (current !== navigationLoad) return;
            profiles = nextProfiles;
            groups = nextGroups;
        } catch (error) {
            console.warn("[sync] navigation data refresh failed:", error);
        }
    }

    function togglePin() {
        if (!app.capabilities().windowPin) return;
        pinned = !pinned;
        getCurrentWindow().setAlwaysOnTop(pinned).catch(e => {
            console.error("setAlwaysOnTop failed:", e);
            pinned = !pinned;
        });
    }

    // Tab drag-and-drop
    let dragTabId = $state<string | null>(null);
    let dropTabId = $state<string | null>(null);

    /* 关闭 tab 的唯一入口：所有关闭路径（快捷键 / 右键菜单 / tab 上的 × 按钮）都走这里。
       开了二次确认就先弹窗存住待关的 tab，否则直接关。home tab 不可关，跟 closeTab 一致。 */
    let closingTabs = $state<Tab[]>([]);
    function closeRequestedTabs(tabs: Tab[]) {
        for (const tab of tabs) app.closeTab(tab.id);
    }
    function requestCloseTabs(ids: string[]) {
        const tabs = app.tabs().filter(tab => ids.includes(tab.id) && tab.id !== "home");
        if (!tabs.length) return;
        if (app.confirmCloseTab()) { closingTabs = tabs; return; }
        closeRequestedTabs(tabs);
    }
    function requestCloseTab(id: string) { requestCloseTabs([id]); }
    function confirmCloseTab() {
        closeRequestedTabs(closingTabs);
        closingTabs = [];
    }

    /* ── 全局快捷键声明表 ── */
    function shortcutsTable(): Shortcut[] {
        return [
            {
                display: keymap.format("tab.close"),
                description: t("shortcut.tab.close"),
                skipInSettings: true,
                match: e => matchBinding(e, keymap.binding("tab.close")),
                handler: () => {
                    const id = app.activePaneId();
                    if (id === "home") return false;
                    requestCloseTab(id);
                },
            },
            {
                display: keymap.format("tab.clone"),
                description: t("shortcut.tab.clone"),
                skipInSettings: true,
                match: e => matchBinding(e, keymap.binding("tab.clone")),
                handler: () => {
                    const tab = app.activeTab();
                    if (!tab || tab.type === "home") return false;
                    cloneTab(tab);
                },
            },
            {
                display: keymap.format("tab.openNewWindow"),
                description: t("shortcut.tab.open_new_window"),
                skipInSettings: true,
                match: e => matchBinding(e, keymap.binding("tab.openNewWindow")),
                handler: () => {
                    const tab = app.activeTab();
                    // serial excluded: the port is exclusive, a second window would fail.
                    if (!tab || !canOpenTabInNewWindow(tab)) return false;
                    openInNewWindow(tab);
                },
            },
            {
                display: keymap.format("ai.toggle"),
                description: t("shortcut.ai.toggle"),
                skipInSettings: true,
                match: e => matchBinding(e, keymap.binding("ai.toggle")),
                handler: () => {
                    const tab = app.activeTab();
                    if (tab && ai.isOpen(tab.id)) {
                        void ai.closePanel(tab.id).catch((e) => {
                            console.warn("[ai] close panel shortcut:", e);
                            toast.error(errMsg(e));
                        });
                        return;
                    }
                    const canOpen = !!tab && app.isAiCapableTabType(tab.type) && !!app.sessionIdForTab(tab.id);
                    if (!canOpen) return false;
                    app.openAiPanel(tab.id);
                },
            },
            {
                display: keymap.format("settings.open"),
                description: t("shortcut.settings.open"),
                skipInSettings: true,
                match: e => matchBinding(e, keymap.binding("settings.open")),
                handler: () => selectSettings(),
            },
            {
                display: "Ctrl+Tab / Ctrl+Shift+Tab",
                description: t("shortcut.tab.cycle"),
                match: e => TAB_CYCLE.some(b => matchBinding(e, b)),
                handler: e => {
                    if (app.settingsFullscreen()) return;
                    if (keymap.recording()) return false;
                    const dir = e.shiftKey ? -1 : 1;
                    if (!tabCycling) {
                        tabCycling = true;
                        const idx = navItems.findIndex(item =>
                            item.kind === "tab" ? item.tab.id === app.activeWorkspaceId() && !app.settingsActive()
                            : item.kind === "settings" ? app.settingsActive()
                            : false
                        );
                        focusIdx = (idx + dir + navItems.length) % navItems.length;
                    } else {
                        focusIdx = (focusIdx + dir + navItems.length) % navItems.length;
                    }
                },
            },
            {
                display: keymap.isMac ? "⌘1 … ⌘9" : "Alt+1 … Alt+9",
                description: t("shortcut.tab.goto"),
                match: e => digitTabIndex(e, keymap.isMac) !== null,
                handler: e => {
                    if (app.settingsFullscreen()) return;
                    if (keymap.recording()) return false;
                    const idx = digitTabIndex(e, keymap.isMac);
                    if (idx === null) return false;
                    const tab = app.workspaceTabs()[idx - 1];
                    if (!tab) return false;
                    app.setActiveWorkspace(tab.id);
                },
            },
            {
                display: "Esc",
                description: t("shortcut.tab.exit_cycle"),
                match: e => tabCycling && e.key === "Escape",
                handler: () => closeDrawer(),
            },
        ];
    }

    onMount(() => {
        keymap.init();
        if (app.capabilities().mcpServer) {
            void mcp.refresh().catch(e => toast.error(errMsg(e)));
        }
        // Crash recovery must settle before any pane can create a replacement
        // backend resource. Otherwise reconcile([]) can race that new session.
        if (!bypassStartupReconcile) {
            void initializeResources();
        }
        consumeCloneQuery();
        consumeAiHandoff();

        // Plugin registry: manifest rows + on-disk root (for iframe entry URLs).
        // A failed load (e.g. plain-browser dev without the shim server) only
        // means no plugins — never block startup on it.
        if (app.capabilities().plugins) {
            void plugins.load().catch((e) => console.warn("[plugins] registry load failed:", e));
        }

        const detachKeydown = attachShortcuts(shortcutsTable());
        const detachBack = back.registerBackHandler({
            priority: 0,
            enabled: () => !app.settingsActive() && (drawerOpen || sftpVisible || pluginSideVisible || pluginStripVisible || aiVisible),
            handle: () => {
                if (drawerOpen) closeDrawer();
                else if (sftpVisible) app.closeSftp();
                else if (pluginSideVisible) plugins.closeSide(app.activePaneId());
                else if (pluginStripVisible) plugins.closeStrip(app.activePaneId());
                else if (aiVisible) void ai.closePanel(aiTabId).catch(e => toast.error(errMsg(e)));
            },
        });
        const detachKeyup = attachKeyup((e) => {
            if (tabCycling && e.key === "Control") {
                const item = navItems[focusIdx];
                tabCycling = false;
                if (item) activateNavItem(item);
                else closeDrawer();
            }
        });
        return () => {
            startup.abort();
            activePanelResizeStop?.();
            mcp.disconnect();
            detachKeydown();
            detachKeyup();
            detachBack();
        };
    });

    $effect(() => {
        if (!app.capabilities().mcpServer) return;
        const connected = app.connectedSessions();
        untrack(() => {
            void mcp.reconcileSessions(connected).catch(e => toast.error(errMsg(e)));
        });
    });

    let systemBackSupported = $derived(app.capabilities().systemBack);
    $effect(() => {
        if (!systemBackSupported) return;
        const connection = connectSystemBack(
            getCurrentWindow().label,
            () => { back.requestBack(); },
            error => toast.error(errMsg(error)),
        );
        $effect(() => { connection.setEnabled(back.canHandleBack()); });
        return () => connection.dispose();
    });

    $effect(() => {
        if (!app.settingsFullscreen()) return;
        closeDrawer();
        menuCtx = null;
        pinnedMenu = null;
    });

    $effect(() => {
        syncStatus.configurationRevision();
        void refreshNavigationData();
    });

    /* Consume window.__rssh_ai_handoff injected by analyze_locally tool.
       工作流：开本地 shell tab → 等 PTY 就绪 → 启动独立 AI 会话 → 把 task 作为首条消息发过去。
       PTY spawn 在 TerminalPane onMount 里走，前端轮询 sessionIdForTab 等就绪。 */
    async function consumeAiHandoff() {
        const data = window.__rssh_ai_handoff;
        if (!data) return;
        delete window.__rssh_ai_handoff;
        if (!app.capabilities().localPty) return;
        let payload: { local_path: string; task: string };
        try {
            payload = JSON.parse(data);
        } catch (e) {
            console.error("Failed to parse AI handoff:", e);
            return;
        }

        // 1. 开本地 shell tab
        const tabId = `local:${crypto.randomUUID()}`;
        app.addTab({type: "local", id: tabId, label: t("ai.handoff.tab_label"), meta: {}});
        app.openAiPanel(tabId);
        const lease = ai.captureSessionLease(tabId);

        // 2. Wait for the local PTY to register itself. The store fires
        //    this Promise the moment registerSession runs in TerminalPane —
        //    no polling. 30 s timeout still covers a stuck spawn.
        const sid = await app.waitForSession(tabId, 30000);
        if (!sid) {
            console.error("AI handoff: 本地 PTY 30s 内未就绪，放弃");
            return;
        }
        // 用户等待 PTY 时可能已经手动关掉 AI；关闭现在代表放弃这轮会话，
        // 不能在后台偷偷把面板对应的 actor 又启动起来。
        if (!ai.isOpen(tabId)) return;

        // 3. 启动独立 AI 会话 + 发首条消息
        try {
            const settings = await ai.loadSettings();
            if (!ai.isOpen(tabId)) return;
            if (!settings.provider || !ai.hasCredentials(settings)) {
                console.error("AI handoff: 缺 Provider/登录凭据，无法自动启动会话");
                return;
            }
            const info = await ai.startSession({
                tabId,
                targetKind: "local",
                targetId: sid,
                skill: "",
                provider: settings.provider,
                model: settings.model,
                lease,
            });
            const initialMsg = t("ai.handoff.initial_msg", { path: payload.local_path, task: payload.task });
            await ai.sendMessage(info.tab_id, initialMsg, lease);
        } catch (e) {
            console.error("AI handoff failed:", e);
        }
    }

    /* Consume window.__rssh_clone injected by open_tab_in_new_window */
    function consumeCloneQuery() {
        const data = window.__rssh_clone;
        if (!data) return;
        try {
            const payload = JSON.parse(data) as Tab;
            const newId = `${payload.type}:${crypto.randomUUID()}`;
            app.addTab({...payload, id: newId});
        } catch (e) {
            console.error("Failed to parse clone payload:", e);
        }
        // Clear so a manual reload doesn't re-clone
        delete window.__rssh_clone;
    }

    function openInNewWindow(tab: Tab) {
        if (!canOpenTabInNewWindow(tab)) return;
        invoke("open_tab_in_new_window", {
            clone: JSON.stringify({type: tab.type, label: tab.label, meta: tab.meta}),
        }).catch(e => console.error("open_tab_in_new_window failed:", e));
    }

    $effect(() => {
        // Desktop no longer opens a drawer; refresh pinned profiles when the
        // touch drawer opens OR when Ctrl+Tab cycling begins.
        if (drawerOpen || tabCycling) {
            void refreshNavigationData();
        }
    });

    // Keep the focused row in view while cycling a long, scrollable tab list.
    $effect(() => {
        const i = focusIdx;        // track focusIdx
        if (!tabCycling) return;   // track tabCycling
        void i;
        requestAnimationFrame(() => {
            document.querySelector(".sidebar .sb-item.focused")
                ?.scrollIntoView({ block: "nearest" });
        });
    });


    $effect(() => {
        if (!app.capabilities().windowControls) return;
        const workspace = app.workspaceTabs().find((tab) => tab.id === app.activeWorkspaceId())
            ?? app.tabs().find((tab) => tab.id === "home");
        const pane = app.tabs().find((tab) => tab.id === app.activePaneId());
        let title = "RSSH";
        if (app.settingsActive()) {
            title = "Settings";
        } else if (workspace || pane) {
            const terminalTitle = app.terminalTitle(app.activePaneId());
            title = terminalTitle || (workspace && app.tabLabel(workspace)) || (pane && app.tabLabel(pane)) || "RSSH";
        }
        void invoke("set_app_window_title", { title }).catch((error) => {
            console.warn("Failed to update window title", error);
        });
        // The Transfers popover does not touch the window title — it is an
        // overlay, not a route.
    });

    let terminalWorkspaceTabs = $derived(
        app.workspaceTabs().filter((tab) => app.isTerminalWorkspace(tab.id)),
    );
    // Edit panes stay mounted like terminal workspaces / SftpBrowser / ChatPanel:
    // the broadcast editor's document lives only in its CodeMirror view, so an
    // unmount on tab switch would wipe it. Visibility toggles per active tab.
    let editTabs = $derived(
        app.workspaceTabs().filter((tab) => tab.type === "edit"),
    );
    // Forward panes too: ForwardPane's onDestroy stops the tunnel, so unmounting
    // on a tab switch would tear down live port-forwards and reconnect on return.
    let forwardTabs = $derived(
        app.workspaceTabs().filter((tab) => tab.type === "forward"),
    );
    let activeRouteTab = $derived(
        app.activeWorkspaceId() === "home"
            ? app.tabs().find((tab) => tab.id === "home")
            : app.workspaceTabs().find((tab) => tab.id === app.activeWorkspaceId()),
    );
    let pinnedProfiles = $derived(
        profiles.filter(p => app.pinnedProfileIds().includes(p.id))
    );
    let sbPos = $derived(app.sidebarPosition());
    let sidebarSign = $derived(sbPos === "left" || sbPos === "right" ? resizeSign(sbPos) : 0);
    let isHorizontal = $derived(sidebarSign === 0);
    let sidebarExpanded = $derived(app.sidebarExpanded());
    let sidebarFull = $derived(sidebarExpanded || drawerOpen);

    // A resize can restore the expanded sidebar while the touch drawer is open.
    $effect(() => {
        if (sidebarExpanded || isHorizontal) drawerOpen = false;
    });

    // AI 面板：仅在 active pane 已连接时可见；位置走 ai.position()
    let aiTabId = $derived(app.activePaneId());
    let aiActiveTab = $derived(app.tabs().find((tab) => tab.id === app.activePaneId()));
    let aiSessionId = $derived(aiActiveTab ? app.sessionIdForTab(aiActiveTab.id) : undefined);
    let aiVisible = $derived(
        ai.isOpen(aiTabId)
        && !!aiActiveTab
        && app.isAiCapableTabType(aiActiveTab.type)
        && !!aiSessionId
        && !app.settingsActive()
        // The Transfers popover does not affect AI panel visibility — overlay.
    );
    // 跟 SFTP 一样：每个已打开 AI 的 tab 保留一个 keyed ChatPanel 实例。
    // 切 tab 只改可见性，草稿、审计页、滚动位置和命令卡局部状态不会串台或丢失。
    let aiTabs = $derived(
        app.tabs().filter((tab) =>
            ai.isOpen(tab.id)
            && app.isAiCapableTabType(tab.type)
        )
    );
    let xferBadge = $derived.by(() => {
        const n = transfers.activeCount();
        return n > 0 ? String(n) : null;
    });
    let aiPos = $derived(ai.position());
    $effect(() => app.reconcileCompactPanels());

    // SFTP per-tab：tabsWithSftp 是所有"开了 SFTP"的 tab（每个挂一个 SftpBrowser 实例保活）。
    // sftpVisible 只控制 aside 视觉是否展开 + 哪个 pane 显示 —— 切到无 SFTP 的 tab 时实例不 unmount。
    let sftpTabs = $derived(app.tabsWithSftp());
    let sftpVisible = $derived(
        !app.settingsActive() && app.sftpOpen()
        // The Transfers popover does not hide SFTP — overlay.
    );

    /* ── Plugin panels: per-tab AND per-area open state. New tabs inherit the
       manager's auto-open toggles (app store addTab → openForNewTab); a split
       closes every panel (addPane → closeAllPanels). Each host region (side
       aside + terminal strip) renders the enabled plugins of manifest.area;
       iframes mount only for connected ssh/local tabs (exec is the only
       channel — no session just means error cards). */
    let pluginHostOk = $derived(plugins.hostSupported());
    let pluginSidePlugins = $derived(plugins.sidePlugins());
    let pluginStripPlugins = $derived(plugins.stripPlugins());
    function pluginTabsFor(open: (tabId: string) => boolean) {
        return app.tabs()
            .filter((tab) =>
                open(tab.id)
                && (tab.type === "ssh" || tab.type === "local"))
            // sessionId may be "" on a disconnected tab: the tab stays listed
            // so its iframes stay mounted (charts survive the drop; exec would
            // answer plugin_no_exec), but pluginAreaActive hides the region
            // itself until the session comes back.
            .map((tab) => ({tabId: tab.id, sessionId: app.sessionIdForTab(tab.id) ?? ""}));
    }
    let pluginSideTabs = $derived(pluginTabsFor(plugins.isSideOpen));
    let pluginStripTabs = $derived(pluginTabsFor(plugins.isStripOpen));
    function pluginAreaActive(open: (tabId: string) => boolean): boolean {
        const tab = app.activeTab();
        return (
            !!tab
            && (tab.type === "ssh" || tab.type === "local")
            && open(tab.id)
            && !!app.sessionIdForTab(tab.id)
        );
    }
    let pluginSideVisible = $derived(
        pluginAreaActive(plugins.isSideOpen) && pluginHostOk && pluginSidePlugins.length > 0
        && !app.settingsActive()
    );
    let pluginStripVisible = $derived(
        pluginAreaActive(plugins.isStripOpen) && pluginHostOk && pluginStripPlugins.length > 0
        && !app.settingsActive()
    );
    let pluginSidePos = $derived(plugins.sidePosition());
    let pluginStripPos = $derived(plugins.stripPosition());

    /* ── 两侧面板宽度：preferred value 按 tab 保存，rendered value 按当前容器
       动态收敛；开第二块面板、切回宽 tab 或缩窗都不能把主区挤穿。 */
    const panelMinWidth = 280;
    const mainPanelMinWidth = 320;
    let aiPanelWidth = $derived(ai.panelWidth(aiTabId));
    let sftpPanelWidth = $derived(app.sftpPanelWidthForTab(app.activePaneId()));
    let contentEl = $state<HTMLDivElement | null>(null);
    let contentWidth = $state(layout.viewportWidth());
    let shellEl = $state<HTMLDivElement | null>(null);
    let compactShellMaxHeight = $state<number | undefined>();
    let panelFitPriorityByTab = $state<Record<string, PanelFitPriority>>({});

    // Constrain the whole shell above overlay keyboards. Its top is stable;
    // capping content in a bottom-navigation column-reverse layout would move
    // content.top down and repeatedly shrink the cap to zero.
    $effect(() => {
        const el = shellEl;
        const viewport = window.visualViewport;
        if (!el || !viewport || !layout.compact() || (!aiVisible && !sftpVisible)) {
            compactShellMaxHeight = undefined;
            return;
        }
        const sync = () => {
            compactShellMaxHeight = Math.max(0,
                viewport.offsetTop + viewport.height - el.getBoundingClientRect().top);
        };
        sync();
        const observer = new ResizeObserver(sync);
        observer.observe(el);
        viewport.addEventListener("resize", sync);
        viewport.addEventListener("scroll", sync);
        return () => {
            observer.disconnect();
            viewport.removeEventListener("resize", sync);
            viewport.removeEventListener("scroll", sync);
        };
    });

    $effect(() => {
        const el = contentEl;
        if (!el) return;
        const sync = () => {
            contentWidth = el.getBoundingClientRect().width;
        };
        sync();
        const observer = new ResizeObserver(sync);
        observer.observe(el);
        return () => observer.disconnect();
    });

    $effect(() => {
        const liveTabIds = new Set(app.tabs().map((tab) => tab.id));
        for (const tabId of Object.keys(panelFitPriorityByTab)) {
            if (!liveTabIds.has(tabId)) delete panelFitPriorityByTab[tabId];
        }
    });

    /* 插件侧栏先适配（最低优先级，先被压缩），AI/SFTP 在剩余宽度上照旧协商。 */
    let pluginSideFitted = $derived(fitPluginSideWidth({
        containerWidth: contentWidth,
        mainMinWidth: mainPanelMinWidth,
        panelMinWidth,
        defaultWidth: defaultPanelWidth(layout.viewportWidth()),
        pluginVisible: pluginSideVisible,
        pluginWidth: plugins.sideWidth(app.activePaneId()),
        aiVisible: !layout.compact() && aiVisible,
        sftpVisible: !layout.compact() && sftpVisible,
    }));
    let fittedPanelWidths = $derived(fitPanelWidths({
        containerWidth: pluginSideFitted.remainingContainerWidth,
        mainMinWidth: mainPanelMinWidth,
        panelMinWidth,
        defaultWidth: defaultPanelWidth(layout.viewportWidth()),
        aiVisible,
        sftpVisible,
        aiWidth: aiPanelWidth,
        sftpWidth: sftpPanelWidth,
        priority: panelFitPriorityByTab[aiTabId],
    }));

    let activePanelResizeStop: (() => void) | null = null;
    $effect(() => {
        // 订阅所有会改变 drag owner/visibility 的坐标；一旦变化，旧手势立即失效。
        aiTabId;
        aiVisible;
        sftpVisible;
        pluginSideVisible;
        sbPos;
        sidebarExpanded;
        drawerOpen;
        layout.compact();
        app.settingsActive();
        activePanelResizeStop?.();
    });

    function startPanelResize(e: MouseEvent, options: {
        tabId: string;
        currentWidth: number | null;
        priority?: PanelFitPriority;
        containerWidth?: number;
        sign: number;
        minWidth: number;
        minMain: number;
        otherPanelVisible: boolean;
        stillActive: () => boolean;
        setWidth: (tabId: string, width: number | null) => void;
        commitWidth: (tabId: string, cancelled: boolean) => unknown;
    }) {
        if (e.button !== 0) return;
        e.preventDefault();
        activePanelResizeStop?.();
        const pointerId = e instanceof PointerEvent ? e.pointerId : null;
        const moveEvent = pointerId === null ? "mousemove" : "pointermove";
        const endEvent = pointerId === null ? "mouseup" : "pointerup";
        // Plugin iframes are separate documents: they swallow document-level
        // mousemove/mouseup while the cursor is over them, freezing the drag
        // (body.panel-resizing punches through, see global.css).
        document.body.classList.add("panel-resizing");
        const startX = e.clientX;
        const sideEl = (e.currentTarget as HTMLElement).parentElement as HTMLElement | null;
        // 取实际渲染宽度作为起点，避免首次拖拽时的"跳变"。
        const measuredWidth = sideEl?.getBoundingClientRect().width ?? 0;
        const startWidth = measuredWidth > 0 ? measuredWidth : (options.currentWidth ?? 380);
        const previousPriority = panelFitPriorityByTab[options.tabId];
        let moved = false;
        let stopped = false;

        function stop(ev?: Event) {
            if (stopped || (ev instanceof PointerEvent && ev.pointerId !== pointerId)) return;
            stopped = true;
            document.body.classList.remove("panel-resizing");
            document.removeEventListener(moveEvent, onMove);
            document.removeEventListener(endEvent, stop, true);
            document.removeEventListener("pointercancel", stop, true);
            window.removeEventListener("blur", stop);
            if (activePanelResizeStop === stop) activePanelResizeStop = null;
            if (!moved) return;
            if (ev?.type === "pointercancel") {
                options.setWidth(options.tabId, options.currentWidth);
                if (options.priority) panelFitPriorityByTab[options.tabId] = previousPriority;
                return;
            }
            options.commitWidth(options.tabId, ev?.type !== endEvent);
        }

        function onMove(ev: MouseEvent) {
            if (ev instanceof PointerEvent && ev.pointerId !== pointerId) return;
            // The primary button may have been released outside this window.
            if (pointerId === null && (e.buttons & 1) && !(ev.buttons & 1)) { stop(); return; }
            // 拖动期间切 tab、关 panel 或关 tab：结束旧手势，绝不能写到新 tab。
            if (!options.stillActive()) { stop(); return; }
            const dx = ev.clientX - startX;
            if (!moved && dx === 0) return;
            if (!moved && options.priority) panelFitPriorityByTab[options.tabId] = options.priority;
            moved = true;
            const next = resizePanelWidth({
                startWidth,
                deltaX: dx,
                sign: options.sign,
                minWidth: options.minWidth,
                containerWidth: options.containerWidth ?? contentWidth,
                mainMinWidth: options.minMain,
                otherPanelVisible: options.otherPanelVisible,
            });
            options.setWidth(options.tabId, next);
        }
        document.addEventListener(moveEvent, onMove);
        // Finish even when the element under the cursor consumes the release.
        document.addEventListener(endEvent, stop, true);
        if (pointerId !== null) document.addEventListener("pointercancel", stop, true);
        window.addEventListener("blur", stop);
        activePanelResizeStop = stop;
    }

    /** 面板在左 → 右移变宽(+1)；在右 → 左移变宽(-1)。 */
    function resizeSign(side: "left" | "right"): number {
        return side === "left" ? 1 : -1;
    }

    // The drawer overlays the terminal. A pinned sidebar shares space with it.
    let sidebarMode = $derived<"drawer" | "expanded">(drawerOpen ? "drawer" : "expanded");
    let sidebarMax = $derived.by(() => {
        const viewport = layout.viewportWidth();
        if (drawerOpen) return Math.max(0, viewport - 40);
        const panels = Number(aiVisible) + Number(sftpVisible) + Number(pluginSideVisible);
        // Leave space for the settings menu or the terminal's side panels.
        const reserved = app.settingsActive() ? 230 : panels * defaultPanelWidth(viewport);
        return Math.max(240, viewport - mainPanelMinWidth - reserved);
    });
    let sidebarMin = $derived(Math.min(160, sidebarMax));
    let sidebarPreview = $state<number | null>(null);
    let sidebarWidth = $derived(clampSidebarWidth(sidebarPreview ?? app.sidebarWidth(sidebarMode)));

    function clampSidebarWidth(width: number) {
        return Math.min(sidebarMax, Math.max(sidebarMin, Math.round(width)));
    }

    function startSidebarResize(e: MouseEvent) {
        const mode = sidebarMode;
        const startWidth = sidebarWidth;
        startPanelResize(e, {
            tabId: app.activePaneId(),
            currentWidth: startWidth,
            sign: sidebarSign,
            minWidth: sidebarMin,
            containerWidth: sidebarMax,
            minMain: 0,
            otherPanelVisible: false,
            stillActive: () => sidebarFull && sidebarMode === mode,
            setWidth: (_, width) => { sidebarPreview = width === startWidth ? null : width; },
            commitWidth: (_, cancelled) => {
                if (!cancelled && sidebarWidth !== startWidth) app.setSidebarWidth(mode, sidebarWidth);
                sidebarPreview = null;
            },
        });
    }

    function resizeSidebarWithKeyboard(e: KeyboardEvent) {
        if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
        e.preventDefault();
        const delta = sidebarSign * (e.key === "ArrowLeft" ? -24 : 24);
        const width = clampSidebarWidth(sidebarWidth + delta);
        if (width !== sidebarWidth) app.setSidebarWidth(sidebarMode, width);
    }

    function startAiResize(e: MouseEvent) {
        const tabId = aiTabId;
        startPanelResize(e, {
            tabId,
            currentWidth: ai.panelWidth(tabId),
            priority: "ai",
            sign: resizeSign(aiPos),
            minWidth: panelMinWidth,
            minMain: mainPanelMinWidth,
            otherPanelVisible: sftpVisible,
            stillActive: () => aiVisible && app.activePaneId() === tabId,
            setWidth: ai.setPanelWidth,
            commitWidth: ai.commitPanelWidth,
        });
    }

    /** 双击 handle：清除手动宽度，回到响应式默认（媒体查询 + 380px）。 */
    function resetAiWidth() {
        const tabId = aiTabId;
        panelFitPriorityByTab[tabId] = "ai";
        ai.setPanelWidth(tabId, null);
        ai.commitPanelWidth(tabId);
    }

    /* ── SFTP 面板宽度：跟 AI 镜像一份，同样按 tab 管理。
       SFTP 永远走 AI 的对侧（aiPos=right → SFTP 左；aiPos=left → SFTP 右），
       靠 sideStacks 的栈顺序翻边，不引入新位置 config。 */
    let sftpSide = $derived<"left" | "right">(aiPos === "left" ? "right" : "left");

    function startSftpResize(e: MouseEvent) {
        const tabId = app.activePaneId();
        startPanelResize(e, {
            tabId,
            currentWidth: app.sftpPanelWidthForTab(tabId),
            priority: "sftp",
            sign: resizeSign(sftpSide),
            minWidth: panelMinWidth,
            minMain: mainPanelMinWidth,
            otherPanelVisible: aiVisible,
            stillActive: () => sftpVisible && app.activePaneId() === tabId,
            setWidth: app.setSftpPanelWidth,
            commitWidth: app.commitSftpPanelWidth,
        });
    }

    function resetSftpWidth() {
        const tabId = app.activePaneId();
        panelFitPriorityByTab[tabId] = "sftp";
        app.setSftpPanelWidth(tabId, null);
        app.commitSftpPanelWidth(tabId);
    }

    /* ── Plugin side panel：跟 AI/SFTP 同一套拖拽骨架（per-tab 宽度存 plugin store）。 */
    function startPluginSideResize(e: MouseEvent) {
        const tabId = app.activePaneId();
        startPanelResize(e, {
            tabId,
            currentWidth: plugins.sideWidth(tabId),
            priority: "plugin",
            sign: resizeSign(pluginSidePos),
            minWidth: panelMinWidth,
            minMain: mainPanelMinWidth,
            otherPanelVisible: !layout.compact() && (aiVisible || sftpVisible),
            stillActive: () => pluginSideVisible && app.activePaneId() === tabId,
            setWidth: plugins.setSideWidth,
            commitWidth: () => {},
        });
    }

    function resetPluginSideWidth() {
        const tabId = app.activePaneId();
        panelFitPriorityByTab[tabId] = "plugin";
        plugins.setSideWidth(tabId, null);
    }

    /* Menu data — sections describe layout (header / scrollable list / footer),
       flat navItems is what the keyboard shortcut cycles through. */
    let navSections = $derived<{ header: NavItem[]; middle: NavItem[]; footer: NavItem[] }>({
        header: [
            {kind: "tab" as const, tab: {id: "home", type: "home", label: app.tabLabel(app.tabs().find((tab) => tab.id === "home")!)} },
            ...(app.capabilities().localPty ? [{kind: "new-tab" as const}] : []),
            {kind: "new-edit" as const},
            // Horizontal strip would burst sideways with N pinned profiles — collapse
            // them into one star button that pops a menu. Vertical sidebar keeps the list.
            ...(isHorizontal
                ? (pinnedProfiles.length > 0 ? [{kind: "pinned-menu" as const}] : [])
                : pinnedProfiles.map(p => ({kind: "pin" as const, profile: p}))),
        ],
        middle: app.workspaceTabs().map(t => ({kind: "tab" as const, tab: t})),
        footer: [
            ...(isHorizontal ? [] : [{
                kind: "sidebar-toggle" as const,
                expanded: sidebarFull,
                right: sbPos === "right",
            }]),
            ...(app.capabilities().windowPin ? [{kind: "pin-window" as const}] : []),
            {kind: "downloads" as const},
            {kind: "settings" as const},
        ],
    });
    let navItems = $derived<NavItem[]>([...navSections.header, ...navSections.middle, ...navSections.footer]);

    // Ctrl+Tab ripple: a row's width falls off with its distance from the
    // focused row. null when not cycling → MenuButton's CSS (:hover / .fill)
    // governs the width instead. See sidebar-ripple.ts.
    function rowWidth(item: NavItem): number | null {
        // Full-width rows keep their width while the focus ring tracks the cycle.
        if (!tabCycling || sidebarFull) return null;
        const key = navItemKey(item);
        const idx = navItems.findIndex(n => navItemKey(n) === key);
        return idx < 0 ? null : rippleWidth(Math.abs(idx - focusIdx));
    }

    function isFocusedItem(item: NavItem): boolean {
        const f = navItems[focusIdx];
        if (!f || f.kind !== item.kind) return false;
        if (f.kind === "tab" && item.kind === "tab") return f.tab.id === item.tab.id;
        if (f.kind === "pin" && item.kind === "pin") return f.profile.id === item.profile.id;
        return true;
    }

    function isActiveItem(item: NavItem): boolean {
        if (item.kind === "tab") return !app.settingsActive() && item.tab.id === app.activeWorkspaceId();
        if (item.kind === "sidebar-toggle") return item.expanded;
        if (item.kind === "settings") return app.settingsActive();
        // Downloads is a popover, not a route. "active" only tracks real
        // routes (home / settings). The open/closed state surfaces through
        // the badge instead of taking sidebar active highlight.
        return false;
    }

    function activateNavItem(item: NavItem, e?: MouseEvent) {
        if (item.kind === "new-tab") addLocalTab();
        else if (item.kind === "new-edit") addEditTab();
        else if (item.kind === "pin") connectPinned(item.profile);
        else if (item.kind === "pinned-menu") openPinnedMenu(e);
        else if (item.kind === "tab") selectTab(item.tab.id);
        else if (item.kind === "sidebar-toggle") {
            const useDrawer = drawerOpen || layout.compact();
            closeDrawer();
            if (!useDrawer) app.toggleSidebarExpanded();
            else if (!item.expanded) openDrawer();
        }
        else if (item.kind === "pin-window") { togglePin(); closeDrawer(); }
        else if (item.kind === "downloads") selectDownloads();
        else selectSettings();
    }

    function openPinnedMenu(e?: MouseEvent) {
        const target = e?.currentTarget as HTMLElement | undefined;
        if (target) {
            const r = target.getBoundingClientRect();
            // Anchor to the bottom-left of the button when bar is on top, otherwise above it.
            const aboveBar = sbPos === "bottom";
            pinnedMenu = { x: r.left, y: aboveBar ? r.top : r.bottom + 4 };
        } else {
            // Keyboard cycle path — no anchor element. Drop near top-left of viewport.
            pinnedMenu = { x: 16, y: 60 };
        }
    }

    function closePinnedMenu() { pinnedMenu = null; }

    function buildPinnedMenu(): CtxMenuItem[][] {
        if (pinnedProfiles.length === 0) return [[]];
        return [pinnedProfiles.map(p => ({
            label: p.name,
            onClick: () => connectPinned(p),
        }))];
    }

    function connectPinned(p: Profile) {
        app.connectSshProfile(p);
        closeDrawer();
    }

    let touchStartX = 0;
    let touchStartY = 0;

    function openDrawer() {
        drawerOpen = true;
    }

    function closeDrawer() {
        drawerOpen = false;
        focusIdx = -1;
        tabCycling = false;
    }

    function selectTab(id: string) {
        if (id === "home") app.setActiveTab(id);
        else app.setActiveWorkspace(id);
        closeDrawer();
    }

    function selectSettings() {
        app.openSettings();
        closeDrawer();
    }

    function selectDownloads() {
        // Popover: every click on the sidebar entry toggles open/closed.
        app.toggleDownloads();
        closeDrawer();
    }

    function addLocalTab() {
        if (!app.capabilities().localPty) return;
        const id = `local:${crypto.randomUUID()}`;
        app.addTab({id, type: "local", label: "Local"});
        closeDrawer();
    }

    function addEditTab() {
        const id = `edit:${crypto.randomUUID()}`;
        app.addTab({ id, type: "edit", label: "Edit" });
        closeDrawer();
    }

    /* ── Tab context menu ── */
    function openCtxMenu(e: MouseEvent, tab: Tab) {
        e.preventDefault();
        menuCtx = {x: e.clientX, y: e.clientY, tab};
        if (app.isTerminalTabType(tab.type)) {
            menuCtx.report = {capture: reportCaptureForEvent(e), ready: false};
            const reportMenu = menuCtx.report;
            // Another window may have renamed or selected a report. Keep the
            // clicked excerpt fixed while refreshing just the destination list.
            void incidentReports.refreshReports()
                .then(() => { reportMenu.ready = true; })
                .catch(error => toast.error(errMsg(error)));
        }
        if (tab.type === "serial") void loadSerialCapabilities();
    }

    async function loadSerialCapabilities() {
        await serial.load();
        const state = serial.state();
        if (state.kind === "error") {
            toast.error(t("serial.capabilities_failed", {error: errMsg(state.error)}));
        }
    }

    function openTabBarMenu(e: MouseEvent, tab: Tab) {
        e.preventDefault();
        e.stopPropagation();
        menuCtx = { x: e.clientX, y: e.clientY, tab, tabBar: true };
    }

    function buildTabBarMenu(tab: Tab): CtxMenuItem[][] {
        const closeItem = (scope: app.TabCloseScope, label: string): CtxMenuItem => ({
            label,
            shortcut: scope === "current" ? keymap.format("tab.close") : undefined,
            disabled: app.tabCloseTargets(tab.id, scope).length === 0,
            onClick: () => requestCloseTabs(app.tabCloseTargets(tab.id, scope)),
        });
        const tabActions: CtxMenuItem[] = [{
            label: t("tab.context.clone"),
            shortcut: tab.type === "home" ? undefined : keymap.format("tab.clone"),
            onClick: () => cloneTab(tab),
            disabled: tab.type === "home",
        }];
        if (canOpenTabInNewWindow(tab)) {
            tabActions.push({
                label: t("tab.context.open_new_window"),
                shortcut: keymap.format("tab.openNewWindow"),
                onClick: () => openInNewWindow(tab),
            });
        }
        return [
            [closeItem("current", t("tab.context.close")),
             closeItem("right", t("tab.context.close_right")),
             closeItem("left", t("tab.context.close_left")),
             closeItem("others", t("tab.context.close_others")),
             closeItem("all", t("tab.context.close_all"))],
            tabActions,
        ];
    }

    /** Detect 10-digit Unix seconds or 13-digit Unix ms timestamp. */
    function tryParseTimestamp(s: string): Date | null {
        const t = s.trim();
        if (/^\d{10}$/.test(t)) return new Date(parseInt(t, 10) * 1000);
        if (/^\d{13}$/.test(t)) return new Date(parseInt(t, 10));
        return null;
    }

    function formatUtc(d: Date): string {
        return d.toISOString().replace("T", " ").slice(0, 19) + "Z";
    }

    function closeCtxMenu() {
        menuCtx = null;
    }

    function cloneTab(tab: Tab) {
        const newId = `${tab.type}:${crypto.randomUUID()}`;
        app.addTab({
            id: newId,
            type: tab.type,
            label: tab.label,
            meta: tab.meta ? {...tab.meta} : undefined,
        });
    }

    function canOpenTabInNewWindow(tab: Tab): boolean {
        return app.capabilities().multiWindow && app.isTerminalTabType(tab.type) && tab.type !== "serial";
    }

    function canSplitTab(tab: Tab): boolean {
        return !layout.compact() && ((app.isTerminalTabType(tab.type) && tab.type !== "serial")
            || (tab.type === "home" && !!tab.paneOf));
    }
    type SplitSide = "left" | "right" | "top" | "bottom";

    async function splitCurrentPane(tab: Tab, side: SplitSide) {
        if (!canSplitTab(tab)) return;
        const opensHome = await app.loadSplitOpensHome();
        if (!canSplitTab(tab) || !app.tabs().some((candidate) => candidate.id === tab.id)) return;
        const workspaceId = tab.workspaceId ?? tab.id;
        if (!app.isTerminalWorkspace(workspaceId)) return;
        app.setActiveWorkspace(workspaceId);
        if (tab.paneOf) app.setActivePane(tab.id);

        const newId = `${opensHome ? "home" : tab.type}:${crypto.randomUUID()}`;
        const newTab: Tab = opensHome ? {
            id: newId,
            type: "home",
            label: "",
        } : {
            id: newId,
            type: tab.type,
            label: tab.label,
            meta: tab.meta ? {...tab.meta} : undefined,
        };
        try {
            const paneId = app.addPane(workspaceId, side, newTab);
            if (!paneId) throw new Error(t("toast.error.add"));
        } catch (error) {
            // Roll back only a failure to add the pane itself, not its connection.
            if (app.tabs().some((candidate) => candidate.id === newId)) app.closePane(newId);
            toast.error(errMsg(error));
        }
    }


    function reportMenuItem(tab: Tab, menu: ReportMenu): CtxMenuItem {
        const current = incidentReports.currentReport();
        const reports = incidentReports.reports();
        const disabled = !menu.ready || !menu.capture;
        function collect(target: string) {
            if (!menu.capture) return;
            menu.capture.releaseAutoSelection();
            const workspaceId = tab.workspaceId ?? tab.id;
            if (workspaceId !== app.activeWorkspaceId()) app.setActiveWorkspace(workspaceId);
            app.setActivePane(tab.id);
            app.terminalFocus(tab.id);
            void addToReport(menu.capture.excerpt, target);
        }
        return {
            label: current
                ? t("report.add", {name: incidentReports.reportLabel(current, reports)})
                : t("report.create_first"),
            shortcut: keymap.format("term.addToReport"),
            disabled,
            onClick: () => collect(current?.id ?? "new"),
            submenu: current ? [
                ...reports.filter(report => report.id !== current.id).map(report => ({
                    label: incidentReports.reportLabel(report, reports),
                    disabled,
                    onClick: () => collect(report.id),
                })),
                {label: t("report.create"), disabled, onClick: () => collect("new")},
            ] : undefined,
        };
    }

    function buildMenu(tab: Tab, report?: ReportMenu): CtxMenuItem[][] {
        // Serial and telnet are also text terminals — they get copy/paste/search/
        // snippets AND AI (the agent runs commands via manual-submit, no shell
        // sentinel). Serial does NOT get open-in-new-window: a serial port is
        // exclusive — a second window opening the same device would fail. Telnet
        // has no such exclusivity (each window is its own TCP connection).
        const isTextTerminal = app.isTerminalTabType(tab.type);
        const isSsh = tab.type === "ssh";
        const sections: CtxMenuItem[][] = [];

        // Copy / Paste (+ UTC if selection is a timestamp) / Add-to-Snippets.
        if (isTextTerminal) {
            const selection = app.terminalGetSelection(tab.id);
            const trimmed = selection?.trim() ?? "";
            // Parse the trimmed selection so timestamps with leading/trailing
            // whitespace still surface the UTC copy action.
            const ts = trimmed ? tryParseTimestamp(trimmed) : null;
            const copyPaste: CtxMenuItem[] = [
                {
                    label: t("tab.context.copy"),
                    disabled: !selection,
                    onClick: () => {
                        if (selection) void writeClipboard(selection).catch((error) => toast.error(errMsg(error)));
                    },
                },
                {
                    label: t("tab.context.paste"),
                    // Activate the target tab, then hand focus back to its
                    // terminal: the menu closing drops focus to <body>, and the
                    // activate-focus $effect in TerminalPane is a no-op when the
                    // tab was already active — so paste-into-current-tab would
                    // otherwise leave the user unable to type. terminalFocus runs
                    // after the async read, so it wins the focus back from <body>.
                    onClick: () => {
                        app.setActivePane(tab.id);
                        void app.terminalPaste(tab.id).finally(() => {
                            if (app.activePaneId() === tab.id && !app.settingsActive()) app.terminalFocus(tab.id);
                        });
                    },
                },
            ];
            if (ts) {
                const utc = formatUtc(ts);
                copyPaste.push({
                    label: `${t("tab.context.copy_utc")}: ${utc}`,
                    onClick: () => { void writeClipboard(utc).catch((error) => toast.error(errMsg(error))); },
                });
            }
            // Save the selected text as a command snippet: name = first 10
            // chars, command = the full selection. All-whitespace selections
            // are disabled — a 10-space-named snippet has no value.
            copyPaste.push({
                label: t("tab.context.add_to_snippets"),
                disabled: !trimmed,
                onClick: async () => {
                    if (!trimmed) return;
                    const name = Array.from(trimmed).slice(0, 10).join("");
                    try {
                        await app.updateSnippet({ name, command: trimmed });
                        toast.success(`${t("tab.context.add_to_snippets")}: ${name}`);
                    } catch (e) {
                        toast.error(`${t("toast.error.save")}: ${errMsg(e)}`);
                    }
                },
            });
            if (report) copyPaste.push(reportMenuItem(tab, report));
            sections.push(copyPaste);
        }

        if (isTextTerminal) {
            const items: CtxMenuItem[] = [
                {
                    label: t("tab.context.search"),
                    shortcut: keymap.format("term.search"),
                    onClick: () => { app.setActivePane(tab.id); app.requestSearch(tab.id); },
                },
                {
                    label: t("tab.context.snippets"),
                    shortcut: keymap.format("term.snippet"),
                    onClick: () => { app.setActivePane(tab.id); app.openSnippetPicker(tab.id); },
                },
            ];
            items.push({
                label: t("tab.context.sftp"),
                shortcut: keymap.format("term.sftp"),
                disabled: !isSsh,
                onClick: () => { app.setActivePane(tab.id); app.openSftp(); },
            });
            sections.push(items);
        }

        // Control lines require both an open session and native signal support.
        if (tab.type === "serial") {
            const sid = app.sessionIdForTab(tab.id);
            const capabilities = serial.capabilities();
            const state = serial.state();
            const disabled = !sid || !capabilities?.signals;
            const ctl = (cmd: string, extra: Record<string, unknown> = {}) => () =>
                void invoke(cmd, {sessionId: sid, ...extra}).catch((e) => toast.error(errMsg(e)));
            const status: CtxMenuItem[] = [];
            if (state.kind === "error") {
                status.push({label: t("serial.capabilities_retry"), onClick: () => void loadSerialCapabilities()});
            } else if (!capabilities) {
                status.push({label: t("serial.capabilities_loading"), disabled: true, onClick: () => {}});
            } else if (!capabilities.signals) {
                status.push({label: t("serial.signals_unsupported"), disabled: true, onClick: () => {}});
            }
            sections.push([
                {
                    label: t("serial.ctl"),
                    onClick: () => {},
                    submenu: [
                        ...status,
                        {label: t("serial.ctl.dtr_assert"), disabled, onClick: ctl("serial_set_dtr", {level: true})},
                        {label: t("serial.ctl.dtr_deassert"), disabled, onClick: ctl("serial_set_dtr", {level: false})},
                        {label: t("serial.ctl.rts_assert"), disabled, onClick: ctl("serial_set_rts", {level: true})},
                        {label: t("serial.ctl.rts_deassert"), disabled, onClick: ctl("serial_set_rts", {level: false})},
                        {label: t("serial.ctl.break"), disabled, onClick: ctl("serial_send_break")},
                    ],
                },
            ]);
        }

        // AI 排障入口：终端需要已经连上（有 sessionId）。
        if (app.isAiCapableTabType(tab.type)) {
            const sid = app.sessionIdForTab(tab.id);
            sections.push([
                {
                    label: t("tab.context.ai"),
                    shortcut: keymap.format("ai.toggle"),
                    disabled: !sid,
                    onClick: () => { app.setActivePane(tab.id); app.openAiPanel(tab.id); },
                },
            ]);
        }

        // Splitting is a frontend layout operation and does not require
        // native multi-window support. Serial ports remain exclusive.
        if (canSplitTab(tab)) {
            sections.push([
                {
                    label: t("tab.context.split"),
                    onClick: () => splitCurrentPane(tab, "right"),
                    submenu: [
                        {label: t("tab.context.split.top"), onClick: () => splitCurrentPane(tab, "top")},
                        {label: t("tab.context.split.bottom"), onClick: () => splitCurrentPane(tab, "bottom")},
                        {label: t("tab.context.split.left"), onClick: () => splitCurrentPane(tab, "left")},
                        {label: t("tab.context.split.right"), onClick: () => splitCurrentPane(tab, "right")},
                    ],
                },
            ]);
        }
        return sections;
    }
    function openPaneContextMenu(e: MouseEvent, tabId: string) {
        if (isTouchContextMenu(e)) return;
        const tab = app.tabs().find((candidate) => candidate.id === tabId);
        if (tab) openCtxMenu(e, tab);
    }

    function closeTerminalPane(tabId: string) {
        requestCloseTab(tabId);
    }

    function tabGroupColor(tab: Tab): string | null {
        if (tab.meta?.dynamicTargetId) return environmentColor(tab.meta.tagColor);
        if (tab.type !== "ssh") return null;
        const profileId = tab.meta?.profileId;
        if (!profileId) return null;
        const profile = profiles.find(p => p.id === profileId);
        if (!profile?.group_id) return null;
        const group = groups.find(g => g.id === profile.group_id);
        return group?.color ?? null;
    }

    /* ── Tab drag-and-drop reorder ── */
    function handleDragStart(e: DragEvent, tabId: string) {
        dragTabId = tabId;
        if (e.dataTransfer) e.dataTransfer.effectAllowed = "move";
    }

    function handleDragOver(e: DragEvent, tabId: string) {
        e.preventDefault();
        if (e.dataTransfer) e.dataTransfer.dropEffect = "move";
        dropTabId = tabId;
    }

    function handleDrop(e: DragEvent, tabId: string) {
        e.preventDefault();
        if (dragTabId && dragTabId !== tabId) {
            const workspaces = app.workspaceTabs();
            if (workspaces.some((tab) => tab.id === dragTabId) && workspaces.some((tab) => tab.id === tabId)) {
                const allTabs = app.tabs();
                const fromIdx = allTabs.findIndex(t => t.id === dragTabId);
                const toIdx = allTabs.findIndex(t => t.id === tabId);
                if (fromIdx >= 0 && toIdx >= 0) app.moveTab(fromIdx, toIdx);
            }
        }
        dragTabId = null;
        dropTabId = null;
    }

    function handleDragEnd(e: DragEvent) {
        const cancelled = e.dataTransfer?.dropEffect === "none";
        if (!cancelled && dragTabId && dropTabId && dragTabId !== dropTabId) {
            const workspaces = app.workspaceTabs();
            if (workspaces.some((tab) => tab.id === dragTabId) && workspaces.some((tab) => tab.id === dropTabId)) {
                const allTabs = app.tabs();
                const fromIdx = allTabs.findIndex(t => t.id === dragTabId);
                const toIdx = allTabs.findIndex(t => t.id === dropTabId);
                if (fromIdx >= 0 && toIdx >= 0) app.moveTab(fromIdx, toIdx);
            }
        }
        dragTabId = null;
        dropTabId = null;
    }

    function handleTouchStart(e: TouchEvent) {
        if (app.settingsFullscreen()) return;
        touchStartX = e.touches[0].clientX;
        touchStartY = e.touches[0].clientY;
    }

    function handleTouchEnd(e: TouchEvent) {
        if (app.settingsFullscreen() || sidebarExpanded) return;
        const dx = e.changedTouches[0].clientX - touchStartX;
        const dy = Math.abs(e.changedTouches[0].clientY - touchStartY);
        const nearEdge = sbPos === "left" ? touchStartX < 50 : touchStartX > window.innerWidth - 50;
        if (!drawerOpen && nearEdge && sidebarSign * dx > 60 && dy < Math.abs(dx)) openDrawer();
        if (drawerOpen && sidebarSign * dx < -60 && dy < Math.abs(dx)) closeDrawer();
    }

    function handleKeydown(e: KeyboardEvent) {
        if (e.defaultPrevented || app.settingsFullscreen()) return;
        if (e.key === "Escape") {
            // The Transfers popover has its own Esc handler. When it's open,
            // a single Esc should only close the topmost overlay (the popover),
            // not also collapse SFTP/drawer underneath it.
            if (app.downloadsActive()) return;
            if (app.sftpOpen()) { app.closeSftp(); e.preventDefault(); }
            // Only swallow Esc when a plugin region is actually showing —
            // the open flags alone would eat the key on tabs where the panel
            // is invisible (no session / settings) and starve the drawer close.
            else if (pluginSideVisible || pluginStripVisible) {
                plugins.closeSide(app.activePaneId());
                plugins.closeStrip(app.activePaneId());
                e.preventDefault();
            }
            else if (drawerOpen) { closeDrawer(); e.preventDefault(); }
        }
    }
</script>

<svelte:window onkeydown={handleKeydown} onfocus={persistSessionSnapshot}/>

{#if app.snippetPickerOpen()}
    <SnippetPicker />
{/if}

{#if menuCtx}
    <TabContextMenu
        x={menuCtx.x}
        y={menuCtx.y}
        sections={menuCtx.tabBar ? buildTabBarMenu(menuCtx.tab) : buildMenu(menuCtx.tab, menuCtx.report)}
        onClose={closeCtxMenu}
    />
{/if}

{#if pinnedMenu}
    <TabContextMenu
        x={pinnedMenu.x}
        y={pinnedMenu.y}
        sections={buildPinnedMenu()}
        onClose={closePinnedMenu}
    />
{/if}

<div
    class="shell"
    bind:this={shellEl}
    style:max-height={compactShellMaxHeight === undefined ? undefined : `${compactShellMaxHeight}px`}
    class:settings-fullscreen={app.settingsFullscreen()}
    class:sb-left={sbPos === "left"}
    class:sb-right={sbPos === "right"}
    class:sb-top={sbPos === "top"}
    class:sb-bottom={sbPos === "bottom"}
    class:sb-expanded={sidebarExpanded}
    style:--sb-width={sidebarExpanded ? `${sidebarWidth}px` : undefined}
    ontouchstart={handleTouchStart}
    ontouchend={handleTouchEnd}
    role="presentation"
>

    {#if drawerOpen}
        <div class="backdrop" onclick={closeDrawer} role="presentation"></div>
    {/if}

    <!-- The rail reserves layout space. Only transient rows and the touch drawer overlay content. -->
    {#if !app.settingsFullscreen()}
    {#if sbPos === "left" || sbPos === "right"}
    <div class="sidebar-rail">
    <nav
        class="sidebar" class:open={drawerOpen} class:right={sbPos === "right"}
        style:width={drawerOpen ? `${sidebarWidth}px` : undefined}
    >
        <div class="sidebar-inner">
            <div class="sidebar-header">
                {#each navSections.header as item (navItemKey(item))}
                    <MenuButton
                        {item}
                        width={rowWidth(item)}
                        fill={sidebarFull}
                        active={isActiveItem(item)}
                        focused={isFocusedItem(item)}
                        pinnedState={pinned}
                        onActivate={(e) => activateNavItem(item, e)}
                    />
                {/each}
            </div>

            <div class="sidebar-list">
                {#each navSections.middle as item (navItemKey(item))}
                    {@const tab = item.kind === "tab" ? item.tab : null}
                    <MenuButton
                        {item}
                        width={rowWidth(item)}
                        fill={sidebarFull}
                        active={isActiveItem(item)}
                        focused={isFocusedItem(item)}
                        dragOver={tab !== null && dropTabId === tab.id && dragTabId !== tab.id}
                        groupColor={tab ? tabGroupColor(tab) : null}
                        showClose={tab !== null}
                        onActivate={(e) => activateNavItem(item, e)}
                        onContextMenu={tab ? (e) => openTabBarMenu(e, tab) : undefined}
                        onClose={tab ? () => requestCloseTab(tab.id) : undefined}
                        onDragStart={tab ? (e) => handleDragStart(e, tab.id) : undefined}
                        onDragOver={tab ? (e) => handleDragOver(e, tab.id) : undefined}
                        onDrop={tab ? (e) => handleDrop(e, tab.id) : undefined}
                        onDragEnd={tab ? handleDragEnd : undefined}
                    />
                {/each}
            </div>

            <div class="sidebar-footer">
                {#each navSections.footer as item (navItemKey(item))}
                    <MenuButton
                        {item}
                        width={rowWidth(item)}
                        fill={sidebarFull}
                        active={isActiveItem(item)}
                        focused={isFocusedItem(item)}
                        pinnedState={pinned}
                        badge={item.kind === "downloads" ? xferBadge : null}
                        redDot={item.kind === "settings" && (updates.hasUpdate() || syncStatus.anyVersionDifference())}
                        onActivate={(e) => activateNavItem(item, e)}
                    />
                {/each}
            </div>
        </div>
        {#if sidebarFull}
            {@render resizeHandle(sbPos, startSidebarResize, () => app.setSidebarWidth(sidebarMode, null), {
                tabindex: 0,
                "aria-label": t("sidebar.resize"),
                "aria-valuemin": sidebarMin,
                "aria-valuemax": sidebarMax,
                "aria-valuenow": sidebarWidth,
                "aria-valuetext": `${sidebarWidth}px`,
                ontouchend: (e) => e.stopPropagation(),
                onkeydown: resizeSidebarWithKeyboard,
            })}
        {/if}
    </nav>
    </div>
    {:else}
        <StripBar
            sections={[navSections.header, navSections.middle, navSections.footer]}
            position={sbPos}
            pinned={pinned}
            dragTabId={dragTabId}
            dropTabId={dropTabId}
            xferBadge={xferBadge}
            settingsRedDot={updates.hasUpdate() || syncStatus.anyVersionDifference()}
            isActiveItem={isActiveItem}
            isFocusedItem={isFocusedItem}
            groupColorOf={tabGroupColor}
            onActivate={activateNavItem}
            onContextMenu={openTabBarMenu}
            onClose={(id) => requestCloseTab(id)}
            onDragStart={handleDragStart}
            onDragOver={handleDragOver}
            onDrop={handleDrop}
            onDragEnd={handleDragEnd}
        />
    {/if}
    {/if}

    {#snippet sideAside(kind: PanelKind, side: "left" | "right")}
        {#if kind === "sftp"}
            <!-- 任何 tab 开了 SFTP 就把 aside 挂上（保留所有 tab 的 SftpBrowser 实例 → 切回时 cwd 不丢）。
                 active tab 没开 / 进入 settings 时整块 aside 走 .hidden 收掉视觉宽度，但 DOM 留着。 -->
            {#if resourcePanesAllowed && sftpTabs.length > 0}
                <SidePanel
                    {side}
                    width={fittedPanelWidths.sftp}
                    hidden={!sftpVisible}
                    stackOnCompact
                    onResizeStart={startSftpResize}
                    onResetWidth={resetSftpWidth}
                    panes={sftpTabs.map((tab) => ({
                        id: tab.id,
                        visible: tab.id === app.activePaneId() && sftpVisible,
                    }))}
                >
                    {#snippet pane(p)}
                        {@const sessionId = app.sessionIdForTab(p.id)}
                        {#if sessionId}
                            {#key sessionId}
                                <SftpBrowser meta={{sessionId}}/>
                            {/key}
                        {:else}
                            <p>{t(app.terminalConnectionStatus(p.id) === "connecting" ? "common.connecting" : "common.disconnected")}</p>
                        {/if}
                    {/snippet}
                </SidePanel>
            {/if}
        {:else if kind === "plugin"}
            {#if resourcePanesAllowed && pluginHostOk && pluginSidePlugins.length > 0 && pluginSideTabs.length > 0}
                <PluginSide
                    {side}
                    width={pluginSideFitted.plugin}
                    hidden={!pluginSideVisible}
                    plugins={pluginSidePlugins}
                    tabs={pluginSideTabs}
                    activeTabId={app.activePaneId()}
                    onResizeStart={startPluginSideResize}
                    onResetWidth={resetPluginSideWidth}
                    onClose={() => plugins.closeSide(app.activePaneId())}
                />
            {/if}
        {:else if kind === "ai"}
            <!-- 任何 tab 开了 AI 就保留对应 ChatPanel；只有当前 tab 的 pane 可见。
                 不能用 {#if aiVisible} 包住 aside，否则切到没开 AI 的 tab 会销毁旧实例。 -->
            {#if resourcePanesAllowed && aiTabs.length > 0}
                <SidePanel
                    {side}
                    width={fittedPanelWidths.ai}
                    hidden={!aiVisible}
                    bordered={false}
                    stackOnCompact
                    onResizeStart={startAiResize}
                    onResetWidth={resetAiWidth}
                    panes={aiTabs.map((tab) => ({
                        id: tab.id,
                        visible: aiVisible && tab.id === aiTabId,
                    }))}
                >
                    {#snippet pane(p)}
                        {@const tab = aiTabs.find((entry) => entry.id === p.id)}
                        {#if tab}
                            {#await loadChatPanel() then { default: ChatPanel }}
                                <ChatPanel
                                    tabId={tab.id}
                                    targetKind={app.aiTargetKind(tab.type as app.AiCapableTabType)}
                                    targetId={app.sessionIdForTab(tab.id) ?? null}
                                    active={aiVisible && tab.id === aiTabId}
                                />
                            {:catch error}
                                <div>{t("pane.load_failed", { error: errMsg(error) })}</div>
                            {/await}
                        {/if}
                    {/snippet}
                </SidePanel>
            {/if}
        {/if}
    {/snippet}

    <div
        class="content"
        bind:this={contentEl}
        class:ai-on={aiVisible}
        class:sftp-on={sftpVisible}
    >
        <!-- 左右栈由 sideStacks(aiPos, pluginSidePos) 决定：SFTP 永远在 AI 对侧，
             插件侧栏贴终端（所选侧最内层）。DOM 顺序 = 视觉顺序，不再用 row-reverse。 -->
        {#each sideStacks(aiPos, pluginSidePos).left as kind (kind)}
            {@render sideAside(kind, "left")}
        {/each}
        <div class="main-area">
            {#if startupError}
                <div class="startup-error" role="alert">
                    <span>{t("session.reconcile_failed")}: {startupError}</span>
                    <button class="btn" onclick={initializeResources} disabled={startupRunning}>
                        {t("common.retry")}
                    </button>
                </div>
            {/if}
            <!-- 插件横条区：终端上/下边缘，per-tab keep-alive，无匹配插件不占位 -->
            {#if resourcePanesAllowed && pluginHostOk && pluginStripPlugins.length > 0 && pluginStripTabs.length > 0 && pluginStripPos === "top"}
                <PluginStrip
                    position="top"
                    hidden={!pluginStripVisible}
                    plugins={pluginStripPlugins}
                    tabs={pluginStripTabs}
                    activeTabId={app.activePaneId()}
                    onClose={() => plugins.closeStrip(app.activePaneId())}
                />
            {/if}
            <div class="terminal-region">
                {#each terminalWorkspaceTabs as workspace (workspace.id)}
                    {@const layout = app.layoutForWorkspace(workspace.id)}
                    <div
                        class="pane terminal-layout-pane"
                        inert={app.settingsActive() || workspace.id !== app.activeWorkspaceId()}
                        class:visible={!app.settingsActive() && workspace.id === app.activeWorkspaceId() && resourcePanesAllowed && !!layout}
                        role="presentation"
                    >
                        {#if resourcePanesAllowed && layout}
                            <BackScope active={!app.settingsActive() && workspace.id === app.activeWorkspaceId()}>
                                <TerminalSplitLayout
                                    {layout}
                                    activePaneId={workspace.id === app.activeWorkspaceId() ? app.activePaneId() : workspace.id}
                                    onActivate={(tabId) => {
                                        // A click bubbling from Home may have just opened settings.
                                        if (!app.settingsActive() && workspace.id === app.activeWorkspaceId()) app.setActivePane(tabId);
                                    }}
                                    onResize={(path, ratio) => app.resizeLayoutPath(workspace.id, path, ratio)}
                                    onClose={closeTerminalPane}
                                    onContextMenu={openPaneContextMenu}
                                />
                            </BackScope>
                        {/if}
                    </div>
                {/each}

                {#each editTabs as tab (tab.id)}
                    <div
                        class="pane"
                        class:visible={!app.settingsActive() && tab.id === app.activeWorkspaceId()}
                        role="presentation"
                    >
                        <BackScope active={!app.settingsActive() && tab.id === app.activeWorkspaceId()}>
                            {#await loadEditPane() then { default: EditPane }}
                                <EditPane tabId={tab.id} active={tab.id === app.activeWorkspaceId() && !app.settingsActive()} />
                            {:catch error}
                                <div>{t("pane.load_failed", { error: errMsg(error) })}</div>
                            {/await}
                        </BackScope>
                    </div>
                {/each}

                {#each forwardTabs as tab (tab.id)}
                    <div
                        class="pane"
                        class:visible={!app.settingsActive() && tab.id === app.activeWorkspaceId() && resourcePanesAllowed}
                        role="presentation"
                    >
                        {#if resourcePanesAllowed}
                            <BackScope active={!app.settingsActive() && tab.id === app.activeWorkspaceId()}>
                                <ForwardPane tabId={tab.id} meta={tab.meta ?? {}}/>
                            </BackScope>
                        {/if}
                    </div>
                {/each}

                {#if app.settingsActive()}
                    <div class="pane visible">
                        <SettingsLayout/>
                    </div>
                {:else if activeRouteTab?.type === "home"}
                    <div class="pane visible" role="presentation">
                        <HomeScreen/>
                    </div>
                {/if}
            </div>
            {#if resourcePanesAllowed && pluginHostOk && pluginStripPlugins.length > 0 && pluginStripTabs.length > 0 && pluginStripPos === "bottom"}
                <PluginStrip
                    position="bottom"
                    hidden={!pluginStripVisible}
                    plugins={pluginStripPlugins}
                    tabs={pluginStripTabs}
                    activeTabId={app.activePaneId()}
                    onClose={() => plugins.closeStrip(app.activePaneId())}
                />
            {/if}
        </div>
        {#each sideStacks(aiPos, pluginSidePos).right as kind (kind)}
            {@render sideAside(kind, "right")}
        {/each}
    </div>

    <!-- Popover lives inside .shell so it inherits the --sb-* layout vars that
         drive its edge offsets. position:fixed still anchors to the viewport
         because .shell does not create a fixed-positioning containing block. -->
    {#if app.downloadsActive()}
        <DownloadsScreen/>
    {/if}

    <!-- 关闭 tab 二次确认。Tauri webview 不支持原生 confirm()，沿用 ChatPanel/AiSettings
         同款自定义 modal。只有开启「关闭标签页前确认」后 关闭请求才会挂起 closingTabs。 -->
    {#if closingTabs.length}
        <Modal onClose={() => (closingTabs = [])} class="stack"
               aria-labelledby="close-tab-title" aria-describedby="close-tab-body">
            <h3 id="close-tab-title" class="dialog-title">{t("tab.close_confirm_title")}</h3>
            <div id="close-tab-body" class="dialog-body">{closingTabs.length === 1 ? t("tab.close_confirm_body", { label: app.tabLabel(closingTabs[0]) }) : t("tab.close_many_confirm_body", { count: closingTabs.length })}</div>
            <div class="modal-actions">
                <button class="btn btn-sm" onclick={() => (closingTabs = [])}>{t("common.cancel")}</button>
                <button class="btn btn-sm btn-primary" onclick={confirmCloseTab}>{t("tab.context.close")}</button>
            </div>
        </Modal>
    {/if}
</div>

<style>
    /* Flow layout: the bar (sidebar rail / stripbar) and .content are flex
       items, so the bar occupies real space and content takes the rest. No
       fixed positioning, no margin reservation — content can never slide
       under the bar (the old position:fixed + margin-top hack let a stray
       document scroll tuck the terminal top behind a viewport-pinned bar). */
    .shell {
        height: 100%;
        position: relative;
        display: flex;
        /* Keep the rail and the Transfers popover's edge offsets in sync. */
        --sb-width: 40px;
        --sb-left: 0px;
        --sb-right: 0px;
        --sb-top: 0px;
        --sb-bottom: 0px;
    }
    .shell.sb-left   { flex-direction: row;            --sb-left:   var(--sb-width); }
    .shell.sb-right  { flex-direction: row-reverse;    --sb-right:  var(--sb-width); }
    .shell.sb-top    { flex-direction: column;         --sb-top:    44px; }
    .shell.sb-bottom { flex-direction: column-reverse; --sb-bottom: 44px; }
    .shell.settings-fullscreen {
        --sb-left: 0px;
        --sb-right: 0px;
        --sb-top: 0px;
        --sb-bottom: 0px;
    }

    /* ── Sidebar: rail + transparent overlay ── */
    .sidebar-rail {
        flex: 0 0 var(--sb-width);
        position: relative;
        z-index: 200;
        background: var(--bg);
    }

    /* The overlay leaves room for the touch drawer and hovering rows.
       Gaps beside collapsed rows pass clicks through to the terminal. */
    .sidebar {
        position: absolute;
        left: 0;
        top: 0;
        width: 260px;
        height: 100%;
        overflow: hidden;
        pointer-events: none;
    }

    .sb-expanded .sidebar { width: 100%; }
    .sb-expanded .sidebar, .sidebar.open { overflow: visible; pointer-events: auto; }
    .sidebar.right { left: auto; right: 0; }

    /* Right sidebar: rows hug the right edge and grow leftward. */
    .sidebar.right .sidebar-header,
    .sidebar.right .sidebar-list,
    .sidebar.right .sidebar-footer { align-items: flex-end; }

    /* Touch drawer (mobile / touch swipe sets drawerOpen): the overlay turns
       into a solid, interactive panel; rows fill it via MenuButton's .fill. */
    .sidebar.open {
        background: var(--bg);
        box-shadow: var(--raised);
    }


    .sidebar-inner {
        width: 100%;
        height: 100%;
        display: flex;
        flex-direction: column;
        padding: 6px 0;            /* no horizontal pad: rows sit flush to the rail */
        gap: 2px;
    }

    /* Long favorites lists must yield space to the footer and a session row. */
    .sidebar-header,
    .sidebar-list {
        overflow-y: auto;
        /* Scrolls via wheel/drag, but the bar is hidden — the overlay is 260px
           wide and transparent, so a visible bar would float over the terminal.
           Same treatment as StripBar's horizontal overflow. */
        scrollbar-width: none;
        -ms-overflow-style: none;
        display: flex;
        flex-direction: column;
        gap: 2px;
    }
    .sidebar-header::-webkit-scrollbar,
    .sidebar-list::-webkit-scrollbar { display: none; }

    .sidebar-list {
        padding-top: 2px;
        flex: 1;
    }
    .sidebar-list:not(:empty) { min-height: 32px; }

    .sidebar-footer {
        padding-top: 6px;
        margin-top: 2px;
        display: flex;
        flex-direction: column;
        gap: 2px;
    }

    /* Keep separators inside the rail unless the touch drawer is open. */
    .sidebar-list,
    .sidebar-footer {
        background: linear-gradient(var(--divider), var(--divider)) no-repeat top left / var(--sb-width) 1px;
    }
    .sidebar.right .sidebar-list,
    .sidebar.right .sidebar-footer { background-position: top right; }

    /* Touch drawer: rows fill the panel, so separators span it full-width too. */
    .sidebar.open .sidebar-list,
    .sidebar.open .sidebar-footer { background-size: 100% 1px; }

    /* ── Backdrop ── */
    .backdrop {
        position: fixed;
        inset: 0;
        background: var(--overlay-soft);
        z-index: 100;
    }

    /* ── Content = 剩余空间（让位 sidebar 后），内部分成 main-area + ai-side flex 横排 ── */
    .content {
        position: relative;
        display: flex;
        flex-direction: row;
        flex: 1;
        min-width: 0;
        min-height: 0;
    }
    /* Rail/content divider. Lives on .content (not the overlay) so a collapsed
       row never paints over it; an expanded row floats above it, as intended. */
    .shell.sb-left  .content { border-left: 1px solid var(--divider); }
    .shell.sb-right .content { border-right: 1px solid var(--divider); }
    .shell.settings-fullscreen .content { border: 0; }

    /* Terminal panes remain mounted inside .terminal-region; plugin strips
       stay on its top/bottom edges. Both axes must be allowed to shrink. */
    .startup-error {
        display: flex;
        align-items: center;
        gap: 12px;
        padding: 12px;
        flex-wrap: wrap;
        overflow-wrap: anywhere;
        color: var(--text);
        background: var(--bg);
        border-bottom: 1px solid var(--divider);
    }
    .main-area {
        display: flex;
        flex-direction: column;
        flex: 1 1 auto;
        position: relative;
        min-width: 0;
        min-height: 0;
        overflow: hidden;
    }
    .terminal-region {
        position: relative;
        flex: 1 1 auto;
        min-width: 0;
        min-height: 0;
    }

    /* AI/SFTP take the first row; the terminal and optional plugin side panel
       share the second. CSS placement keeps terminal instances mounted. */
    @media (max-width: 639px) {
        .content {
            display: grid;
            grid-template-columns: auto minmax(0, 1fr) auto;
            grid-template-rows: minmax(0, 1fr);
        }
        .content.ai-on, .content.sftp-on {
            grid-template-rows: repeat(2, minmax(0, 1fr));
        }
        .main-area {
            grid-column: 2;
            grid-row: -2 / -1;
        }
    }

    .pane {
        position: absolute;
        inset: 0;
        display: none;
        min-width: 0;
        min-height: 0;
        overflow: hidden;
    }

    .pane.visible {
        display: flex;
        flex-direction: column;
    }

    /* 关闭 tab 二次确认弹窗 —— 外壳（scrim + 卡片）由 Modal.svelte 统一提供，
       标题/正文排版用全局 .dialog-title/.dialog-body。 */
</style>
