import { Terminal } from "@xterm/xterm";
import { flushSync, mount, unmount } from "svelte";
import { describe, expect, it, onTestFinished, vi } from "vitest";
import { setLocale } from "../i18n/index.svelte.ts";
import * as layout from "../stores/layout.svelte.ts";
import { createCommandBlockTracker } from "../terminal/command-blocks.ts";
import { createFoldStore } from "../terminal/folds.ts";
import TerminalSearch from "./TerminalSearch.svelte";

function setup() {
  setLocale("en");
  const term = new Terminal({ cols: 40, rows: 6, allowProposedApi: true });
  const tracker = createCommandBlockTracker(term);
  const folds = createFoldStore(term, tracker, { maxVisibleLines: 2 });
  const select = vi.spyOn(term, "select").mockImplementation(() => {});
  const clear = vi.spyOn(term, "clearSelection").mockImplementation(() => {});
  const close = vi.fn();
  const target = document.createElement("div");
  target.innerHTML = '<div class="xterm-screen"></div>';
  vi.spyOn(term, "element", "get").mockReturnValue(target);
  document.body.append(target);
  const component = mount(TerminalSearch, {
    target, props: { source: { term, tracker, folds }, tabId: "test", frame: target, onClose: close },
  });
  flushSync();
  const input = target.querySelector("input")!;
  onTestFinished(async () => {
    await unmount(component);
    target.remove();
    folds.dispose();
    tracker.dispose();
    term.dispose();
  });
  return {
    term, folds, input, select, clear, close, target,
    write: (text: string) => new Promise<void>(resolve => term.write(text, resolve)),
    halo: () => [...target.querySelectorAll<HTMLElement>(".xterm-screen .search-halo")].map(el => [
      Math.round(parseFloat(el.style.left) * term.cols / 100),
      Math.round(parseFloat(el.style.top) * term.rows / 100),
      Math.round(parseFloat(el.style.width) * term.cols / 100),
    ]),
    results: () => [...target.querySelectorAll<HTMLButtonElement>(".result")],
    search: (text: string) => {
      input.value = text;
      input.dispatchEvent(new Event("input", { bubbles: true }));
      flushSync();
    },
    key: (key: string, opts: KeyboardEventInit = {}) => {
      input.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true, ...opts }));
      flushSync();
    },
  };
}

