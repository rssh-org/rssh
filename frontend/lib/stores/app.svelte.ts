import { invoke } from "@tauri-apps/api/core";
import * as ai from "../ai/store.svelte.ts";
import type { AiTargetKind } from "../ai/types.ts";
import * as pluginStore from "../plugins/store.svelte.ts";
import { errMsg, t } from "../i18n/index.svelte.ts";
import { capabilities } from "./runtime.svelte.ts";
import * as layout from "./layout.svelte.ts";
import type {
  CommandBlockRedactionRule as RedactionRule,
  CommandBlockRedactionSettings as RedactionSettings,
} from "../terminal/command-block-redaction.ts";
import type { CommandBlockSplitMode } from "../terminal/command-blocks.ts";
import type { Snippet } from "../terminal/snippet-parameters.ts";
import {
  COMMAND_BLOCK_MAX_LINES_DEFAULT,
  normalizeCommandBlockMaxLines,
} from "../terminal/limits.ts";
import type { ViewportSnapshot } from "../terminal/viewport-snapshot.ts";
import { toast } from "./toast.svelte.ts";
import type { AwsAuthCommit } from "./aws-auth.svelte.ts";
import type { DiscoveryTag } from "./discovery.svelte.ts";

export type { CommandBlockSplitMode } from "../terminal/command-blocks.ts";
import { addSplit, collectLeafIds, leaf, normalizeRatio, removeLeaf, replaceLeaf } from "../terminal/layout.ts";
import type { SplitDirection, TerminalLayout } from "../terminal/layout.ts";
import { createSidePanelState } from "./panel-state.svelte.ts";

/* ═══════════════════════════════════════════════════════
   Platform
   ═══════════════════════════════════════════════════════ */
export { capabilities };

/* ═══════════════════════════════════════════════════════
   Types
   ═══════════════════════════════════════════════════════ */
export type TabType = "home" | "ssh" | "local" | "serial" | "telnet" | "docker_exec" | "kubectl_exec" | "aws_ssm" | "aws_native" | "forward" | "edit";
/** Tab types that render a TerminalPane (byte-stream terminals). */
export type TerminalTabType = Exclude<TabType, "home" | "forward" | "edit">;
export type TerminalConnectionStatus = "connecting" | "connected" | "disconnected";
export function isTerminalTabType(type: TabType): type is TerminalTabType {
  return type === "ssh" || type === "local" || type === "serial" || type === "telnet"
    || type === "docker_exec" || type === "kubectl_exec" || type === "aws_ssm" || type === "aws_native";
}
export type AiCapableTabType = TerminalTabType;
export function isAiCapableTabType(type: TabType): type is AiCapableTabType {
  return isTerminalTabType(type);
}
/** Connector tabs use their existing PTY, including the remote shell. */
export function aiTargetKind(type: AiCapableTabType): AiTargetKind {
  if (type === "aws_native") return "ssm";
  return type === "docker_exec" || type === "kubectl_exec" || type === "aws_ssm" ? "local" : type;
}
export interface Tab {
  id: string;
  type: TabType;
  label: string;
  meta?: Record<string, string>;
  workspaceId?: string;
  paneOf?: string;
}

/** Settings sub-pages (rendered inside the settings tab) */
export type SettingsPage =
  | "menu"
  | "connections"
  | "connection-edit"
  | "credentials"
  | "credential-edit"
  | "dynamic-discovery"
  | "tags"
  | "snippets"
  | "highlights"
  | "sync"
  | "recording-settings"
  | "incident-reports"
  | "playback"
  | "shell-settings"
  | "command-blocks"
  | "groups"
  | "group-edit"
  | "cli"
  | "shortcuts"
  | "appearance"
  | "ai"
  | "plugins"
  | "about";

export interface Group {
  id: string; name: string; color: string; sort_order: number;
  terminal_waves_enabled: boolean;
}
export type ConnectionKind = "ssh" | "forward" | "serial" | "telnet";
export type ConnectionEditorIntent =
  | { mode: "create"; kind: ConnectionKind; sourceId: null }
  | { mode: "edit" | "copy"; kind: ConnectionKind; sourceId: string };
export interface SshAlgorithms {
  kex: string[];
  key: string[];
  cipher: string[];
  mac: string[];
  compression: string[];
}
export interface SshAlgorithmCatalog {
  defaults: SshAlgorithms;
  supported: SshAlgorithms;
}
export type SshRoute =
  | { kind: "direct" }
  | { kind: "bastion"; profile_id: string }
  | { kind: "socks5" | "http"; host: string; port: number };
export interface Profile {
  id: string; name: string; host: string; port: number;
  credential_id: string; route: SshRoute; init_command: string | null;
  terminal_encoding: "utf-8" | "gbk";
  group_id: string | null;
  algorithms: SshAlgorithms;
}
export interface Credential {
  id: string; name: string; username: string;
  type: string; secret: string | null; save_to_remote: boolean;
  passphrase: string | null;
}
export interface ForwardRule {
  type: "local" | "remote" | "dynamic";
  local_port: number; remote_host: string; remote_port: number;
}
export interface Forward {
  id: string; name: string; profile_id: string;
  group_id: string | null;
  rules: ForwardRule[];
}
export interface SerialProfile {
  id: string; name: string; port: string;
  baud_rate: number; data_bits: number; parity: string;
  stop_bits: number; flow_control: string;
  // Tabby-style extras (xany is a wire flag; the rest are terminal-layer)
  xany: boolean;
  input_newline: string; output_newline: string;
  local_echo: boolean; backspace: string; slow_send: boolean;
  input_mode: string; output_mode: string; login_script: string;
  group_id: string | null;
}
export interface TelnetProfile {
  id: string; name: string; host: string; port: number;
  // Line-discipline knobs shared with serial (no UART-isms: no baud/hex/slow_send)
  input_newline: string; output_newline: string;
  /** Explicit Telnet echo policy. Missing on legacy sync payloads. */
  echo_mode?: "auto" | "on" | "off";
  local_echo: boolean; backspace: string; login_script: string;
  save_script_to_remote?: boolean;
  group_id: string | null;
}
export type DynamicPlatform = "docker" | "k8s" | "aws_ssm" | "aws_native";
export interface AwsSsmSshOptions {
  credential_id: string;
  document_name: string;
  port_number?: number | null;
}
export type ConnectorSpec =
  | { type: "docker_exec"; context: string; container_id: string; container_name: string; shell: string }
  | { type: "kubectl_exec"; context: string; namespace: string; pod: string; container: string | null; shell: string }
  | { type: "aws_ssm"; profile: string; region: string; instance_id: string; account_id: string }
  | { type: "aws_native"; source_id: string; region: string; instance_id: string; account_id: string; ssh?: AwsSsmSshOptions | null };
export type DynamicDiscoverySource =
  | { id: string; name: string; enabled: boolean; platform: "docker"; context: string; shell: string }
  | { id: string; name: string; enabled: boolean; platform: "k8s"; context: string; namespace: string | null; shell: string }
  | { id: string; name: string; enabled: boolean; platform: "aws_ssm"; profile: string; region: string; only_ssm_available: boolean }
  | { id: string; name: string; enabled: boolean; platform: "aws_native"; region: string; only_ssm_available: boolean };
export interface DynamicDiscoveryContext {
  platform: DynamicPlatform;
  name: string;
  current: boolean;
}
export interface DynamicDiscoveryToolStatus {
  platform: DynamicPlatform;
  available: boolean;
  version: string | null;
  error: string | null;
}
export interface DynamicDiscoveredTarget {
  id: string;
  source_id: string;
  source_name: string;
  platform: DynamicPlatform;
  name: string;
  sub: string;
  status?: string;
  private_ip?: string;
  public_ip?: string;
  image?: string;
  connector_spec: ConnectorSpec;
}
export interface DynamicDiscoveryError {
  source_id: string;
  source_name: string;
  platform: DynamicPlatform;
  message: string;
}
export interface DynamicDiscoverySnapshot {
  targets: DynamicDiscoveredTarget[];
  errors: DynamicDiscoveryError[];
}
export type { Snippet } from "../terminal/snippet-parameters.ts";
export interface HighlightRule { keyword: string; name: string; color: string; enabled: boolean; is_regex: boolean; is_case_sensitive: boolean; }
export interface RemoteEntry {
    name: string;
    is_dir: boolean;
    is_symlink: boolean;
    size: number;
    /** unix epoch seconds; 0 means server didn't provide mtime */
    mtime: number;
}

