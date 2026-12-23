/** Minimal structural slice of xterm we read — a real Terminal satisfies it. */
export interface ViewportCell {
  getChars(): string;
  getWidth(): number;
}
export interface ViewportLine {
  getCell(x: number): ViewportCell | undefined;
}
export interface ViewportBuffer {
  viewportY: number;
  baseY: number;
  cursorY: number;
  getLine(y: number): ViewportLine | undefined;
}
export interface ViewportSource {
  cols: number;
  rows: number;
  buffer: { active: ViewportBuffer };
}

/**
 * Read the text preview from the existing terminal buffer. Interior blanks
 * keep the <pre> aligned. Skip a wide glyph's trailing cell (width 0) so it
 * isn't doubled. Rows are right-trimmed. With recentRows, read the live screen
 * instead of the scrolled viewport and return its tail, excluding unused rows
 * below both the cursor and the last nonblank row.
 */
export function readViewportText(src: ViewportSource, recentRows?: number): string[] {
  const { cols, rows } = src;
  const buf = src.buffer.active;
  const lines: string[] = [];
  const startY = recentRows === undefined ? buf.viewportY : buf.baseY;

  for (let r = 0; r < rows; r++) {
    const line = buf.getLine(startY + r);
    if (!line) {
      lines.push("");
      continue;
    }
    let s = "";
    for (let c = 0; c < cols; c++) {
      const cell = line.getCell(c);
      if (!cell) {
        s += " ";
        continue;
      }
      if (cell.getWidth() === 0) continue; // trailing half of a wide glyph
      const ch = cell.getChars();
      s += ch === "" ? " " : ch;
    }
    lines.push(s.replace(/\s+$/, ""));
  }

  if (recentRows === undefined) return lines;
  let end = lines.length;
  while (end > buf.cursorY + 1 && lines[end - 1] === "") end--;
  return lines.slice(Math.max(0, end - Math.max(0, recentRows)), end);
}
