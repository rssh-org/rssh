import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import HomeScreen from "./HomeScreen.svelte";
import { setLocale } from "../i18n/index.svelte.ts";
import { registerBackHandler, requestBack } from "../stores/back.svelte.ts";

const app = vi.hoisted(() => ({
  activePane: "home:a",
  workspace: "ssh:root",
  settings: false,
  localPty: true,
  openTab: vi.fn(),
  connectSshProfile: vi.fn(),
  loadProfiles: vi.fn(),
  setActivePane: vi.fn(),
}));

vi.mock("../stores/app.svelte.ts", () => ({
  tabs: () => [
    { id: "home", type: "home" },
    { id: "home:a", type: "home", workspaceId: "ssh:root", paneOf: "ssh:root" },
    { id: "home:b", type: "home", workspaceId: "ssh:root", paneOf: "ssh:root" },
  ],
  activeTabId: () => app.activePane,
  activeWorkspaceId: () => app.workspace,
  settingsActive: () => app.settings,
  capabilities: () => ({ localPty: app.localPty, serial: false, localDiscovery: false }),
  loadProfiles: app.loadProfiles,
  loadCredentials: async () => [],
  loadForwards: async () => [],
  loadGroups: async () => [],
  loadTelnetProfiles: async () => [],
  recentHomeItemIds: () => [],
  isProfilePinned: () => false,
  openTab: app.openTab,
  connectSshProfile: app.connectSshProfile,
  setActivePane: app.setActivePane,
}));
vi.mock("../stores/sync.svelte.ts", () => ({ configurationRevision: () => 0 }));

const components: ReturnType<typeof mount>[] = [];

async function settle() {
  flushSync();
  await tick();
  await Promise.resolve();
  flushSync();
}

async function renderHome(paneId = "home") {
  const target = document.createElement("div");
  target.className = "pane";
  document.body.append(target);
  components.push(mount(HomeScreen, { target, props: { paneId } }));
  await settle();
  await settle();
  return target;
}

beforeEach(() => {
  vi.clearAllMocks();
  localStorage.clear();
  setLocale("en");
  app.activePane = "home:a";
  app.workspace = "ssh:root";
  app.settings = false;
  app.localPty = true;
  app.setActivePane.mockImplementation((paneId: string) => { app.activePane = paneId; });
  app.loadProfiles.mockResolvedValue([
    { id: "profile:one", name: "Production", host: "example.com", port: 22, credential_id: "credential:one", group_id: null, route: { kind: "direct" } },
  ]);
});

afterEach(async () => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  for (const component of components.splice(0)) await unmount(component);
  document.body.innerHTML = "";
});

