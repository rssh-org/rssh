import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import ProfileEditor from "./ProfileEditor.svelte";
import ForwardEditor from "./ForwardEditor.svelte";
import SerialProfileEditor from "./SerialProfileEditor.svelte";
import TelnetProfileEditor from "./TelnetProfileEditor.svelte";
import CredentialEditor from "./CredentialEditor.svelte";
import { setLocale } from "../i18n/index.svelte.ts";
import type { Profile } from "../stores/app.svelte.ts";

const invokeMock = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("../stores/app.svelte.ts", () => ({
  capabilities: () => ({ sshAgent: true, defaultKeyFiles: true }),
  loadCredentials: async () => [{ id: "credential", name: "Login", username: "root" }],
  loadProfiles: async () => [{ id: "jump", name: "Jump", host: "jump.example", port: 22 }],
  loadGroups: async () => [{ id: "work", name: "Work" }],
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
  credential_id: "credential", route: { kind: "direct" as const }, init_command: null,
  group_id: null, algorithms,
};
let profile: Partial<Profile>;
let component: ReturnType<typeof mount> | undefined;

async function settle() {
  flushSync();
  await tick();
  flushSync();
}

async function render(props: { id?: string; copyFromId?: string } = {}, Editor = ProfileEditor) {
  component = mount(Editor, { target: document.body, props });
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
    if (command === "serial_list_ports") return [];
    if (command === "serial_get_capabilities") return { baudRates: [], flowControl: true, xany: true };
    if (["create_forward", "create_serial_profile", "create_telnet_profile"].includes(command)) return null;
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

function formSections() {
  return [...document.querySelectorAll(".form > fieldset")];
}

it("keeps a key on same-type selection but never reuses it as a password", async () => {
  invokeMock.mockResolvedValueOnce({
    id: "c", name: "Login", username: "root", type: "key", secret: "old key", save_to_remote: false,
  }).mockResolvedValueOnce(null);
  component = mount(CredentialEditor, { target: document.body, props: { id: "c" } });
  await settle();
  await select("credential-type", "Private Key (PEM)");
  expect(document.querySelector("textarea")!.value).toBe("old key");
  await select("credential-type", "Password");
  const password = document.querySelector<HTMLInputElement>('input[type="password"]')!;
  expect(password.value).toBe("");
  password.value = " new password ";
  password.dispatchEvent(new Event("input", { bubbles: true }));
  await settle();
  document.querySelector<HTMLButtonElement>(".form .btn-accent")!.click();
  await settle();
  expect(invokeMock).toHaveBeenCalledWith("update_credential", {
    credential: expect.objectContaining({ type: "password", secret: " new password " }),
  });
});

it("does not let a pending default key read race a type change or save", async () => {
  let resolveKey!: (key: string) => void;
  invokeMock.mockResolvedValueOnce({
    id: "c", name: "Login", username: "root", type: "key", secret: null, save_to_remote: false,
  }).mockReturnValueOnce(new Promise<string>(resolve => { resolveKey = resolve; }));
  component = mount(CredentialEditor, { target: document.body, props: { id: "c" } });
  await settle();
  document.querySelector<HTMLButtonElement>(".key-quick .chip")!.click();
  await settle();
  expect(document.querySelector<HTMLButtonElement>(".rssh-select-trigger")!.disabled).toBe(true);
  expect(document.querySelector<HTMLButtonElement>(".form .btn-accent")!.disabled).toBe(true);
  resolveKey("new key");
  await settle();
  expect(document.querySelector("textarea")!.value).toBe("new key");
  await select("credential-type", "None");
  await select("credential-type", "Private Key (PEM)");
  expect(document.querySelector("textarea")!.value).toBe("");
});

it("keeps forwarding details together and numbers each new rule separately", async () => {
  await render({}, ForwardEditor);
  const [general, rule] = formSections();
  expect(general.querySelectorAll("#forward-name, #forward-group, #forward-profile")).toHaveLength(3);
  expect(rule.querySelector("#forward-local-port-0")).not.toBeNull();
  input("forward-name", "Tunnel");
  await select("forward-group", "Work");
  await select("forward-profile", "Jump");
  document.querySelector<HTMLButtonElement>(".rules-header button")!.click();
  await settle();
  expect(formSections().map(section => section.querySelector("legend")?.textContent))
    .toEqual(["General", "Rule 1", "Rule 2"]);
  await save();
  expect(invokeMock).toHaveBeenCalledWith("create_forward", {
    forward: expect.objectContaining({
      name: "Tunnel", group_id: "work", profile_id: "jump",
      rules: [expect.objectContaining({ local_port: 8080 }), expect.objectContaining({ local_port: 8081 })],
    }),
  });
});

it("groups serial line and terminal controls without changing the saved settings", async () => {
  await render({}, SerialProfileEditor);
  const [general, line, terminal, script] = formSections();
  expect(general.querySelectorAll("#serial-name, #serial-group")).toHaveLength(2);
  expect(line.querySelectorAll("#serial-port, #serial-baud, #serial-flow")).toHaveLength(3);
  expect(terminal.querySelectorAll("#serial-input-mode, #serial-output-mode")).toHaveLength(2);
  expect(script.querySelector("#serial-login-script")).not.toBeNull();
  input("serial-name", "Console");
  await select("serial-group", "Work");
  input("serial-port", "/dev/tty.test");
  input("serial-baud", "9600");
  await save();
  expect(invokeMock).toHaveBeenCalledWith("create_serial_profile", {
    profile: expect.objectContaining({ name: "Console", group_id: "work", port: "/dev/tty.test", baud_rate: 9600 }),
  });
});

it("pairs the Telnet host and port and keeps script sync opt-in next to the script", async () => {
  await render({}, TelnetProfileEditor);
  const [general, endpoint, terminal, script] = formSections();
  expect(general.querySelectorAll("#telnet-name, #telnet-group")).toHaveLength(2);
  expect(endpoint.querySelectorAll(".address-row input")).toHaveLength(2);
  expect(terminal.querySelectorAll("#telnet-backspace, #telnet-echo-mode")).toHaveLength(2);
  expect(script.querySelector("#telnet-login-script")).not.toBeNull();
  expect(script.querySelector<HTMLInputElement>('input[type="checkbox"]')!.checked).toBe(false);
  input("telnet-name", "Router");
  await select("telnet-group", "Work");
  input("telnet-host", "router.example");
  input("telnet-port", "2323");
  await save();
  expect(invokeMock).toHaveBeenCalledWith("create_telnet_profile", {
    profile: expect.objectContaining({ name: "Router", group_id: "work", port: 2323, save_script_to_remote: false }),
  });
});

it("groups SSH fields and keeps each host next to its own port", async () => {
  await render();
  const sections = formSections();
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
      profile: expect.objectContaining({ name: "Server", terminal_encoding: encoding, route: { kind: "direct" } }),
    });
  });

  it("defaults an old profile to UTF-8 and saves a changed encoding", async () => {
    await render({ id: "source" });
    expect(document.getElementById("profile-terminal-encoding")?.textContent).toContain("UTF-8");
    await select("profile-terminal-encoding", "GBK");
    await save();

    expect(invokeMock).toHaveBeenCalledWith("update_profile", {
      previous: sourceProfile,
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
      ...(mode === "edit" ? { previous: profile } : {}),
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

  it.each([undefined, { kind: "future" }])("blocks editing a missing or unknown route (%j)", async (route) => {
    profile.route = route as Profile["route"];
    await render({ id: "source" });
    expect(document.querySelector(".load-error")).not.toBeNull();
    expect(saveDisabled()).toBe(true);
  });

  it.each([
    ["SOCKS5", "socks5", "1080"], ["HTTP CONNECT", "http", "8080"],
  ])("adds %s to a direct profile and rejects malformed addresses and ports", async (label, kind, defaultPort) => {
    await render({ id: "source" });
    expect(document.getElementById("profile-connection-method")?.textContent).toContain("Direct");
    await choose(label);
    expect(document.getElementById("profile-bastion")).toBeNull();
    expect(document.querySelector<HTMLInputElement>("#profile-proxy-port")?.value).toBe(defaultPort);
    expect(saveDisabled()).toBe(true);
    for (const host of ["socks5://127.0.0.1:10808", "user:secret@proxy.example", "proxy example",
      "proxy.example:1080", "127.0.0.1:80", "[::1]:80", "2001:::1", "a".repeat(256)]) {
      input("profile-proxy-host", host);
      expect(saveDisabled()).toBe(true);
      expect(document.querySelector(".form-error")).not.toBeNull();
    }
    input("profile-proxy-host", " 127.0.0.1 ");
    for (const port of ["0", "65536", "1.5", ""]) {
      input("profile-proxy-port", port);
      expect(saveDisabled()).toBe(true);
    }
    input("profile-proxy-port", "10808");
    await save();
    expect(invokeMock).toHaveBeenCalledWith("update_profile", {
      previous: sourceProfile,
      profile: expect.objectContaining({
        credential_id: "credential",
        route: { kind, host: "127.0.0.1", port: 10808 },
      }),
    });
  });

  it("validates both endpoints for a proxy and keeps the original route while editing", async () => {
    profile.route = { kind: "http", host: "proxy.example", port: 8080 };
    await render({ id: "source" });
    input("profile-host", "server.example:22");
    expect(saveDisabled()).toBe(true);
    input("profile-host", "2001:db8::1");
    input("profile-proxy-host", "::ffff:192.0.2.1");
    for (const port of ["0", "65536", "1.5", ""]) {
      input("profile-port", port);
      expect(saveDisabled()).toBe(true);
    }
    input("profile-port", "2222");
    await save();
    expect(invokeMock).toHaveBeenCalledWith("update_profile", {
      previous: { ...sourceProfile, route: { kind: "http", host: "proxy.example", port: 8080 } },
      profile: expect.objectContaining({
        host: "2001:db8::1", port: 2222,
        route: { kind: "http", host: "::ffff:192.0.2.1", port: 8080 },
      }),
    });
  });

  it("keeps each protocol's port while editing a copy and saves only the selected method", async () => {
    profile.route = { kind: "http", host: "proxy.example", port: 8888 };
    await render({ copyFromId: "source" });
    expect(document.getElementById("profile-connection-method")?.textContent).toContain("HTTP CONNECT");
    await choose("SOCKS5");
    expect(document.querySelector<HTMLInputElement>("#profile-proxy-port")?.value).toBe("1080");
    await choose("SSH jump host");
    await select("profile-bastion", "Jump (jump.example:22)");
    await choose("HTTP CONNECT");
    await save();
    expect(invokeMock).toHaveBeenCalledWith("create_profile", {
      profile: { ...profile, id: expect.any(String), name: "Server_copy", terminal_encoding: "utf-8" },
    });
  });

  it("requires a jump host when switching from a proxy and clears the proxy on save", async () => {
    profile.route = { kind: "socks5", host: "proxy.example", port: 1080 };
    await render({ id: "source" });
    await choose("SSH jump host");
    expect(document.querySelector("#profile-proxy-host, #profile-proxy-port")).toBeNull();
    expect(saveDisabled()).toBe(true);
    await select("profile-bastion", "Jump (jump.example:22)");
    await save();
    expect(invokeMock).toHaveBeenCalledWith("update_profile", {
      previous: profile,
      profile: { ...sourceProfile, terminal_encoding: "utf-8", route: { kind: "bastion", profile_id: "jump" } },
    });
  });

  it("restores a jump host and clears it when switching to a proxy", async () => {
    profile.route = { kind: "bastion", profile_id: "jump" };
    await render({ id: "source" });
    expect(document.getElementById("profile-connection-method")?.textContent).toContain("SSH jump host");
    expect(document.getElementById("profile-bastion")?.textContent).toContain("Jump (jump.example:22)");
    await choose("SOCKS5");
    input("profile-proxy-host", "proxy.example");
    await save();
    expect(invokeMock).toHaveBeenCalledWith("update_profile", {
      previous: profile,
      profile: expect.objectContaining({
        route: { kind: "socks5", host: "proxy.example", port: 1080 },
      }),
    });
  });

  it("does not silently make a missing jump host direct", async () => {
    profile.route = { kind: "bastion", profile_id: "deleted" };
    await render({ id: "source" });
    expect(document.getElementById("profile-bastion")).not.toBeNull();
    expect(saveDisabled()).toBe(true);
    await choose("Direct");
    await save();
    expect(invokeMock).toHaveBeenCalledWith("update_profile", {
      previous: profile,
      profile: expect.objectContaining({ route: { kind: "direct" } }),
    });
  });

  it("clears an invalid proxy explicitly when switching back to direct", async () => {
    profile.route = { kind: "socks5", host: "proxy.example", port: 1080 };
    await render({ id: "source" });
    input("profile-proxy-port", "");
    expect(saveDisabled()).toBe(true);
    await choose("Direct");
    await save();
    expect(invokeMock).toHaveBeenCalledWith("update_profile", {
      previous: profile,
      profile: expect.objectContaining({ route: { kind: "direct" } }),
    });
  });
});
