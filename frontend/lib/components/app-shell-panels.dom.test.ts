import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import AppShell from "./AppShell.svelte";
import { rippleWidth } from "./sidebar-ripple.ts";
import { lifecycle } from "./test-fixtures/TerminalWorkspace.svelte";
import { t } from "../i18n/index.svelte.ts";
import * as app from "../stores/app.svelte.ts";
import * as ai from "../ai/store.svelte.ts";
import * as layout from "../stores/layout.svelte.ts";
import * as plugins from "../plugins/store.svelte.ts";

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("./TerminalSplitLayout.svelte", async () => import("./test-fixtures/TerminalWorkspace.svelte"));

let component: ReturnType<typeof mount> | undefined;
let stopViewport: (() => void) | undefined;

async function settle() {
  flushSync();
  await tick();
  flushSync();
}

async function resize(width: number) {
  window.innerWidth = width;
  window.dispatchEvent(new Event("resize"));
  await settle();
}

beforeEach(() => {
  invokeMock.mockReset().mockImplementation(async (command: string) => {
    if (command === "sftp_connect_session") return "sftp:compact";
    if (command === "sftp_home") return "/home/test";
    if (command === "get_setting" || command === "ai_settings_get") return null;
    return [];
  });
  lifecycle.mounted = 0;
  lifecycle.destroyed = 0;
  app.closeSettings();
  window.innerWidth = 900;
  stopViewport = layout.observeViewport();
});

