import { WebglAddon as XtermWebglAddon } from "@xterm/addon-webgl";
import type { IDisposable, Terminal } from "@xterm/xterm";

interface TerminalCore {
  _coreBrowserService: { mainDocument: Document; window: Window & typeof globalThis };
  optionsService: object;
  _themeService: object;
  linkifier: object;
}

// 0.19.0 starts blink, subscribes to xterm and attaches canvases before
// creating its shaders. If construction throws, the addon has no renderer to
// dispose. Scope those registrations to this synchronous activation only.
export class WebglAddon extends XtermWebglAddon {
  override activate(terminal: Terminal): void {
    const core = (terminal as Terminal & { _core: TerminalCore })._core;
    const rollback: (() => void)[] = [];
    const restore: (() => void)[] = [];

    // Shadow properties only on the candidate's views and its own canvases.
    function temporary(view: object, key: string, value: unknown) {
      Object.defineProperty(view, key, { configurable: true, value });
      restore.push(() => Reflect.deleteProperty(view, key));
    }
    function watch(service: object, ...events: string[]) {
      const view = Object.create(service);
      for (const name of events) {
        const subscribe = view[name];
        temporary(view, name, (...args: unknown[]) => {
          const subscription: IDisposable = subscribe(...args);
          rollback.push(() => subscription.dispose());
          return subscription;
        });
      }
      return view;
    }

    const browser = watch(core._coreBrowserService, "onWindowChange");
    const { mainDocument, window: win } = core._coreBrowserService;
    temporary(browser, "mainDocument", {
      createElement(tag: string) {
        const canvas = mainDocument.createElement(tag);
        rollback.push(() => canvas.remove());
        const listen = canvas.addEventListener.bind(canvas);
        temporary(canvas, "addEventListener", (...args: Parameters<HTMLElement["addEventListener"]>) => {
          listen(...args);
          rollback.push(() => canvas.removeEventListener(...args));
        });
        return canvas;
      },
    });
    temporary(browser, "window", {
      devicePixelRatio: win.devicePixelRatio,
      setTimeout(cb: () => void, delay: number) {
        const id = win.setTimeout(cb, delay);
        rollback.push(() => win.clearTimeout(id));
        return id;
      },
      ResizeObserver: function (callback: ResizeObserverCallback) {
        const observer = new win.ResizeObserver(callback);
        rollback.push(() => observer.disconnect());
        return observer;
      },
    });
    const candidate = Object.create(terminal);
    temporary(candidate, "_core", Object.create(core, {
      _coreBrowserService: { value: browser },
      optionsService: { value: watch(core.optionsService, "onOptionChange") },
      _themeService: { value: watch(core._themeService, "onChangeColors") },
      linkifier: { value: watch(core.linkifier, "onShowLinkUnderline", "onHideLinkUnderline") },
    }));
    try {
      super.activate(candidate);
    } catch (error) {
      for (const undo of rollback.reverse()) undo();
      throw error;
    } finally {
      for (const reset of restore) reset();
    }
  }
}

interface WebglAddonInternals {
  _renderer?: { _cursorBlinkStateManager?: IDisposable };
}

export function disposeWebglAddon(addon: WebglAddon | null | undefined): void {
  if (!addon) return;

  // @xterm/addon-webgl 0.19.0 omits this manager from renderer disposal,
  // leaving blink timers that retain the renderer and terminal. Remove this
  // private-API workaround once our dependency includes the upstream fix:
  // https://github.com/xtermjs/xterm.js/pull/5817
  try {
    (addon as WebglAddon & WebglAddonInternals)._renderer?._cursorBlinkStateManager?.dispose();
  } catch (error) {
    console.warn("[terminal] WebGL cursor blink cleanup failed:", error);
  }
  addon.dispose();
}
