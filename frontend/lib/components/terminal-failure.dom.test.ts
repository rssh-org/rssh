import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import AppShell from "./AppShell.svelte";
import * as app from "../stores/app.svelte.ts";
import * as layout from "../stores/layout.svelte.ts";
import * as runtime from "../stores/runtime.svelte.ts";
import { isMac } from "../stores/keymap.svelte.ts";
import { setLocale, t } from "../i18n/index.svelte.ts";
import { installInputTracking } from "../input.ts";
import { toast } from "../stores/toast.svelte.ts";

const mocks = vi.hoisted(() => {
  const disposable = () => ({ dispose() {} });
  class Terminal {
    static instances: Terminal[] = [];
    cols = 80;
    rows = 24;
    unicode = { activeVersion: "" };
    modes = { bracketedPasteMode: false };
    parser = { registerOscHandler: disposable, registerEscHandler: disposable };
    buffer = {
      active: { type: "normal", baseY: 0, viewportY: 0, cursorX: 0, cursorY: 0, getLine: () => undefined },
      normal: { cursorX: 0, cursorY: 0 },
      onBufferChange: disposable,
    };
    output!: HTMLPreElement;
    textarea = document.createElement("textarea");
    disposed = false;
    private dataListeners = new Set<(data: string) => void>();
    private titleListeners = new Set<(title: string) => void>();
    constructor(public options: Record<string, unknown>) { Terminal.instances.push(this); }
    open(host: HTMLElement) {
      this.output = document.createElement("pre");
      this.textarea.setAttribute("aria-label", "Terminal input");
      host.append(this.output, this.textarea);
    }
    write(data: string | Uint8Array, callback?: () => void) {
      this.output.textContent += typeof data === "string" ? data : new TextDecoder().decode(data);
      callback?.();
    }
    onData(listener: (data: string) => void) {
      this.dataListeners.add(listener);
      return { dispose: () => this.dataListeners.delete(listener) };
    }
    input(data: string) { for (const listener of [...this.dataListeners]) listener(data); }
    onTitleChange(listener: (title: string) => void) {
      this.titleListeners.add(listener);
      return { dispose: () => this.titleListeners.delete(listener) };
    }
    setTitle(title: string) { for (const listener of this.titleListeners) listener(title); }
    onResize = disposable;
    onWriteParsed = disposable;
    onScroll = disposable;
    onRender = disposable;
    onCursorMove = disposable;
    onLineFeed = disposable;
    registerMarker() { return undefined; }
    loadAddon() {}
    attachCustomKeyEventHandler() {}
    getSelection() { return ""; }
    getSelectionPosition() { return undefined; }
    focus() {}
    dispose() { this.disposed = true; this.dataListeners.clear(); this.titleListeners.clear(); }
  }
  class Addon {
    fit() {}
    proposeDimensions() { return { cols: 80, rows: 24 }; }
    dispose() {}
  }
  return { Terminal, Addon, invoke: vi.fn(), listen: vi.fn() };
});

vi.mock("@tauri-apps/api/core", () => ({ invoke: mocks.invoke }));
vi.mock("@tauri-apps/api/event", () => ({ listen: mocks.listen }));
vi.mock("@xterm/xterm", () => ({ Terminal: mocks.Terminal }));
vi.mock("@xterm/addon-fit", () => ({ FitAddon: mocks.Addon }));
vi.mock("@xterm/addon-webgl", () => ({ WebglAddon: mocks.Addon }));
vi.mock("@xterm/addon-unicode11", () => ({ Unicode11Addon: mocks.Addon }));
vi.mock("@xterm/addon-image", () => ({ ImageAddon: mocks.Addon }));

const rootId = "ssh:failure-root";
let component: ReturnType<typeof mount> | undefined;
let target: HTMLDivElement;
let stopViewport: (() => void) | undefined;
let stopInputTracking: (() => void) | undefined;
let resolveConnection: (() => void) | undefined;
let rejectConnection: ((error: Error) => void) | undefined;
let firstPaneAttempt: string | undefined;

async function settle() {
  flushSync();
  await tick();
  flushSync();
}

beforeEach(async () => {
  vi.spyOn(toast, "error").mockImplementation(() => {});
  vi.spyOn(toast, "success").mockImplementation(() => {});
  stopInputTracking = installInputTracking();
  mocks.Terminal.instances = [];
  resolveConnection = undefined;
  rejectConnection = undefined;
  firstPaneAttempt = undefined;
  mocks.listen.mockReset().mockResolvedValue(() => {});
  mocks.invoke.mockReset().mockImplementation(async (command: string, args?: Record<string, unknown>) => {
    if (command === "get_runtime_capabilities") return {
      ...runtime.capabilities(),
      terminalPolicy: { imageStorageLimitMb: 128, imagePixelLimit: 16_000_000,
        outputBacklogLimitBytes: 8_000_000, gpuRenderDefault: false },
    };
    if (command === "list_profiles") return [{
      id: "profile:unavailable", name: "Unavailable server", host: "unavailable.example", port: 22,
      credential_id: "credential", group_id: null,
    }];
    if (command === "get_profile") return { group_id: null };
    if (command.startsWith("list_")) return [];
    if (command === "get_setting") return args?.key === "command_block_bar" ? "false" : null;
    if (command === "ssh_connect") {
      if (args?.logSessionId !== rootId && !firstPaneAttempt) {
        firstPaneAttempt = args?.sessionId as string;
        return new Promise((resolve, reject) => {
          resolveConnection = () => resolve(args?.sessionId);
          rejectConnection = reject;
        });
      }
      return args?.sessionId;
    }
    return null;
  });
  setLocale("en");
  app.closeSettings();
  app.closeDownloads();
  app.closeSnippetPicker();
  window.innerWidth = 1200;
  stopViewport = layout.observeViewport();
  await runtime.load();
  app.addTab({ id: rootId, type: "ssh", label: "Existing session", meta: { profileId: "profile:existing" } });
  target = document.createElement("div");
  document.body.append(target);
  component = mount(AppShell, { target });
  await vi.waitFor(() => expect(app.sessionIdForTab(rootId)).toBeTruthy());
});

afterEach(async () => {
  vi.restoreAllMocks();
  if (component) await unmount(component);
  component = undefined;
  stopViewport?.();
  stopViewport = undefined;
  stopInputTracking?.();
  stopInputTracking = undefined;
  window.getSelection()?.removeAllRanges();
  for (const tab of app.workspaceTabs()) app.closeTab(tab.id);
  await settle();
  document.body.innerHTML = "";
});

