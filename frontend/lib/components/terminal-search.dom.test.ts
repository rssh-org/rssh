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
    const { term, folds, write, results, select, search, key, close, clear, input } = setup();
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
    expect(select).not.toHaveBeenCalled();
    key("Enter");
    expect(select).toHaveBeenLastCalledWith(0, 2, 5);
    expect(folds.isFolded(1)).toBe(true);
    key("Enter");
    expect(select).toHaveBeenLastCalledWith(6, 2, 5);
    key("Enter", { shiftKey: true });
    expect(select).toHaveBeenLastCalledWith(0, 2, 5);
    results()[0].click();
    flushSync();
    expect(select).toHaveBeenLastCalledWith(0, 1, 5);
    expect(folds.isFolded(1)).toBe(false);
    expect(results()[0].textContent).not.toContain("Folded");
    expect(document.activeElement).toBe(input);
    key("Enter");
    expect(select).toHaveBeenLastCalledWith(0, 3, 5);
    search("");
    expect(results()).toHaveLength(0);
    expect(clear).toHaveBeenCalled();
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
    expect(a.select).toHaveBeenLastCalledWith(0, 1, 3);
    await a.write("\r\n$ vim");
    a.term.input("\r");
    await a.write("\x1b[?1049h\x1b[Hbar");
    await vi.waitFor(() => expect(a.results()).toHaveLength(0));
    await a.write("foo");
    await vi.waitFor(() => expect(a.results()[0]?.textContent).toContain("barfoo"));
    await a.write("\x1b[?1049l");
    await vi.waitFor(() => expect(a.results()[0]?.textContent).toContain("cmd"));
    expect(b.results()).toHaveLength(0);
    expect(b.select).not.toHaveBeenCalled();
  });

  it("flushes pending output before Enter and updates a selection after a wide overwrite", async () => {
    const { term, write, search, key, select } = setup();
    search("error");
    await write("xERROR");
    key("Enter");
    expect(select).toHaveBeenLastCalledWith(1, 0, 5);
    vi.spyOn(term, "getSelectionPosition").mockReturnValue({ start: { x: 1, y: 0 }, end: { x: 6, y: 0 } });
    await write("\r界ERROR");
    await vi.waitFor(() => expect(select).toHaveBeenLastCalledWith(2, 0, 5));
  });

  it("keeps native search editing out of the terminal context menu and pages dense hits", async () => {
    const { input, target, write, search, results, key, select } = setup();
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
    expect(select).toHaveBeenLastCalledWith(39, 0, 1);
    target.querySelector<HTMLButtonElement>('[aria-label="Clear search"]')!.click();
    flushSync();
    expect(input.value).toBe("");
    expect(results()).toHaveLength(0);
  });

  it("never jumps to a different result when a pending write removes the clicked hit", async () => {
    const { write, search, results, select } = setup();
    await write("first hit\r\nsecond hit");
    search("hit");
    const first = results()[0];
    await write("\x1b[H\x1b[2K");
    first.click();
    flushSync();
    expect(select).not.toHaveBeenCalled();
    expect(results()).toHaveLength(1);
    expect(results()[0].textContent).toContain("second");
  });
});
