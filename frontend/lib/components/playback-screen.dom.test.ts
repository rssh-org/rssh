import { afterEach, expect, it, vi } from "vitest";
import { flushSync, mount, unmount } from "svelte";
import PlaybackScreen from "./PlaybackScreen.svelte";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn(), fit: vi.fn(), resize: vi.fn(), write: vi.fn(), dispose: vi.fn(),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: mocks.invoke }));
vi.mock("../stores/app.svelte.ts", () => ({ editingId: () => "test.cast" }));
vi.mock("@xterm/addon-fit", () => ({ FitAddon: class { fit = mocks.fit; } }));
vi.mock("@xterm/xterm", () => ({
  Terminal: class {
    options = {};
    loadAddon() {}
    open() {}
    reset() {}
    resize = mocks.resize;
    write = mocks.write;
    dispose = mocks.dispose;
  },
}));

const cast = '{"width":90,"height":30}\n[1,"o","hello"]';

afterEach(() => {
  vi.clearAllMocks();
  document.body.replaceChildren();
});

it.each(["success", "failure"])("ignores a recording %s arriving after unmount", async result => {
  let finish!: () => void;
  mocks.invoke.mockReturnValueOnce(new Promise<string>((resolve, reject) => {
    finish = () => result === "success" ? resolve(cast) : reject(new Error("read failed"));
  }));
  const component = mount(PlaybackScreen, { target: document.body });
  flushSync();
  expect(mocks.invoke).toHaveBeenCalledWith("read_recording", { name: "test.cast" });
  await unmount(component);
  expect(mocks.dispose).toHaveBeenCalledOnce();
  mocks.fit.mockClear();

  finish();
  await new Promise(resolve => setTimeout(resolve, 0));
  window.dispatchEvent(new Event("resize"));
  expect(mocks.fit).not.toHaveBeenCalled();
  expect(mocks.resize).not.toHaveBeenCalled();
  expect(mocks.write).not.toHaveBeenCalled();
});

it("sizes a mounted terminal from the recording and keeps it responsive", async () => {
  mocks.invoke.mockResolvedValueOnce(cast);
  const component = mount(PlaybackScreen, { target: document.body });
  flushSync();
  await new Promise(resolve => setTimeout(resolve, 0));
  expect(mocks.resize).toHaveBeenCalledWith(90, 30);
  mocks.fit.mockClear();
  window.dispatchEvent(new Event("resize"));
  expect(mocks.fit).toHaveBeenCalledOnce();
  await unmount(component);
});
