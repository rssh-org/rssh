import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import ConnectionList from "./ConnectionList.svelte";
import { errMsg, setLocale, t } from "../i18n/index.svelte.ts";
import type { Profile } from "../stores/app.svelte.ts";
import { toasts } from "../stores/toast.svelte.ts";

const { invokeMock, pickTextFileMock, saveTextFileMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  pickTextFileMock: vi.fn(),
  saveTextFileMock: vi.fn(),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("../pick-file.ts", () => ({ pickTextFile: pickTextFileMock }));
vi.mock("../save-file.ts", async (importOriginal) => ({
  ...await importOriginal<typeof import("../save-file.ts")>(), saveTextFile: saveTextFileMock,
}));

let component: ReturnType<typeof mount> | undefined;
let profiles: Profile[];

const importedProfile: Profile = {
  id: "imported-profile",
  name: "Imported production",
  host: "prod.example.com",
  port: 22,
  credential_id: "credential-1",
  route: { kind: "direct" },
  init_command: null,
  terminal_encoding: "utf-8",
  group_id: null,
  algorithms: { kex: [], key: [], cipher: [], mac: [], compression: [] },
};

async function settle() {
  flushSync();
  await tick();
  flushSync();
}

async function renderList() {
  const target = document.createElement("div");
  document.body.append(target);
  component = mount(ConnectionList, { target });
  await settle();
  await vi.waitFor(() => expect(target.querySelector('[aria-busy="false"]')).not.toBeNull());
  return target;
}

function actionButton(target: HTMLElement, action: "import" | "export"): HTMLButtonElement {
  const button = Array.from(target.querySelectorAll("button"))
    .find((candidate) => candidate.textContent?.trim() === t(`common.${action}`));
  expect(button).toBeDefined();
  return button!;
}

beforeEach(() => {
  vi.useFakeTimers();
  profiles = [];
  invokeMock.mockReset().mockImplementation(async (command: string) => {
    if (command === "list_profiles") return profiles;
    if (command === "import_config") profiles = [importedProfile];
    return [];
  });
  pickTextFileMock.mockReset().mockResolvedValue({ name: "backup.json", text: '{"profiles":[]}' });
  saveTextFileMock.mockReset().mockResolvedValue("backup.json");
  setLocale("en");
});

afterEach(async () => {
  if (component) await unmount(component);
  component = undefined;
  await vi.runOnlyPendingTimersAsync();
  vi.useRealTimers();
  document.body.innerHTML = "";
});

describe("connection list import", () => {
  it("imports the selected JSON and immediately displays the merged connections", async () => {
    const target = await renderList();

    actionButton(target, "import").click();

    await vi.waitFor(() => expect(target.textContent).toContain(importedProfile.name));
    expect(pickTextFileMock).toHaveBeenCalledWith({ accept: ".json,application/json" });
    expect(invokeMock).toHaveBeenCalledWith("import_config", { json: '{"profiles":[]}' });
    expect(toasts()).toMatchObject([{ kind: "success", message: t("import_export.imported_from", { path: "backup.json" }) }]);
  });

  it("refreshes partially imported connections and retains multiline error details", async () => {
    const details = "Profile rejected: missing host\nCredential rejected: missing username";
    const error = `__rssh_err__|${JSON.stringify({
      code: "import_partial_failed",
      params: { count: 2, details },
    })}`;
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "list_profiles") return profiles;
      if (command === "import_config") {
        profiles = [importedProfile];
        throw error;
      }
      return [];
    });
    const target = await renderList();
    actionButton(target, "import").click();

    await vi.waitFor(() => expect(target.textContent).toContain(importedProfile.name));
    const message = t("import_export.partial_failure_count", { count: 2 });
    expect(toasts()).toMatchObject([{ kind: "error", message }]);
    expect(target.textContent).toContain(errMsg(error));

    await vi.advanceTimersByTimeAsync(4000);
    expect(toasts()).toEqual([]);
    expect(target.textContent).toContain(details);

    pickTextFileMock.mockResolvedValue(null);
    actionButton(target, "import").click();
    await settle();
    expect(target.textContent).toContain(details);
    pickTextFileMock.mockResolvedValue({ name: "fixed.json", text: "{}" });
    invokeMock.mockResolvedValue([]);
    actionButton(target, "import").click();
    await vi.waitFor(() => expect(target.textContent).not.toContain(details));
  });

  it("leaves the configuration alone when the file picker is cancelled", async () => {
    pickTextFileMock.mockResolvedValue(null);
    const target = await renderList();

    actionButton(target, "import").click();
    await settle();

    expect(pickTextFileMock).toHaveBeenCalledOnce();
    expect(invokeMock.mock.calls.some(([command]) => command === "import_config")).toBe(false);
    expect(actionButton(target, "import").disabled).toBe(false);
    expect(target.textContent).toContain(t("connection.empty"));
    expect(toasts()).toEqual([]);
  });

  it("reports an unreadable file without opening a partial import report", async () => {
    pickTextFileMock.mockRejectedValue(new Error("Cannot read file"));
    const target = await renderList();
    actionButton(target, "import").click();
    await vi.waitFor(() => expect(toasts()).toMatchObject([
      { kind: "error", message: `${t("toast.error.import")}: Cannot read file` },
    ]));
    expect(target.textContent).not.toContain("Cannot read file");
  });
});