/* ═══════════════════════════════════════════════════════
   Reactive state
   ═══════════════════════════════════════════════════════ */
let _tabs = $state<Tab[]>([{ id: "home", type: "home", label: "" }]);
let _activeTabId = $state("home");
let _activeWorkspaceId = $state("home");
let _activePaneId = $state("home");
let _focusedPaneByWorkspace = $state<Record<string, string>>({});
let _layoutByWorkspace = $state<Record<string, TerminalLayout | null>>({});
let _terminalConnectionStatusByTab = $state<Record<string, TerminalConnectionStatus>>({});
let _settingsActive = $state(false);
let _settingsPage = $state<SettingsPage>("menu");
let _editingId = $state<string | null>(null);
let _connectionEditorIntent = $state<ConnectionEditorIntent>({ mode: "create", kind: "ssh", sourceId: null });

/* SFTP per-tab：每个 ssh tab 独立 open/close（local PTY 没远端 fs，openSftp gate 掉）。
   SFTP 共用对应 tab 的 SSH 连接；切 tab 不影响其他 tab 已打开的 SFTP；
   新开 tab 不自动开 SFTP——每个 tab 手动开。
   (老的全局 _sftpOpen 已废，那是 fullscreen overlay 时代的产物。) */
const sftpPanelWidthKey = "sftp-panel-width";
const sftpPanelMinWidth = 280;
/* SFTP per-tab panel state — the shared side-panel skeleton (open flags +
   widths + persisted committed default). Opening stays ssh-gated (openSftp). */
const sftpPanel = createSidePanelState({
  minWidth: sftpPanelMinWidth,
  storageKey: sftpPanelWidthKey,
});
/* Transfers popover: an overlay, no longer a sibling route of Settings.
   State is independent — switching tabs / opening Settings does not close it;
   the user must dismiss explicitly (X / click outside / Esc / re-click entry).
   The variable name keeps `_downloadsActive` because the sidebar entry id is
   still "downloads" — renaming buys little. */
let _downloadsActive = $state(false);
/**
 * Read a JSON-encoded array of strings from localStorage. Returns [] on any
 * failure (key missing, value not JSON, value not an array). Module-load
 * code path — a raw `JSON.parse` would throw and white-screen the app on
 * any corruption (extension wrote garbage, user fiddled in DevTools).
 */
function loadStringArray(key: string): string[] {
    try {
        return parseStringArray(localStorage.getItem(key));
    } catch {
        return [];
    }
}

function parseStringArray(raw: string | null): string[] {
    if (raw === null) return [];
    try {
        const parsed = JSON.parse(raw);
        return Array.isArray(parsed) ? parsed.filter((v) => typeof v === "string") : [];
    } catch {
        return [];
    }
}

/**
 * Best-effort localStorage write. Symmetric with `loadStringArray` on the
 * read side. Swallows QuotaExceededError (Safari private mode caps), SecurityError
 * (enterprise GPO disables storage), and any other DOMException. The state in
 * memory is already updated by the caller — failing to persist degrades to
 * "preference resets on next reload", not "UI throws and Promise chain breaks".
 *
 * Use for preference-style writes where a lost setting is annoying but not
 * destructive. NOT for anything where losing the write means losing data.
 */
function safeSetItem(key: string, value: string) {
    try {
        localStorage.setItem(key, value);
    } catch (e) {
        // One warn per failure is enough; don't spam if quota stays exceeded.
        console.warn(`[app] localStorage setItem(${key}) failed:`, e);
    }
}

function safeRemoveItem(key: string) {
    try {
        localStorage.removeItem(key);
    } catch (e) {
        console.warn(`[app] localStorage removeItem(${key}) failed:`, e);
    }
}

const RECENT_HOME_ITEMS_KEY = "home.recent_items.v1";
const MAX_RECENT_HOME_ITEMS = 256;

function normalizeRecentHomeItemIds(ids: string[]): string[] {
  const seen = new Set<string>();
  const normalized: string[] = [];
  for (const id of ids) {
    if (!id || seen.has(id)) continue;
    seen.add(id);
    normalized.push(id);
    if (normalized.length === MAX_RECENT_HOME_ITEMS) break;
  }
  return normalized;
}

let _pinnedProfileIds = $state<string[]>(loadStringArray("pinned_profiles"));
let _recentHomeItemIds = $state<string[]>(
  normalizeRecentHomeItemIds(loadStringArray(RECENT_HOME_ITEMS_KEY)),
);
if (typeof window !== "undefined") {
  window.addEventListener("storage", (event) => {
    if (event.key !== RECENT_HOME_ITEMS_KEY) return;
    _recentHomeItemIds = normalizeRecentHomeItemIds(parseStringArray(event.newValue));
  });
}

/* Terminal title (from remote shell OSC sequence), separate from tab label */
let _terminalTitles = $state<Record<string, string>>({});

/* ─── Getters ─── */
export function tabs() { return _tabs; }
export function activeTabId() { return _activeTabId; }
export function activeTab() { return _tabs.find(t => t.id === _activeTabId); }
export function settingsActive() { return _settingsActive; }
export function settingsFullscreen() { return layout.compact() && _settingsActive; }
export function settingsCanGoBack() { return _settingsActive; }
export function settingsPage() { return _settingsPage; }
export function editingId() { return _editingId; }
export function connectionEditorIntent(): ConnectionEditorIntent { return _connectionEditorIntent; }
export function connectionTypeLocked() { return _connectionEditorIntent.mode !== "create"; }
export function connectionUpdateId(): string | null {
  return _connectionEditorIntent.mode === "edit" ? _connectionEditorIntent.sourceId : null;
}
/** 当前活跃 tab 的 SFTP 是否打开（toolbar / Esc / × 按钮等用这个）。 */
export function sftpOpen() { return sftpPanel.isOpen(_activeTabId); }
/** 任意 tab 是否查询；用 tab id 显式问。 */
export function sftpOpenForTab(tabId: string) { return sftpPanel.isOpen(tabId); }
/** 模板 {#each} 遍历所有"开了 SFTP"的 tab 用——保持 SftpBrowser 实例存活以便切回时 cwd 不丢。 */
export function tabsWithSftp(): Tab[] { return _tabs.filter(t => sftpPanel.isOpen(t.id)); }
export function sftpPanelWidthForTab(tabId: string): number | null { return sftpPanel.width(tabId); }
export function setSftpPanelWidth(tabId: string, width: number | null) {
  sftpPanel.setWidth(tabId, width);
}
export function commitSftpPanelWidth(tabId: string) {
  sftpPanel.commitWidth(tabId);
}
export function downloadsActive() { return _downloadsActive; }
export function pinnedProfileIds() { return _pinnedProfileIds; }
export function recentHomeItemIds() { return _recentHomeItemIds; }
export function terminalTitle(tabId: string) { return _terminalTitles[tabId]; }
export function activeWorkspaceId() { return _activeWorkspaceId; }
export function activePaneId() { return _activePaneId; }
export function workspaceTabs(): Tab[] {
  return _tabs.filter((tab) => tab.type !== "home" && !tab.paneOf);
}

export function tabLabel(tab: Tab): string {
  return tab.type === "home" ? t("tab.home") : tab.label;
}
export function layoutForWorkspace(workspaceId: string): TerminalLayout | null {
  return _layoutByWorkspace[workspaceId] ?? null;
}
export function paneIdsForWorkspace(workspaceId: string): string[] {
  const layout = layoutForWorkspace(workspaceId);
  return layout ? collectLeafIds(layout) : [];
}
export function isTerminalWorkspace(workspaceId: string): boolean {
  const root = _tabs.find((tab) => tab.id === workspaceId && !tab.paneOf);
  return !!root && isTerminalTabType(root.type);
}
export function ensureWorkspaceLayout(rootId: string): TerminalLayout | null {
  if (!isTerminalWorkspace(rootId)) return null;
  if (!Object.prototype.hasOwnProperty.call(_layoutByWorkspace, rootId) || !_layoutByWorkspace[rootId]) {
    _layoutByWorkspace[rootId] = leaf(rootId);
  }
  return _layoutByWorkspace[rootId] ?? null;
}
export function terminalLayout(): TerminalLayout | null {
  return layoutForWorkspace(_activeWorkspaceId);
}