describe("terminal search panel", () => {
  it("follows the shared viewport layout even in a narrow split pane", () => {
    const width = window.innerWidth;
    const stop = layout.observeViewport();
    onTestFinished(() => {
      window.innerWidth = width;
      window.dispatchEvent(new Event("resize"));
      stop();
    });
    const { target, input, search } = setup();
    target.style.width = "400px";
    search("error");
    for (const viewport of [1024, 639, 640]) {
      window.innerWidth = viewport;
      window.dispatchEvent(new Event("resize"));
      flushSync();
      expect(target.querySelector(".search-bar")!.classList.contains("compact")).toBe(layout.compact());
      expect(input.value).toBe("error");
    }
  });

  it("previews hits, navigates occurrences, and expands only on activation", async () => {
    const { term, folds, write, results, halo, select, search, key, close, clear, input } = setup();
    term.input("\r");
    await write("$ logs\r\nERROR\r\nok\r\nERROR ERROR");
    search("error");
    expect(results()).toHaveLength(3);
    expect(results()[0].querySelector(".command")?.textContent).toBe("logs");
    expect(results()[0].textContent).toContain("Folded");
    expect(results()[0].querySelector("mark")?.textContent).toBe("ERROR");
    key("Enter", { isComposing: true });
    key("ArrowDown");
    expect(results()[1].getAttribute("aria-current")).toBe("true");
    expect(halo()).toEqual([]);
    key("Enter");
    expect(halo()).toEqual([[0, 2, 5]]);
    expect(folds.isFolded(1)).toBe(true);
    key("Enter");
    expect(halo()).toEqual([[6, 2, 5]]);
    key("Enter", { shiftKey: true });
    expect(halo()).toEqual([[0, 2, 5]]);
    results()[0].click();
    flushSync();
    expect(halo()).toEqual([[0, 1, 5]]);
    expect(folds.isFolded(1)).toBe(false);
    expect(results()[0].textContent).not.toContain("Folded");
    expect(document.activeElement).toBe(input);
    key("Enter");
    expect(halo()).toEqual([[0, 3, 5]]);
    search("");
    expect(results()).toHaveLength(0);
    expect(halo()).toEqual([]);
    expect(select).not.toHaveBeenCalled();
    expect(clear).not.toHaveBeenCalled();
    key("Escape");
    expect(close).toHaveBeenCalledOnce();
  });

  it("updates for output, folds and alternate buffer switches in this pane only", async () => {
    const a = setup();
    const b = setup();
    a.search("foo");
    b.search("foo");
    a.term.input("\r");
    await a.write("cmd\r\nfoo\r\na\r\nb");
    await vi.waitFor(() => expect(a.results()[0]?.textContent).toContain("Folded"));
    a.folds.unfold(1);
    a.key("Enter"); // don't wait for the next scheduled refresh
    expect(a.halo()).toEqual([[0, 1, 3]]);
    await a.write("\r\n$ vim");
    a.term.input("\r");
    await a.write("\x1b[?1049h\x1b[Hbar");
    await vi.waitFor(() => expect(a.results()).toHaveLength(0));
    expect(a.halo()).toEqual([]);
    await a.write("foo");
    await vi.waitFor(() => expect(a.results()[0]?.textContent).toContain("barfoo"));
    a.key("Enter");
    expect(a.halo()).toEqual([[3, 0, 3]]);
    expect(b.halo()).toEqual([]);
    await a.write("\x1b[?1049l");
    await vi.waitFor(() => expect(a.results()[0]?.textContent).toContain("cmd"));
    expect(b.results()).toHaveLength(0);
    expect(b.select).not.toHaveBeenCalled();
  });

  it("flushes pending output before Enter and updates a halo after a wide overwrite", async () => {
    const { write, search, key, halo } = setup();
    search("error");
    await write("xERROR");
    key("Enter");
    expect(halo()).toEqual([[1, 0, 5]]);
    await write("\r界ERROR");
    await vi.waitFor(() => expect(halo()).toEqual([[2, 0, 5]]));
  });

  it("marks visible hits beyond the results page without unfolding or selecting them", async () => {
    const { term, target, folds, search, write, key, halo, select, clear } = setup();
    term.input("\r");
    await write("$ logs\r\nhit\r\n" + "hit ".repeat(10) + "\r\nhit");
    search("hit");
    const toggle = target.querySelector<HTMLButtonElement>('[aria-label="Mark all"]')!;
    const outlines = () => target.querySelector(".xterm-screen .search-marks path")?.getAttribute("d") ?? "";
    expect(toggle.getAttribute("aria-pressed")).toBe("false");
    toggle.click();
    flushSync();
    expect(toggle.getAttribute("aria-pressed")).toBe("true");
    expect(outlines().match(/M/g)).toHaveLength(11);
    expect(folds.isFolded(1)).toBe(true);
    expect(halo()).toEqual([]);
    key("Enter");
    expect(folds.isFolded(1)).toBe(false);
    expect(halo()).toEqual([[0, 1, 3]]);
    expect(outlines().match(/M/g)).toHaveLength(11);
    toggle.click();
    flushSync();
    expect(outlines()).toBe("");
    expect(halo()).toEqual([[0, 1, 3]]);
    expect(select).not.toHaveBeenCalled();
    expect(clear).not.toHaveBeenCalled();
  });

  it("draws a separate halo on each wrapped row and skips a wide character's padding", async () => {
    const { write, search, key, halo } = setup();
    await write("a".repeat(38) + "x界e\u0301");
    search("x界e");
    key("Enter");
    expect(halo()).toEqual([[38, 0, 1], [0, 1, 3]]);
  });

  it("follows the same hit through reflow and removes its anchor on clear", async () => {
    const { term, write, search, key, halo } = setup();
    await write("abcdefghijklmnopqrstuvERROR\r\n");
    search("error");
    key("Enter");
    expect(halo()).toEqual([[22, 0, 5]]);
    term.resize(20, 6);
    await vi.waitFor(() => expect(halo()).toEqual([[2, 1, 5]]));
    term.resize(40, 6);
    await vi.waitFor(() => expect(halo()).toEqual([[22, 0, 5]]));
    search("");
    expect(term.markers).toHaveLength(0);
  });

  it("moves visible outlines with the viewport and drops a trimmed target", async () => {
    const { term, target, write, search, key, halo } = setup();
    term.options.scrollback = 2;
    await write("hit\r\n1\r\n2\r\n3\r\n4\r\n5\r\nxxhit");
    search("hit");
    target.querySelector<HTMLButtonElement>(".mark-all")!.click();
    key("Enter");
    await vi.waitFor(() => expect(halo()).toEqual([[0, 0, 3]]));
    const outlines = () => target.querySelector(".search-marks path")?.getAttribute("d");
    expect(outlines()).toBeUndefined();
    term.scrollToBottom();
    await vi.waitFor(() => expect(outlines()).toContain("M2 5"));
    expect(halo()).toEqual([]);
    await write("\r\n6\r\n7");
    await vi.waitFor(() => expect(outlines()).toContain("M2 3"));
    term.scrollToTop();
    await vi.waitFor(() => expect(outlines()).toContain("M2 5"));
    expect(halo()).toEqual([]);
    expect(term.markers).toHaveLength(0);
  });

  it("keeps native search editing out of the terminal context menu and pages dense hits", async () => {
    const { input, target, write, search, results, key, halo } = setup();
    const menu = vi.fn();
    document.addEventListener("contextmenu", menu);
    onTestFinished(() => document.removeEventListener("contextmenu", menu));
    const event = new MouseEvent("contextmenu", { bubbles: true, cancelable: true });
    input.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(false);
    expect(menu).not.toHaveBeenCalled();
    await write("a".repeat(40));
    search("a");
    expect(results().length).toBeLessThan(40);
    expect(target.querySelector(".scope")?.textContent).toContain("1 / 40");
    key("ArrowUp");
    key("Enter");
    expect(halo()).toEqual([[39, 0, 1]]);
    target.querySelector<HTMLButtonElement>('[aria-label="Clear search"]')!.click();
    flushSync();
    expect(input.value).toBe("");
    expect(results()).toHaveLength(0);
  });

  it("never jumps to a different result when a pending write removes the clicked hit", async () => {
    const { write, search, results, halo } = setup();
    await write("first hit\r\nsecond hit");
    search("hit");
    const first = results()[0];
    await write("\x1b[H\x1b[2K");
    first.click();
    flushSync();
    expect(halo()).toEqual([]);
    expect(results()).toHaveLength(1);
    expect(results()[0].textContent).toContain("second");
  });
});