it("keeps discovery settings open when the Home button click bubbles to its split pane", async () => {
  vi.spyOn(runtime, "capabilities").mockReturnValue({ ...runtime.capabilities(), cloudDiscovery: true });
  const paneId = "home:discovery";
  app.addPane(rootId, "right", { id: paneId, type: "home", label: "" });
  await settle();
  target.querySelector<HTMLButtonElement>(".terminal-split-layout .source-trigger")!.click();
  await settle();
  target.querySelector<HTMLButtonElement>(".terminal-split-layout .add-source")!.click();
  await settle();
  expect(app.settingsActive()).toBe(true);
  expect(app.settingsPage()).toBe("dynamic-discovery");
  expect(target.querySelector("#discovery-refresh-title")).not.toBeNull();
  app.closeSettings();
  await settle();
  expect(app.activePaneId()).toBe(paneId);
  expect(app.terminalConnectionStatus(rootId)).toBe("connected");
});

it.each([false, true])("drains the final SSH output before the disconnect banner (immediate reconnect=%s)", async reconnect => {
  const terminal = mocks.Terminal.instances[0];
  const sessionId = app.sessionIdForTab(rootId);
  const receive = (name: string, payload?: string) => mocks.listen.mock.calls
    .find(([event]) => event === `ssh:${name}:${sessionId}`)![1]({ payload });
  const write = terminal.write.bind(terminal);
  let parsed!: () => void;
  vi.spyOn(terminal, "write").mockImplementationOnce((data, callback) => {
    write(data);
    parsed = callback!;
  });
  receive("data", btoa("result: "));
  receive("data", btoa("last line\r\n"));
  receive("close");
  receive("data", btoa("stale output"));
  if (reconnect) terminal.input("\r");
  expect(terminal.output.textContent).not.toContain("Disconnected");
  expect(terminal.output.textContent).not.toContain("Reconnecting");
  parsed();
  await vi.waitFor(() => expect(terminal.output.textContent).toMatch(/result: last line[\s\S]*Disconnected/));
  expect(terminal.output.textContent).not.toContain("stale output");
  if (reconnect) {
    await vi.waitFor(() => expect(app.terminalConnectionStatus(rootId)).toBe("connected"));
    expect(app.sessionIdForTab(rootId)).not.toBe(sessionId);
    expect(terminal.output.textContent).toMatch(/Disconnected[\s\S]*Reconnecting/);
  }
});

it("opens native AWS without a local PTY and routes input, output, errors, and close by session", async () => {
  const previous = mocks.invoke.getMockImplementation()!;
  mocks.invoke.mockImplementation(async (command, args) => command === "aws_ssm_open" ? args.sessionId : previous(command, args));
  const nativeId = "aws_native:session";
  const spec = { type: "aws_native", source_id: "native-source", region: "us-east-1", instance_id: "i-0123456789abcdef0", account_id: "123456789012" };
  app.addTab({ id: nativeId, type: "aws_native", label: "Native EC2", meta: { connectorSpec: JSON.stringify(spec) } });
  await vi.waitFor(() => expect(app.terminalConnectionStatus(nativeId)).toBe("connected"));
  const sessionId = app.sessionIdForTab(nativeId)!;
  expect(mocks.invoke).toHaveBeenCalledWith("aws_ssm_open", {
    sourceId: spec.source_id, region: spec.region, instanceId: spec.instance_id,
    accountId: spec.account_id, cols: 80, rows: 24, sessionId,
  });
  expect(mocks.invoke.mock.calls.some(([command]) => command.startsWith("pty_"))).toBe(false);
  const terminal = mocks.Terminal.instances.find(instance => instance.output.closest(".pane")?.getAttribute("data-tab-id") === nativeId)
    ?? mocks.Terminal.instances[mocks.Terminal.instances.length - 1]!;
  terminal.input("pwd\r");
  expect(mocks.invoke).toHaveBeenCalledWith("aws_ssm_write", { sessionId, data: Array.from(new TextEncoder().encode("pwd\r")) });
  const receive = (name: string, payload?: unknown) => mocks.listen.mock.calls.find(([event]) => event === `${name}:${sessionId}`)![1]({ payload });
  receive("ssm:data", btoa("/home/ssm-user\r\n"));
  await vi.waitFor(() => expect(terminal.output.textContent).toContain("/home/ssm-user"));
  receive("ssm:error", '__rssh_err__|{"code":"aws_ssm_connect_failed","params":{}}');
  expect(toast.error).toHaveBeenCalledWith(expect.stringMatching(/^Could not connect to the SSM session/));
  receive("ssm:close");
  await vi.waitFor(() => expect(app.terminalConnectionStatus(nativeId)).toBe("disconnected"));
  expect(mocks.invoke).toHaveBeenCalledWith("aws_ssm_close", { sessionId });
  expect(mocks.invoke.mock.calls.some(([command]) => command.startsWith("pty_"))).toBe(false);
});

it.each([true, false])("uses the discovery tag for the SSH over SSM tab and optional waves (enabled=%s)", async (enabled) => {
  const previous = mocks.invoke.getMockImplementation()!;
  mocks.invoke.mockImplementation(async (command, args) => command === "aws_ssh_connect" ? args.sessionId : previous(command, args));
  const tag = { color: "#E05868", terminal_waves_enabled: enabled };
  app.connectDynamicTarget({
    id: "ec2", source_id: "source", source_name: "AWS", platform: "aws_native", name: "Tagged EC2", sub: "us-east-1",
    connector_spec: { type: "aws_native", source_id: "source", region: "us-east-1", instance_id: "i-0123", account_id: "123456789012" },
  }, undefined, { credential_id: "cred", document_name: "ssh-session-mgmt" }, tag);
  const id = app.activeTabId();
  tag.color = "#123456";
  await vi.waitFor(() => expect(app.terminalConnectionStatus(id)).toBe("connected"));
  const icon = target.querySelector('.sb-item[title="Tagged EC2"] .sb-icon');
  expect(icon?.getAttribute("style")).toContain("#E05868");
  const wave = target.querySelector<HTMLElement>(".environment-wave");
  if (enabled) expect(wave?.style.getPropertyValue("--group-wave-color")).toBe("#E05868");
  else expect(wave).toBeNull();
});