export function setActiveWorkspace(id: string) {
  const tab = _tabs.find((candidate) => candidate.id === id && !candidate.paneOf);
  if (!tab) return;
  _activeWorkspaceId = id;
  const focusedPaneId = _focusedPaneByWorkspace[id];
  const paneId = focusedPaneId && paneIdsForWorkspace(id).includes(focusedPaneId)
    ? focusedPaneId
    : id;
  _activePaneId = paneId;
  _activeTabId = paneId;
  _settingsActive = false;
  const idx = _tabs.findIndex((candidate) => candidate.id === id);
  if (_tabMru && idx > 1) moveTab(idx, 1);
}

export function setActivePane(id: string) {
  const tab = _tabs.find((candidate) => candidate.id === id);
  if (!tab) return;
  const workspaceId = tab.paneOf ? tab.workspaceId : tab.id;
  if (!workspaceId || workspaceId !== _activeWorkspaceId) return;
  if (tab.paneOf && !paneIdsForWorkspace(workspaceId).includes(id)) return;
  _activePaneId = id;
  _activeTabId = id;
  _focusedPaneByWorkspace[workspaceId] = id;
  _settingsActive = false;
}

export type PaneSide = "left" | "right" | "top" | "bottom";

function directionForSide(side: PaneSide): SplitDirection {
  return side === "top" || side === "bottom" ? "vertical" : "horizontal";
}

function swapInsertedPane(layout: TerminalLayout, targetId: string, newId: string): TerminalLayout {
  if (layout.kind === "leaf") return layout;
  if (layout.first.kind === "leaf" && layout.first.tabId === newId && collectLeafIds(layout.second).includes(targetId)) {
    return { ...layout, first: layout.second, second: layout.first };
  }
  const first = swapInsertedPane(layout.first, targetId, newId);
  if (first !== layout.first) return { ...layout, first };
  const second = swapInsertedPane(layout.second, targetId, newId);
  return second === layout.second ? layout : { ...layout, second };
}

function resizeLayoutNode(layout: TerminalLayout, path: readonly number[], index: number, ratio: number): TerminalLayout {
  if (index === path.length) {
    return layout.kind === "split" ? { ...layout, ratio: normalizeRatio(ratio) } : layout;
  }
  if (layout.kind !== "split") return layout;
  const branch = path[index];
  if (branch !== 0 && branch !== 1) return layout;
  if (branch === 0) {
    const first = resizeLayoutNode(layout.first, path, index + 1, ratio);
    return first === layout.first ? layout : { ...layout, first };
  }
  const second = resizeLayoutNode(layout.second, path, index + 1, ratio);
  return second === layout.second ? layout : { ...layout, second };
}

export function resizeLayoutPath(workspaceId: string, path: readonly number[], ratio: number) {
  const layout = layoutForWorkspace(workspaceId);
  if (!layout) return;
  const next = resizeLayoutNode(layout, path, 0, ratio);
  if (next !== layout) _layoutByWorkspace[workspaceId] = next;
}

export function addPane(workspaceId: string, side: PaneSide, tab: Tab): string | null {
  const root = _tabs.find((candidate) => candidate.id === workspaceId && !candidate.paneOf);
  if (!root || !isTerminalTabType(root.type) || root.type === "serial") return null;
  if (tab.type !== "home" && (!isTerminalTabType(tab.type) || tab.type === "serial")) return null;
  if (_tabs.some((candidate) => candidate.id === tab.id)) return null;
  const layout = ensureWorkspaceLayout(workspaceId);
  if (!layout) return null;
  const targetId = _activeWorkspaceId === workspaceId && paneIdsForWorkspace(workspaceId).includes(_activePaneId)
    ? _activePaneId
    : workspaceId;
  let nextLayout = addSplit(layout, targetId, tab.id, directionForSide(side), 0.5);
  if (side === "right" || side === "bottom") {
    nextLayout = swapInsertedPane(nextLayout, targetId, tab.id);
  }
  if (nextLayout === layout) return null;

  const { workspaceId: _workspaceId, paneOf: _paneOf, ...tabWithoutPaneMetadata } = tab;
  const pane: Tab = { ...tabWithoutPaneMetadata, workspaceId, paneOf: workspaceId };
  _layoutByWorkspace[workspaceId] = nextLayout;
  ai.activateTab(pane.id);
  if (pane.type === "ssh") sftpPanel.seedWidth(pane.id);
  _tabs.push(pane);
  // Split view takes over the terminal region — plugin panels close everywhere.
  pluginStore.closeAllPanels();
  setActiveWorkspace(workspaceId);
  setActivePane(pane.id);
  return pane.id;
}

function disposeTabResources(id: string) {
  delete _terminalTitles[id];
  delete _terminalConnectionStatusByTab[id];
  sftpPanel.clearTab(id);
  pluginStore.disposeTab(id);
  ai.disposeTab(id).catch((error) => {
    console.warn("[ai] dispose on tab close:", error);
    toast.error(errMsg(error));
  });
}

export function closePane(id: string) {
  const pane = _tabs.find((tab) => tab.id === id);
  if (!pane?.paneOf || !pane.workspaceId) return;
  const layout = layoutForWorkspace(pane.workspaceId);
  if (!layout || !paneIdsForWorkspace(pane.workspaceId).includes(id)) return;
  const nextLayout = removeLeaf(layout, id);
  if (!nextLayout) return;
  const wasActive = _activePaneId === id;
  _layoutByWorkspace[pane.workspaceId] = nextLayout;
  _tabs = _tabs.filter((tab) => tab.id !== id);
  disposeTabResources(id);
  if (_focusedPaneByWorkspace[pane.workspaceId] === id) {
    _focusedPaneByWorkspace[pane.workspaceId] = collectLeafIds(nextLayout)[0] ?? pane.workspaceId;
  }
  if (wasActive) {
    const nextPaneId = _focusedPaneByWorkspace[pane.workspaceId];
    _activePaneId = nextPaneId;
    _activeTabId = nextPaneId;
  }
}


/* ─── Tab Operations ─── */
export function setActiveTab(id: string) {
  const tab = _tabs.find((candidate) => candidate.id === id);
  if (!tab) return;
  if (id === "home") {
    _activeWorkspaceId = "home";
    _activePaneId = "home";
    _activeTabId = "home";
    _settingsActive = false;
  } else if (tab.paneOf) {
    setActivePane(id);
  } else {
    setActiveWorkspace(id);
  }
}

export function addTab(tab: Tab) {
  const { workspaceId: _workspaceId, paneOf: _paneOf, ...rootTab } = tab;
  ai.activateTab(rootTab.id);
  if (rootTab.type === "ssh") {
    sftpPanel.seedWidth(rootTab.id);
  }
  // Plugin panels follow the manager's per-area auto-open toggles. Local
  // shell tabs run exec as a child process, same capability class as ssh.
  if (capabilities().plugins && (rootTab.type === "ssh" || rootTab.type === "local")) {
    pluginStore.openForNewTab(rootTab.id);
  }
  // MRU on: new tab is the most-recently-focused → front of the session region.
  _tabs.splice(_tabMru ? 1 : _tabs.length, 0, rootTab);
  if (isTerminalTabType(rootTab.type)) ensureWorkspaceLayout(rootTab.id);
  _activeWorkspaceId = rootTab.id;
  _activePaneId = rootTab.id;
  _activeTabId = rootTab.id;
  _focusedPaneByWorkspace[rootTab.id] = rootTab.id;
  _settingsActive = false;
  recordRecentHomeItem(rootTab);
}