describe("Home card details", () => {
  it("ignores a quick pass, allows moving into the preview and dismisses with Escape", async () => {
    const home = await renderHome("home:a");
    const card = home.querySelector<HTMLButtonElement>(".card-btn")!;
    const tip = () => home.querySelector<HTMLElement>('[role="tooltip"]');
    vi.useFakeTimers();
    const mouse = (el: Element, type: string) => el.dispatchEvent(new PointerEvent(type, { pointerType: "mouse" }));
    mouse(card, "pointerenter");
    await vi.advanceTimersByTimeAsync(300);
    expect(tip()).toBeNull();
    mouse(card, "pointerleave");
    await vi.advanceTimersByTimeAsync(400);
    expect(tip()).toBeNull();
    mouse(card, "pointerenter");
    await vi.advanceTimersByTimeAsync(350);
    expect(tip()?.textContent).toContain("Production");
    expect(tip()?.textContent).toContain("example.com");
    expect(card.getAttribute("aria-describedby")).toBe(tip()!.id);
    mouse(card, "pointerleave");
    mouse(tip()!, "pointerenter");
    await vi.advanceTimersByTimeAsync(300);
    expect(tip()).not.toBeNull();
    const escape = new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
    card.dispatchEvent(escape);
    await settle();
    expect(escape.defaultPrevented).toBe(true);
    expect(tip()).toBeNull();
    expect(app.connectSshProfile).not.toHaveBeenCalled();
    card.click();
    expect(app.connectSshProfile).toHaveBeenCalledTimes(1);
  });

  it("lets Escape reach the active terminal while hovering a different pane", async () => {
    const home = await renderHome("home:a");
    const terminal = document.createElement("textarea");
    document.body.append(terminal);
    app.activePane = "ssh:root";
    terminal.focus();
    const keydown = vi.fn();
    terminal.addEventListener("keydown", keydown);
    vi.useFakeTimers();
    home.querySelector(".card-btn")!.dispatchEvent(new PointerEvent("pointerenter", { pointerType: "mouse" }));
    await vi.advanceTimersByTimeAsync(350);
    expect(home.querySelector('[role="tooltip"]')).not.toBeNull();
    const escape = new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
    terminal.dispatchEvent(escape);
    expect(keydown).toHaveBeenCalledWith(escape);
    expect(escape.defaultPrevented).toBe(false);
    expect(app.activePane).toBe("ssh:root");
  });

  it("keeps focus inside the preview when selecting text in a split pane", async () => {
    const home = await renderHome("home:a");
    home.tabIndex = 0;
    vi.useFakeTimers();
    home.querySelector(".card-btn")!.dispatchEvent(new PointerEvent("pointerenter", { pointerType: "mouse" }));
    await vi.advanceTimersByTimeAsync(350);
    const content = home.querySelector<HTMLElement>('[role="tooltip"] .content')!;
    // Native mouse selection focuses the nearest focusable ancestor.
    expect(content.getAttribute("tabindex")).toBe("-1");
    content.focus();
    await settle();
    expect(document.activeElement).toBe(content);
    expect(content.isConnected).toBe(true);
    content.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    await settle();
    expect(home.querySelector('[role="tooltip"]')).toBeNull();
  });

  it("switches the preview directly between cards on consecutive long presses", async () => {
    app.loadProfiles.mockResolvedValue([
      { id: "a", name: "A", host: "one.example", port: 22, route: { kind: "direct" } },
      { id: "b", name: "B", host: "two.example", port: 22, route: { kind: "direct" } },
    ]);
    const home = await renderHome("home:a");
    vi.useFakeTimers();
    for (const card of home.querySelectorAll<HTMLButtonElement>(".card-btn")) {
      card.dispatchEvent(new PointerEvent("pointerdown", { pointerType: "touch", bubbles: true }));
      await vi.advanceTimersByTimeAsync(500);
      card.dispatchEvent(new PointerEvent("pointerup", { pointerType: "touch", bubbles: true }));
      card.click();
      expect(app.connectSshProfile).not.toHaveBeenCalled();
    }
    expect(home.querySelector('[role="tooltip"]')?.textContent).toContain("two.example");
  });

  it("does not launch after a long press, or open a preview when swiping", async () => {
    const home = await renderHome("home:a");
    const card = home.querySelector<HTMLButtonElement>(".card-btn")!;
    const touch = (type: string, clientY = 10) => card.dispatchEvent(new PointerEvent(type, {
      pointerType: "touch", clientY, bubbles: true,
    }));
    vi.useFakeTimers();
    touch("pointerdown");
    touch("pointermove", 55);
    await vi.advanceTimersByTimeAsync(600);
    expect(home.querySelector('[role="tooltip"]')).toBeNull();
    touch("pointercancel");
    touch("pointerdown");
    await vi.advanceTimersByTimeAsync(600);
    touch("pointerup");
    card.click();
    expect(home.querySelector('[role="tooltip"]')).not.toBeNull();
    expect(app.connectSshProfile).not.toHaveBeenCalled();
    expect(requestBack()).toBe(true);
    await settle();
    expect(home.querySelector('[role="tooltip"]')).toBeNull();
    touch("pointerdown");
    touch("pointerup");
    card.click();
    expect(app.connectSshProfile).toHaveBeenCalledTimes(1);
  });

  it("keeps the preview above a bottom edge card and clears it on scroll or removal", async () => {
    const home = await renderHome("home:a");
    const card = home.querySelector<HTMLButtonElement>(".card-btn")!;
    vi.spyOn(card, "getBoundingClientRect").mockReturnValue(new DOMRect(window.innerWidth - 202, window.innerHeight - 65, 190, 62));
    vi.spyOn(HTMLElement.prototype, "offsetWidth", "get").mockReturnValue(340);
    vi.spyOn(HTMLElement.prototype, "scrollHeight", "get").mockReturnValue(230);
    vi.useFakeTimers();
    const hover = () => card.dispatchEvent(new PointerEvent("pointerenter", { pointerType: "mouse" }));
    hover();
    await vi.advanceTimersByTimeAsync(350);
    const tip = home.querySelector<HTMLElement>('[role="tooltip"]')!;
    expect(tip.style.bottom).toBe("75px");
    expect(parseFloat(tip.style.left) + 340).toBeLessThan(window.innerWidth);
    home.querySelector(".home")!.dispatchEvent(new Event("scroll"));
    await settle();
    expect(home.querySelector('[role="tooltip"]')).toBeNull();
    hover();
    home.querySelector<HTMLButtonElement>(".section-toggle")!.click();
    await vi.advanceTimersByTimeAsync(500);
    expect(home.querySelector('[role="tooltip"]')).toBeNull();
  });
});

