import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import ProfileEditor from "./ProfileEditor.svelte";
import { setLocale } from "../i18n/index.svelte.ts";
import type { Profile } from "../stores/app.svelte.ts";

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("../stores/app.svelte.ts", () => ({
  loadCredentials: async () => [{ id: "credential", name: "Login", username: "root" }],
  loadProfiles: async () => [{ id: "jump", name: "Jump", host: "jump.example", port: 22 }],
  loadGroups: async () => [],
  navigate: vi.fn(),
}));

const algorithms = {
  kex: ["curve25519-sha256"],
  key: ["ssh-ed25519"],
  cipher: ["aes256-gcm@openssh.com"],
  mac: ["hmac-sha2-256"],
  compression: ["none"],
};
const sourceProfile = {
  id: "source", name: "Server", host: "server.example", port: 22,
  credential_id: "credential", bastion_profile_id: null, init_command: null,
  group_id: null, algorithms,
};
let profile: Partial<Profile>;
let component: ReturnType<typeof mount> | undefined;

async function settle() {
  flushSync();
  await tick();
  flushSync();
}

async function render(props: { id?: string; copyFromId?: string } = {}) {
  component = mount(ProfileEditor, { target: document.body, props });
  await settle();
  await vi.waitFor(() => expect(document.querySelector(".form")?.getAttribute("aria-busy")).toBe("false"));
}

async function select(id: string, label: string) {
  const trigger = document.getElementById(id) as HTMLButtonElement;
  trigger.click();
  await settle();
  const option = [...trigger.parentElement!.querySelectorAll<HTMLButtonElement>(".rssh-select-option")]
    .find((button) => button.textContent.trim() === label)!;
  option.click();
  await settle();
}

async function save() {
  const button = document.querySelector<HTMLButtonElement>(".form-actions .btn-accent")!;
  expect(button.disabled).toBe(false);
  button.click();
  await settle();
}

function input(id: string, value: string) {
  const field = document.getElementById(id) as HTMLInputElement;
  field.value = value;
  field.dispatchEvent(new Event("input", { bubbles: true }));
  flushSync();
}

beforeEach(() => {
  profile = { ...sourceProfile };
  invokeMock.mockReset().mockImplementation(async (command: string) => {
    if (command === "ssh_algorithm_catalog") return { defaults: algorithms, supported: algorithms };
    if (command === "get_profile") return profile;
    if (command === "create_profile" || command === "update_profile") return null;
    throw new Error(`Unexpected command: ${command}`);
  });
  setLocale("en");
});

afterEach(async () => {
  if (component) await unmount(component);
  component = undefined;
  document.body.innerHTML = "";
});

it("groups SSH fields and keeps each host next to its own port", async () => {
  await render();
  const sections = [...document.querySelectorAll(".form > fieldset")];
  expect(sections.map(section => section.querySelector("legend")?.textContent))
    .toEqual(["General", "SSH connection", "Terminal"]);
  expect(sections[0].querySelectorAll("#profile-name, #profile-group")).toHaveLength(2);
  expect(sections[1].querySelectorAll("#profile-credential, #profile-connection-method")).toHaveLength(2);
  expect(sections[2].querySelectorAll("#profile-init-command, #profile-terminal-encoding")).toHaveLength(2);

  await select("profile-connection-method", "SOCKS5");
  const rows = sections[1].querySelectorAll(".address-row");
  expect(rows).toHaveLength(2);
  expect(rows[0].querySelectorAll("#profile-host, #profile-port")).toHaveLength(2);
  expect(rows[1].querySelectorAll("#profile-proxy-host, #profile-proxy-port")).toHaveLength(2);
});

describe("SSH profile terminal encoding", () => {
  it.each(["utf-8", "gbk"])("creates a profile with %s encoding", async (encoding) => {
    await render();
    expect(document.getElementById("profile-terminal-encoding")?.textContent).toContain("UTF-8");
    input("profile-name", "Server");
    input("profile-host", "server.example");
    await select("profile-credential", "Login (root)");
    if (encoding === "gbk") await select("profile-terminal-encoding", "GBK");
    await save();

    expect(invokeMock).toHaveBeenCalledWith("create_profile", {
      profile: expect.objectContaining({ name: "Server", terminal_encoding: encoding, proxy: null }),
    });
  });

  it("defaults an old profile to UTF-8 and saves a changed encoding", async () => {
    await render({ id: "source" });
    expect(document.getElementById("profile-terminal-encoding")?.textContent).toContain("UTF-8");
    await select("profile-terminal-encoding", "GBK");
    await save();

    expect(invokeMock).toHaveBeenCalledWith("update_profile", {
      profile: expect.objectContaining({ id: "source", terminal_encoding: "gbk" }),
    });
  });

  it.each(["edit", "copy"])("preserves GBK when opening a profile to %s", async (mode) => {
    profile.terminal_encoding = "gbk";
    await render(mode === "edit" ? { id: "source" } : { copyFromId: "source" });
    expect(document.getElementById("profile-terminal-encoding")?.textContent).toContain("GBK");
    await save();

    const command = mode === "edit" ? "update_profile" : "create_profile";
    expect(invokeMock).toHaveBeenCalledWith(command, {
      profile: expect.objectContaining({
        id: mode === "edit" ? "source" : expect.not.stringMatching(/^source$/),
        name: mode === "edit" ? "Server" : "Server_copy",
        terminal_encoding: "gbk",
      }),
    });
  });
});