/** Home selections replace only the explicitly targeted split pane. */
export function openTab(tab: Tab, targetPaneId = "home") {
  if (targetPaneId === "home" || !isTerminalTabType(tab.type)) {
    addTab(tab);
    return;
  }
  const target = _tabs.find((candidate) => candidate.id === targetPaneId);
  if (target?.type !== "home" || !target.paneOf || !target.workspaceId) return;
  const layout = layoutForWorkspace(target.workspaceId);
  if (!layout || !collectLeafIds(layout).includes(targetPaneId)) return;
  if (_tabs.some((candidate) => candidate.id === tab.id)) return;

  const pane: Tab = { ...tab, workspaceId: target.workspaceId, paneOf: target.paneOf };
  _layoutByWorkspace[target.workspaceId] = replaceLeaf(layout, targetPaneId, pane.id);
  _tabs = _tabs.map((candidate) => candidate.id === targetPaneId ? pane : candidate);
  disposeTabResources(targetPaneId);
  ai.activateTab(pane.id);
  if (pane.type === "ssh") sftpPanel.seedWidth(pane.id);
  setActiveWorkspace(target.workspaceId);
  setActivePane(pane.id);
  recordRecentHomeItem(pane);
}


function recordRecentHomeItem(tab: Tab): void {
  const itemId = homeItemIdForTab(tab);
  if (!itemId) return;
  _recentHomeItemIds = normalizeRecentHomeItemIds([
    itemId,
    ...loadStringArray(RECENT_HOME_ITEMS_KEY),
    ..._recentHomeItemIds.filter((id) => id !== itemId),
  ]);
  safeSetItem(RECENT_HOME_ITEMS_KEY, JSON.stringify(_recentHomeItemIds));
}

function homeItemIdForTab(tab: Tab): string | null {
  const meta = tab.meta;
  if (meta?.sourceId && meta.dynamicTargetId) return `dynamic:${meta.sourceId}:${meta.dynamicTargetId}`;
  switch (tab.type) {
    case "ssh":
      return meta?.profileId ? `ssh:${meta.profileId}` : null;
    case "forward":
      return meta?.forwardId ? `forward:${meta.forwardId}` : null;
    case "serial":
      return meta?.serialProfileId ? `serial:${meta.serialProfileId}` : null;
    case "telnet":
      return meta?.profileId ? `telnet:${meta.profileId}` : null;
    case "docker_exec":
    case "kubectl_exec":
    case "aws_ssm":
    case "aws_native":
    case "home":
    case "local":
    case "edit":
      return null;
  }
}

export function moveTab(fromIdx: number, toIdx: number) {
  if (fromIdx === toIdx || fromIdx < 0 || toIdx < 0) return;
  if (fromIdx >= _tabs.length || toIdx >= _tabs.length) return;
  const next = [..._tabs];
  const [tab] = next.splice(fromIdx, 1);
  next.splice(toIdx, 0, tab);
  _tabs = next;
}

export type TabCloseScope = "current" | "left" | "right" | "others" | "all";

/** Only visible workspace tabs participate; closing a workspace disposes its panes. */
export function tabCloseTargets(id: string, scope: TabCloseScope): string[] {
  const visible = workspaceTabs();
  const index = visible.findIndex(tab => tab.id === id);
  if (index < 0) return [];
  return visible.filter((tab, position) => tab.type !== "home" && (
    scope === "all" ||
    (scope === "current" && position === index) ||
    (scope === "left" && position < index) ||
    (scope === "right" && position > index) ||
    (scope === "others" && position !== index)
  )).map(tab => tab.id);
}

export function closeTab(id: string) {
  const tab = _tabs.find((candidate) => candidate.id === id);
  if (!tab || id === "home") return;
  if (tab.paneOf) {
    closePane(id);
    return;
  }

  const wasActiveWorkspace = _activeWorkspaceId === id || _activeTabId === id;
  const visibleBefore = workspaceTabs();
  const visibleIndex = visibleBefore.findIndex((candidate) => candidate.id === id);
  const idsToClose = [id, ..._tabs.filter((candidate) => candidate.workspaceId === id).map((candidate) => candidate.id)];
  _tabs = _tabs.filter((candidate) => !idsToClose.includes(candidate.id));
  for (const tabId of idsToClose) disposeTabResources(tabId);
  delete _layoutByWorkspace[id];
  delete _focusedPaneByWorkspace[id];

  if (wasActiveWorkspace) {
    const remaining = workspaceTabs();
    const next = remaining[Math.min(Math.max(visibleIndex, 0), remaining.length - 1)];
    const nextId = next?.id ?? "home";
    setActiveWorkspace(nextId);
  }
}

export function updateTabLabel(id: string, label: string) {
  const tab = _tabs.find(t => t.id === id);
  if (tab) tab.label = label;
}

export function setTerminalTitle(tabId: string, title: string) {
  _terminalTitles[tabId] = title;
}

/* ─── Settings Navigation ─── */
export function openSettings() {
  if (!_settingsActive && layout.compact()) settingsNavigate("menu");
  _settingsActive = true;
  // SFTP 不强制关 —— settings 路径下走可见性 derived 隐藏，state 保留
  // Transfers popover state is independent — leave it untouched here.
}

export function closeSettings() { _settingsActive = false; }

/** Open the transfers popover. State is independent from settings/tab — the
 *  popover is itself an overlay. */
export function openDownloads() { _downloadsActive = true; }
export function closeDownloads() { _downloadsActive = false; }
export function toggleDownloads() { _downloadsActive = !_downloadsActive; }

export function settingsNavigate(page: SettingsPage, editId?: string) {
  _settingsPage = page;
  _editingId = editId ?? null;
}

export function openConnectionCreate(kind: ConnectionKind = "ssh") {
  _connectionEditorIntent = { mode: "create", kind, sourceId: null };
  navigate("connection-edit");
}

export function openConnectionEdit(kind: ConnectionKind, sourceId: string) {
  _connectionEditorIntent = { mode: "edit", kind, sourceId };
  navigate("connection-edit");
}

export function openConnectionCopy(kind: ConnectionKind, sourceId: string) {
  _connectionEditorIntent = { mode: "copy", kind, sourceId };
  navigate("connection-edit");
}

export function settingsBack(): boolean {
  if (!_settingsActive) return false;
  if (_settingsPage === "menu") closeSettings();
  else if (_settingsPage === "connection-edit" || _settingsPage === "groups") settingsNavigate("connections");
  else if (_settingsPage === "tags") settingsNavigate("dynamic-discovery");
  else if (_settingsPage === "credential-edit") settingsNavigate("credentials");
  else if (_settingsPage === "playback") settingsNavigate("recording-settings");
  else settingsNavigate("menu");
  return true;
}

/* ─── Sidebar position (wide / compact layout) ─── */
export type SidebarPosition = "left" | "right" | "top" | "bottom";
// Keep the existing storage keys so users retain their two layout preferences.
const _SB_KEY_WIDE = "sidebar.position.desktop";
const _SB_KEY_COMPACT = "sidebar.position.mobile";
const _SB_KEY_EXPANDED = "sidebar.expanded";
function _loadSidebarPos(key: string, fallback: SidebarPosition): SidebarPosition {
  const v = localStorage.getItem(key);
  return v === "left" || v === "right" || v === "top" || v === "bottom" ? v : fallback;
}
let _sidebarPosWide = $state<SidebarPosition>(_loadSidebarPos(_SB_KEY_WIDE, "top"));
let _sidebarPosCompact = $state<SidebarPosition>(_loadSidebarPos(_SB_KEY_COMPACT, "top"));
let _sidebarExpanded = $state(localStorage.getItem(_SB_KEY_EXPANDED) === "true");
export function sidebarExpanded(): boolean {
  return _sidebarExpanded && !layout.compact() && (_sidebarPosWide === "left" || _sidebarPosWide === "right");
}
export function toggleSidebarExpanded() {
  _sidebarExpanded = !_sidebarExpanded;
  safeSetItem(_SB_KEY_EXPANDED, String(_sidebarExpanded));
}
export function sidebarPosition(): SidebarPosition {
  return layout.compact() ? _sidebarPosCompact : _sidebarPosWide;
}
export function setSidebarPosition(pos: SidebarPosition) {
  if (layout.compact()) {
    _sidebarPosCompact = pos;
    safeSetItem(_SB_KEY_COMPACT, pos);
  } else {
    _sidebarPosWide = pos;
    safeSetItem(_SB_KEY_WIDE, pos);
  }
}