afterEach(async () => {
  if (component) await unmount(component);
  component = undefined;
  stopViewport?.();
  for (const tab of app.workspaceTabs()) if (tab.id !== "home") app.closeTab(tab.id);
  ai.setPosition("right");
  plugins.setSidePosition("right");
  document.body.innerHTML = "";
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("AppShell sidebar", () => {
  async function swipeOpen(target: HTMLElement, side: "left" | "right") {
    const shell = target.querySelector(".shell")!;
    const touch = (x: number) => new Touch({
      identifier: 1, target: shell, clientX: side === "left" ? x : window.innerWidth - x,
    });
    shell.dispatchEvent(new TouchEvent("touchstart", { bubbles: true, touches: [touch(5)] }));
    shell.dispatchEvent(new TouchEvent("touchend", { bubbles: true, changedTouches: [touch(105)] }));
    await settle();
    expect(target.querySelector(".backdrop")).not.toBeNull();
  }

  it.each(["left", "right"] as const)("closes the %s swipe drawer without pinning the wide sidebar", async (side) => {
    app.setSidebarPosition(side);
    const target = document.createElement("div");
    document.body.append(target);
    component = mount(AppShell, { target });
    await settle();

    await swipeOpen(target, side);
    const toggle = target.querySelector<HTMLButtonElement>(".sidebar-footer button[aria-expanded]")!;
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    expect(toggle.title).toBe(t("sidebar.collapse"));
    toggle.click();
    await settle();
    expect(target.querySelector(".backdrop")).toBeNull();
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(app.sidebarExpanded()).toBe(false);
  });

  it.each(["left", "right"] as const)("cycles through the %s sidebar toggle in footer order", async (side) => {
    app.setSidebarPosition(side);
    app.addTab({ id: "ssh:cycle", type: "ssh", label: "Server" });
    const target = document.createElement("div");
    document.body.append(target);
    component = mount(AppShell, { target });
    await settle();
    const toggle = target.querySelector<HTMLButtonElement>(".sidebar-footer button[aria-expanded]")!;
    const cycle = async (shiftKey = false) => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Tab", ctrlKey: true, shiftKey }));
      await settle();
      return target.querySelector(".sidebar .focused");
    };
    const confirm = async () => {
      window.dispatchEvent(new KeyboardEvent("keyup", { key: "Control" }));
      await settle();
      expect(target.querySelector(".sidebar .focused, .sidebar .rippling")).toBeNull();
      expect(app.activeWorkspaceId()).toBe("ssh:cycle");
    };

    expect(await cycle()).toBe(toggle);
    expect(toggle.classList.contains("rippling")).toBe(true);
    expect(toggle.style.width).toBe(`${rippleWidth(0)}px`);
    expect(await cycle()).toBe(toggle.nextElementSibling);
    expect(toggle.style.width).toBe(`${rippleWidth(1)}px`);
    expect(await cycle(true)).toBe(toggle);
    await confirm();
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    expect(await cycle()).toBe(toggle);
    expect(target.querySelector(".sidebar .rippling")).toBeNull();
    await confirm();
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
  });

  it.each(["left", "right", "top", "bottom"] as const)("keeps input focus on toggle presses in the %s menu", async (side) => {
    vi.spyOn(app, "capabilities").mockReturnValue({ ...app.capabilities(), windowPin: true });
    app.setSidebarPosition(side);
    const target = document.createElement("div");
    document.body.append(target);
    component = mount(AppShell, { target });
    await settle();

    const preventsFocus = (selector: string) => {
      const event = new MouseEvent("mousedown", { bubbles: true, cancelable: true });
      target.querySelector(selector)!.dispatchEvent(event);
      return event.defaultPrevented;
    };
    expect(preventsFocus(`.sb-item[title="${t("window.pin")}"]`)).toBe(true);
    if (side === "left" || side === "right") expect(preventsFocus(".sb-item[aria-expanded]")).toBe(true);
    expect(preventsFocus("[data-transfers-trigger]")).toBe(false);
  });

  it("keeps the sidebar expanded across navigation without covering or remounting the terminal", async () => {
    app.setSidebarPosition("left");
    app.addTab({ id: "ssh:sidebar", type: "ssh", label: "Server" });
    const target = document.createElement("div");
    document.body.append(target);
    component = mount(AppShell, { target });
    await settle();

    const toggle = target.querySelector<HTMLButtonElement>(".sidebar-footer button[aria-expanded]")!;
    const session = target.querySelector<HTMLButtonElement>('.sidebar-list button[title="Server"]')!;
    expect(toggle).toBe(target.querySelector(".sidebar-footer button"));
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    toggle.click();
    await settle();
    target.querySelector<HTMLButtonElement>("[data-home-trigger]")!.click();
    await settle();
    session.click();
    await settle();
    expect(app.activeWorkspaceId()).toBe("ssh:sidebar");
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    expect(target.querySelector(".backdrop")).toBeNull();
    expect(session.classList.contains("fill")).toBe(true);

    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Tab", ctrlKey: true }));
    await settle();
    expect(target.querySelector(".sidebar .focused")).toBe(toggle);
    expect(target.querySelector(".sidebar .rippling")).toBeNull();
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    await settle();
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    toggle.click();
    await settle();
    expect(target.querySelector(".sidebar .fill")).toBeNull();
    expect(lifecycle).toEqual({ mounted: 1, destroyed: 0 });
  });

  it("restores the wide sidebar after changing edges or opening the compact drawer", async () => {
    app.setSidebarPosition("left");
    app.toggleSidebarExpanded();
    const target = document.createElement("div");
    document.body.append(target);
    component = mount(AppShell, { target });
    const toggle = () => target.querySelector<HTMLButtonElement>(".sidebar-footer button[aria-expanded]");
    for (const position of ["top", "bottom"] as const) {
      app.setSidebarPosition(position);
      await settle();
      expect(target.querySelector(".stripbar button[aria-expanded]")).toBeNull();
    }
    app.setSidebarPosition("right");
    await settle();
    expect(toggle()!.getAttribute("aria-expanded")).toBe("true");
    await resize(639);
    app.setSidebarPosition("left");
    await settle();
    expect(toggle()!.getAttribute("aria-expanded")).toBe("false");
    expect(target.querySelector(".sidebar .fill")).toBeNull();
    toggle()!.click();
    await settle();
    expect(target.querySelector(".backdrop")).not.toBeNull();
    expect(toggle()!.getAttribute("aria-expanded")).toBe("true");
    toggle()!.click();
    await settle();
    expect(target.querySelector(".backdrop")).toBeNull();
    await swipeOpen(target, "left");
    await resize(640);
    expect(target.querySelector(".backdrop")).toBeNull();
    expect(toggle()!.getAttribute("aria-expanded")).toBe("true");
    toggle()!.click();
  });
});

describe("AppShell compact panels", () => {
  it.each(["saved", ""])("waits for SSH profile %j instead of dialing a separate SFTP connection", async (profileId) => {
    const tabId = `ssh:proxy:${profileId}`;
    app.addTab({ id: tabId, type: "ssh", label: "Proxy", meta: { profileId, host: "internal.test", port: "3022" } });
    app.openSftp();
    const target = document.createElement("div");
    document.body.append(target);
    component = mount(AppShell, { target });
    await settle();
    expect(invokeMock.mock.calls.some(([name]) => name === "sftp_connect")).toBe(false);
    app.registerSession({ tabId, sessionId: "ssh:ready", type: "ssh" });
    await vi.waitFor(() => expect(invokeMock).toHaveBeenCalledWith("sftp_connect_session", { sessionId: "ssh:ready" }));
    app.unregisterSession(tabId);
    await settle();
    expect(invokeMock.mock.calls.some(([name]) => name === "sftp_connect")).toBe(false);
  });

  it.each([
    ["ai", "left"], ["ai", "right"], ["sftp", "left"], ["sftp", "right"],
  ] as const)("allows the %s split's %s plugin panel to resize using the terminal row's full width", async (panel, side) => {
    vi.spyOn(plugins, "hostSupported").mockReturnValue(true);
    vi.spyOn(plugins, "sidePlugins").mockReturnValue([{
      id: "test", name: "Test plugin", version: "1", description: "", author: "",
      area: "side", preview: "", enabled: true, installed_at: 0, sort_order: 0,
    }]);
    vi.spyOn(plugins, "entryUrl").mockReturnValue(null);
    const bounds = HTMLElement.prototype.getBoundingClientRect;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function () {
      if (this.classList.contains("content")) return new DOMRect(0, 0, 639, 800);
      if (this.classList.contains("side-panel")) return new DOMRect(0, 400, 280, 400);
      return bounds.call(this);
    });
    await resize(639);
    app.setSidebarPosition("top");
    const tabId = "ssh:compact-plugin-resize";
    app.addTab({ id: tabId, type: "ssh", label: "Plugin resize" });
    app.registerSession({ tabId, sessionId: "ssh:plugin-resize", type: "ssh" });
    plugins.setSidePosition(side);
    plugins.openSide(tabId);
    plugins.setSideWidth(tabId, 280);
    if (panel === "ai") app.openAiPanel(tabId);
    else app.openSftp();
    const target = document.createElement("div");
    document.body.append(target);
    component = mount(AppShell, { target });
    await settle();

    const pluginPanel = target.querySelector(".region-header")!.closest("aside")!;
    const handle = pluginPanel.querySelector(".resize-handle")!;
    handle.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, clientX: 100 }));
    document.dispatchEvent(new MouseEvent("mousemove", { clientX: side === "left" ? 139 : 61 }));
    document.dispatchEvent(new MouseEvent("mouseup"));
    await settle();
    expect(plugins.sideWidth(tabId)).toBe(319);
  });

  it.each(["ai", "sftp"] as const)("keeps the %s split visible with bottom navigation after repeated keyboard resize notifications", async (panel) => {
    const viewport = Object.assign(new EventTarget(), { offsetTop: 30, height: 500 });
    vi.stubGlobal("visualViewport", viewport);
    const observers: Array<{ notify: () => void; targets: Set<Element> }> = [];
    vi.stubGlobal("ResizeObserver", class {
      targets = new Set<Element>();
      constructor(public notify: () => void) { observers.push(this); }
      observe(target: Element) { this.targets.add(target); }
      disconnect() { this.targets.clear(); }
    });
    await resize(400);
    app.setSidebarPosition("bottom");
    const tabId = "ssh:bottom-viewport";
    app.addTab({ id: tabId, type: "ssh", label: "Bottom viewport" });
    app.registerSession({ tabId, sessionId: "ssh:bottom", type: "ssh" });
    const target = document.createElement("div");
    document.body.append(target);
    component = mount(AppShell, { target });
    await settle();

    const shell = target.querySelector<HTMLElement>(".shell")!;
    const content = target.querySelector<HTMLElement>(".content")!;
    // Model the existing column-reverse layout: the bottom bar takes 44px,
    // and capping content alone moves its top down instead of its bottom up.
    const cappedHeight = (el: HTMLElement, available: number) =>
      Math.min(available, el.style.maxHeight ? parseFloat(el.style.maxHeight) : available);
    vi.spyOn(shell, "getBoundingClientRect").mockImplementation(() =>
      new DOMRect(0, 40, 400, cappedHeight(shell, 760)));
    vi.spyOn(content, "getBoundingClientRect").mockImplementation(() => {
      const bounds = shell.getBoundingClientRect();
      const height = cappedHeight(content, bounds.height - 44);
      return new DOMRect(0, bounds.bottom - 44 - height, 400, height);
    });
    const settleGeometry = async () => {
      for (let i = 0; i < 5; i++) {
        for (const observer of observers) {
          if (observer.targets.has(shell) || observer.targets.has(content)) observer.notify();
        }
        await settle();
      }
    };
    if (panel === "ai") app.openAiPanel(tabId);
    else app.openSftp();
    await settle();
    await settleGeometry();
    expect(content.getBoundingClientRect().height).toBe(446);
    expect(content.getBoundingClientRect().top).toBe(40);
    expect(shell.getBoundingClientRect().bottom).toBe(530);

    viewport.height = 320;
    viewport.dispatchEvent(new Event("resize"));
    await settle();
    await settleGeometry();
    expect(content.getBoundingClientRect().height).toBe(266);
    expect(shell.getBoundingClientRect().bottom).toBe(350);

    viewport.height = 800;
    viewport.dispatchEvent(new Event("resize"));
    await settle();
    await settleGeometry();
    expect(content.getBoundingClientRect().height).toBe(716);
    expect(shell.getBoundingClientRect().bottom).toBe(800);
  });

  it.each(["ai", "sftp"] as const)("fits the %s split above the visual viewport bottom and releases the constraint when inactive", async (panel) => {
    const viewport = Object.assign(new EventTarget(), { offsetTop: 30, height: 500 });
    vi.stubGlobal("visualViewport", viewport);
    const addListener = vi.spyOn(viewport, "addEventListener");
    const removeListener = vi.spyOn(viewport, "removeEventListener");
    const tabId = "ssh:compact-viewport";
    app.addTab({ id: tabId, type: "ssh", label: "Viewport test" });
    app.registerSession({ tabId, sessionId: "ssh:viewport", type: "ssh" });
    const target = document.createElement("div");
    document.body.append(target);
    component = mount(AppShell, { target });
    await settle();

    const shell = target.querySelector<HTMLElement>(".shell")!;
    let shellTop = 40;
    const bounds = vi.spyOn(shell, "getBoundingClientRect")
      .mockImplementation(() => new DOMRect(0, shellTop, 400, 700));
    const openPanel = () => panel === "ai" ? app.openAiPanel(tabId) : app.openSftp();
    const closePanel = () => panel === "ai" ? ai.closePanel(tabId) : app.closeSftp();
    await resize(400);
    app.setSidebarPosition("left");
    await settle();
    addListener.mockClear();
    openPanel();
    await settle();
    expect(shell.style.maxHeight).toBe("490px");
    const sync = addListener.mock.calls.find(([type]) => type === "resize")![1];
    expect(addListener).toHaveBeenCalledWith("scroll", sync);

    viewport.height = 320;
    viewport.dispatchEvent(new Event("resize"));
    await settle();
    expect(shell.style.maxHeight).toBe("310px");
    viewport.offsetTop = 45;
    viewport.dispatchEvent(new Event("scroll"));
    await settle();
    expect(shell.style.maxHeight).toBe("325px");

    for (const position of ["top", "right", "bottom", "left"] as const) {
      app.setSidebarPosition(position);
      await settle();
      expect(shell.style.maxHeight).toBe("325px");
      expect(target.querySelector<HTMLElement>(".content")!.style.maxHeight).toBe("");
    }
    shellTop = 80;
    viewport.dispatchEvent(new Event("scroll"));
    await settle();
    expect(shell.style.maxHeight).toBe("285px");
    const currentSync = addListener.mock.calls.filter(([type]) => type === "resize").at(-1)![1];

    await closePanel();
    await settle();
    expect(shell.style.maxHeight).toBe("");
    expect(removeListener).toHaveBeenCalledWith("resize", currentSync);
    expect(removeListener).toHaveBeenCalledWith("scroll", currentSync);
    bounds.mockClear();
    viewport.dispatchEvent(new Event("resize"));
    viewport.dispatchEvent(new Event("scroll"));
    await settle();
    expect(bounds).not.toHaveBeenCalled();
    expect(shell.style.maxHeight).toBe("");

    addListener.mockClear();
    openPanel();
    await settle();
    expect(shell.style.maxHeight).toBe("285px");
    const reopenedSync = addListener.mock.calls.find(([type]) => type === "resize")![1];
    await resize(640);
    expect(shell.style.maxHeight).toBe("");
    expect(removeListener).toHaveBeenCalledWith("resize", reopenedSync);
    expect(removeListener).toHaveBeenCalledWith("scroll", reopenedSync);
    bounds.mockClear();
    viewport.dispatchEvent(new Event("resize"));
    viewport.dispatchEvent(new Event("scroll"));
    await settle();
    expect(bounds).not.toHaveBeenCalled();
    expect(shell.style.maxHeight).toBe("");
  });

  it.each(["left", "right"] as const)("keeps the terminal mounted while switching %s AI and SFTP across the breakpoint", async (position) => {
    const tabId = "ssh:compact-panels";
    app.addTab({ id: tabId, type: "ssh", label: "Panel test" });
    app.registerSession({ tabId, sessionId: "ssh:compact", type: "ssh" });
    ai.setPosition(position);
    app.openAiPanel(tabId);
    app.openSftp();
    const target = document.createElement("div");
    document.body.append(target);
    component = mount(AppShell, { target });
    await vi.waitFor(() => expect(target.querySelector(".sftp")).not.toBeNull());
    const terminal = target.querySelector('[data-testid="terminal-workspace"]');
    expect(terminal).not.toBeNull();

    await resize(640);
    expect(app.sftpOpen()).toBe(true);
    await resize(639);
    expect(ai.isOpen(tabId)).toBe(true);
    expect(app.sftpOpen()).toBe(false);
    expect(target.querySelector(".sftp")).toBeNull();
    expect(invokeMock).toHaveBeenCalledWith("sftp_close", { sftpId: "sftp:compact" });

    app.openSftp();
    await settle();
    expect(ai.isOpen(tabId)).toBe(false);
    expect(app.sftpOpen()).toBe(true);
    app.openAiPanel(tabId);
    await settle();
    expect(ai.isOpen(tabId)).toBe(true);
    expect(app.sftpOpen()).toBe(false);

    await resize(900);
    expect(app.sftpOpen()).toBe(false);
    expect(ai.position()).toBe(position);
    expect(target.querySelector('[data-testid="terminal-workspace"]')).toBe(terminal);
    expect(lifecycle).toEqual({ mounted: 1, destroyed: 0 });
  });
});