describe("SSH connection method", () => {
  const saveDisabled = () => document.querySelector<HTMLButtonElement>(".form-actions .btn-accent")!.disabled;
  const choose = (label: string) => select("profile-connection-method", label);

  it("offers one method selector and hides the route fields by default", async () => {
    await render();
    const method = document.getElementById("profile-connection-method")!;
    expect(method.textContent).toContain("Direct");
    expect(document.querySelector("#profile-bastion, #profile-proxy, #profile-proxy-host, #profile-proxy-port")).toBeNull();
    method.click();
    await settle();
    expect([...method.parentElement!.querySelectorAll(".rssh-select-option")].map(el => el.textContent?.trim()))
      .toEqual(["Direct", "SSH jump host", "SOCKS5", "HTTP CONNECT"]);
  });

  it.each([
    ["SOCKS5", "socks5", "1080"], ["HTTP CONNECT", "http", "8080"],
  ])("adds %s to a legacy profile and rejects malformed addresses and ports", async (label, kind, defaultPort) => {
    await render({ id: "source" });
    expect(document.getElementById("profile-connection-method")?.textContent).toContain("Direct");
    await choose(label);
    expect(document.getElementById("profile-bastion")).toBeNull();
    expect(document.querySelector<HTMLInputElement>("#profile-proxy-port")?.value).toBe(defaultPort);
    expect(saveDisabled()).toBe(true);
    for (const host of ["socks5://127.0.0.1:10808", "user:secret@proxy.example", "proxy example"]) {
      input("profile-proxy-host", host);
      expect(saveDisabled()).toBe(true);
    }
    input("profile-proxy-host", " 127.0.0.1 ");
    for (const port of ["0", "65536", "1.5", ""]) {
      input("profile-proxy-port", port);
      expect(saveDisabled()).toBe(true);
    }
    input("profile-proxy-port", "10808");
    await save();
    expect(invokeMock).toHaveBeenCalledWith("update_profile", {
      profile: expect.objectContaining({
        credential_id: "credential",
        proxy: { kind, host: "127.0.0.1", port: 10808 },
      }),
    });
  });

  it("keeps each protocol's port while editing a copy and saves only the selected method", async () => {
    profile.proxy = { kind: "http", host: "proxy.example", port: 8888 };
    await render({ copyFromId: "source" });
    expect(document.getElementById("profile-connection-method")?.textContent).toContain("HTTP CONNECT");
    await choose("SOCKS5");
    expect(document.querySelector<HTMLInputElement>("#profile-proxy-port")?.value).toBe("1080");
    await choose("SSH jump host");
    await select("profile-bastion", "Jump (jump.example:22)");
    await choose("HTTP CONNECT");
    await save();
    expect(invokeMock).toHaveBeenCalledWith("create_profile", {
      profile: expect.objectContaining({ proxy: profile.proxy, bastion_profile_id: null }),
    });
  });

  it("requires a jump host when switching from a proxy and clears the proxy on save", async () => {
    profile.proxy = { kind: "socks5", host: "proxy.example", port: 1080 };
    await render({ id: "source" });
    await choose("SSH jump host");
    expect(document.querySelector("#profile-proxy-host, #profile-proxy-port")).toBeNull();
    expect(saveDisabled()).toBe(true);
    await select("profile-bastion", "Jump (jump.example:22)");
    await save();
    expect(invokeMock).toHaveBeenCalledWith("update_profile", {
      profile: expect.objectContaining({ bastion_profile_id: "jump", proxy: null }),
    });
  });

  it("restores a legacy jump host and clears it when switching to a proxy", async () => {
    profile.bastion_profile_id = "jump";
    await render({ id: "source" });
    expect(document.getElementById("profile-connection-method")?.textContent).toContain("SSH jump host");
    expect(document.getElementById("profile-bastion")?.textContent).toContain("Jump (jump.example:22)");
    await choose("SOCKS5");
    input("profile-proxy-host", "proxy.example");
    await save();
    expect(invokeMock).toHaveBeenCalledWith("update_profile", {
      profile: expect.objectContaining({
        bastion_profile_id: null,
        proxy: { kind: "socks5", host: "proxy.example", port: 1080 },
      }),
    });
  });

  it("does not silently make a missing jump host direct", async () => {
    profile.bastion_profile_id = "deleted";
    await render({ id: "source" });
    expect(document.getElementById("profile-bastion")).not.toBeNull();
    expect(saveDisabled()).toBe(true);
    await choose("Direct");
    await save();
    expect(invokeMock).toHaveBeenCalledWith("update_profile", {
      profile: expect.objectContaining({ bastion_profile_id: null, proxy: null }),
    });
  });

  it("clears an invalid proxy explicitly when switching back to direct", async () => {
    profile.proxy = { kind: "socks5", host: "proxy.example", port: 1080 };
    await render({ id: "source" });
    input("profile-proxy-port", "");
    expect(saveDisabled()).toBe(true);
    await choose("Direct");
    await save();
    expect(invokeMock).toHaveBeenCalledWith("update_profile", {
      profile: expect.objectContaining({ bastion_profile_id: null, proxy: null }),
    });
  });
});