/* ─── Terminal key modifiers (sticky Ctrl/Alt) ─── */
// Two arming modes on the terminal keybar:
//  - one-shot (setCtrl, a short tap): arms for the next key only
//  - lock (lockCtrl, a long-press): stays armed across keys until tapped off
// clearModifiers clears one-shot arms but leaves locks — so a locked Ctrl keeps
// producing Ctrl+arrow on every tap without re-arming.
let _ctrlActive = $state(false);
let _altActive = $state(false);
let _ctrlLocked = $state(false);
let _altLocked = $state(false);
export function ctrlActive() { return _ctrlActive; }
export function altActive() { return _altActive; }
export function ctrlLocked() { return _ctrlLocked; }
export function altLocked() { return _altLocked; }
export function setCtrl(v: boolean) { _ctrlActive = v; if (!v) _ctrlLocked = false; }
export function setAlt(v: boolean) { _altActive = v; if (!v) _altLocked = false; }
export function lockCtrl() { _ctrlActive = true; _ctrlLocked = true; }
export function lockAlt() { _altActive = true; _altLocked = true; }
export function clearModifiers() {
  if (!_ctrlLocked) _ctrlActive = false;
  if (!_altLocked) _altActive = false;
}

/* ─── Active terminal soft keyboard controller ─── */
// On keybar-enabled platforms, only its keyboard button opens the system keyboard;
// terminal taps never pop it (issue #225). The pane owns show/hide (it holds the hidden
// helper textarea); the store just routes the toggle and mirrors the open state
// for the button's active styling.
let _softKeyboardOpen = $state(false);
export function softKeyboardOpen() { return _softKeyboardOpen; }
export function setSoftKeyboardOpen(v: boolean) { _softKeyboardOpen = v; }
let _softKeyboardToggle: (() => void) | null = null;
export function registerSoftKeyboardToggle(fn: () => void) { _softKeyboardToggle = fn; }
/** Owner-guarded: panes stay mounted per tab — a hidden pane being destroyed
 *  must not clear the slot the active pane owns. */
export function unregisterSoftKeyboardToggle(fn: () => void) {
  if (_softKeyboardToggle === fn) {
    _softKeyboardToggle = null;
    _softKeyboardOpen = false;
  }
}
export function toggleSoftKeyboard() { _softKeyboardToggle?.(); }

/** Arrow keys need DECCKM-aware encoding (CSI vs SS3). The terminal owner
 *  holds that state and encodes the sequence before sending it. */
export type ArrowDir = "A" | "B" | "C" | "D";

/* ─── Per-tab terminal controls ─── */
interface TerminalControls {
  getSelection(): string;
  paste(): Promise<void>;
  /** Raw control sequences (Esc/Tab); distinct from line-oriented user text. */
  writeControl(text: string): void;
  sendArrow(dir: ArrowDir, mod: number): void;
  /** Inject user text as input (snippet / broadcast). The pane applies its own
   *  transport rules — serial EOL transform + slow-send — so callers here stay
   *  transport-agnostic. NOT for control bytes (arrows/Esc/Tab): those are raw,
   *  see sendToTerminal. */
  sendText(text: string): void;
  focus(): void;
  /** Read-only minimap projection of the visible viewport, for the broadcast
   *  editor's session previews. Optional: panes that predate it just show blank. */
  readViewport?(): ViewportSnapshot | null;
  /** Read-only viewport text, or the live screen's tail when recentRows is
   *  supplied. Optional, same as readViewport. */
  readViewportText?(recentRows?: number): string[] | null;
}

const _terminalControls = new Map<string, TerminalControls>();
export function registerTerminalControls(tabId: string, controls: TerminalControls) {
  _terminalControls.set(tabId, controls);
}
export function unregisterTerminalControls(tabId: string) {
  _terminalControls.delete(tabId);
}
export function sendToTerminal(text: string) {
  _terminalControls.get(_activeTabId)?.writeControl(text);
}
export function sendArrow(dir: ArrowDir, mod: number) {
  _terminalControls.get(_activeTabId)?.sendArrow(dir, mod);
}
export function terminalGetSelection(tabId: string): string {
  return _terminalControls.get(tabId)?.getSelection() ?? "";
}
export async function terminalPaste(tabId: string) {
  await _terminalControls.get(tabId)?.paste();
}
/** Send user text to the active terminal honoring its EOL. */
export function sendTextToActiveTerminal(text: string) {
  _terminalControls.get(_activeTabId)?.sendText(text);
}
/** Return keyboard focus to a tab's terminal — used by modals (snippet picker,
 *  search) that steal focus and must hand it back on close, else focus falls
 *  to document.body and the user can't type until they click the terminal. */
export function terminalFocus(tabId: string) {
  _terminalControls.get(tabId)?.focus();
}

/** Read-only viewport minimap for a tab, or null if the pane can't provide one.
 *  Reuses the tab's existing terminal buffer — no new connection, no replay. */
export function readTerminalViewport(tabId: string): ViewportSnapshot | null {
  return _terminalControls.get(tabId)?.readViewport?.() ?? null;
}

/** Read-only viewport text, or recent live rows, for a tab's preview. Returns
 *  null if unavailable. Reuses the tab's existing terminal buffer. */
export function readTerminalViewportText(tabId: string, recentRows?: number): string[] | null {
  return _terminalControls.get(tabId)?.readViewportText?.(recentRows) ?? null;
}
/* ─── Session registry (for broadcast) ─── */
interface SessionEntry {
  tabId: string;
  sessionId: string;
  type: TerminalTabType;
}
export interface SessionInfo extends SessionEntry {
  label: string;
}
let _sessions = $state<SessionEntry[]>([]);

export function terminalConnectionStatus(tabId: string): TerminalConnectionStatus {
  return _terminalConnectionStatusByTab[tabId] ?? "connecting";
}
export function setTerminalConnectionStatus(tabId: string, status: TerminalConnectionStatus) {
  _terminalConnectionStatusByTab[tabId] = status;
}
export function clearTerminalConnectionStatus(tabId: string) {
  delete _terminalConnectionStatusByTab[tabId];
}

/**
 * Pending `waitForSession` calls keyed by tabId. A poll-loop in AppShell
 * used to busy-check `sessionIdForTab` every 300 ms for up to 30 s; we
 * own the state, so we can just notify when registerSession fires.
 */
const _sessionWaiters: Map<string, Array<(sid: string | null) => void>> = new Map();

export function registerSession(info: SessionEntry) {
  _sessions = [..._sessions.filter(s => s.tabId !== info.tabId), info];
  const waiters = _sessionWaiters.get(info.tabId);
  if (waiters && waiters.length) {
    _sessionWaiters.delete(info.tabId);
    for (const fn of waiters) fn(info.sessionId);
  }
}
export function unregisterSession(tabId: string) {
  _sessions = _sessions.filter(s => s.tabId !== tabId);
}

/**
 * Resolve when a session is registered for `tabId`. `null` after `timeoutMs`
 * if the session never appears (e.g. PTY spawn failure). Replaces a 30s
 * setInterval poll — the store is the source of truth, no reason to spin.
 */
export function waitForSession(tabId: string, timeoutMs = 30000): Promise<string | null> {
  const existing = sessionIdForTab(tabId);
  if (existing) return Promise.resolve(existing);
  return new Promise((resolve) => {
    let done = false;
    const fire = (val: string | null) => {
      if (done) return;
      done = true;
      resolve(val);
    };
    const arr = _sessionWaiters.get(tabId) ?? [];
    arr.push(fire);
    _sessionWaiters.set(tabId, arr);
    setTimeout(() => fire(null), timeoutMs);
  });
}
export function connectedSessions(): SessionInfo[] {
  return _sessions.map(s => ({
    ...s,
    label: _tabs.find(t => t.id === s.tabId)?.label ?? s.tabId,
  }));
}
export function sessionIdForTab(tabId: string): string | undefined {
  return _sessions.find(s => s.tabId === tabId)?.sessionId;
}

export function broadcastToSessions(tabIds: string[], text: string) {
  // Route through each pane's sendText (registered while mounted — all tabs
  // mount, only the active one is visible). The pane owns its transport + the
  // serial EOL/slow-send transform, so no per-type invoke switch belongs here.
  for (const tabId of tabIds) {
    _terminalControls.get(tabId)?.sendText(text);
  }
}

