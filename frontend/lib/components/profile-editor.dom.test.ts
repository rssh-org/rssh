import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import ProfileEditor from "./ProfileEditor.svelte";
import { setLocale } from "../i18n/index.svelte.ts";
import type { Profile } from "../stores/app.svelte.ts";

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("../stores/app.svelte.ts", () => ({
  loadCredentials: async () => [
    { id: "credential", name: "Login", username: "root", type: "key" },
    { id: "proxy-auth", name: "Proxy", username: "user", type: "password" },
  ],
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
let profile: typeof sourceProfile & Partial<Profile>;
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

describe("SSH outbound proxy", () => {
  const saveDisabled = () => document.querySelector<HTMLButtonElement>(".form-actions .btn-accent")!.disabled;

  it("upgrades a direct profile to SOCKS5 using only a password credential reference", async () => {
    await render({ id: "source" });
    expect(document.getElementById("profile-proxy-host")).toBeNull();
    await select("profile-proxy", "SOCKS5");
    expect(saveDisabled()).toBe(true);
    for (const invalid of ["socks5://127.0.0.1:10808", "user:secret@proxy.example", "proxy example"]) {
      input("profile-proxy-host", invalid);
      expect(saveDisabled()).toBe(true);
    }
    input("profile-proxy-host", " 127.0.0.1 ");
    for (const invalid of ["0", "65536", "1.5", ""]) {
      input("profile-proxy-port", invalid);
      expect(saveDisabled()).toBe(true);
    }
    input("profile-proxy-port", "10808");
    const auth = document.getElementById("profile-proxy-credential")!;
    auth.click();
    await settle();
    expect(auth.parentElement!.textContent).not.toContain("Login (root)");
    auth.click();
    await settle();
    await select("profile-proxy-credential", "Proxy (user)");
    await save();
    expect(invokeMock).toHaveBeenCalledWith("update_profile", {
      profile: expect.objectContaining({
        credential_id: "credential", bastion_profile_id: null,
        proxy: { kind: "socks5", host: "127.0.0.1", port: 10808, credential_id: "proxy-auth" },
      }),
    });
  });

  it("excludes the SSH password from proxy choices without discarding a conflicting selection", async () => {
    profile.proxy = { kind: "http", host: "proxy.example", port: 8080, credential_id: "proxy-auth" };
    await render({ id: "source" });
    await select("profile-credential", "Proxy (user)");
    expect(saveDisabled()).toBe(true);
    expect(document.querySelector('[role="alert"]')).not.toBeNull();
    const auth = document.getElementById("profile-proxy-credential")!;
    auth.click();
    await settle();
    expect(auth.parentElement!.textContent).not.toContain("Proxy (user)");
    auth.click();
    await select("profile-credential", "Login (root)");
    expect(auth.textContent).toContain("Proxy (user)");
    await save();
    expect(invokeMock).toHaveBeenCalledWith("update_profile", {
      profile: expect.objectContaining({ proxy: profile.proxy }),
    });
  });

  it("copies HTTP CONNECT settings and blocks a conflicting bastion until explicitly cleared", async () => {
    profile.proxy = { kind: "http", host: "proxy.example", port: 8080, credential_id: null };
    await render({ copyFromId: "source" });
    expect(document.getElementById("profile-proxy")?.textContent).toContain("HTTP CONNECT");
    await select("profile-bastion", "Jump (jump.example:22)");
    expect(saveDisabled()).toBe(true);
    await select("profile-bastion", "(none)");
    await save();
    expect(invokeMock).toHaveBeenCalledWith("create_profile", {
      profile: expect.objectContaining({ proxy: profile.proxy, bastion_profile_id: null }),
    });
  });

  it("does not silently discard a missing proxy credential or switch back to direct", async () => {
    profile.proxy = { kind: "socks5", host: "proxy.example", port: 1080, credential_id: "deleted" };
    await render({ id: "source" });
    expect(saveDisabled()).toBe(true);
    expect(document.querySelector('[role="alert"]')).not.toBeNull();
    await select("profile-proxy", "(none)");
    await save();
    expect(invokeMock).toHaveBeenCalledWith("update_profile", {
      profile: expect.objectContaining({ proxy: null }),
    });
  });
});