describe("connection list export", () => {
  it("reports the saved path, and cancelling a later export leaves the existing message alone", async () => {
    const target = await renderList();
    const exportButton = actionButton(target, "export");
    exportButton.click();
    await vi.waitFor(() => expect(toasts()).toMatchObject([
      { kind: "success", message: t("import_export.exported_to", { path: "backup.json" }) },
    ]));
    saveTextFileMock.mockResolvedValue(null);
    exportButton.click();
    await settle();
    expect(saveTextFileMock).toHaveBeenCalledTimes(2);
    expect(toasts()).toHaveLength(1);
  });

  it("reports a file save failure as an error", async () => {
    saveTextFileMock.mockRejectedValue(new Error("Disk full"));
    const target = await renderList();
    actionButton(target, "export").click();
    await vi.waitFor(() => expect(toasts()).toMatchObject([
      { kind: "error", message: `${t("toast.error.export")}: Disk full` },
    ]));
  });
});

it("retains a failed close across settings visits and allows retry after the toast expires", async () => {
  const cleanup = await import("../stores/session-cleanup.svelte.ts");
  const close = vi.fn().mockRejectedValueOnce(new Error("Could not release USB device")).mockResolvedValue(undefined);
  const scope = cleanup.sessionCleanupScope("serial:usb", "USB adapter");
  scope.requestClose("old-session", close);
  await expect(scope.wait()).rejects.toThrow("Could not release USB device");
  const target = await renderList();
  expect(target.textContent).toContain("USB adapter");
  expect(target.textContent).toContain("Could not release USB device");
  await unmount(component!);
  component = undefined;
  const second = await renderList();
  await vi.advanceTimersByTimeAsync(15_000);
  expect(toasts()).toHaveLength(0);
  const retry = Array.from(second.querySelectorAll("button")).find(button => button.textContent?.trim() === t("common.retry"));
  expect(retry).toBeDefined();
  retry!.click();
  await settle();
  expect(close.mock.calls).toEqual([["old-session"], ["old-session"]]);
  expect(second.textContent).not.toContain("USB adapter");
});

it("removes a pending connection when the window observes a successful backend cleanup", async () => {
  const cleanup = await import("../stores/session-cleanup.svelte.ts");
  const stop = cleanup.observeSessionCleanupStatus();
  try {
    const close = vi.fn().mockRejectedValue(new Error("Remote timeout"));
    const scope = cleanup.sessionCleanupScope("tab:aws", "Production EC2");
    scope.requestClose("remote-session", close);
    await expect(scope.wait()).rejects.toThrow("Remote timeout");
    const target = await renderList();
    expect(target.textContent).toContain("Production EC2");
    invokeMock.mockResolvedValueOnce(["remote-session"]);
    await vi.advanceTimersByTimeAsync(5000);
    await settle();
    expect(invokeMock).toHaveBeenCalledWith("session_cleanup_status", { sessionIds: ["remote-session"] });
    expect(target.textContent).not.toContain(t("session.cleanup_pending"));
    expect(target.textContent).not.toContain("Production EC2");
    expect(close).toHaveBeenCalledOnce();
  } finally {
    stop();
  }
});