it("opens SSH over SSM with the selected credential and uses SSH events and input", async () => {
  const previous = mocks.invoke.getMockImplementation()!;
  mocks.invoke.mockImplementation(async (command, args) => command === "aws_ssh_connect" ? args.sessionId : previous(command, args));
  const awsTarget = { source_id: "source", region: "us-east-1", instance_id: "i-0123",
    account_id: "123456789012", credential_id: "cred", document_name: "ssh-session-mgmt" };
  const id = "ssh:aws-instance";
  app.addTab({ id, type: "ssh", label: "EC2", meta: { awsSshTarget: JSON.stringify(awsTarget) } });
  await vi.waitFor(() => expect(app.terminalConnectionStatus(id)).toBe("connected"));
  const sessionId = app.sessionIdForTab(id)!;
  expect(mocks.invoke).toHaveBeenCalledWith("aws_ssh_connect", { target: awsTarget, logSessionId: id, cols: 80, rows: 24, sessionId });
  expect(mocks.listen).toHaveBeenCalledWith(`ssh:host_key_prompt:${sessionId}`, expect.any(Function));
  mocks.Terminal.instances[mocks.Terminal.instances.length - 1]!.input("pwd\r");
  expect(mocks.invoke).toHaveBeenCalledWith("ssh_write", { sessionId, data: [112, 119, 100, 13] });
});

