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

function wrappedWidth(line: Row["line"], next: Row["line"], cols: number, cell: IBufferCell) {
  const at = (row: Row["line"], col: number) =>
    "getCell" in row ? row.getCell(col, cell)! : row.loadCell(col, cell);
  // A tab can leave real spaces. Only skip xterm's padding before a wide glyph.
  const tail = at(line, cols - 1);
  return tail.getWidth() === 1 && !tail.getChars() && at(next, 0).getWidth() === 2 ? cols - 1 : cols;
}

export function findTerminalMatches(source: SearchSource, query: string): TerminalMatch[] {
  if (!query) return [];
  const pattern = new RegExp(query.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), "giu");
  const rows = searchRows(source);
  const { cols, buffer } = source.term;
  const cell = buffer.active.getNullCell();
  const matches: TerminalMatch[] = [];
  let command: string | undefined;
  for (let first = 0; first < rows.length;) {
    let last = first;
    let text = "";
    let isCommand = rows[first].isCommand;
    while (rows[last + 1]?.line.isWrapped) {
      const line = rows[last].line;
      text += line.translateToString(false, 0, wrappedWidth(line, rows[last + 1].line, cols, cell));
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

/** Restoring a fold can trim the buffer head and move or dispose the marker. */
export function locateTerminalMatch({ term, folds, tracker }: SearchSource, match: TerminalMatch) {
  const buf = term.buffer.active;
  let row = match.row;
  if (match.foldedBlockId !== undefined) {
    const fold = folds.getFold(match.foldedBlockId);
    const block = tracker.blocks.find(b => b.id === match.foldedBlockId);
    if (!fold || !block || buf.type !== "normal") return;
    const trim = Math.max(0, buf.baseY + fold.count - term.options.scrollback!);
    row -= trim;
    if (row < 0) return; // Unfolding would evict the hit itself.

    // xterm adjusts selections for head trims, but not inserted rows. A
    // contiguous selection cannot span new content and keep its original text.
    const selection = term.getSelectionPosition();
    const insertAt = block.start.line + 1;
    if (selection) {
      const { start, end } = selection;
      if (start.y < insertAt && (end.y >= insertAt || start.y < trim)) return "selection" as const;
      // select(length) cannot encode an end at column zero of the next
      // line, nor can we reselect blank padding removed during unfold.
      if (start.y >= insertAt && (end.x === 0 ||
          (fold.pushedBlankRefs.length && end.y > buf.baseY + buf.cursorY))) return "selection" as const;
    }

    // unfold returns false if the command was trimmed, even when the
    // requested output row survived. Resolve that row in the new buffer.
    if (!folds.unfold(match.foldedBlockId) && folds.isFolded(match.foldedBlockId)) return;
    if (selection && selection.start.y >= insertAt) {
      const { start, end } = selection;
      const length = (end.y - start.y) * term.cols + end.x - start.x;
      term.select(start.x, start.y + fold.count - trim, length);
    }
  }
  return matchRange(term, match, row);
}

function matchRange(term: Terminal, match: TerminalMatch, row: number, cache = new Map<number, number[]>()) {
  function columns(y: number) {
    let cells = cache.get(y);
    if (cells) return cells;
    const line = term.buffer.active.getLine(y);
    if (!line) return;
    cells = readLineCells(line).cellAt;
    cache.set(y, cells);
    return cells;
  }
  const starts = columns(row);
  const ends = columns(row + match.span);
  if (!starts || !ends) return;
  // Wrapped tab padding may extend beyond the last written cell.
  const column = (cells: number[], offset: number) =>
    cells[offset] ?? cells[cells.length - 1] + offset - (cells.length - 1);
  const col = column(starts, match.start);
  let end = match.end;
  while (end < ends.length && ends[end] === ends[end - 1]) end++;
  const right = column(ends, end);
  return { row, col, size: match.span * term.cols + right - col };
}

/** Only live, unfolded matches have ordered buffer coordinates. Skip the
 * scrollback on scroll and decode each visible row at most once per pass. */
export function visibleSearchMarks(term: Terminal, unfolded: TerminalMatch[], top: number, current?: TerminalMatch) {
  const { cols, rows } = term;
  const buf = term.buffer.active;
  const cell = buf.getNullCell();
  const cache = new Map<number, number[]>();
  const halos: { row: number; col: number; width: number }[] = [];
  let path = "";
  let lo = 0, hi = unfolded.length;
  while (lo < hi) {
    const mid = Math.floor((lo + hi) / 2);
    if (unfolded[mid].row + unfolded[mid].span < top) lo = mid + 1;
    else hi = mid;
  }
  for (let i = lo; i < unfolded.length; i++) {
    const hit = unfolded[i];
    if (hit.row >= top + rows) break;
    const range = matchRange(term, hit, hit.row, cache);
    if (!range) continue;
    const last = hit.row + hit.span;
    for (let y = Math.max(top, hit.row); y <= last && y < top + rows; y++) {
      const col = y === hit.row ? range.col : 0;
      const right = y === last ? range.col + range.size - hit.span * cols
        : wrappedWidth(buf.getLine(y)!, buf.getLine(y + 1)!, cols, cell);
      const width = right - col;
      if (width <= 0) continue;
      if (hit === current) halos.push({ row: y - top, col, width });
      // Batch the static outlines in one SVG path even for dense matches.
      else path += `M${col} ${y - top}h${width}v1h-${width}Z`;
    }
  }
  return { cols, rows, halos, path };
}
