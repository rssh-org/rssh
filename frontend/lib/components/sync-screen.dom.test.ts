import { afterEach, expect, it, vi } from "vitest";
import { flushSync, mount, tick, unmount } from "svelte";
import SyncScreen from "./SyncScreen.svelte";
import * as syncStatus from "../stores/sync.svelte.ts";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

let component: ReturnType<typeof mount>;
async function render(filter: string, groupsError?: string) {
  vi.spyOn(syncStatus, "runCheck").mockResolvedValue();
  vi.spyOn(syncStatus, "refreshLocalMetadata").mockResolvedValue();
  invoke.mockReset().mockImplementation(async (command, args) => {
    if (command === "list_groups") {
      if (groupsError) throw new Error(groupsError);
      return [{ id: "work", name: "Work", color: "" }];
    }
    if (command === "get_setting" && args.key === "sync_profile_group_ids") return filter;
    if (command === "get_setting" && args.key === "sync_include_highlights") return "0";
    return null;
  });
  component = mount(SyncScreen, { target: document.body });
  flushSync();
  await tick();
  await tick();
  flushSync();
}

afterEach(async () => {
  await unmount(component);
  vi.restoreAllMocks();
  document.body.innerHTML = "";
});

it.each(["{", "[1]"])("preserves a broken group filter (%s) until an explicit selection", async filter => {
  await render(filter);
  expect(invoke).not.toHaveBeenCalledWith("set_setting", expect.anything());
  expect(document.querySelector(".sync-card [role=alert]")).not.toBeNull();
  expect(document.querySelectorAll(".chip.selected")).toHaveLength(0);
  document.querySelector<HTMLButtonElement>(".chip")!.click();
  await vi.waitFor(() => expect(document.querySelector(".sync-card [role=alert]")).toBeNull());
  expect(invoke).toHaveBeenCalledWith("set_setting", {
    key: "sync_profile_group_ids", value: '["work"]',
  });
});

it("does not offer a misleading ungrouped-only choice when the group list fails", async () => {
  await render('["work"]', "groups unavailable");
  expect(document.querySelector(".sync-card [role=alert]")?.textContent).toContain("groups unavailable");
  expect(document.querySelector(".chip")).toBeNull();
  expect(document.querySelector<HTMLInputElement>(".sync-card input")!.checked).toBe(false);
  expect(invoke).not.toHaveBeenCalledWith("set_setting", expect.anything());
});

it.each([["", 2], ["[]", 0], ['["work"]', 1]] as const)("reads group filter %j without rewriting it", async (filter, count) => {
  await render(filter);
  expect(document.querySelectorAll(".chip.selected")).toHaveLength(count);
  expect(document.querySelector(".sync-card [role=alert]")).toBeNull();
  expect(invoke).not.toHaveBeenCalledWith("set_setting", expect.anything());
});