describe("native terminal selection handle context menus", () => {
  it("reads the clipboard on a native paste request and preserves bracketed paste", async () => {
    vi.spyOn(runtime, "capabilities").mockReturnValue({ ...runtime.capabilities(), nativeClipboard: true });
    const previous = mocks.invoke.getMockImplementation()!;
    mocks.invoke.mockImplementation(async (command, args) => command === "clipboard_read" ? "echo '你好'\nnext" : previous(command, args));
    const terminal = mocks.Terminal.instances[0];
    terminal.modes.bracketedPasteMode = true;
    const host = terminal.output.closest<HTMLElement>(".xterm-host")!;
    const sessionId = app.sessionIdForTab(rootId)!;
    mocks.invoke.mockClear();
    host.dispatchEvent(new CustomEvent(`terminal:paste:${sessionId}`, { detail: { readClipboard: true } }));
    await vi.waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith("ssh_write", {
      sessionId, data: Array.from(new TextEncoder().encode("\x1b[200~echo '你好'\rnext\x1b[201~")),
    }));
    expect(mocks.invoke.mock.calls.filter(([command]) => command === "clipboard_read")).toHaveLength(1);
    expect(mocks.invoke.mock.calls.filter(([command]) => command === "ssh_write")).toHaveLength(1);
  });

  it.each(["workspace", "settings", "disconnect", "close"])("discards clipboard text when %s changes while permission is pending", async (change) => {
    vi.spyOn(runtime, "capabilities").mockReturnValue({ ...runtime.capabilities(), nativeClipboard: true });
    const previous = mocks.invoke.getMockImplementation()!;
    let finishRead!: (text: string) => void;
    mocks.invoke.mockImplementation((command, args) => command === "clipboard_read"
      ? new Promise<string>(resolve => { finishRead = resolve; }) : previous(command, args));
    const host = mocks.Terminal.instances[0].output.closest<HTMLElement>(".xterm-host")!;
    const sessionId = app.sessionIdForTab(rootId)!;
    mocks.invoke.mockClear();
    host.dispatchEvent(new CustomEvent(`terminal:paste:${sessionId}`, { detail: { readClipboard: true } }));
    expect(mocks.invoke).toHaveBeenCalledWith("clipboard_read");
    if (change === "workspace") app.setActiveWorkspace("home");
    if (change === "settings") app.openSettings();
    if (change === "disconnect") mocks.listen.mock.calls.find(([name]) => name === `ssh:close:${sessionId}`)![1]({ payload: null });
    if (change === "close") app.closeTab(rootId);
    await settle();
    finishRead("must not send");
    await settle();
    expect(mocks.invoke.mock.calls.some(([command]) => command === "ssh_write")).toBe(false);
  });

  it("reports a denied native clipboard request without writing terminal input", async () => {
    vi.spyOn(runtime, "capabilities").mockReturnValue({ ...runtime.capabilities(), nativeClipboard: true });
    const previous = mocks.invoke.getMockImplementation()!;
    mocks.invoke.mockImplementation(async (command, args) => {
      if (command === "clipboard_read") throw new Error("Clipboard access denied");
      return previous(command, args);
    });
    const host = mocks.Terminal.instances[0].output.closest<HTMLElement>(".xterm-host")!;
    const sessionId = app.sessionIdForTab(rootId)!;
    mocks.invoke.mockClear();
    host.dispatchEvent(new CustomEvent(`terminal:paste:${sessionId}`, { detail: { readClipboard: true } }));
    await vi.waitFor(() => expect(toast.error).toHaveBeenCalledWith(expect.stringContaining("Clipboard access denied")));
    expect(mocks.invoke.mock.calls.some(([command]) => command === "ssh_write")).toBe(false);
  });

  it.each([false, true])("routes native paste to the selected session with bracketed paste=%s", async (bracketed) => {
    const terminal = mocks.Terminal.instances[0];
    terminal.modes.bracketedPasteMode = bracketed;
    const host = terminal.output.closest<HTMLElement>(".xterm-host")!;
    const sessionId = app.sessionIdForTab(rootId)!;
    expect(host.dataset.terminalSession).toBe(sessionId);
    const before = terminal.output.textContent;
    mocks.invoke.mockClear();
    host.dispatchEvent(new CustomEvent(`terminal:paste:${sessionId}`, {
      detail: { text: "echo '你好'\r\nprintf done" },
    }));
    const text = "echo '你好'\rprintf done";
    expect(mocks.invoke).toHaveBeenCalledExactlyOnceWith("ssh_write", {
      sessionId,
      data: Array.from(new TextEncoder().encode(bracketed ? `\x1b[200~${text}\x1b[201~` : text)),
    });
    expect(terminal.output.textContent).toBe(before);
  });

  it("pastes into a visible split without requiring a preceding activation click", async () => {
    const host = mocks.Terminal.instances[0].output.closest<HTMLElement>(".xterm-host")!;
    const sessionId = app.sessionIdForTab(rootId)!;
    app.addPane(rootId, "right", { id: "home:paste-split", type: "home", label: "Home", meta: {} });
    await settle();
    expect(app.activePaneId()).not.toBe(rootId);
    mocks.invoke.mockClear();
    host.dispatchEvent(new CustomEvent(`terminal:paste:${sessionId}`, { detail: { text: "selected split" } }));
    expect(mocks.invoke).toHaveBeenCalledExactlyOnceWith("ssh_write", {
      sessionId, data: Array.from(new TextEncoder().encode("selected split")),
    });
  });

  it("rejects stale-session, hidden-workspace, and disconnected native paste", async () => {
    const host = mocks.Terminal.instances[0].output.closest<HTMLElement>(".xterm-host")!;
    const sessionId = app.sessionIdForTab(rootId)!;
    mocks.invoke.mockClear();
    host.dispatchEvent(new CustomEvent("terminal:paste:old-session", { detail: { text: "old" } }));
    app.setActiveWorkspace("home");
    host.dispatchEvent(new CustomEvent(`terminal:paste:${sessionId}`, { detail: { text: "other workspace" } }));
    app.setActiveWorkspace(rootId);
    app.openSettings();
    host.dispatchEvent(new CustomEvent(`terminal:paste:${sessionId}`, { detail: { text: "hidden" } }));
    expect(mocks.invoke.mock.calls.some(([command]) => command === "ssh_write")).toBe(false);
    app.closeSettings();
    const close = mocks.listen.mock.calls.find(([name]) => name === `ssh:close:${sessionId}`)!;
    close[1]({ payload: null });
    host.dispatchEvent(new CustomEvent(`terminal:paste:${sessionId}`, { detail: { text: "closed" } }));
    await settle();
    expect(host.dataset.terminalSession).toBeUndefined();
    expect(mocks.invoke.mock.calls.some(([command]) => command === "ssh_write")).toBe(false);
  });

  it("shows native clipboard failures without writing terminal input", () => {
    const host = mocks.Terminal.instances[0].output.closest<HTMLElement>(".xterm-host")!;
    const sessionId = app.sessionIdForTab(rootId)!;
    mocks.invoke.mockClear();
    host.dispatchEvent(new CustomEvent(`terminal:paste:${sessionId}`, { detail: { error: "Access denied" } }));
    expect(toast.error).toHaveBeenCalledWith(t("error.window_clipboard_failed", { op: "read", err: "Access denied" }));
    expect(mocks.invoke).not.toHaveBeenCalled();
  });

  it("captures the opening selection, switches the destination, and returns focus to the terminal", async () => {
    const backend = mocks.invoke.getMockImplementation()!;
    const reports = [
      { id: "current", title: "Gateway investigation", createdAt: 10, isCurrent: true },
      { id: "other", title: "Response timing", createdAt: 5, isCurrent: false },
    ];
    mocks.invoke.mockImplementation(async (command, args) => {
      if (command === "list_incident_reports") return reports;
      if (command === "capture_incident_excerpt") {
        return reports.map(r => ({ ...r, isCurrent: r.id === args.target.existing }));
      }
      return backend(command, args);
    });
    const terminal = mocks.Terminal.instances[0];
    const text = "  request\n response  ";
    vi.spyOn(terminal, "getSelection").mockReturnValue(text);
    const focus = vi.spyOn(terminal, "focus");
    await app.setRightClickAction("menu");
    terminal.output.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, button: 2 }));
    const find = (label: string) => [...target.querySelectorAll<HTMLButtonElement>(".ctx-item")]
      .find(btn => btn.querySelector(".ctx-label")?.textContent === label);
    const current = t("report.add", { name: reports[0].title });
    await vi.waitFor(() => expect(find(current)?.disabled).toBe(false));
    const parent = find(current)!.parentElement!;
    expect(parent.previousElementSibling).toBe(find(t("tab.context.add_to_snippets")));
    expect(parent.querySelector(".ctx-submenu")?.lastElementChild).toBe(find(t("report.create")));
    find("Response timing")!.click();
    await vi.waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith("capture_incident_excerpt", expect.objectContaining({
      target: { existing: "other" },
      excerpt: { sessionId: app.sessionIdForTab(rootId), sessionName: "Existing session", text },
    })));
    expect(focus).toHaveBeenCalled();
    expect(target.querySelector(".ctx-menu")).toBeNull();
    expect(toast.success).toHaveBeenCalledWith(t("report.added", { name: "Response timing", preview: "request response" }));
  });

  it("opens snippets for the right-clicked terminal after a workspace shortcut", async () => {
    const other = "ssh:other-workspace";
    const invoke = mocks.invoke.getMockImplementation()!;
    mocks.invoke.mockImplementation(async (command, args) => {
      if (command === "load_snippets") return [{ name: "Location", command: "pwd" }];
      if (command === "load_recent_commands") return [];
      if (command === "ssh_connect" && args.logSessionId === other) return args.sessionId;
      return invoke(command, args);
    });
    app.addTab({ id: other, type: "ssh", label: "Other", meta: { profileId: "profile:other" } });
    await vi.waitFor(() => expect(app.terminalConnectionStatus(other)).toBe("connected"));
    app.setActiveWorkspace(rootId);
    await app.setRightClickAction("menu");
    const pane = mocks.Terminal.instances[0].output.closest<HTMLElement>(".pane")!;
    pane.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, button: 2 }));
    await settle();

    const digit = app.workspaceTabs().findIndex(tab => tab.id === other) + 1;
    window.dispatchEvent(new KeyboardEvent("keydown", {
      code: "Digit" + digit, metaKey: isMac, altKey: !isMac, cancelable: true,
    }));
    await settle();
    expect(app.activeWorkspaceId()).toBe(other);
    const snippets = [...target.querySelectorAll<HTMLButtonElement>(".ctx-item")]
      .find(button => button.querySelector(".ctx-label")?.textContent === t("tab.context.snippets"))!;
    snippets.click();
    await vi.waitFor(() => expect(target.querySelector(".picker-item")).not.toBeNull());
    expect(app.snippetPickerTargetId()).toBe(rootId);
    target.querySelector<HTMLButtonElement>(".picker-item")!.click();
    await vi.waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith("ssh_write", {
      sessionId: app.sessionIdForTab(rootId), data: Array.from(new TextEncoder().encode("pwd")),
    }));
    expect(app.activeWorkspaceId()).toBe(rootId);
  });

  it("quick-adds selected text as a plain snippet without opening the parameter editor", async () => {
    const command = "echo view😀 \"${HOME}\" '{{.Names}}'";
    vi.spyOn(mocks.Terminal.instances[0], "getSelection").mockReturnValue(command);
    await app.setRightClickAction("menu");
    const pane = target.querySelector<HTMLElement>(".terminal-split-layout > .pane")!;
    pane.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, button: 2 }));
    await settle();
    const add = [...target.querySelectorAll<HTMLButtonElement>(".ctx-item")]
      .find(button => button.textContent?.includes(t("tab.context.add_to_snippets")))!;
    add.click();
    await vi.waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith("update_snippet", {
      snippet: { name: "echo view😀", command },
    }));
    expect(app.settingsActive()).toBe(false);
    expect(app.snippetPickerOpen()).toBe(false);
  });

  it.each(["terminal output", "pane"])("keeps handle drags on %s native, then accepts mouse and keyboard menus", async (area) => {
    await app.setRightClickAction("menu");
    const output = mocks.Terminal.instances[0].output;
    const pane = output.closest<HTMLElement>(".pane")!;
    const menuTarget = area === "terminal output" ? output : pane;
    output.textContent = "selected terminal output";

    output.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true, pointerType: "touch" }));
    output.dispatchEvent(new PointerEvent("pointerup", { bubbles: true, pointerType: "touch" }));
    const selection = window.getSelection()!;
    const range = document.createRange();
    range.setStart(output.firstChild!, 0);
    range.setEnd(output.firstChild!, 8);
    selection.addRange(range);
    expect(selection.toString()).toBe("selected");
    const initialMenu = new PointerEvent("contextmenu", {
      bubbles: true, cancelable: true, pointerType: "touch", button: 2,
    });
    output.dispatchEvent(initialMenu);
    await settle();
    expect(initialMenu.defaultPrevented).toBe(false);
    expect(target.querySelector(".ctx-menu")).toBeNull();

    // Android's native handles extend the DOM selection without a pointerdown
    // in the page. Older WebViews then dispatch a mouse-tagged contextmenu.
    for (const [index, sourceCapabilities] of [undefined, null, { firesTouchEvents: false }].entries()) {
      range.setEnd(output.firstChild!, 10 + index * 5);
      const selectedText = selection.toString();
      expect(selectedText).toBe(output.textContent.slice(0, 10 + index * 5));
      const event = new PointerEvent("contextmenu", {
        bubbles: true, cancelable: true, pointerType: "mouse", button: 2,
      });
      if (sourceCapabilities !== undefined) {
        Object.defineProperty(event, "sourceCapabilities", { value: sourceCapabilities });
      }
      menuTarget.dispatchEvent(event);
      await settle();
      expect(target.querySelector(".ctx-menu")).toBeNull();
      expect(event.defaultPrevented).toBe(false);
      expect(selection.toString()).toBe(selectedText);
    }

    // A real mouse supplies its own pointerdown and must regain the pane menu.
    menuTarget.dispatchEvent(new PointerEvent("pointerdown", {
      bubbles: true, pointerType: "mouse", button: 2,
    }));
    const mouseMenu = new PointerEvent("contextmenu", {
      bubbles: true, cancelable: true, pointerType: "mouse", button: 2,
    });
    menuTarget.dispatchEvent(mouseMenu);
    await settle();
    expect(target.querySelector(".ctx-menu")).not.toBeNull();
    expect(mouseMenu.defaultPrevented).toBe(true);
    target.querySelector<HTMLElement>(".ctx-backdrop")!.click();
    await settle();

    // The keyboard context-menu key also supersedes the previous touch source.
    output.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true, pointerType: "touch" }));
    menuTarget.dispatchEvent(new KeyboardEvent("keydown", { bubbles: true, key: "ContextMenu" }));
    const keyboardMenu = new MouseEvent("contextmenu", { bubbles: true, cancelable: true });
    menuTarget.dispatchEvent(keyboardMenu);
    await settle();
    expect(target.querySelector(".ctx-menu")).not.toBeNull();
    expect(keyboardMenu.defaultPrevented).toBe(true);
  });
});

