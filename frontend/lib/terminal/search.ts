import type { IBufferCell, IBufferLine, Terminal } from "@xterm/xterm";
import { visibleBlockEndLine } from "./block-content.ts";
import type { CommandBlock, CommandBlockTracker } from "./command-blocks.ts";
import type { FoldStore } from "./folds.ts";
import { readLineCells } from "./highlight-decorations.ts";

export interface SearchSource {
  term: Terminal;
  tracker: CommandBlockTracker;
  folds: FoldStore;
}

export interface TerminalMatch {
  text: string;
  index: number;
  blockId?: number;
  command?: string;
  foldedBlockId?: number;
  // Buffer row as if just the matching fold had been restored, before trim.
  row: number;
  span: number;
  // UTF-16 offsets within the first and last physical rows.
  start: number;
  end: number;
}

// FoldStore keeps xterm's BufferLine objects, not public BufferLineApiView wrappers.
type SavedLine = Pick<IBufferLine, "translateToString" | "isWrapped"> & {
  loadCell(x: number, cell: IBufferCell): IBufferCell;
};

interface Row {
  line: IBufferLine | SavedLine;
  y: number;
  block?: CommandBlock;
  foldedBlockId?: number;
  isCommand?: boolean;
  offset: number;
}

function searchRows({ term, tracker, folds }: SearchSource): Row[] {
  const buf = term.buffer.active;
  const starts = new Map<number, CommandBlock>();
  if (buf.type === "normal") {
    for (const block of tracker.blocks) {
      if (!block.start.isDisposed) starts.set(block.start.line, block);
    }
  }
  const rows: Row[] = [];
  let block: CommandBlock | undefined;
  let end = -1;
  for (let y = 0; y < buf.length; y++) {
    const line = buf.getLine(y);
    if (!line) continue;
    const next = starts.get(y);
    if (next || y > end) block = next;
    rows.push({ line, y, block, isCommand: !!next, offset: 0 });
    if (!next) continue;
    const fold = folds.getFold(next.id);
    end = visibleBlockEndLine(next, buf.baseY + buf.cursorY, fold);
    if (!fold) continue;
    for (const [i, saved] of (fold.savedLines as SavedLine[]).entries()) {
      rows.push({ line: saved, y: y + i + 1, block, foldedBlockId: next.id, offset: 0 });
    }
  }
  return rows;
}

export function findTerminalMatches(source: SearchSource, query: string): TerminalMatch[] {
  if (!query) return [];
  const pattern = new RegExp(query.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), "giu");
  const rows = searchRows(source);
  const { cols, buffer } = source.term;
  const cell = buffer.active.getNullCell();
  const at = (line: Row["line"], col: number) =>
    "getCell" in line ? line.getCell(col, cell)! : line.loadCell(col, cell);
  const matches: TerminalMatch[] = [];
  let command: string | undefined;
  for (let first = 0; first < rows.length;) {
    let last = first;
    let text = "";
    let isCommand = rows[first].isCommand;
    while (rows[last + 1]?.line.isWrapped) {
      // A tab can leave real spaces at the wrap. Only drop the empty last
      // cell xterm skipped because a wide glyph needed two columns.
      const line = rows[last].line;
      const tail = at(line, cols - 1);
      const pad = tail.getWidth() === 1 && !tail.getChars() && at(rows[last + 1].line, 0).getWidth() === 2;
      text += line.translateToString(false, 0, pad ? cols - 1 : cols);
      last++;
      rows[last].offset = text.length;
      isCommand ||= rows[last].isCommand;
    }
    text += rows[last].line.translateToString(true);

    // Enter mode can place the start marker on the LAST row of a long command.
    const block = rows[last].block ?? rows[first].block;
    if (isCommand) command = text;
    let start = first;
    for (let hit; (hit = pattern.exec(text));) {
      while (start < last && rows[start + 1].offset <= hit.index) start++;
      let end = start;
      // Part of a long command may be hidden in the PREVIOUS block.
      let foldedBlockId = rows[start].foldedBlockId;
      while (end < last && rows[end + 1].offset < pattern.lastIndex) {
        end++;
        foldedBlockId ??= rows[end].foldedBlockId;
      }
      matches.push({
        text, index: hit.index, blockId: block?.id, command: block && !isCommand ? command : undefined,
        foldedBlockId, row: rows[start].y, span: end - start,
        start: hit.index - rows[start].offset, end: pattern.lastIndex - rows[end].offset,
      });
    }
    first = last + 1;
  }
  return matches;
}

/** Resolve only the chosen occurrence against public cells, after any splice.
 * Restoring a fold can trim the buffer head and move or dispose the marker. */
export function locateTerminalMatch({ term, folds }: SearchSource, match: TerminalMatch) {
  const buf = term.buffer.active;
  let row = match.row;
  if (match.foldedBlockId !== undefined) {
    const fold = folds.getFold(match.foldedBlockId);
    if (!fold || buf.type !== "normal") return;
    row -= Math.max(0, buf.baseY + fold.count - term.options.scrollback!);
    if (row < 0) return; // Unfolding would evict the hit itself.
    // unfold returns false if the command was trimmed, even when the
    // requested output row survived. Resolve that row in the new buffer.
    if (!folds.unfold(match.foldedBlockId) && folds.isFolded(match.foldedBlockId)) return;
  }
  const first = buf.getLine(row);
  const last = buf.getLine(row + match.span);
  if (!first || !last) return;
  const starts = readLineCells(first).cellAt;
  const ends = match.span ? readLineCells(last).cellAt : starts;
  // Wrapped tab padding may extend beyond the last written cell.
  const column = (cells: number[], offset: number) =>
    cells[offset] ?? cells[cells.length - 1] + offset - (cells.length - 1);
  const col = column(starts, match.start);
  let end = match.end;
  while (end < ends.length && ends[end] === ends[end - 1]) end++;
  const right = column(ends, end);
  return { row, col, size: match.span * term.cols + right - col };
}
