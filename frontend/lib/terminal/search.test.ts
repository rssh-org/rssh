import { Terminal } from "@xterm/xterm";
import { describe, expect, it, onTestFinished } from "vitest";
import { createCommandBlockTracker } from "./command-blocks.ts";
import { createFoldStore } from "./folds.ts";
import { findTerminalMatches, locateTerminalMatch } from "./search.ts";

function setup(cols = 80, maxVisibleLines = 50, maxCachedLines = 949, scrollback = 1000) {
  const term = new Terminal({ cols, rows: 6, allowProposedApi: true, scrollback });
  const tracker = createCommandBlockTracker(term);
  const folds = createFoldStore(term, tracker, { maxVisibleLines, maxCachedLines });
  const source = { term, tracker, folds };
  onTestFinished(() => { folds.dispose(); tracker.dispose(); term.dispose(); });
  return {
    ...source,
    write: (data: string) => new Promise<void>(resolve => term.write(data, resolve)),
    find: (query: string) => findTerminalMatches(source, query),
    locate: (query: string, n = 0) => locateTerminalMatch(source, findTerminalMatches(source, query)[n]),
  };
}

describe("terminal search with real xterm buffers", () => {
  it("finds row 4 of 100 before expansion and uses the restored coordinates immediately", async () => {
    const { term, folds, write, find, locate } = setup();
    term.input("\r");
    await write("$ logs\r\n" + Array.from({ length: 100 }, (_, i) =>
      i === 3 ? "4 ERROR" : "row " + (i + 1)).join("\r\n"));
    expect(folds.getFold(1)?.count).toBe(50);
    expect(find("error")).toMatchObject([{ command: "$ logs", text: "4 ERROR", foldedBlockId: 1, blockId: 1 }]);
    expect(find("row 100")).toMatchObject([{ foldedBlockId: undefined }]);
    expect(folds.isFolded(1)).toBe(true);
    expect(locate("ERROR")).toEqual({ col: 2, row: 4, size: 5 });
    expect(term.buffer.active.getLine(4)?.translateToString(true)).toBe("4 ERROR");
    expect(find("error")).toMatchObject([{ foldedBlockId: undefined }]);
    expect(locate("row 100")).toEqual({ col: 0, row: 100, size: 7 });
    folds.enforceAutoFold();
    expect(find("error")[0].foldedBlockId).toBe(1);
    folds.unfold(1);
    expect(locate("error")).toEqual({ col: 2, row: 4, size: 5 });
  });

  it("keeps preamble, command and duplicate hits in order and unfolds only the target", async () => {
    const { term, folds, write, find, locate } = setup();
    await write("hit\r\n$ hit");
    term.input("\r");
    await write("\r\nhit\r\n$ next");
    term.input("\r");
    await write("\r\nHit HIT\r\n$ ");
    term.input("\r");
    expect(folds.fold(1)).toBe(true);
    expect(folds.fold(2)).toBe(true);
    expect(find("hit").map(m => [m.blockId, m.command, !!m.foldedBlockId])).toEqual([
      [undefined, undefined, false], [1, undefined, false], [1, "$ hit", true],
      [2, "$ next", true], [2, "$ next", true],
    ]);
    expect(locate("hit", 3)).toEqual({ row: 3, col: 0, size: 3 });
    expect(locate("hit", 4)).toEqual({ row: 3, col: 4, size: 3 });
    expect(folds.isFolded(1)).toBe(true);
    expect(folds.isFolded(2)).toBe(false);
  });

  it("maps a soft wrap across the hidden tail, wide padding and combined cells", async () => {
    const { term, write, find, locate, folds } = setup(10, 1);
    term.input("\r");
    await write("$ logs\r\n12345678a界e\u0301rr");
    expect(find("a界e")).toMatchObject([{ text: "12345678a界e\u0301rr", foldedBlockId: 1 }]);
    expect(locate("rr")).toEqual({ row: 1, col: 3, size: 2 });
    expect(folds.isFolded(1)).toBe(true);
    expect(locate("a界e")).toEqual({ row: 1, col: 8, size: 5 });
    expect(locate("界")).toEqual({ row: 2, col: 0, size: 2 });
    expect(locate("\u0301")).toEqual({ row: 2, col: 2, size: 1 });
  });

  it("handles a command submitted on its last wrapped row and reflow", async () => {
    const { term, write, find, locate } = setup(10);
    await write("$ echo something");
    term.input("\r");
    await write("\r\nresult\r\n$ ");
    expect(find("echo some")).toMatchObject([{ blockId: 1, text: "$ echo something" }]);
    expect(find("result")[0].command).toBe("$ echo something");
    expect(locate("something")).toEqual({ row: 0, col: 7, size: 9 });
    term.resize(22, 6);
    expect(locate("result")).toEqual({ row: 1, col: 0, size: 6 });
  });

  it("searches literal text without blocks and isolates the alternate buffer", async () => {
    const { term, write, folds, find, locate } = setup(20, 1);
    await write("boot.*\r\n$ run");
    term.input("\r");
    await write("\r\nnormal\r\nend");
    expect(find(".*")).toHaveLength(1);
    expect(find("")).toHaveLength(0);
    await write("\x1b[?1049h\x1b[Halt.*");
    expect(find("normal")).toHaveLength(0);
    expect(find(".*")[0].blockId).toBeUndefined();
    expect(locate("alt")).toEqual({ row: 0, col: 0, size: 3 });
    expect(folds.isFolded(1)).toBe(true);
    await write("\x1b[?1049l");
    expect(find("normal")[0].foldedBlockId).toBe(1);
    expect(find("alt")).toHaveLength(0);
  });

  it("never resurrects discarded folded rows or trimmed scrollback", async () => {
    const { term, write, find, locate } = setup(20, 2, 2, 8);
    await write("banner\r\n$ log");
    term.input("\r");
    await write("\r\nold\r\na\r\nb\r\nkept\r\nc\r\nd");
    expect(find("old")).toHaveLength(0);
    expect(locate("kept")).toEqual({ row: 3, col: 0, size: 4 });
    for (let i = 0; i < 18; i++) {
      term.input("\r");
      await write("\r\nnext");
    }
    expect(find("banner")).toHaveLength(0);
    expect(find("kept")).toHaveLength(0);
  });

  it("unfolds the physical owner when a wrapped command starts in the previous fold", async () => {
    const { term, write, find, locate, folds } = setup(10);
    await write("$ first");
    term.input("\r");
    await write("\r\noutput\r\n$ second long");
    term.input("\r");
    await write("\r\nother\r\n$ ");
    expect(folds.fold(1)).toBe(true);
    expect(find("second")[0]).toMatchObject({ blockId: 2, command: undefined, foldedBlockId: 1 });
    expect(find("other")[0].command).toBe("$ second long");
    expect(locate("second")).toEqual({ row: 2, col: 2, size: 6 });
  });

  it("does not join a truncated wrapped output to the command", async () => {
    const { term, write, find, locate } = setup(10, 1, 1, 8);
    term.input("\r");
    await write("$ abc\r\n12345678901234567890HELLO6789012345");
    expect(find("abc     HELLO")).toHaveLength(0);
    expect(locate("HELLO")).toEqual({ row: 1, col: 0, size: 5 });
    expect(find("abc     HELLO")).toHaveLength(0);
  });

  it("protects the tail when restoring a fold trims its own command and oldest rows", async () => {
    const { term, write, locate, folds } = setup(10, 2, 5, 8);
    term.input("\r");
    await write("$ first\r\nA\r\nB\r\nC\r\nD\r\nE\r\n$ next");
    term.input("\r");
    for (let i = 0; i < 10; i++) {
      await write("\r\n$ n" + i);
      term.input("\r");
    }
    expect(locate("A")).toBeUndefined();
    expect(folds.isFolded(1)).toBe(true);
    expect(locate("D")).toEqual({ row: 1, col: 0, size: 1 });
    const buf = term.buffer.active;
    expect(Array.from({ length: buf.length }, (_, i) => buf.getLine(i)!.translateToString(true))).toEqual([
      "C", "D", "E", "$ next", ...Array.from({ length: 10 }, (_, i) => "$ n" + i),
    ]);
  });

  it("keeps a tab gap at a wide wrap and searches ordinary text with no block markers", async () => {
    const { write, find, locate } = setup(10);
    await write("A\t\t日志");
    expect(find("A日志")).toHaveLength(0);
    expect(find("日志")[0].text).toBe("A        日志");
    expect(locate("A        日")).toEqual({ row: 0, col: 0, size: 12 });
    expect(locate(" 日")).toEqual({ row: 0, col: 8, size: 4 });
  });
});