describe("Home in split panes", () => {
  it("scrolls the keyboard selection into view only in the active pane", async () => {
    app.loadProfiles.mockResolvedValue([
      { id: "1", name: "A", host: "one.test", port: 22 },
      { id: "2", name: "B", host: "two.test", port: 22 },
    ]);
    await renderHome("home:b");
    const pane = await renderHome("home:a");
    const cards = pane.querySelectorAll<HTMLButtonElement>(".card-btn");
    const scroll = vi.spyOn(Element.prototype, "scrollIntoView");
    for (const [index, card] of cards.entries()) {
      document.body.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true }));
      await settle();
      expect(pane.querySelector(".card-btn.selected")).toBe(card);
      expect(scroll.mock.contexts[index]).toBe(card);
      expect(scroll).toHaveBeenLastCalledWith({ block: "nearest" });
    }
    expect(scroll).toHaveBeenCalledTimes(2);
  });

  it("starts a search in the active Home and returns to the filtered grid on Enter", async () => {
    app.loadProfiles.mockResolvedValue([
      { id: "1", name: "Prod API", host: "one.test", port: 22 },
      { id: "2", name: "Staging", host: "two.test", port: 22 },
    ]);
    const pane = await renderHome("home:a");
    const sibling = await renderHome("home:b");
    const input = pane.querySelector<HTMLInputElement>(".search-input")!;
    const press = async (key: string, options: KeyboardEventInit = {}) => {
      const event = new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true, ...options });
      document.activeElement!.dispatchEvent(event);
      await settle();
      return event.defaultPrevented;
    };
    expect(await press("P", { shiftKey: true })).toBe(true);
    expect(document.activeElement).toBe(input);
    expect(input.value).toBe("P");
    expect(input.closest(".home-search")?.classList.contains("expanded")).toBe(true);
    expect(sibling.querySelector<HTMLInputElement>(".search-input")!.value).toBe("");
    expect(await press("r")).toBe(false); // Normal editing belongs to the input.
    input.value = "Pr";
    input.dispatchEvent(new Event("input"));
    await settle();
    expect(await press("Enter", { isComposing: true })).toBe(false);
    expect(document.activeElement).toBe(input);
    expect(await press("Enter")).toBe(true);
    expect(document.activeElement).toBe(pane.querySelector(".home"));
    expect(input.value).toBe("Pr");
    expect(pane.querySelectorAll(".card-btn")).toHaveLength(1);
    await press("Enter", { repeat: true });
    expect(pane.querySelector(".card-btn.selected")).toBeNull();
    expect(app.connectSshProfile).not.toHaveBeenCalled();
    await press("ArrowRight");
    expect(pane.querySelector(".card-btn.selected .card-name")?.textContent).toBe("Prod API");
    await press("Enter");
    expect(app.connectSshProfile).toHaveBeenCalledWith(expect.objectContaining({ id: "1", name: "Prod API" }), "home:a");
  });

  it("accepts letters from Home controls but leaves shortcuts, IME and other inputs alone", async () => {
    const pane = await renderHome("home:a");
    const toggle = pane.querySelector<HTMLButtonElement>(".section-toggle")!;
    const input = pane.querySelector<HTMLInputElement>(".search-input")!;
    const outside = document.createElement("textarea");
    document.body.append(outside);
    const key = (options: KeyboardEventInit = {}) =>
      new KeyboardEvent("keydown", { key: "p", bubbles: true, cancelable: true, ...options });
    for (const options of [{ ctrlKey: true }, { metaKey: true }, { altKey: true }, { isComposing: true }, { key: "1" }]) {
      expect(document.body.dispatchEvent(key(options))).toBe(true);
    }
    expect(outside.dispatchEvent(key())).toBe(true);
    expect(input.value).toBe("");
    toggle.focus();
    toggle.dispatchEvent(key());
    await settle();
    expect(document.activeElement).toBe(input);
    expect(input.value).toBe("p");
  });

  it.each(["home", "home:a"])("navigates %s from body focus and yields to transient UI", async (paneId) => {
    app.workspace = "home";
    app.activePane = "home";
    await renderHome();
    app.workspace = "ssh:root";
    await renderHome("home:a");
    await renderHome("home:b");
    app.workspace = paneId === "home" ? "home" : "ssh:root";
    app.activePane = paneId;

    const arrow = new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true });
    document.body.dispatchEvent(arrow);
    await settle();
    expect(arrow.defaultPrevented).toBe(true);
    expect(document.querySelectorAll(".card-btn.selected")).toHaveLength(1);

    const unregister = registerBackHandler({ handle: vi.fn() });
    try {
      for (const key of ["ArrowDown", "Enter", "p"]) {
        const event = new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true });
        document.body.dispatchEvent(event);
        expect(event.defaultPrevented).toBe(false);
        expect(app.connectSshProfile).not.toHaveBeenCalled();
      }
    } finally {
      unregister();
    }

    const enter = new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true });
    document.body.dispatchEvent(enter);
    expect(enter.defaultPrevented).toBe(true);
    expect(app.connectSshProfile).toHaveBeenCalledTimes(1);
    expect(app.connectSshProfile).toHaveBeenCalledWith(expect.objectContaining({ id: "profile:one", name: "Production" }), paneId);
  });

  it("loads visible Home panes and sends keyboard selection only to the focused pane", async () => {
    await renderHome();
    const first = await renderHome("home:a");
    const second = await renderHome("home:b");
    expect(app.loadProfiles).toHaveBeenCalledTimes(2);
    expect(first.querySelector(".card-name")?.textContent).toBe("Production");
    expect(second.querySelector(".card-name")?.textContent).toBe("Production");
    expect(first.querySelector("h2")?.id).not.toBe(second.querySelector("h2")?.id);

    first.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    await settle();
    first.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    expect(app.connectSshProfile).toHaveBeenCalledTimes(1);
    expect(app.connectSshProfile).toHaveBeenCalledWith(expect.objectContaining({ id: "profile:one", name: "Production" }), "home:a");

    app.connectSshProfile.mockClear();
    app.activePane = "ssh:root";
    first.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    expect(app.connectSshProfile).not.toHaveBeenCalled();
  });

  it("focuses the correct Home without intercepting typing and opens local terminals in that pane", async () => {
    const first = await renderHome("home:a");
    const second = await renderHome("home:b");
    const search = second.querySelector<HTMLInputElement>(".search-input")!;
    search.focus();
    expect(app.activePane).toBe("home:b");
    search.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    search.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    expect(app.openTab).not.toHaveBeenCalled();
    expect(app.connectSshProfile).not.toHaveBeenCalled();

    second.querySelector<HTMLButtonElement>(".home-controls > .btn")!.click();
    expect(app.openTab).toHaveBeenCalledWith(expect.objectContaining({ type: "local" }), "home:b");
    app.openTab.mockClear();
    first.querySelector<HTMLButtonElement>(".card-btn")!.click();
    expect(app.connectSshProfile).toHaveBeenCalledWith(expect.objectContaining({ id: "profile:one" }), "home:a");
  });

  it("leaves external buttons and Home actions usable before and after grid selection", async () => {
    const pane = await renderHome("home:a");
    const externalButton = document.createElement("button");
    externalButton.textContent = "Confirm close";
    document.body.append(externalButton);
    const localButton = pane.querySelector<HTMLButtonElement>(".home-controls > .btn")!;
    // Action buttons must also work when moved out of the controls container.
    pane.querySelector(".home")!.append(localButton);

    for (const selected of [false, true]) {
      if (selected) {
        pane.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true }));
        await settle();
        expect(pane.querySelector(".card-btn.selected")).not.toBeNull();
      }
      for (const button of [externalButton, localButton]) {
        const enter = new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true });
        button.dispatchEvent(enter);
        expect(enter.defaultPrevented).toBe(false);
        expect(app.openTab).not.toHaveBeenCalled();
        expect(app.connectSshProfile).not.toHaveBeenCalled();
      }
    }
  });

  it("respects keyboard events already handled by a child control", async () => {
    const pane = await renderHome("home:a");
    const card = pane.querySelector<HTMLButtonElement>(".card-btn")!;
    const handled = new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true });
    handled.preventDefault();
    card.dispatchEvent(handled);
    await settle();
    expect(pane.querySelector(".card-btn.selected")).toBeNull();
    expect(app.openTab).not.toHaveBeenCalled();
    expect(app.connectSshProfile).not.toHaveBeenCalled();

    card.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true }));
    await settle();
    card.dispatchEvent(handled);
    expect(app.openTab).not.toHaveBeenCalled();
    expect(app.connectSshProfile).not.toHaveBeenCalled();
  });

  it("keeps the primary Home behavior and respects local PTY capability", async () => {
    app.workspace = "home";
    app.activePane = "home";
    const primary = await renderHome();
    expect(primary.querySelector(".home-controls > .btn")).toBeNull();
    primary.querySelector<HTMLButtonElement>(".card-btn")!.click();
    expect(app.connectSshProfile).toHaveBeenCalledWith(expect.objectContaining({ id: "profile:one" }), "home");

    app.workspace = "ssh:root";
    app.localPty = false;
    const pane = await renderHome("home:a");
    expect(pane.querySelector(".home-controls > .btn")).toBeNull();
  });
});