/* ─── Snippet picker ─── */
let _snippetPickerTargetId = $state<string | null>(null);
export function snippetPickerOpen() { return _snippetPickerTargetId !== null; }
export function snippetPickerTargetId() { return _snippetPickerTargetId; }
export function openSnippetPicker(targetId = _activeTabId) { _snippetPickerTargetId = targetId; }
export function closeSnippetPicker() { _snippetPickerTargetId = null; }
export function sendSnippetToTerminal(targetId: string, text: string): boolean {
  const tab = _tabs.find(candidate => candidate.id === targetId);
  const controls = _terminalControls.get(targetId);
  if (!tab || !controls || terminalConnectionStatus(targetId) !== "connected") return false;
  // The picker returns keyboard focus to the active pane when it closes.
  const workspaceId = tab.workspaceId ?? tab.id;
  if (_activeWorkspaceId !== workspaceId) setActiveWorkspace(workspaceId);
  setActivePane(targetId);
  controls.sendText(text);
  return true;
}

/** Open a terminal tab from a saved serial profile (Home cards + the manager
 *  use this). meta carries the config in snake_case — TerminalPane feeds it to
 *  serial_open verbatim, no remapping. id is ignored (ad-hoc connects pass ""). */
export function connectSerialProfile(sp: SerialProfile, targetPaneId?: string) {
  openTab({
    id: `serial:${crypto.randomUUID()}`,
    type: "serial",
    label: sp.name,
    meta: {
      serialProfileId: sp.id,
      groupId: sp.group_id ?? "",
      port: sp.port,
      baud_rate: String(sp.baud_rate),
      data_bits: String(sp.data_bits),
      parity: sp.parity,
      stop_bits: String(sp.stop_bits),
      flow_control: sp.flow_control,
      xany: String(sp.xany),
      input_newline: sp.input_newline,
      output_newline: sp.output_newline,
      local_echo: String(sp.local_echo),
      backspace: sp.backspace,
      slow_send: String(sp.slow_send),
      input_mode: sp.input_mode,
      output_mode: sp.output_mode,
      login_script: sp.login_script,
    },
  }, targetPaneId);
}

/** Open a terminal tab from a saved telnet profile. Non-secret connection
 *  settings live in tab meta; the login script is fetched by profileId only
 *  after TerminalPane mounts, so window-clone persistence never sees it. */
export function connectTelnetProfile(tp: TelnetProfile, targetPaneId?: string) {
  openTab({
    id: `telnet:${crypto.randomUUID()}`,
    type: "telnet",
    label: tp.name,
    meta: {
      profileId: tp.id,
      groupId: tp.group_id ?? "",
      host: tp.host,
      port: String(tp.port),
      input_newline: tp.input_newline,
      output_newline: tp.output_newline,
      local_echo: String(tp.local_echo),
      echo_mode: tp.echo_mode ?? (tp.local_echo ? "on" : "off"),
      backspace: tp.backspace,
    },
  }, targetPaneId);
}

export function connectDynamicTarget(
  target: DynamicDiscoveredTarget,
  targetPaneId: string | undefined,
  ssh: AwsSsmSshOptions | null,
  tag?: Pick<DiscoveryTag, "color" | "terminal_waves_enabled">,
) {
  const spec = target.connector_spec;
  const tabType = spec.type === "aws_native" && ssh ? "ssh" : connectorTabType(spec);
  const meta: Record<string, string> = {
    dynamicTargetId: target.id, sourceId: target.source_id, sourceName: target.source_name,
  };
  if (tag) {
    meta.tagColor = tag.color;
    meta.tagWavesEnabled = String(tag.terminal_waves_enabled);
  }
  if (spec.type === "aws_native" && ssh) {
    meta.awsSshTarget = JSON.stringify({
      source_id: spec.source_id, region: spec.region, instance_id: spec.instance_id,
      account_id: spec.account_id, ...ssh,
    });
    meta.host = spec.instance_id;
  } else {
    meta.connectorSpec = JSON.stringify(spec.type === "aws_native" ? { ...spec, ssh: null } : spec);
  }
  openTab({
    id: `${tabType}:${crypto.randomUUID()}`,
    type: tabType,
    label: target.name,
    meta,
  }, targetPaneId);
}

function connectorTabType(spec: ConnectorSpec): Extract<TerminalTabType, ConnectorSpec["type"]> {
  switch (spec.type) {
    case "docker_exec":
      return "docker_exec";
    case "kubectl_exec":
      return "kubectl_exec";
    case "aws_ssm":
      return "aws_ssm";
    case "aws_native":
      return "aws_native";
  }

  const _exhaustive: never = spec;
  throw new Error(`Unsupported connector spec: ${JSON.stringify(_exhaustive)}`);
}

/* ─── Terminal command block side-bar ─── */
let _commandBlockSplitMode = $state<CommandBlockSplitMode>("enter");
let _cbsmLoaded = false;
let _cbsmLoad: Promise<CommandBlockSplitMode> | null = null;
export function commandBlockSplitMode() { return _commandBlockSplitMode; }
export async function loadCommandBlockSplitMode(): Promise<CommandBlockSplitMode> {
  if (_cbsmLoaded) return _commandBlockSplitMode;
  if (!_cbsmLoad) {
    _cbsmLoad = (async () => {
      try {
        const value = await invoke<string | null>("get_setting", { key: "command_block_split_mode" });
        _commandBlockSplitMode = value === "prompt" ? "prompt" : "enter";
      } catch (error) {
        console.warn("[settings] command-block split mode load failed:", error);
        toast.error(errMsg(error));
      }
      _cbsmLoaded = true;
      return _commandBlockSplitMode;
    })();
  }
  return _cbsmLoad;
}
export async function setCommandBlockSplitMode(value: CommandBlockSplitMode) {
  await invoke("set_setting", { key: "command_block_split_mode", value });
  _commandBlockSplitMode = value;
  _cbsmLoaded = true;
}

let _commandBlockMaxLines = $state(COMMAND_BLOCK_MAX_LINES_DEFAULT);
let _cbmlLoaded = false;
let _cbmlLoad: Promise<number> | null = null;
export function commandBlockMaxLines() { return _commandBlockMaxLines; }
export async function loadCommandBlockMaxLines(): Promise<number> {
  if (_cbmlLoaded) return _commandBlockMaxLines;
  if (!_cbmlLoad) {
    _cbmlLoad = (async () => {
      try {
        const value = await invoke<string | null>("get_setting", { key: "command_block_max_lines" });
        _commandBlockMaxLines = value === null
          ? COMMAND_BLOCK_MAX_LINES_DEFAULT
          : normalizeCommandBlockMaxLines(value);
      } catch (error) {
        console.warn("[settings] command-block line limit load failed:", error);
        toast.error(errMsg(error));
      }
      _cbmlLoaded = true;
      return _commandBlockMaxLines;
    })();
  }
  return _cbmlLoad;
}
export async function setCommandBlockMaxLines(value: number) {
  const normalized = normalizeCommandBlockMaxLines(value);
  await invoke("set_setting", {
    key: "command_block_max_lines",
    value: String(normalized),
  });
  _commandBlockMaxLines = normalized;
  _cbmlLoaded = true;
}

let _commandBlockBar = $state(true);
let _cbbLoaded = false;
export function commandBlockBar() { return _commandBlockBar; }
export async function loadCommandBlockBar(): Promise<boolean> {
  if (!_cbbLoaded) {
    _cbbLoaded = true;
    try {
      const v = await invoke<string | null>("get_setting", { key: "command_block_bar" });
      _commandBlockBar = v !== "false";
    } catch {}
  }
  return _commandBlockBar;
}
export async function setCommandBlockBar(v: boolean) {
  _commandBlockBar = v;
  _cbbLoaded = true;
  await invoke("set_setting", { key: "command_block_bar", value: String(v) });
}