describe("SSH terminal prompts", () => {
  const tabId = "ssh:interactive";
  const password = { prompt: "Password: ", echo: false };
  const code = { prompt: "Code: ", echo: true };

  function receive(event: string, payload: unknown) {
    mocks.listen.mock.calls.find(([name]) => name === event + ":" + firstPaneAttempt)![1]({ payload });
  }

  beforeEach(async () => {
    app.addTab({ id: tabId, type: "ssh", label: "Interactive", meta: { profileId: "test" } });
    await vi.waitFor(() => expect(firstPaneAttempt).toBeTruthy());
  });

  it("announces each active question without exposing answers or changing the terminal label", async () => {
    const terminal = mocks.Terminal.instances[1];
    const id = terminal.textarea.getAttribute("aria-describedby");
    // WebKit flattens descendants of a button in the macOS accessibility tree.
    expect(terminal.textarea.closest('button, [role="button"]')).toBeNull();
    expect(id).toBeTruthy();
    expect(mocks.Terminal.instances[0].textarea.getAttribute("aria-describedby")).not.toBe(id);
    const status = document.getElementById(id!)!;
    expect(status.getAttribute("aria-live")).toBe("polite");
    expect(status.textContent).toBe("");
    receive("ssh:auth_prompt", { name: "Login", instructions: "Verify\x07 account", prompts: [password, password, code] });
    await settle();
    const first = status.querySelector("span");
    expect(status.textContent).toMatch(/Login\s+Verify account\s+Password:/);
    expect(terminal.textarea.closest(".hidden-answer")).not.toBeNull();
    terminal.input("private-answer");
    await settle();
    expect(status.textContent).not.toContain("private-answer");
    terminal.input("\r");
    await settle();
    expect(status.querySelector("span")).not.toBe(first);
    expect(status.textContent).toContain("Password:");
    app.setActiveWorkspace(rootId);
    await settle();
    expect(status.textContent).toBe("");
    app.setActiveWorkspace(tabId);
    await settle();
    expect(status.textContent).toContain("Password:");
    terminal.input("again\r");
    await settle();
    expect(terminal.textarea.closest(".hidden-answer")).toBeNull();
    expect(status.textContent).toContain("Code:");
    expect(status.textContent).not.toMatch(/Password|private-answer|again/);
    terminal.input("\x03");
    await settle();
    expect(status.textContent).toBe("");
    expect(terminal.textarea.getAttribute("aria-label")).toBe("Terminal input");
  });

  it("keeps the cursor at the prompt when xterm is still parsing handshake logs", async () => {
    const terminal = mocks.Terminal.instances[1];
    const write = terminal.write.bind(terminal);
    let parsed!: () => void;
    vi.spyOn(terminal, "write").mockImplementationOnce((data, callback) => {
      write(data);
      parsed = callback!;
    });
    receive("ssh:data", btoa("Connected\r\n"));
    receive("ssh:data", btoa("Authenticating\r\n"));
    receive("ssh:auth_prompt", { prompts: [password] });
    parsed();
    await settle();
    expect(terminal.output.textContent).toMatch(/Connected\r\nAuthenticating\r\n\s*Password: $/);
  });

  it("lets xterm handle a paste without also inserting the password in its accessible textarea", () => {
    const terminal = mocks.Terminal.instances[1];
    const paste = () => {
      const event = new ClipboardEvent("paste", { cancelable: true, clipboardData: new DataTransfer() });
      terminal.textarea.dispatchEvent(event);
      return event.defaultPrevented;
    };
    receive("ssh:auth_prompt", { prompts: [password, code] });
    expect(paste()).toBe(true);
    terminal.input("secret\r");
    expect(paste()).toBe(false);
  });

  it("asks in order, echoes only public answers and submits once per server request", async () => {
    const terminal = mocks.Terminal.instances[1];
    receive("ssh:auth_prompt", { name: "Login", instructions: "Step 1\nStep 2", prompts: [password, code] });
    await settle();
    expect(target.querySelector(".auth-dialog")).toBeNull();
    expect(terminal.output.textContent).toContain("Login\r\nStep 1\r\nStep 2\r\nPassword: ");
    expect(terminal.output.textContent).not.toContain("Code:");
    expect(terminal.output.closest(".term-wrap")?.classList.contains("hide-composition")).toBe(true);
    terminal.input("secret😀\x7f");
    terminal.input("\x1b[D");
    terminal.input("\x1b[3~");
    terminal.input("\r");
    await settle();
    expect(terminal.output.closest(".term-wrap")?.classList.contains("hide-composition")).toBe(false);
    expect(terminal.output.textContent).not.toContain("secret");
    expect(terminal.output.textContent).toContain("Password: \r\nCode: ");
    expect(mocks.invoke).not.toHaveBeenCalledWith("ssh_auth_respond", expect.anything());
    terminal.input("123\r");
    expect(terminal.output.textContent).toContain("Code: \x1b7123\r\n");
    receive("ssh:auth_prompt", { name: "", instructions: "Approved", prompts: [] });
    expect(terminal.output.textContent).toContain("Approved");
    receive("ssh:auth_prompt", { name: "", instructions: "", prompts: [password] });
    terminal.input("again\r");
    expect(mocks.invoke.mock.calls.filter(([cmd]) => cmd === "ssh_auth_respond")).toEqual([
      ["ssh_auth_respond", { tabId: firstPaneAttempt, responses: ["secret", "123"] }],
      ["ssh_auth_respond", { tabId: firstPaneAttempt, responses: [] }],
      ["ssh_auth_respond", { tabId: firstPaneAttempt, responses: ["again"] }],
    ]);
    expect(mocks.invoke).not.toHaveBeenCalledWith("ssh_write", expect.anything());
  });

  it.each(["Login:", "用户名", "Long\r\nLogin:"])("keeps a full-width prompt intact on backspace (%s)", async prompt => {
    const { Terminal } = await vi.importActual<typeof import("@xterm/xterm")>("@xterm/xterm");
    const screen = new Terminal({ cols: 6, rows: 5, allowProposedApi: true });
    const terminal = mocks.Terminal.instances[1];
    terminal.cols = screen.cols;
    Object.defineProperty(terminal.buffer, "active", { get: () => screen.buffer.active });
    vi.spyOn(terminal, "write").mockImplementation((data, done) => screen.write(data, done));
    try {
      receive("ssh:auth_prompt", { prompts: [{ prompt, echo: true }] });
      terminal.input("a");
      await new Promise<void>(resolve => screen.write("", resolve));
      terminal.input("\x7f");
      terminal.input("X\r");
      await vi.waitFor(() => expect(mocks.invoke).toHaveBeenCalledWith("ssh_auth_respond", {
        tabId: firstPaneAttempt, responses: ["X"],
      }));
      await new Promise<void>(resolve => screen.write("", resolve));
      const lines = prompt.split("\r\n");
      lines.forEach((line, i) => expect(screen.buffer.active.getLine(i + 1)?.translateToString(true)).toBe(line));
      expect(screen.buffer.active.getLine(lines.length + 1)?.translateToString(true)).toBe("X");
    } finally {
      screen.dispose();
    }
  });

  it("keeps fast answers and ignores a late cursor save after moving to a hidden question", async () => {
    const terminal = mocks.Terminal.instances[1];
    const write = terminal.write.bind(terminal);
    let parsed!: () => void;
    vi.spyOn(terminal, "write").mockImplementation((data, callback) => {
      write(data);
      if (data === code.prompt) parsed = callback!;
      else callback?.();
    });
    receive("ssh:auth_prompt", { prompts: [code, password] });
    terminal.input("12\x7f3\r");
    terminal.input("secret");
    parsed();
    terminal.input("\r");
    expect(terminal.output.textContent).toContain("Code: 13\r\nPassword: \r\n");
    expect(mocks.invoke).toHaveBeenCalledWith("ssh_auth_respond", {
      tabId: firstPaneAttempt, responses: ["13", "secret"],
    });
  });

  it("keeps the displayed answer in sync after deleting wide and combining characters", async () => {
    const { Terminal } = await vi.importActual<typeof import("@xterm/xterm")>("@xterm/xterm");
    const screen = new Terminal({ cols: 10, rows: 5, allowProposedApi: true });
    const terminal = mocks.Terminal.instances[1];
    const before = terminal.output.textContent!.length;
    try {
      receive("ssh:auth_prompt", { prompts: [{ prompt: "User: ", echo: true }] });
      terminal.input("中\x7fe\u0301\x7f1234\x7f\x7fX\r");
      await new Promise<void>(resolve => screen.write(terminal.output.textContent!.slice(before), resolve));
      expect(screen.buffer.active.getLine(1)?.translateToString(true)).toBe("User: e12X");
      expect(screen.buffer.active.getLine(2)?.translateToString(true)).toBe("");
      expect(mocks.invoke).toHaveBeenCalledWith("ssh_auth_respond", { tabId: firstPaneAttempt, responses: ["e12X"] });
    } finally {
      screen.dispose();
    }
  });

  it("renders server text without terminal controls and cancels a partially answered challenge", () => {
    const terminal = mocks.Terminal.instances[1];
    const before = terminal.output.textContent!.length;
    receive("ssh:auth_prompt", {
      name: "\x1b[2JLogin", instructions: "\x9d52;c;test\x07", prompts: [password, { ...code, prompt: "\x1b[6nCode: " }],
    });
    terminal.input("secret\r");
    app.setCtrl(true);
    terminal.input("c");
    terminal.input("ignored\r");
    const output = terminal.output.textContent!.slice(before).replace("\x1b7", "");
    expect(output).not.toMatch(/[\x07\x1b\x9d]|secret|ignored/);
    expect(output).toContain("Code: ^C");
    expect(mocks.invoke).toHaveBeenCalledWith("ssh_auth_cancel", { tabId: firstPaneAttempt });
    expect(mocks.invoke).not.toHaveBeenCalledWith("ssh_auth_respond", expect.anything());
  });

  it("binds clipboard reads to the question that requested them", async () => {
    const terminal = mocks.Terminal.instances[1];
    vi.spyOn(runtime, "capabilities").mockReturnValue({ ...runtime.capabilities(), nativeClipboard: true });
    const previous = mocks.invoke.getMockImplementation()!;
    let finishRead!: (text: string) => void;
    mocks.invoke.mockImplementation((command, args) => command === "clipboard_read"
      ? new Promise<string>(resolve => { finishRead = resolve; }) : previous(command, args));
    receive("ssh:auth_prompt", { name: "", instructions: "", prompts: [password, code] });
    const first = app.terminalPaste(tabId);
    finishRead("pasted");
    await first;
    const second = app.terminalPaste(tabId);
    terminal.input("\r");
    finishRead("stale");
    await second;
    terminal.input("42\r");
    expect(terminal.output.textContent).not.toMatch(/pasted|stale/);
    expect(mocks.invoke).toHaveBeenCalledWith("ssh_auth_respond", { tabId: firstPaneAttempt, responses: ["pasted", "42"] });
    expect(mocks.invoke).not.toHaveBeenCalledWith("ssh_write", expect.anything());
  });

  it("routes native selection paste only to the question that opened the menu", async () => {
    const terminal = mocks.Terminal.instances[1];
    const host = terminal.output.closest<HTMLElement>(".xterm-host")!;
    vi.spyOn(runtime, "capabilities").mockReturnValue({ ...runtime.capabilities(), nativeClipboard: true });
    const previous = mocks.invoke.getMockImplementation()!;
    let finishRead!: (text: string) => void;
    mocks.invoke.mockImplementation((command, args) => command === "clipboard_read"
      ? new Promise<string>(resolve => { finishRead = resolve; }) : previous(command, args));
    receive("ssh:auth_prompt", { prompts: [password, code] });
    await settle();
    const first = host.dataset.terminalSession;
    expect(first).toBeTruthy();
    host.dispatchEvent(new CustomEvent(`terminal:paste:${first}`, { detail: { text: "pasted" } }));
    host.dispatchEvent(new CustomEvent(`terminal:paste:${first}`, { detail: { readClipboard: true } }));
    terminal.input("\r");
    finishRead("late");
    await settle();
    const second = host.dataset.terminalSession;
    expect(second).toBeTruthy();
    expect(second).not.toBe(first);
    host.dispatchEvent(new CustomEvent(`terminal:paste:${first}`, { detail: { text: "stale" } }));
    host.dispatchEvent(new CustomEvent(`terminal:paste:${second}`, { detail: { text: "42\r" } }));
    await settle();
    expect(host.dataset.terminalSession).toBeUndefined();
    expect(terminal.output.textContent).not.toMatch(/pasted|late|stale/);
    expect(mocks.invoke).toHaveBeenCalledWith("ssh_auth_respond", { tabId: firstPaneAttempt, responses: ["pasted", "42"] });
    expect(mocks.invoke).not.toHaveBeenCalledWith("ssh_write", expect.anything());
  });

  async function startPasswordComposition() {
    const terminal = mocks.Terminal.instances[1];
    const helper = terminal.textarea;
    const view = document.createElement("div");
    view.className = "composition-view";
    helper.after(view);
    receive("ssh:auth_prompt", { prompts: [password] });
    await settle();
    view.classList.add("active");
    helper.dispatchEvent(new Event("compositionstart"));
    helper.value = view.textContent = "unfinished";
    helper.dispatchEvent(new Event("compositionupdate"));
    return { terminal, helper, view };
  }

  it.each(["commit", "cancel"])("keeps a password private through a late IME %s after timeout", async (action) => {
    const { terminal, helper, view } = await startPasswordComposition();
    rejectConnection!(new Error("timeout"));
    await vi.waitFor(() => expect(app.terminalConnectionStatus(tabId)).toBe("disconnected"));
    expect(helper.value).toBe("");
    expect(view.textContent).toBe("");
    expect(view.closest(".hide-composition")).not.toBeNull();
    expect(helper.closest(".hidden-answer")).not.toBeNull();
    expect(document.getElementById(helper.getAttribute("aria-describedby")!)!.textContent).toBe("");

    // xterm updates its own overlay and queues onData before our compositionend listener.
    helper.value = view.textContent = "late-answer";
    helper.dispatchEvent(new Event("compositionupdate"));
    expect(view.closest(".hide-composition")).not.toBeNull();
    view.classList.remove("active");
    if (action === "commit") setTimeout(() => terminal.input("late-answer"), 0);
    helper.dispatchEvent(new Event("compositionend"));
    await new Promise(resolve => setTimeout(resolve, 0));
    expect(view.closest(".hide-composition")).toBeNull();
    expect(helper.closest(".hidden-answer")).toBeNull();
    expect(helper.value).toBe("");
    expect(view.textContent).toBe("");
    expect(app.terminalConnectionStatus(tabId)).toBe("disconnected");
    expect(terminal.output.textContent).not.toMatch(/unfinished|late-answer|Reconnecting/);
    terminal.input("\r");
    await vi.waitFor(() => expect(app.terminalConnectionStatus(tabId)).toBe("connected"));
    expect(mocks.invoke).not.toHaveBeenCalledWith("ssh_auth_respond", expect.anything());
    expect(mocks.invoke).not.toHaveBeenCalledWith("ssh_write", expect.anything());
  });

  it("ignores a cancelled composition even when xterm flushes it on the next keydown", async () => {
    const { terminal, helper, view } = await startPasswordComposition();
    rejectConnection!(new Error("timeout"));
    await vi.waitFor(() => expect(app.terminalConnectionStatus(tabId)).toBe("disconnected"));
    view.classList.remove("active");
    terminal.input("");
    await settle();
    expect(helper.closest(".hidden-answer")).toBeNull();
    expect(terminal.output.textContent).not.toContain("Reconnecting");
    terminal.input("\r");
    await vi.waitFor(() => expect(app.terminalConnectionStatus(tabId)).toBe("connected"));
  });

  it("drops the old composition if a paste completes login before the IME commits", async () => {
    const { terminal, helper, view } = await startPasswordComposition();
    terminal.input("pasted\r");
    expect(mocks.invoke).toHaveBeenCalledWith("ssh_auth_respond", { tabId: firstPaneAttempt, responses: ["pasted"] });
    resolveConnection!();
    await vi.waitFor(() => expect(app.terminalConnectionStatus(tabId)).toBe("connected"));
    view.classList.remove("active");
    helper.dispatchEvent(new Event("compositionend"));
    terminal.input("late-answer");
    expect(mocks.invoke).not.toHaveBeenCalledWith("ssh_write", expect.anything());
    terminal.input("x");
    expect(mocks.invoke).toHaveBeenCalledWith("ssh_write", { sessionId: firstPaneAttempt, data: [120] });
  });

  it("drops the active question on failure and ignores old prompts after reconnect", async () => {
    const terminal = mocks.Terminal.instances[1];
    const challenge = { name: "", instructions: "", prompts: [password] };
    receive("ssh:auth_prompt", challenge);
    terminal.input("unfinished");
    terminal.textarea.value = "unfinished";
    rejectConnection!(new Error("timeout"));
    await vi.waitFor(() => expect(app.terminalConnectionStatus(tabId)).toBe("disconnected"));
    expect(terminal.textarea.value).toBe("");
    terminal.input("\r");
    await vi.waitFor(() => expect(app.terminalConnectionStatus(tabId)).toBe("connected"));
    receive("ssh:auth_prompt", challenge);
    terminal.input("ls\r");
    expect(mocks.invoke).not.toHaveBeenCalledWith("ssh_auth_respond", expect.anything());
    expect(mocks.invoke).toHaveBeenCalledWith("ssh_write", { sessionId: app.sessionIdForTab(tabId), data: [108, 115, 13] });
  });

  it("keeps host key and passphrase input separate and cancels the pending question on close", async () => {
    const terminal = mocks.Terminal.instances[1];
    receive("ssh:host_key_prompt", { banner: "Trust? " });
    terminal.input("yes\r");
    receive("ssh:passphrase_prompt", { prompt: "Key: " });
    terminal.input("phrase\r");
    expect(terminal.output.textContent).toContain("Trust? \x1b7yes");
    expect(terminal.output.textContent).not.toContain("phrase");
    expect(mocks.invoke).toHaveBeenCalledWith("ssh_host_key_respond", { tabId: firstPaneAttempt, answer: "yes" });
    expect(mocks.invoke).toHaveBeenCalledWith("ssh_passphrase_respond", { tabId: firstPaneAttempt, passphrase: "phrase" });
    receive("ssh:auth_prompt", { name: "", instructions: "", prompts: [password] });
    app.closeTab(tabId);
    await settle();
    expect(mocks.invoke).toHaveBeenCalledWith("ssh_auth_cancel", { tabId: firstPaneAttempt });
    expect(mocks.invoke).not.toHaveBeenCalledWith("ssh_passphrase_cancel", expect.anything());
  });
});

