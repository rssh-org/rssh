import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import DynamicDiscoverySettings from "./DynamicDiscoverySettings.svelte";
import HomeScreen from "./HomeScreen.svelte";
import * as app from "../stores/app.svelte.ts";
import * as discovery from "../stores/discovery.svelte.ts";
import { setLocale, t } from "../i18n/index.svelte.ts";
import { requestBack } from "../stores/back.svelte.ts";

const invokeMock = vi.hoisted(() => vi.fn());
const capabilities = vi.hoisted(() => ({ localDiscovery: true, cloudDiscovery: false, localPty: true, serial: false }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("../stores/runtime.svelte.ts", () => ({
  capabilities: () => capabilities,
}));

const components: ReturnType<typeof mount>[] = [];
const target = {
  id: "docker:example", source_id: "docker", source_name: "Development",
  platform: "docker", name: "refreshed-container", sub: "running",
  connector_spec: { type: "docker_exec", context: "default", container_id: "example", container_name: "refreshed-container", shell: "sh" },
};

async function settle() {
  for (let i = 0; i < 4; i++) { flushSync(); await tick(); }
}

function render(component: typeof DynamicDiscoverySettings | typeof HomeScreen) {
  const host = document.createElement("div");
  document.body.append(host);
  components.push(mount(component, { target: host }));
  return host;
}

beforeEach(async () => {
  localStorage.clear();
  capabilities.localDiscovery = true;
  capabilities.cloudDiscovery = false;
  setLocale("en");
  app.closeSettings();
  app.setActiveWorkspace("home");
  invokeMock.mockReset().mockImplementation(async (command) => {
    if (command === "get_setting") return JSON.stringify({ auto_refresh: false, interval_seconds: 60 });
    if (command === "dynamic_discovery_tool_status") return { available: true, version: "1", error: null };
    if (command === "discover_dynamic_targets") return { targets: [], errors: [] };
    return [];
  });
  await discovery.loadPreferences();
  await discovery.refresh();
  invokeMock.mockClear();
});

afterEach(async () => {
  for (const component of components.splice(0)) await unmount(component);
  discovery.stopBackgroundRefresh();
  app.closeSettings();
  document.body.innerHTML = "";
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("shared discovery refresh controls", () => {
  it.each(["list_profiles", "list_discovery_tags"])("keeps discovered targets accessible when %s fails", async (failure) => {
    invokeMock.mockImplementation(async command => {
      if (command === failure) throw new Error("Unavailable");
      if (command === "list_dynamic_discovery_sources") return [{ id: "docker", name: "Development", enabled: true, platform: "docker" }];
      if (command === "discover_dynamic_targets") return { targets: [target], errors: [] };
      return [];
    });
    await discovery.refresh();
    const home = render(HomeScreen);
    await settle();
    expect(home.querySelector(".card-name")?.textContent).toBe(target.name);
  });

  it("refreshes the source title and open picker without showing renamed targets under the old label", async () => {
    const dev = { id: "docker", name: "Development", enabled: true, platform: "docker" };
    const prod = { ...dev, name: "Production" };
    let sources = [dev];
    let release!: () => void;
    const pending = new Promise<void>(resolve => { release = resolve; });
    invokeMock.mockImplementation(async command => {
      if (command === "list_dynamic_discovery_sources") {
        if (sources[0] === prod) await pending;
        return sources;
      }
      if (command === "discover_dynamic_targets") return {
        targets: [{ ...target, source_name: sources[0].name, name: sources[0].name + "-api" }], errors: [],
      };
      return [];
    });
    await discovery.refresh();
    const home = render(HomeScreen);
    await settle();
    expect(home.textContent).toContain("Development-api");
    const trigger = home.querySelector<HTMLButtonElement>(".source-trigger")!;
    trigger.click();
    await settle();
    sources = [prod, { ...dev, id: "qa", name: "QA" }];
    await discovery.refresh();
    await settle();
    expect(home.textContent).not.toContain("Production-api");
    release();
    await vi.waitFor(() => expect(home.querySelector('[data-source="qa"]')).not.toBeNull());
    expect(trigger.textContent).toContain("Production");
    expect(home.querySelector('[data-source="docker"]')?.textContent).toContain("Production");
    expect(home.textContent).toContain("Production-api");
  });

  it("keeps folds made in another pane when toggling a different section", async () => {
    invokeMock.mockImplementation(async command => {
      if (command === "list_profiles") return [{ id: "1", name: "API", group_id: "prod" }, { id: "2", name: "DB" }];
      if (command === "list_groups") return [{ id: "prod", name: "Prod", sort_order: 1 }];
      return [];
    });
    const left = render(HomeScreen);
    const right = render(HomeScreen);
    await settle();
    const heading = left.querySelector("h2")!;
    heading.click();
    heading.querySelector<HTMLElement>(".count")!.click();
    await settle();
    expect(left.querySelectorAll(".card-btn")).toHaveLength(2);
    left.querySelectorAll<HTMLButtonElement>(".section-toggle")[0].click();
    await settle();
    right.querySelectorAll<HTMLButtonElement>(".section-toggle")[1].click();
    await settle();
    expect(right.querySelectorAll(".card-btn")).toHaveLength(0);
  });

  it("keeps a plain connection title when the host cannot discover targets", async () => {
    capabilities.localDiscovery = false;
    const home = render(HomeScreen);
    await settle();
    const title = home.querySelector<HTMLButtonElement>(".source-trigger")!;
    expect(title.textContent).toContain(t("settings.section.connection_list"));
    expect(title.disabled).toBe(true);
    expect(title.hasAttribute("aria-expanded")).toBe(false);
  });

  it("refreshes the selected Home source from empty and failed states and keeps the button before the folds", async () => {
    const source = { id: target.source_id, name: target.source_name, enabled: true, platform: target.platform };
    let finish!: (value: unknown) => void;
    invokeMock.mockImplementation(async command => {
      if (command === "list_dynamic_discovery_sources") return [source];
      if (command === "discover_dynamic_targets") return new Promise(resolve => { finish = resolve; });
      return [];
    });
    const home = render(HomeScreen);
    await settle();
    const refresh = home.querySelector<HTMLButtonElement>(".summary .refresh-source")!;
    expect(refresh?.getAttribute("aria-label")).toBe("Refresh Development");
    expect(refresh.querySelector("svg")).not.toBeNull();
    refresh.click();
    await settle();
    expect(refresh.disabled).toBe(true);
    refresh.click();
    expect(invokeMock.mock.calls.filter(([command]) => command === "discover_dynamic_targets"))
      .toEqual([["discover_dynamic_targets", { sourceId: source.id }]]);
    finish({ targets: [], errors: [{ source_id: source.id, source_name: source.name, platform: source.platform, message: "offline" }] });
    await settle();
    expect(home.querySelector('[role="alert"]')?.textContent).toContain("offline");
    expect(refresh.disabled).toBe(false);
    refresh.click();
    finish({ targets: [target], errors: [] });
    await settle();
    expect(home.querySelector('[role="alert"]')).toBeNull();
    expect(home.querySelector(".card-name")?.textContent).toBe(target.name);
    expect(home.querySelector(".fold-all")?.previousElementSibling).toBe(refresh);
  });

  it("dismisses the source picker with Escape, system Back or outside interaction", async () => {
    const home = render(HomeScreen);
    await settle();
    const trigger = home.querySelector<HTMLButtonElement>(".source-trigger")!;
    const open = async () => {
      trigger.click();
      await settle();
      expect(trigger.getAttribute("aria-expanded")).toBe("true");
      expect(home.querySelector(".add-source")).not.toBeNull();
    };
    await open();
    const current = home.querySelector<HTMLButtonElement>('[data-source=""][aria-current="page"]')!;
    expect(document.activeElement).toBe(current);
    current.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true }));
    expect(document.activeElement).toBe(home.querySelector(".add-source"));
    document.activeElement!.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowUp", bubbles: true, cancelable: true }));
    expect(document.activeElement).toBe(current);
    document.activeElement!.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    await settle();
    expect(document.activeElement).toBe(trigger);
    expect(trigger.getAttribute("aria-expanded")).toBe("false");
    await open();
    expect(requestBack()).toBe(true);
    await settle();
    expect(requestBack()).toBe(false);
    await open();
    document.body.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
    await settle();
    expect(home.querySelector(".source-menu")).toBeNull();
    await open();
    const input = home.querySelector<HTMLInputElement>(".search-input")!;
    input.focus();
    await settle();
    expect(document.activeElement).toBe(input);
    expect(home.querySelector(".source-menu")).toBeNull();
  });

  it("isolates sources, applies tags to names, searches collapsed sections and remembers per-source controls", async () => {
    const sources = ["a", "b", "empty", "off"].map(id => ({
      id, name: id === "a" || id === "b" ? "Team" : id, platform: "docker", enabled: id !== "off",
    }));
    const tags = [{ id: "prod", name: "Production", pattern: "^prod-", color: "#123456", terminal_waves_enabled: true }];
    const targets = ["prod-api", "cache", "prod-db"].map((name, i) => ({
      ...target, name, id: name, source_id: i === 2 ? "b" : "a", source_name: "Team",
    }));
    invokeMock.mockImplementation(async (command, args) => {
      if (command === "list_profiles") return [{ id: "static", name: "prod-static", host: "localhost", port: 22 }];
      if (command === "list_dynamic_discovery_sources") return sources;
      if (command === "discover_dynamic_targets") return { targets, errors: [] };
      if (command === "list_discovery_tags") return tags;
      if (command === "match_discovery_tags") {
        expect(args.patterns).toEqual(["^prod-"]);
        return args.names.map((name: string) => name.startsWith("prod-") ? 0 : null);
      }
      return [];
    });
    await discovery.refresh();
    const home = render(HomeScreen);
    await settle();
    const click = async (selector: string) => { home.querySelector<HTMLButtonElement>(selector)!.click(); await settle(); };
    const pick = async (id: string) => {
      await click(".source-trigger");
      await click(`[data-source="${id}"]`);
      expect(home.querySelector(".source-menu")).toBeNull();
      expect(document.activeElement).toBe(home.querySelector(".source-trigger"));
    };
    const names = () => [...home.querySelectorAll(".card-name")].map(el => el.textContent);
    expect(names()).toEqual(["prod-static"]);
    expect(home.querySelector(".refresh-source")).toBeNull();
    expect(home.querySelector(".home-header, .logo, .source-tabs, .source-menu")).toBeNull();
    expect(home.querySelector(".view-bar .source-trigger")?.textContent).toContain(t("settings.section.connection_list"));
    await click(".source-trigger");
    expect(home.querySelectorAll("[data-source]")).toHaveLength(4);
    expect(home.querySelector('[data-source="a"] .count')?.textContent).toBe("2");
    expect(home.querySelector('[data-source="empty"] .count')?.textContent).toBe("0");
    await click(".source-trigger");
    const input = home.querySelector<HTMLInputElement>(".search-input")!;
    const sort = home.querySelector<HTMLElement>(`[aria-label="${t("home.sort.aria")}"]`)!;
    const checkSearch = (source: string) => {
      expect(sort.nextElementSibling?.querySelector('input[type="search"]')).toBe(input);
      expect(input.getAttribute("aria-label")).toBe(t("home.search_source", { source }));
    };
    checkSearch(t("settings.section.connection_list"));
    input.focus();
    await settle();
    expect(sort.hasAttribute("inert")).toBe(true);
    input.blur();
    await settle();
    expect(sort.hasAttribute("inert")).toBe(false);
    await click(".segmented:first-of-type button:last-child");
    await pick("a");
    expect(home.querySelector(".source-trigger")?.textContent).toContain("Team");
    checkSearch("Team");
    expect(names()).toEqual(["prod-api", "cache"]);
    expect(home.querySelectorAll(".segmented")).toHaveLength(1);
    expect(home.querySelector("h2")?.textContent).toContain("Production");
    expect(home.querySelector(".summary span")?.textContent).toBe(t("home.tag_count", { sections: 1, count: 2 }));
    await click(".segmented button:last-child");
    await click("h2 .count");
    expect(names()).toEqual(["prod-api", "cache"]);
    home.querySelector("h2 button svg")!.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    await settle();
    expect(names()).toEqual(["cache"]);
    input.value = "prod";
    input.dispatchEvent(new Event("input"));
    await settle();
    expect(sort.hasAttribute("inert")).toBe(true);
    expect(names()).toEqual(["prod-api"]);
    await pick("b");
    expect(sort.hasAttribute("inert")).toBe(false);
    expect(input.value).toBe("");
    expect(names()).toEqual(["prod-db"]);
    expect(home.querySelector(".segmented .active")?.textContent).toBe("A–Z");
    await pick("a");
    expect(home.querySelector(".segmented .active")?.textContent).toBe("Recent");
    expect(names()).toEqual(["cache"]);
    await click(".fold-all");
    expect(names()).toEqual(["prod-api", "cache"]);
    await click(".fold-all");
    expect(names()).toEqual([]);
    await pick("");
    expect(home.querySelector(".segmented .active")?.textContent).toBe("Types");
    await pick("empty");
    expect(names()).toEqual([]);
    await click(".source-trigger");
    await click(".add-source");
    expect(app.settingsActive()).toBe(true);
    expect(app.settingsPage()).toBe("dynamic-discovery");
  });

  it("does not open a target with an obsolete wave color while a new tag match is pending", async () => {
    const tag = { id: "tag", name: "Dev", pattern: "container", color: "#123456", terminal_waves_enabled: true };
    let tags = [tag];
    let resolve!: (indices: number[]) => void;
    const pending = new Promise<number[]>(done => { resolve = done; });
    invokeMock.mockImplementation(async (command, args) => {
      if (command === "list_dynamic_discovery_sources") return [{ id: "docker", name: "Development", enabled: true, platform: "docker" }];
      if (command === "discover_dynamic_targets") return { targets: [target], errors: [] };
      if (command === "list_discovery_tags") return tags;
      if (command === "save_discovery_tags") tags = args.tags;
      if (command === "match_discovery_tags") return tags[0].color === tag.color ? [0] : pending;
      return [];
    });
    await discovery.refresh();
    const home = render(HomeScreen);
    await settle();
    await vi.waitFor(() => expect(home.querySelector("h2")?.textContent).toContain("Dev"));
    await discovery.saveTags([{ ...tag, color: "#654321" }], tags);
    await vi.waitFor(() => expect(home.querySelector(".card-btn")).toBeNull());
    resolve([0]);
    await vi.waitFor(() => expect(home.querySelector(".card-btn")).not.toBeNull());
    home.querySelector<HTMLButtonElement>(".card-btn")!.click();
    expect(app.activeTab()?.meta).toMatchObject({ tagColor: "#654321", tagWavesEnabled: "true" });
    app.closeTab(app.activeTabId());
  });

  const instance = { source_id: "native", region: "us-east-1", account_id: "123456789012", instance_id: "i-0123456789abcdef0" };
  const source = { id: "native", name: "AWS", platform: "aws_native", region: instance.region, enabled: true, only_ssm_available: false };
  const aws = { ...target, id: "ec2", source_id: "native", source_name: "AWS", name: "My EC2", platform: "aws_native",
    connector_spec: { type: "aws_native", ...instance } };

  it("uses CLI edits for card and dialog launches without waiting for discovery", async () => {
    capabilities.cloudDiscovery = true;
    const ssh = { credential_id: "new", document_name: "AWS-StartSSHSession" };
    let saved: app.AwsSsmSshOptions | null = null;
    invokeMock.mockImplementation(async command => {
      if (command === "list_dynamic_discovery_sources") return [source];
      if (command === "list_credentials") return [{ id: "new", name: "Ops", username: "ec2-user" }];
      if (command === "discover_dynamic_targets") return {
        targets: [{ ...aws, connector_spec: { ...aws.connector_spec, ssh: { ...ssh, credential_id: "deleted" } } }], errors: [],
      };
      if (command === "get_aws_connection_preferences") return [saved];
      return [];
    });
    await discovery.refresh();
    const home = render(HomeScreen);
    await settle();
    const card = home.querySelector<HTMLButtonElement>(".card-btn")!;
    card.click();
    await settle();
    expect(app.activeTab()?.type).toBe("aws_native");
    expect(JSON.parse(app.activeTab()!.meta!.connectorSpec).ssh).toBeNull();
    app.closeTab(app.activeTabId());
    await settle();
    expect(card.querySelector(".card-sub")?.textContent).toContain("SSM Shell");
    saved = ssh;
    card.click();
    await settle();
    expect(JSON.parse(app.activeTab()!.meta!.awsSshTarget)).toEqual({ ...instance, ...ssh });
    app.closeTab(app.activeTabId());
    await settle();
    expect(card.querySelector(".card-sub")?.textContent).toContain("SSH over SSM");
    home.querySelector<HTMLButtonElement>(".method-btn")!.click();
    await settle();
    expect(home.querySelector(".rssh-select-trigger")?.textContent).toContain("Ops");
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "discover_dynamic_targets")).toHaveLength(1);
  });

  it("does not open a cached connection after a failed read or source removal", async () => {
    capabilities.cloudDiscovery = true;
    let finish!: (result: unknown) => void;
    invokeMock.mockImplementation(async command => {
      if (command === "list_dynamic_discovery_sources") return [source];
      if (command === "discover_dynamic_targets") return { targets: [aws], errors: [] };
      if (command === "get_aws_connection_preferences") return new Promise(resolve => { finish = resolve; });
      return [];
    });
    await discovery.refresh();
    const home = render(HomeScreen);
    await settle();
    const card = home.querySelector<HTMLButtonElement>(".card-btn")!;
    invokeMock.mockRejectedValueOnce(new Error("failed to read preferences"));
    card.click();
    await settle();
    expect(app.activeTabId()).toBe("home");
    card.click();
    discovery.invalidateSourceResults(new Set([source.id]));
    finish([null]);
    await settle();
    expect(app.activeTabId()).toBe("home");
  });

  it("shows the current SSH over SSM destination and keeps the method button independent", async () => {
    capabilities.cloudDiscovery = true;
    const ssh = { credential_id: "private-id", document_name: "AWS-StartSSHSession", port_number: 2222 };
    let targets = [{ ...aws, private_ip: "10.20.8.47", status: "running", connector_spec: { ...aws.connector_spec, ssh } }];
    invokeMock.mockImplementation(async command => {
      if (command === "list_dynamic_discovery_sources") return [source];
      if (command === "discover_dynamic_targets") return { targets, errors: [] };
      if (command === "get_aws_connection_preferences") return [ssh];
      if (command === "list_credentials") return [{ id: "private-id", name: "Running", username: "ec2-user", type: "key", secret: "sensitive" }];
      return [];
    });
    await discovery.refresh();
    const home = render(HomeScreen);
    await settle();
    const card = home.querySelector<HTMLButtonElement>(".card-btn")!;
    card.dispatchEvent(new PointerEvent("pointerenter", { pointerType: "mouse" }));
    const tip = () => home.querySelector<HTMLElement>('[role="tooltip"]');
    await vi.waitFor(() => expect(tip()).not.toBeNull());
    for (const value of ["AWS", "My EC2", instance.instance_id, "10.20.8.47", "SSH over SSM", "Running", "ec2-user", "2222", ssh.document_name]) {
      expect(tip()?.textContent).toContain(value);
    }
    expect(Array.from(tip()!.querySelectorAll("dd.running"), row => row.textContent)).toEqual(["running"]);
    expect(tip()?.textContent).not.toMatch(/private-id|sensitive/);
    // Another machine entering the grid can move this card without resizing it.
    vi.spyOn(card, "getBoundingClientRect").mockReturnValue(new DOMRect(100, 80, 190, 62));
    targets = [{ ...targets[0], private_ip: "10.20.8.52" }];
    await discovery.refresh();
    await settle();
    expect(tip()?.textContent).toContain("10.20.8.52");
    expect(tip()?.style.left).toBe("100px");
    home.querySelector<HTMLButtonElement>(".method-btn")!.click();
    await settle();
    expect(tip()).toBeNull();
    expect(home.querySelector('[role="dialog"]')).not.toBeNull();
    expect(app.activeTabId()).toBe("home");
  });

  it("waits for a fresh tag match in an open AWS dialog and rejects a renamed instance", async () => {
    capabilities.cloudDiscovery = true;
    let name = aws.name;
    let tags: discovery.DiscoveryTag[] = [];
    let resolve!: (indices: number[]) => void;
    const pending = new Promise<number[]>(done => { resolve = done; });
    invokeMock.mockImplementation(async (command, args) => {
      if (command === "list_dynamic_discovery_sources") return [source];
      if (command === "discover_dynamic_targets") return { targets: [{ ...aws, name }], errors: [] };
      if (command === "get_aws_connection_preferences") return [null];
      if (command === "list_discovery_tags") return tags;
      if (command === "save_discovery_tags") tags = args.tags;
      if (command === "match_discovery_tags") return pending;
      return [];
    });
    await discovery.refresh();
    const home = render(HomeScreen);
    await settle();
    home.querySelector<HTMLButtonElement>(".method-btn")!.click();
    await settle();
    const connect = home.querySelector<HTMLButtonElement>(".modal-actions .btn-accent")!;
    await discovery.saveTags([{ id: "prod", name: "Prod", pattern: "EC2", color: "#654321", terminal_waves_enabled: true }], []);
    await vi.waitFor(() => expect(home.querySelector(".card-btn")).toBeNull());
    expect(connect.disabled).toBe(true);
    resolve([0]);
    await vi.waitFor(() => expect(connect.disabled).toBe(false));
    name = "Renamed EC2";
    await discovery.refresh();
    await settle();
    expect(connect.disabled).toBe(true);
    name = aws.name;
    await discovery.refresh();
    await settle();
    connect.click();
    await settle();
    expect(app.activeTab()?.meta).toMatchObject({ tagColor: "#654321", tagWavesEnabled: "true" });
    app.closeTab(app.activeTabId());
  });

  it("remembers SSH and shell for only the selected AWS instance without rediscovering its source", async () => {
    capabilities.cloudDiscovery = true;
    let saved: app.AwsSsmSshOptions | null = null;
    let savedElsewhere = false;
    invokeMock.mockImplementation(async (command, args) => {
      if (command === "discover_dynamic_targets") return { targets: [
        { ...aws, connector_spec: { ...aws.connector_spec, ssh: saved } },
        { ...aws, name: "Other EC2", id: "other", connector_spec: { ...aws.connector_spec, instance_id: "i-99999999" } },
      ], errors: [] };
      if (command === "list_dynamic_discovery_sources") return [source];
      if (command === "get_aws_connection_preferences") return [saved];
      if (command === "save_aws_connection_preference") {
        if (savedElsewhere) throw '__rssh_err__|{"code":"dynamic_discovery_sources_changed","params":{}}';
        saved = args.ssh;
      }
      if (command === "list_credentials") return [{ id: "cred", name: "Ops", username: "ec2-user" }];
      return [];
    });
    await discovery.refresh();
    const home = render(HomeScreen);
    await settle();
    const open = async () => {
      const button = home.querySelector<HTMLButtonElement>(".method-btn")!;
      button.focus();
      const enter = new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true });
      button.dispatchEvent(enter);
      expect(enter.defaultPrevented).toBe(false);
      expect(app.activeTabId()).toBe("home");
      button.click(); // Native button activation in a browser.
      await settle();
      expect(home.querySelector('[role="dialog"]')?.contains(document.activeElement)).toBe(true);
      expect(home.querySelector<HTMLInputElement>('[role="dialog"] input[type="checkbox"]')?.checked).toBe(false);
    };
    const click = async (selector: string) => { home.querySelector<HTMLButtonElement>(selector)!.click(); await settle(); };
    const closeTab = () => { app.closeTab(app.activeTabId()); app.setActiveWorkspace("home"); };
    await click(".card-btn");
    expect(app.activeTab()?.type).toBe("aws_native");
    closeTab();
    for (const fixedPort of [false, true]) {
      const previous = saved;
      await open();
      expect(home.querySelector<HTMLInputElement>('input[value="ssh"]')?.checked).toBe(fixedPort);
      if (fixedPort) {
        const advanced = home.querySelector("details")!;
        expect(advanced.open).toBe(false);
        await click("details summary");
        expect(advanced.open).toBe(true);
        const port = home.querySelector<HTMLInputElement>('input[type="number"]')!;
        port.value = "2222";
        port.dispatchEvent(new Event("input", { bubbles: true }));
        await settle();
        expect(advanced.open).toBe(true);
        const doc = home.querySelector<HTMLInputElement>('[name="document"]')!;
        doc.value = "ssh-session-mgmt";
        doc.dispatchEvent(new Event("input", { bubbles: true }));
        await settle();
        expect(advanced.open).toBe(true);
        expect(port.value).toBe("");
      } else {
        await click('input[value="ssh"]');
        await click('.rssh-select button');
        const option = [...home.querySelectorAll<HTMLButtonElement>(".rssh-select-option")].find(el => el.textContent?.includes("Ops (ec2-user)"))!;
        option.click();
        await settle();
      }
      await click(".modal-actions .btn-accent");
      expect(app.activeTab()?.type).toBe("ssh");
      const config = fixedPort ? { credential_id: "cred", document_name: "ssh-session-mgmt" }
        : { credential_id: "cred", document_name: "AWS-StartSSHSession", port_number: 22 };
      expect(JSON.parse(app.activeTab()!.meta!.awsSshTarget)).toEqual({ ...instance, ...config });
      expect(invokeMock).toHaveBeenCalledWith("save_aws_connection_preference", {
        target: { ...aws.connector_spec, ssh: previous }, ssh: config,
      });
      closeTab();
      await settle();
      expect(home.querySelectorAll(".card-sub")[0].textContent).toContain("SSH over SSM");
      expect(home.querySelectorAll(".card-sub")[1].textContent).toContain("SSM Shell");
    }
    await click(".card-btn");
    expect(JSON.parse(app.activeTab()!.meta!.awsSshTarget).document_name).toBe("ssh-session-mgmt");
    closeTab();
    await settle();
    await open();
    expect(home.querySelector("details")!.open).toBe(true);
    await click("details summary");
    expect(home.querySelector("details")!.open).toBe(false);
    await click('input[value="shell"]');
    savedElsewhere = true;
    await click(".modal-actions .btn-accent");
    expect(home.querySelector('[role="alert"]')?.textContent).toContain(t("error.dynamic_discovery_sources_changed"));
    expect(app.activeTabId()).toBe("home");
    expect(home.querySelector(".card-sub")?.textContent).toContain("SSH over SSM");
    savedElsewhere = false;
    await click(".modal-actions .btn-accent");
    expect(app.activeTab()?.type).toBe("aws_native");
    expect(saved).toBeNull();
    closeTab();
    await settle();
    expect(home.querySelector(".card-sub")?.textContent).toContain("SSM Shell");
    expect(invokeMock.mock.calls.filter(([name]) => name === "discover_dynamic_targets")).toHaveLength(1);
    expect(invokeMock.mock.calls.some(([name]) => name === "save_dynamic_discovery_sources")).toBe(false);
  });

  it("fits a long credential list inside the AWS dialog and lets the user select the last entry", async () => {
    capabilities.cloudDiscovery = true;
    const credentials = Array.from({ length: 30 }, (_, i) => ({ id: String(i), name: "Key " + i, username: "ops" }));
    invokeMock.mockImplementation(async command => {
      if (command === "list_dynamic_discovery_sources") return [source];
      if (command === "discover_dynamic_targets") return { targets: [aws], errors: [] };
      if (command === "get_aws_connection_preferences") return [null];
      if (command === "list_credentials") return credentials;
      return [];
    });
    await discovery.refresh();
    const home = render(HomeScreen);
    await settle();
    home.querySelector<HTMLButtonElement>(".method-btn")!.click();
    await settle();
    home.querySelector<HTMLInputElement>('input[value="ssh"]')!.click();
    await settle();
    const dialog = home.querySelector<HTMLElement>('[role="dialog"]')!;
    const trigger = dialog.querySelector<HTMLButtonElement>(".rssh-select-trigger")!;
    vi.spyOn(dialog, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 100, 340, 320));
    const position = vi.spyOn(trigger, "getBoundingClientRect").mockReturnValue(new DOMRect(20, 290, 300, 36));
    trigger.click();
    await settle();
    const panel = dialog.querySelector<HTMLElement>(".rssh-select-list")!;
    expect(trigger.closest(".drop-up")).not.toBeNull();
    expect(parseFloat(panel.style.maxHeight)).toBeGreaterThan(36);
    expect(parseFloat(panel.style.maxHeight)).toBeLessThanOrEqual(190 + 36);
    position.mockReturnValue(new DOMRect());
    window.dispatchEvent(new Event("resize"));
    await settle();
    expect(trigger.closest(".drop-up")).not.toBeNull();
    position.mockReturnValue(new DOMRect(20, 180, 300, 36));
    dialog.dispatchEvent(new Event("scroll"));
    await settle();
    expect(trigger.closest(".drop-up")).toBeNull();
    expect(parseFloat(panel.style.maxHeight)).toBeGreaterThan(36);
    expect(parseFloat(panel.style.maxHeight)).toBeLessThanOrEqual(420 - 180);
    panel.querySelector<HTMLButtonElement>("li:last-child button")!.click();
    await settle();
    expect(trigger.textContent).toContain("Key 29 (ops)");
    expect(trigger.getAttribute("aria-expanded")).toBe("false");

    // The keyboard and zoom can move the visible area inside the same dialog.
    const viewport = Object.assign(new EventTarget(), { height: 280, offsetTop: 0 });
    vi.stubGlobal("visualViewport", viewport);
    const rect = new DOMRect(20, 240, 300, 36);
    position.mockReturnValue(rect);
    trigger.click();
    await settle();
    const reopened = dialog.querySelector<HTMLElement>(".rssh-select-list")!;
    expect(trigger.closest(".drop-up")).not.toBeNull();
    viewport.offsetTop = 120;
    viewport.dispatchEvent(new Event("scroll"));
    await settle();
    expect(trigger.closest(".drop-up")).toBeNull();
    expect(parseFloat(reopened.style.maxHeight)).toBe(viewport.offsetTop + viewport.height - rect.top - 4);
    viewport.height = 190;
    viewport.dispatchEvent(new Event("resize"));
    await settle();
    expect(trigger.closest(".drop-up")).not.toBeNull();
    expect(parseFloat(reopened.style.maxHeight)).toBe(rect.bottom - viewport.offsetTop - 4);
    trigger.click();
    await settle();
    position.mockClear();
    viewport.dispatchEvent(new Event("scroll"));
    viewport.dispatchEvent(new Event("resize"));
    expect(position).not.toHaveBeenCalled();
  });

  it("only overwrites other discovered instances on Connect, including when resetting to Shell", async () => {
    capabilities.cloudDiscovery = true;
    const ssh = { credential_id: "ops", document_name: "AWS-StartSSHSession", port_number: 2222 };
    const selected = { ...aws.connector_spec, ssh };
    const peer = { ...aws.connector_spec, instance_id: "i-99999999", ssh: { ...ssh, port_number: 22 } };
    const blank = { ...aws.connector_spec, instance_id: "i-88888888" };
    invokeMock.mockImplementation(async command => {
      if (command === "list_dynamic_discovery_sources") return [source];
      if (command === "discover_dynamic_targets") return {
        targets: [selected, peer, blank].map((connector_spec, i) => ({
          ...aws, id: connector_spec.instance_id, name: "EC2-" + i, connector_spec,
        })), errors: [],
      };
      if (command === "list_credentials") return [{ id: "ops", name: "Ops", username: "ec2-user" }];
      if (command === "get_aws_connection_preferences") return [ssh];
      return [];
    });
    await discovery.refresh();
    const home = render(HomeScreen);
    await settle();
    const click = async (selector: string) => { home.querySelector<HTMLElement>(selector)!.click(); await settle(); };
    const check = async () => {
      await click(".method-btn");
      const box = home.querySelector<HTMLInputElement>('[role="dialog"] input[type="checkbox"]')!;
      expect(box.checked).toBe(false);
      expect(box.closest("label")?.textContent).toContain("2");
      box.click();
      await settle();
    };
    await check();
    await click(".modal-actions .btn:not(.btn-accent)");
    expect(invokeMock.mock.calls.some(([name]) => name === "save_aws_connection_preference")).toBe(false);
    await check();
    await click(".modal-actions .btn-accent");
    expect(invokeMock).toHaveBeenCalledWith("save_aws_connection_preference", {
      target: selected, ssh, otherTargets: [peer, blank],
    });
    expect(app.activeTab()?.type).toBe("ssh");
    app.closeTab(app.activeTabId());
    app.setActiveWorkspace("home");
    await settle();
    expect([...home.querySelectorAll(".card-sub")].filter(el => el.textContent?.includes("SSH over SSM"))).toHaveLength(3);
    await check();
    await click('input[value="shell"]');
    await click(".modal-actions .btn-accent");
    expect(invokeMock).toHaveBeenCalledWith("save_aws_connection_preference", {
      target: selected, ssh: null, otherTargets: [{ ...peer, ssh }, { ...blank, ssh }],
    });
    expect(app.activeTab()?.type).toBe("aws_native");
    app.closeTab(app.activeTabId());
    expect(discovery.targets().map(t => t.connector_spec)).toEqual([selected, peer, blank].map(t => ({ ...t, ssh: null })));
  });

  it("never extends a confirmed overwrite to replacement instances or silently accepts newer credentials", async () => {
    capabilities.cloudDiscovery = true;
    let peer = { ...aws.connector_spec, instance_id: "i-11111111", ssh: null as app.AwsSsmSshOptions | null };
    invokeMock.mockImplementation(async command => {
      if (command === "list_dynamic_discovery_sources") return [source];
      if (command === "discover_dynamic_targets") return {
        targets: [aws, { ...aws, id: peer.instance_id, name: "Other", connector_spec: peer }], errors: [],
      };
      if (command === "get_aws_connection_preferences") return [null];
      if (command === "save_aws_connection_preference") throw new Error("conflict");
      return [];
    });
    await discovery.refresh();
    const home = render(HomeScreen);
    await settle();
    home.querySelector<HTMLButtonElement>(".method-btn")!.click();
    await settle();
    const box = home.querySelector<HTMLInputElement>('[role="dialog"] input[type="checkbox"]')!;
    const connect = home.querySelector<HTMLButtonElement>(".modal-actions .btn-accent")!;
    box.click();
    await settle();
    peer = { ...peer, instance_id: "i-22222222" };
    await discovery.refresh();
    await settle();
    connect.click();
    await settle();
    expect(invokeMock.mock.calls.some(([name]) => name === "save_aws_connection_preference")).toBe(false);
    expect(box.checked).toBe(false);
    expect(home.querySelector('[role="alert"]')).not.toBeNull();
    box.click();
    await settle();
    const confirmed = peer;
    peer = { ...peer, ssh: { credential_id: "new", document_name: "AWS-StartSSHSession" } };
    await discovery.refresh();
    await settle();
    connect.click();
    await settle();
    expect(invokeMock).toHaveBeenCalledWith("save_aws_connection_preference", {
      target: aws.connector_spec, ssh: null, otherTargets: [confirmed],
    });
    expect(home.querySelector('[role="alert"]')?.textContent).toContain("conflict");
    expect(app.activeTabId()).toBe("home");
  });

  it("asks for a replacement when the instance's SSH credential no longer exists", async () => {
    capabilities.cloudDiscovery = true;
    const ssh = { credential_id: "deleted", document_name: "ssh-session-mgmt" };
    let currentCredential = ssh.credential_id;
    invokeMock.mockImplementation(async (command) => {
      if (command === "discover_dynamic_targets") return { targets: [{ ...aws, connector_spec: { ...aws.connector_spec, ssh } }], errors: [] };
      if (command === "list_dynamic_discovery_sources") return [source];
      if (command === "list_credentials") return [{ id: currentCredential, name: "Ops", username: "ec2-user" }];
      if (command === "get_aws_connection_preferences") return [ssh];
      return [];
    });
    await discovery.refresh();
    const home = render(HomeScreen);
    await settle();
    currentCredential = "replacement";
    await discovery.refresh(source.id);
    await settle();
    home.querySelector<HTMLButtonElement>(".card-btn")!.click();
    await vi.waitFor(() => expect(home.querySelector('[role="dialog"]')).not.toBeNull());
    expect(app.activeTabId()).toBe("home");
    expect(home.querySelector<HTMLInputElement>('input[value="ssh"]')?.checked).toBe(true);
    expect(home.querySelector('[role="alert"]')?.textContent).toContain(t("error.cred_not_found"));
    const connect = home.querySelector<HTMLButtonElement>(".modal-actions .btn-accent")!;
    expect(connect.disabled).toBe(true);
    home.querySelector<HTMLButtonElement>(".rssh-select button")!.click();
    await settle();
    home.querySelector<HTMLButtonElement>(".rssh-select-option")!.click();
    await settle();
    expect(home.querySelector('[role="alert"]')).toBeNull();
    connect.click();
    await settle();
    expect(JSON.parse(app.activeTab()!.meta!.awsSshTarget)).toEqual({ ...instance, ...ssh, credential_id: "replacement" });
    expect(invokeMock).toHaveBeenCalledWith("save_aws_connection_preference", {
      target: { ...aws.connector_spec, ssh }, ssh: { ...ssh, credential_id: "replacement" },
    });
    app.closeTab(app.activeTabId());
  });

  it("blocks connections if discovery drops the target or changes its AWS account", async () => {
    capabilities.cloudDiscovery = true;
    let account = instance.account_id;
    invokeMock.mockImplementation(async (command) => {
      if (command === "list_dynamic_discovery_sources") return [source];
      if (command === "discover_dynamic_targets") return { targets: [{ ...aws, connector_spec: { ...aws.connector_spec, account_id: account } }], errors: [] };
      if (command === "get_aws_connection_preferences") return [null];
      return [];
    });
    await discovery.refresh();
    const home = render(HomeScreen);
    await settle();
    home.querySelector<HTMLButtonElement>(".method-btn")!.click();
    await settle();
    const connect = home.querySelector<HTMLButtonElement>(".modal-actions .btn-accent")!;
    await discovery.refresh();
    await settle();
    expect(connect.disabled).toBe(false);
    account = "999999999999";
    await discovery.refresh();
    await settle();
    expect(connect.disabled).toBe(true);
    expect(home.querySelector('[role="alert"]')?.textContent).toContain(t("error.dynamic_discovery_sources_changed"));
    account = instance.account_id;
    await discovery.refresh();
    await settle();
    expect(connect.disabled).toBe(false);
    discovery.invalidateSourceResults(new Set([source.id]));
    await settle();
    expect(connect.disabled).toBe(true);
    connect.click();
    expect(app.activeTabId()).toBe("home");
    expect(invokeMock.mock.calls.some(([name]) => name === "save_aws_connection_preference")).toBe(false);
  });

  it("does not launch or restore an instance removed while its method is saving", async () => {
    capabilities.cloudDiscovery = true;
    let finish!: () => void;
    invokeMock.mockImplementation(async command => {
      if (command === "list_dynamic_discovery_sources") return [source];
      if (command === "discover_dynamic_targets") return { targets: [aws], errors: [] };
      if (command === "get_aws_connection_preferences") return [null];
      if (command === "save_aws_connection_preference") return new Promise<void>(resolve => { finish = resolve; });
      return [];
    });
    await discovery.refresh();
    const home = render(HomeScreen);
    await settle();
    home.querySelector<HTMLButtonElement>(".method-btn")!.click();
    await settle();
    const connect = home.querySelector<HTMLButtonElement>(".modal-actions .btn-accent")!;
    connect.click();
    connect.click();
    await settle();
    expect(connect.disabled).toBe(true);
    expect(invokeMock.mock.calls.filter(([name]) => name === "save_aws_connection_preference")).toHaveLength(1);
    discovery.invalidateSourceResults(new Set([source.id]));
    finish();
    await settle();
    expect(discovery.targets()).toHaveLength(0);
    expect(app.activeTabId()).toBe("home");
  });

  it("offers native AWS on cloud-only mobile hosts without probing desktop CLIs", async () => {
    capabilities.localDiscovery = false;
    capabilities.cloudDiscovery = true;
    invokeMock.mockImplementation(async command => {
      if (command === "aws_signin_status") return { authenticated: false };
      if (command === "get_setting") return JSON.stringify({ auto_refresh: false, interval_seconds: 60 });
      return [];
    });
    const settings = render(DynamicDiscoverySettings);
    await settle();
    settings.querySelector<HTMLButtonElement>('.toolbar .btn-accent')!.click();
    await settle();
    expect(settings.textContent).toContain("AWS SSM (Native)");
    expect(settings.textContent).toContain("Sign in to AWS");
    expect(settings.textContent).not.toContain("Docker CLI");
    expect(settings.textContent).not.toContain("session-manager-plugin");
    expect(invokeMock.mock.calls.some(([command]) => command === "dynamic_discovery_tool_status" || command === "list_dynamic_discovery_contexts")).toBe(false);
  });

  it("saves a synced Docker source on a cloud-only host without probing it", async () => {
    capabilities.localDiscovery = false;
    capabilities.cloudDiscovery = true;
    let sources = [{ id: "docker", name: "Development", enabled: false, platform: "docker", context: "default", shell: "sh" }];
    invokeMock.mockImplementation(async (command, args) => {
      if (command === "list_dynamic_discovery_sources") return sources;
      if (command === "save_dynamic_discovery_sources") sources = args.sources;
      if (command === "discover_dynamic_targets") return { targets: [], errors: [] };
      return [];
    });
    const settings = render(DynamicDiscoverySettings);
    await settle();
    const toggle = settings.querySelector<HTMLInputElement>(".item-row input")!;
    toggle.click();
    await settle();
    expect(invokeMock.mock.calls.filter(([command]) => command === "list_dynamic_discovery_sources")).toHaveLength(2);
    expect(sources[0].enabled).toBe(true);
    expect(invokeMock.mock.calls.some(([command]) => command === "discover_dynamic_targets")).toBe(false);
  });

  it("places manual and automatic controls below New source and publishes manual results to Home", async () => {
    invokeMock.mockImplementation(async command => {
      if (command === "list_dynamic_discovery_sources") return [{ id: "docker", name: "Development", enabled: true, platform: "docker", context: "default", shell: "sh" }];
      if (command === "dynamic_discovery_tool_status") return { available: true, version: "1", error: null };
      if (command === "discover_dynamic_targets") return { targets: [target], errors: [] };
      return [];
    });
    const home = render(HomeScreen);
    const settings = render(DynamicDiscoverySettings);
    await settle();
    expect(invokeMock.mock.calls.some(([command]) => command === "discover_dynamic_targets")).toBe(false);
    const block = settings.querySelector<HTMLElement>('[aria-labelledby="discovery-refresh-title"]')!;
    expect(block).not.toBeNull();
    expect(settings.querySelector(".toolbar")!.compareDocumentPosition(block) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
    expect(block.querySelector('input[type="checkbox"]')).not.toBeNull();
    expect(block.querySelector('input[type="number"]')).not.toBeNull();
    const refresh = [...block.querySelectorAll("button")].find((button) => button.textContent === t("dynamic_discovery.manual_refresh"))!;
    expect(refresh).toBeDefined();
    refresh.click();
    await settle();
    expect(home.textContent).toContain("refreshed-container");
    app.openSettings();
    await settle();
    app.closeSettings();
    await settle();
    expect(invokeMock.mock.calls.filter(([command]) => command === "discover_dynamic_targets")).toHaveLength(1);
  });

  it("persists the shared interval without running discovery when automatic refresh is disabled", async () => {
    const settings = render(DynamicDiscoverySettings);
    await settle();
    const interval = settings.querySelector<HTMLInputElement>('input[type="number"]')!;
    expect(interval).not.toBeNull();
    interval.value = "120";
    interval.dispatchEvent(new Event("change", { bubbles: true }));
    await settle();
    expect(invokeMock).toHaveBeenCalledWith("set_setting", {
      key: "dynamic_discovery_refresh", value: JSON.stringify({ auto_refresh: false, interval_seconds: 120 }),
    });
    expect(invokeMock.mock.calls.some(([command]) => command === "discover_dynamic_targets")).toBe(false);
  });

  it("restores the switch when saving fails so its display agrees with the active schedule", async () => {
    const settings = render(DynamicDiscoverySettings);
    await settle();
    const toggle = settings.querySelector<HTMLInputElement>('.refresh-settings input[type="checkbox"]')!;
    expect(toggle.checked).toBe(false);
    invokeMock.mockRejectedValueOnce(new Error("settings read-only"));
    toggle.click();
    await settle();
    expect(toggle.checked).toBe(false);
    expect(discovery.preferences().auto_refresh).toBe(false);
  });

  it("refreshes only the edited source even when Home shows another source and automatic refresh is off", async () => {
    const dev = { id: target.source_id, name: target.source_name, enabled: true, platform: "docker", context: "default", shell: "sh" };
    const keep = { ...target, id: "keep", source_id: "other", source_name: "Other", name: "untouched" };
    let sources = [{ ...dev, id: keep.source_id, name: keep.source_name }, dev];
    let finish!: () => void;
    const pending = new Promise<void>(resolve => { finish = resolve; });
    invokeMock.mockImplementation(async (command, args) => {
      if (command === "list_dynamic_discovery_sources") return sources;
      if (command === "dynamic_discovery_tool_status") return { available: true, version: "1", error: null };
      if (command === "save_dynamic_discovery_sources") sources = args.sources;
      if (command === "discover_dynamic_targets") {
        if (!args) return { targets: [keep, target], errors: [] };
        await pending;
        return { targets: [{ ...target, source_name: sources[1].name, name: "new-container" }], errors: [] };
      }
      return [];
    });
    await discovery.refresh();
    invokeMock.mockClear();
    const home = render(HomeScreen);
    const settings = render(DynamicDiscoverySettings);
    await settle();
    expect(home.querySelector(".card-name")?.textContent).toBe(keep.name);
    settings.querySelector<HTMLButtonElement>('[aria-label="Edit Development"]')!.click();
    await settle();
    const name = settings.querySelector<HTMLInputElement>('.inline-form input[type="text"]')!;
    name.value = "Production";
    name.dispatchEvent(new Event("input", { bubbles: true }));
    await settle();
    settings.querySelector<HTMLButtonElement>(".form-actions .btn-accent")!.click();
    await vi.waitFor(() => expect(settings.querySelector(".inline-form")).toBeNull());
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "discover_dynamic_targets"))
      .toEqual([["discover_dynamic_targets", { sourceId: dev.id }]]);
    expect(discovery.targets()).toEqual([keep]);
    finish();
    await settle();
    expect(home.querySelector(".card-name")?.textContent).toBe(keep.name);
    home.querySelector<HTMLButtonElement>(".source-trigger")!.click();
    await settle();
    home.querySelector<HTMLButtonElement>('[data-source="docker"]')!.click();
    await settle();
    expect(home.querySelector(".source-trigger")?.textContent).toContain("Production");
    expect(home.querySelector(".card-name")?.textContent).toBe("new-container");
  });

  it.each([false, true])("invalidates Home targets only after a source disable is saved (save fails=%s)", async (fails) => {
    const notify = vi.spyOn(localStorage, "setItem");
    let sources = [{ id: "docker", name: "Development", enabled: true, platform: "docker", context: "default", shell: "sh" }];
    invokeMock.mockImplementation(async (command, args) => {
      if (command === "list_dynamic_discovery_sources") return sources;
      if (command === "dynamic_discovery_tool_status") return { available: true, version: "1", error: null };
      if (command === "discover_dynamic_targets") return { targets: [target], errors: [] };
      if (command === "save_dynamic_discovery_sources") {
        if (fails) throw new Error("settings read-only");
        sources = args.sources;
      }
      return [];
    });
    await discovery.refresh();
    invokeMock.mockClear();
    const home = render(HomeScreen);
    const settings = render(DynamicDiscoverySettings);
    await settle();
    expect(home.textContent).toContain(target.name);
    const toggle = settings.querySelector<HTMLInputElement>('.item-actions input[type="checkbox"]')!;
    toggle.click();
    await settle();
    expect(toggle.checked).toBe(fails);
    expect(home.textContent!.includes(target.name)).toBe(fails);
    expect(invokeMock.mock.calls.some(([command]) => command === "discover_dynamic_targets")).toBe(false);
    const sourceChanges = notify.mock.calls.filter(([key]) => key === "dynamic_discovery_sources.changed");
    expect(sourceChanges).toHaveLength(fails ? 0 : 1);
    if (fails) return;
    expect(JSON.parse(sourceChanges[0][1])).toEqual({ ids: ["docker"], nonce: expect.any(String) });
    await vi.waitFor(() => expect(toggle.disabled).toBe(false));
    toggle.click();
    await vi.waitFor(() => expect(home.textContent).toContain(target.name));
    expect(invokeMock.mock.calls.filter(([cmd]) => cmd === "discover_dynamic_targets"))
      .toEqual([["discover_dynamic_targets", { sourceId: target.source_id }]]);
  });

  it("blocks all source edits during a pending save and preserves both sequential disables", async () => {
    let sources = ["first", "second"].map((id) => ({
      id, name: id, enabled: true, platform: "docker", context: "default", shell: "sh",
    }));
    let finishSave!: () => void;
    invokeMock.mockImplementation(async (command, args) => {
      if (command === "list_dynamic_discovery_sources") return sources;
      if (command === "dynamic_discovery_tool_status") return { available: true, version: "1", error: null };
      if (command === "save_dynamic_discovery_sources") {
        await new Promise<void>((resolve) => { finishSave = resolve; });
        sources = args.sources;
      }
      return [];
    });
    const settings = render(DynamicDiscoverySettings);
    await settle();
    const toggles = () => [...settings.querySelectorAll<HTMLInputElement>('.item-actions input[type="checkbox"]')];
    toggles()[0].click();
    await settle();
    expect(toggles().every((input) => input.matches(":disabled"))).toBe(true);
    expect([...settings.querySelectorAll<HTMLButtonElement>(".toolbar button, .item-actions button")]
      .every((button) => button.matches(":disabled"))).toBe(true);
    toggles()[1].click();
    await settle();
    expect(invokeMock.mock.calls.filter(([command]) => command === "save_dynamic_discovery_sources")).toHaveLength(1);

    finishSave();
    await vi.waitFor(() => expect(toggles().every((input) => !input.matches(":disabled"))).toBe(true));
    expect(toggles().map((input) => input.checked)).toEqual([false, true]);
    toggles()[1].click();
    await settle();
    finishSave();
    await vi.waitFor(() => expect(toggles().every((input) => !input.matches(":disabled"))).toBe(true));
    expect(sources.map((source) => source.enabled)).toEqual([false, false]);
    expect(toggles().map((input) => input.checked)).toEqual([false, false]);
  });
});