/* ─── Auto-color every command block ─── */
// When on, each new block is colored automatically (same effect as right-click
// "color"); right-click can still uncolor an individual block. Default false:
// only an explicit "true" enables, same encoding as copyOnSelect.
let _autoColorBlocks = $state(false);
let _acbLoaded = false;
export function autoColorBlocks() { return _autoColorBlocks; }
export async function loadAutoColorBlocks(): Promise<boolean> {
  if (!_acbLoaded) {
    _acbLoaded = true;
    try {
      const v = await invoke<string | null>("get_setting", { key: "command_block_auto_color" });
      _autoColorBlocks = v === "true";
    } catch {}
  }
  return _autoColorBlocks;
}
export async function setAutoColorBlocks(v: boolean) {
  _autoColorBlocks = v;
  _acbLoaded = true;
  await invoke("set_setting", { key: "command_block_auto_color", value: String(v) });
}

/* ─── Command-block copy redaction ─── */
export interface CommandBlockRedactRule extends RedactionRule {
  id: string;
}

export interface CommandBlockRedactionSettings extends RedactionSettings {
  rules: CommandBlockRedactRule[];
}

let _commandBlockRedaction = $state<CommandBlockRedactionSettings>({
  promptEnabled: true,
  promptReplacement: "anonymous@rssh",
  rules: [],
});
let _commandBlockRedactionLoaded = false;
let _commandBlockRedactionLoad: Promise<CommandBlockRedactionSettings> | null = null;

function commandBlockRedactionValue(): CommandBlockRedactionSettings {
  return {
    promptEnabled: _commandBlockRedaction.promptEnabled,
    promptReplacement: _commandBlockRedaction.promptReplacement,
    rules: _commandBlockRedaction.rules.map((rule) => ({ ...rule })),
  };
}

export function commandBlockRedaction(): CommandBlockRedactionSettings {
  return commandBlockRedactionValue();
}

export async function loadCommandBlockRedaction(
  force = false,
): Promise<CommandBlockRedactionSettings> {
  if (!force && _commandBlockRedactionLoaded) return commandBlockRedactionValue();
  if (_commandBlockRedactionLoad) return _commandBlockRedactionLoad;

  _commandBlockRedactionLoad = (async () => {
    const [enabled, replacement, rules] = await Promise.all([
      invoke<string | null>("get_setting", { key: "command_block_prompt_redact_enabled" }),
      invoke<string | null>("get_setting", { key: "command_block_prompt_replacement" }),
      invoke<CommandBlockRedactRule[]>("command_block_list_redact_rules"),
    ]);
    _commandBlockRedaction = {
      promptEnabled: enabled !== "false",
      promptReplacement: replacement ?? "anonymous@rssh",
      rules,
    };
    _commandBlockRedactionLoaded = true;
    return commandBlockRedactionValue();
  })();

  try {
    return await _commandBlockRedactionLoad;
  } finally {
    _commandBlockRedactionLoad = null;
  }
}

export async function setCommandBlockPromptRedactEnabled(value: boolean) {
  await invoke("set_setting", {
    key: "command_block_prompt_redact_enabled",
    value: String(value),
  });
  _commandBlockRedaction.promptEnabled = value;
}

export async function setCommandBlockPromptReplacement(value: string) {
  await invoke("set_setting", {
    key: "command_block_prompt_replacement",
    value,
  });
  _commandBlockRedaction.promptReplacement = value;
}

export async function saveCommandBlockRedactRule(rule: CommandBlockRedactRule) {
  await invoke("command_block_save_redact_rule", {
    id: rule.id,
    pattern: rule.pattern,
    replacement: rule.replacement,
  });
  await loadCommandBlockRedaction(true);
}

export async function deleteCommandBlockRedactRule(id: string) {
  await invoke("command_block_delete_redact_rule", { id });
  await loadCommandBlockRedaction(true);
}

/* ─── Copy selected terminal text on selection ─── */
// Default false: never silently touch the clipboard unless the user opts in,
// so encoding is inverted vs commandBlockBar (only an explicit "true" enables).
let _copyOnSelect = $state(false);
let _cosLoaded = false;
export function copyOnSelect() { return _copyOnSelect; }
export async function loadCopyOnSelect(): Promise<boolean> {
  if (!_cosLoaded) {
    _cosLoaded = true;
    try {
      const v = await invoke<string | null>("get_setting", { key: "copy_on_select" });
      _copyOnSelect = v === "true";
    } catch {}
  }
  return _copyOnSelect;
}
export async function setCopyOnSelect(v: boolean) {
  _copyOnSelect = v;
  _cosLoaded = true;
  await invoke("set_setting", { key: "copy_on_select", value: String(v) });
}

/* ─── Terminal right-click action (single choice) ─── */
// menu = keep the native system menu; paste = paste; copyPaste = copy the
// selection if any, else paste (PuTTY convention).
export type RightClickAction = "menu" | "paste" | "copyPaste";
let _rightClickAction = $state<RightClickAction>("menu");
let _rcaLoaded = false;
export function rightClickAction() { return _rightClickAction; }
export async function loadRightClickAction(): Promise<RightClickAction> {
  if (!_rcaLoaded) {
    _rcaLoaded = true;
    try {
      const v = await invoke<string | null>("get_setting", { key: "right_click_action" });
      if (v === "paste" || v === "copyPaste" || v === "menu") _rightClickAction = v;
    } catch {}
  }
  return _rightClickAction;
}
export async function setRightClickAction(v: RightClickAction) {
  _rightClickAction = v;
  _rcaLoaded = true;
  await invoke("set_setting", { key: "right_click_action", value: v });
}

/* ─── Confirm before closing a tab ─── */
// Off by default so existing close behavior is unchanged; only an explicit
// "true" turns the confirmation on. Same encoding as copyOnSelect.
let _confirmCloseTab = $state(false);
let _cctLoaded = false;
export function confirmCloseTab() { return _confirmCloseTab; }
export async function loadConfirmCloseTab(): Promise<boolean> {
  if (!_cctLoaded) {
    _cctLoaded = true;
    try {
      const v = await invoke<string | null>("get_setting", { key: "confirm_close_tab" });
      _confirmCloseTab = v === "true";
    } catch {}
  }
  return _confirmCloseTab;
}
export async function setConfirmCloseTab(v: boolean) {
  _confirmCloseTab = v;
  _cctLoaded = true;
  await invoke("set_setting", { key: "confirm_close_tab", value: String(v) });
}

/* ─── Open Home in new split panes ─── */
// Existing installations have no value: only an explicit "false" restores
// the previous behavior of connecting another instance of the current session.
let _splitOpensHome = $state(true);
let _splitOpensHomeLoaded = false;
let _splitOpensHomeLoad: Promise<boolean> | null = null;
export function splitOpensHome() { return _splitOpensHome; }
export async function loadSplitOpensHome(): Promise<boolean> {
  if (_splitOpensHomeLoaded) return _splitOpensHome;
  if (!_splitOpensHomeLoad) {
    _splitOpensHomeLoad = (async () => {
      try {
        const value = await invoke<string | null>("get_setting", { key: "split_opens_home" });
        // A setting saved while this read was pending takes precedence.
        if (!_splitOpensHomeLoaded) {
          _splitOpensHome = value !== "false";
          _splitOpensHomeLoaded = true;
        }
      } catch (error) {
        console.warn("[settings] split Home preference load failed:", error);
      } finally {
        _splitOpensHomeLoad = null;
      }
      return _splitOpensHome;
    })();
  }
  return _splitOpensHomeLoad;
}
export async function setSplitOpensHome(value: boolean) {
  await invoke("set_setting", { key: "split_opens_home", value: String(value) });
  _splitOpensHome = value;
  _splitOpensHomeLoaded = true;
}

/* ─── MRU tab reorder ─── */
// Off by default: tabs keep their insertion order (see setActiveTab / addTab).
// On makes focusing a session tab move it to the front of the strip. Default-
// false encoding: only an explicit "true" enables — so a user who previously
// chose either way (stored "true"/"false") keeps that choice; only the never-
// touched default flips to off.
let _tabMru = $state(false);
let _tabMruLoaded = false;
export function tabMru() { return _tabMru; }
export async function loadTabMru(): Promise<boolean> {
  if (!_tabMruLoaded) {
    _tabMruLoaded = true;
    try {
      const v = await invoke<string | null>("get_setting", { key: "tab_mru_reorder" });
      _tabMru = v === "true";
    } catch {}
  }
  return _tabMru;
}
export async function setTabMru(v: boolean) {
  _tabMru = v;
  _tabMruLoaded = true;
  await invoke("set_setting", { key: "tab_mru_reorder", value: String(v) });
}