describe("failed split connections", () => {
  it.each(["Home selection", "cloned session"])("keeps the pane and retries after a failed %s", async (entry) => {
    await app.setSplitOpensHome(entry === "Home selection");
    const rootSession = app.sessionIdForTab(rootId);
    const rootTerminal = mocks.Terminal.instances[0];
    const rootPane = target.querySelector<HTMLElement>(".terminal-split-layout > .pane")!;
    rootPane.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, button: 2 }));
    await settle();
    const splitButton = [...target.querySelectorAll<HTMLButtonElement>(".ctx-item")]
      .find((button) => button.querySelector(".ctx-label")?.textContent === t("tab.context.split"))!;
    expect(splitButton).toBeTruthy();
    splitButton.click();
    await settle();

    if (entry === "Home selection") {
      await vi.waitFor(() => expect(target.querySelector(".terminal-split-layout .card-btn")).not.toBeNull());
      target.querySelector<HTMLButtonElement>(".terminal-split-layout .card-btn")!.click();
    }
    await vi.waitFor(() => expect(rejectConnection).toBeTypeOf("function"));
    const paneId = app.paneIdsForWorkspace(rootId).find((id) => id !== rootId)!;
    app.resizeLayoutPath(rootId, [], 0.37);
    await settle();
    const splitLayout = JSON.stringify(app.layoutForWorkspace(rootId));
    const failedTerminal = mocks.Terminal.instances[1];
    const failedPane = failedTerminal.output.closest(".pane");

    rejectConnection!(new Error("Connection refused by test server"));
    await vi.waitFor(() => expect(failedTerminal.output.textContent).toContain("Connection refused by test server"));
    await settle();

    expect(app.tabs().some((tab) => tab.id === paneId)).toBe(true);
    expect(app.terminalConnectionStatus(paneId)).toBe("disconnected");
    expect(app.activePaneId()).toBe(paneId);
    expect(JSON.stringify(app.layoutForWorkspace(rootId))).toBe(splitLayout);
    expect(app.paneIdsForWorkspace(rootId)).toEqual([rootId, paneId]);
    expect(failedTerminal.output.isConnected).toBe(true);
    expect(failedPane?.textContent).toContain("Connection refused by test server");
    expect(failedPane?.textContent).toContain("Press any key to reconnect");
    expect(app.sessionIdForTab(rootId)).toBe(rootSession);
    expect(rootTerminal.disposed).toBe(false);
    expect(rootTerminal.output.closest(".pane")).toBe(rootPane);

    // Exercise TerminalPane's existing onData retry, with the real session
    // attempt/lifecycle helpers and application stores still in the path.
    failedTerminal.input("x");
    await vi.waitFor(() => expect(app.terminalConnectionStatus(paneId)).toBe("connected"));
    expect(app.sessionIdForTab(paneId)).toBeTruthy();
    expect(app.sessionIdForTab(paneId)).not.toBe(firstPaneAttempt);
    failedTerminal.setTitle("Recovered remote shell");
    expect(app.terminalTitle(paneId)).toBe("Recovered remote shell");
    expect(JSON.stringify(app.layoutForWorkspace(rootId))).toBe(splitLayout);
    expect(failedTerminal.output.closest(".pane")).toBe(failedPane);
    expect(app.sessionIdForTab(rootId)).toBe(rootSession);
    expect(mocks.invoke.mock.calls.filter(([command, args]) =>
      command === "ssh_connect" && args.logSessionId === rootId)).toHaveLength(1);
    expect(mocks.invoke.mock.calls.some(([command, args]) =>
      command === "ssh_disconnect" && args.sessionId === rootSession)).toBe(false);
  });
});
