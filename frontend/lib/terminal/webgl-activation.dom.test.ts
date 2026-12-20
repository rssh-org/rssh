import { afterEach, expect, it, vi } from "vitest";
import { Terminal } from "@xterm/xterm";
import { WebglAddon, disposeWebglAddon } from "./webgl-addon";

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  document.body.replaceChildren();
});

it.each([true, false])("rolls back a shader allocation failure (focused: %s)", focused => {
  const host = document.createElement("div");
  document.body.appendChild(host);
  const term = new Terminal({ cursorBlink: true });
  term.open(host);
  vi.spyOn(document, "hasFocus").mockReturnValue(true);
  if (focused) term.focus();
  const canvas = document.createElement("canvas");
  host.querySelector(".xterm-screen")!.appendChild(canvas);

  // Reach the real renderer's shader setup, after it installs blink, listeners,
  // the link layer and the device pixel observer, before addon._renderer exists.
  const gl = { getParameter: () => 2048, createProgram: vi.fn(() => null) };
  const contexts = vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockImplementation(
    type => (type === "webgl2" ? gl : { clearRect() {} }) as never,
  );
  const disconnect = vi.fn();
  vi.stubGlobal("ResizeObserver", class { observe() {} disconnect = disconnect; });
  const timers = vi.spyOn(window, "setTimeout");
  const clear = vi.spyOn(window, "clearTimeout");
  const addon = new WebglAddon();
  try {
    expect(() => term.loadAddon(addon)).toThrow();
    disposeWebglAddon(addon);
    expect(gl.createProgram).toHaveBeenCalledOnce();
    expect(timers.mock.calls.some(([, ms]) => ms === 600)).toBe(focused);
    expect(Array.from(host.querySelectorAll("canvas"))).toEqual([canvas]);
    expect(disconnect).toHaveBeenCalled();
    const index = contexts.mock.calls.findIndex(([type]) => type === "webgl2");
    const failed = contexts.mock.contexts[index] as HTMLCanvasElement;
    expect(failed.dispatchEvent(new Event("webglcontextlost", { cancelable: true }))).toBe(true);
    term.focus();
    term.options.fontSize = 18;
    term.options.theme = { background: "#112233" };
    expect(term.textarea).toBe(document.activeElement);
  } finally {
    term.dispose();
  }
  timers.mock.calls.forEach(([, ms], index) => {
    if (ms === 600) expect(clear).toHaveBeenCalledWith(timers.mock.results[index].value);
  });
});