/* ─── Ctrl/Cmd+right-click opens the native system menu ─── */
// When right-click is set to paste/copyPaste, holding Ctrl (Cmd on macOS)
// while right-clicking falls back to the native context menu. Default off:
// paste/copyPaste modes already suppress the menu by design, and this is an
// opt-in escape hatch for users who occasionally need the system menu.
let _ctrlRightClickMenu = $state(false);
let _crcmLoaded = false;
export function ctrlRightClickMenu() { return _ctrlRightClickMenu; }
export async function loadCtrlRightClickMenu(): Promise<boolean> {
  if (!_crcmLoaded) {
    _crcmLoaded = true;
    try {
      const v = await invoke<string | null>("get_setting", { key: "ctrl_right_click_menu" });
      _ctrlRightClickMenu = v === "true";
    } catch {}
  }
  return _ctrlRightClickMenu;
}
export async function setCtrlRightClickMenu(v: boolean) {
  _ctrlRightClickMenu = v;
  _crcmLoaded = true;
  await invoke("set_setting", { key: "ctrl_right_click_menu", value: String(v) });
}

/* ─── Per-tab search pulse (context menu → TerminalPane.openSearch) ─── */
let _searchRequest = $state<{ tabId: string; n: number } | null>(null);
export function searchRequest() { return _searchRequest; }
export function requestSearch(tabId: string) {
  _searchRequest = { tabId, n: (_searchRequest?.n ?? 0) + 1 };
}

/* ─── AI / SFTP panel coordination ─── */
export function openAiPanel(tabId: string) {
  const tab = _tabs.find(t => t.id === tabId);
  if (!tab || !isAiCapableTabType(tab.type)) return;
  if (layout.compact()) sftpPanel.closePanel(tabId);
  ai.openPanel(tabId);
}

export async function toggleAiPanel(tabId: string): Promise<void> {
  if (ai.isOpen(tabId)) await ai.closePanel(tabId);
  else openAiPanel(tabId);
}

/** Narrowing a wide workspace keeps AI when both panels were open. */
export function reconcileCompactPanels() {
  if (!layout.compact()) return;
  for (const tab of _tabs) {
    if (ai.isOpen(tab.id) && sftpPanel.isOpen(tab.id)) sftpPanel.closePanel(tab.id);
  }
}

/** 给当前活跃 tab 开 SFTP。仅 ssh tab 有意义（共用其 SSH channel；local PTY
 *  没有远端文件系统）。这里 gate tab.type，防止键盘 navigate("sftp") 等路径
 *  绕过 UI，把 home/local/edit tab 错误标为 open。 */
export function openSftp() {
  if (!_activeTabId) return;
  const tab = _tabs.find(t => t.id === _activeTabId);
  if (!tab || tab.type !== "ssh") return;
  if (layout.compact() && ai.isOpen(tab.id)) {
    // Closing hides AI synchronously. Its teardown must not delay opening SFTP
    // or later reopen it after another user action has changed the panel.
    ai.closePanel(tab.id).catch((error) => {
      console.warn("[app] close AI panel before SFTP:", error);
      toast.error(errMsg(error));
    });
  }
  sftpPanel.openPanel(tab.id);
}
export function closeSftp() {
  if (!_activeTabId || !sftpPanel.isOpen(_activeTabId)) return;
  sftpPanel.closePanel(_activeTabId);
}

/* ─── Pinned profiles ─── */
function savePins() { safeSetItem("pinned_profiles", JSON.stringify(_pinnedProfileIds)); }
export function pinProfile(id: string) {
  if (!_pinnedProfileIds.includes(id)) { _pinnedProfileIds.push(id); savePins(); }
}
export function unpinProfile(id: string) {
  _pinnedProfileIds = _pinnedProfileIds.filter(x => x !== id); savePins();
}
export function isProfilePinned(id: string) { return _pinnedProfileIds.includes(id); }

/* ─── Legacy navigate (redirect to settings) ─── */
export function navigate(s: string, editId?: string) {
  if (s === "main") { closeSettings(); return; }
  if (s === "settings") { openSettings(); _settingsPage = "menu"; return; }
  if (s === "sftp") { openSftp(); return; }
  openSettings();
  settingsNavigate(s as SettingsPage, editId);
}
export function goBack() { return settingsBack(); }

/* ═══════════════════════════════════════════════════════
   Data fetching helpers
   ═══════════════════════════════════════════════════════ */
export async function loadProfiles(): Promise<Profile[]> {
  return invoke<Profile[]>("list_profiles");
}
export async function loadCredentials(): Promise<Credential[]> {
  return invoke<Credential[]>("list_credentials");
}
export async function loadForwards(): Promise<Forward[]> {
  return invoke<Forward[]>("list_forwards");
}
export async function loadSerialProfiles(): Promise<SerialProfile[]> {
  if (!capabilities().serial) return [];
  return invoke<SerialProfile[]>("list_serial_profiles").catch((e) => {
    console.warn("[serial] list_serial_profiles failed:", e);
    return [];
  });
}
export async function loadTelnetProfiles(): Promise<TelnetProfile[]> {
  // Registered on every platform (plain TCP), so any failure is a real problem
  // (DB / serialization) — log it instead of silently showing "no profiles".
  return invoke<TelnetProfile[]>("list_telnet_profiles").catch((e) => {
    console.warn("[telnet] list_telnet_profiles failed:", e);
    return [];
  });
}
export async function loadDynamicDiscoverySources(): Promise<DynamicDiscoverySource[]> {
  return invoke<DynamicDiscoverySource[]>("list_dynamic_discovery_sources");
}
export async function saveDynamicDiscoverySources(sources: DynamicDiscoverySource[], authCommit?: AwsAuthCommit, expectedSources?: DynamicDiscoverySource[]): Promise<void> {
  await invoke("save_dynamic_discovery_sources", {
    sources,
    ...(authCommit ? { authCommit } : {}),
    ...(expectedSources ? { expectedSources } : {}),
  });
}
export async function dynamicDiscoveryToolStatus(platform: DynamicPlatform): Promise<DynamicDiscoveryToolStatus> {
  return invoke<DynamicDiscoveryToolStatus>("dynamic_discovery_tool_status", { platform });
}
export async function loadDynamicDiscoveryContexts(platform: DynamicPlatform): Promise<DynamicDiscoveryContext[]> {
  return invoke<DynamicDiscoveryContext[]>("list_dynamic_discovery_contexts", { platform });
}
export async function loadSnippets(): Promise<Snippet[]> {
  return invoke<Snippet[]>("load_snippets");
}

export function updateSnippet(snippet: Snippet | null, edit?: { index: number; previous: Snippet }): Promise<Snippet[]> {
  return invoke<Snippet[]>("update_snippet", { ...edit, snippet });
}

// Keep submissions in order across panes, including a picker opened immediately after Enter.
let recentCommandWrites = Promise.resolve();
export function recordRecentCommand(command: string) {
  recentCommandWrites = recentCommandWrites
    .then(() => invoke<void>("record_recent_command", { command }))
    .catch(error => { toast.error(errMsg(error)); });
}
export async function loadRecentCommands(): Promise<string[]> {
  await recentCommandWrites;
  return invoke<string[]>("load_recent_commands");
}

export async function loadHighlights(): Promise<HighlightRule[]> {
  return invoke<HighlightRule[]>("list_highlights");
}

/**
 * Bumped whenever the user adds/removes/resets a highlight rule via
 * HighlightManager. TerminalPane reads this in a `$effect` and reloads
 * its rule cache + recompiles its regex. Without this, every highlight
 * edit silently fails until the user reconnects the terminal — the kind
 * of "did this even save?" bug that erodes trust.
 *
 * A revision counter (not the full rule list) lives in the store so
 * consumers can subscribe with a single reactive dep regardless of how
 * the underlying list mutates, and so we don't double-store the rules
 * (DB is the source of truth; this is just a "go re-read" signal).
 */
let _highlightsRevision = $state(0);
export function highlightsRevision(): number { return _highlightsRevision; }
export function bumpHighlights() { _highlightsRevision += 1; }
export async function loadGroups(): Promise<Group[]> {
  return invoke<Group[]>("list_groups");
}
