/**
 * Bounded, read-only provider screen. A stripped output stream is not a screen:
 * Codex draws separate rows with CUP instead of newlines and erases old prompts in place.
 * Unsupported screen edits invalidate the reading until a full clear; they never authorize input.
 * Transcript/result extraction remains separate from this current-state projection.
 */
export interface RenderedTerminalScreen {
  text: string;
  /** Raw stream position of the newest write in this rendered range, or -1. */
  writtenAt(start: number, end: number): number;
  /** Raw position of the clear establishing this screen, or -1 before the first clear. */
  clearedAt: number;
}

export class InputScreen {
  private lines: string[][] = [];
  private positions: number[][] = [];
  private uncertainRows: boolean[] = [];
  private columnReliable = true;
  private offset = 0;
  private clearedAt = -1;
  private cached: RenderedTerminalScreen | undefined;
  private row = 0;
  private column = 0;
  private top = 0;
  private bottom = 199;
  private reliable = true;
  private updating = false;
  private primaryCursor?: { row: number; column: number; top: number; bottom: number; blank: boolean } | undefined;
  private restoringBlank = false;

  reset(): void {
    this.lines = [];
    this.positions = [];
    this.uncertainRows = [];
    this.columnReliable = true;
    this.offset = 0;
    this.clearedAt = -1;
    this.cached = undefined;
    this.row = this.column = this.top = 0;
    this.bottom = 199;
    this.reliable = true;
    this.updating = false;
    this.primaryCursor = undefined;
    this.restoringBlank = false;
  }

  text(): string {
    return this.snapshot()?.text ?? "";
  }

  snapshot(): RenderedTerminalScreen | undefined {
    if (!this.reliable || this.restoringBlank || this.updating || this.uncertainRows.some(Boolean)) return undefined;
    if (this.cached !== undefined) return this.cached;
    const rows = Array.from(this.lines, (line) => line?.join("").trimEnd() ?? "");
    const positions: number[] = [];
    for (let row = 0; row < rows.length; row += 1) {
      positions.push(...(this.positions[row] ?? []).slice(0, rows[row]!.length), -1);
    }
    return this.cached = {
      text: rows.join("\n"), clearedAt: this.clearedAt,
      writtenAt: (start, end) => {
        let at = -1;
        for (let index = start; index < end; index += 1) at = Math.max(at, positions[index] ?? -1);
        return at;
      },
    };
  }

  /** Receives complete escape sequences, after ReplayDigest's UTF-8 and control-sequence carry. */
  append(segment: string, offset = this.offset): void {
    this.cached = undefined;
    const tokens = /\u001b\](?:[^\u0007\u001b]|\u001b(?!\\))*(?:\u0007|\u001b\\)|\u001b\[([0-?]*)([ -/]*)([@-~])|\u001b(?:[()][0-9A-Z]|[@-Z\\^-_])|[^\u001b]+/gu;
    let consumed = 0;
    for (const token of segment.matchAll(tokens)) {
      if (token.index !== consumed) this.reliable = false;
      consumed = token.index + token[0].length;
      if (token[1] !== undefined) {
        this.control(token[1], token[2]!, token[3]!, offset + token.index);
      } else if (token[0] === "\u001bM") {
        if (this.row === this.top) {
          this.lines.length = Math.max(this.lines.length, this.bottom + 1);
          this.positions.length = Math.max(this.positions.length, this.bottom + 1);
          this.uncertainRows.length = Math.max(this.uncertainRows.length, this.bottom + 1);
          this.lines.splice(this.top, 0, []);
          this.positions.splice(this.top, 0, []);
          this.uncertainRows.splice(this.top, 0, false);
          this.lines.splice(this.bottom + 1, 1);
          this.positions.splice(this.bottom + 1, 1);
          this.uncertainRows.splice(this.bottom + 1, 1);
        }
        else this.row = Math.max(0, this.row - 1);
        this.lines.length = Math.min(this.lines.length, 200);
        this.positions.length = Math.min(this.positions.length, 200);
        this.uncertainRows.length = Math.min(this.uncertainRows.length, 200);
      } else if (!token[0].startsWith("\u001b")) {
        let at = offset + token.index;
        for (const character of token[0]) {
          this.print(character, at);
          at += character.length;
        }
      }
    }
    if (consumed !== segment.length) this.reliable = false;
    this.offset = offset + segment.length;
  }

  private print(character: string, at: number): void {
    if (character === "\r") { this.column = 0; this.columnReliable = true; return; }
    if (character === "\n") {
      this.column = 0;
      this.columnReliable = true;
      if (this.row === this.bottom) {
        this.lines.length = Math.max(this.lines.length, this.bottom + 1);
        this.positions.length = Math.max(this.positions.length, this.bottom + 1);
        this.uncertainRows.length = Math.max(this.uncertainRows.length, this.bottom + 1);
        this.lines.splice(this.top, 1);
        this.lines.splice(this.bottom, 0, []);
        this.positions.splice(this.top, 1);
        this.positions.splice(this.bottom, 0, []);
        this.uncertainRows.splice(this.top, 1);
        this.uncertainRows.splice(this.bottom, 0, false);
      } else this.row = Math.min(199, this.row + 1);
      return;
    }
    if (character === "\b") { this.column = Math.max(0, this.column - 1); return; }
    if (character === "\t") { this.column = Math.min(511, (Math.floor(this.column / 8) + 1) * 8); return; }
    if (character < " ") return;
    // Unknown widths taint their rendered rows, not every future frame. Keep the reading closed
    // until those rows are erased or scroll out; absolute cursor positioning restores the column.
    if (character.length > 1 || /[\p{Mark}\p{Cf}\u1100-\u115f\u2329-\u232a\u2e80-\ua4cf\uac00-\ud7a3\uf900-\ufaff\ufe10-\ufe19\ufe30-\ufe6f\uff00-\uff60\uffe0-\uffe6]/u.test(character)) {
      this.columnReliable = false;
    }
    if (!this.columnReliable) this.uncertainRows[this.row] = true;
    if (this.column + character.length > 512) { this.reliable = false; return; }
    const line = this.lines[this.row] ??= [];
    const positions = this.positions[this.row] ??= [];
    while (line.length < this.column) { line.push(" "); positions.push(-1); }
    // UTF-16 offsets in the snapshot and the replay must agree for ordering OSC and screen writes.
    for (const unit of character.split("")) {
      line[this.column] = unit;
      positions[this.column++] = at;
    }
  }

  private control(parameters: string, intermediate: string, command: string, at: number): void {
    // Colors, cursor style, queries and keyboard/mouse modes do not edit the screen.
    // Kitty keyboard push/pop/set flags change input encoding, never rendered cells.
    if (intermediate === "" && command === "u" && /^[<=>][\d;]*$/u.test(parameters)) return;
    if (intermediate === "$" && command === "p" && /^\?\d+$/u.test(parameters)) return;
    // XTVERSION asks about the terminal without touching the displayed cells.
    if (intermediate === "" && command === "q" && (parameters === ">0" || parameters === ">")) return;
    // DECST8C restores the same eight-column tab stops used by print().
    if (parameters === "?5" && intermediate === "" && command === "W") return;
    if (parameters.startsWith("?") || parameters.startsWith(">") || intermediate !== "") {
      if (parameters === "?2026" && (command === "h" || command === "l")) {
        this.updating = command === "h";
      } else if (/^\?(?:47|1047|1049)$/u.test(parameters) && (command === "h" || command === "l")) {
        // DECSET 1049 saves the normal cursor. Restore its coordinates
        // only for a matched pair. Neither buffer authorizes input again
        // until we observe a clear, including ED0 from the restored origin.
        const saved = this.primaryCursor;
        this.primaryCursor = undefined;
        const blank = !this.restoringBlank && this.lines.length === 0 && this.row === 0 && this.column === 0;
        this.restoringBlank = false;
        if (parameters === "?1049" && intermediate === "") {
          if (command === "h" && !saved && this.reliable && this.columnReliable && !this.updating) {
            this.primaryCursor = { row: this.row, column: this.column, top: this.top, bottom: this.bottom, blank };
          } else if (command === "l" && saved) {
            this.row = saved.row; this.column = saved.column;
            this.top = saved.top; this.bottom = saved.bottom; this.columnReliable = true;
            this.restoringBlank = saved.blank;
          }
        }
        this.lines = []; this.positions = []; this.uncertainRows = []; this.reliable = this.restoringBlank;
      } else if (parameters === "?6" && command === "h") {
        this.reliable = false;
      } else if (!("hmnlcu".includes(command) || (intermediate === " " && command === "q"))) {
        // Rectangular erases and unfamiliar edits may carry intermediate/private bytes too.
        this.reliable = false;
      }
      return;
    }
    const values = parameters.split(";").map((value) => Number(value));
    const count = values[0] || 1;
    switch (command) {
      case "H": case "f": this.row = count - 1; this.column = (values[1] || 1) - 1; this.columnReliable = true; break;
      case "A": this.row = Math.max(0, this.row - count); break;
      case "B": this.row += count; break;
      case "C": this.column += count; break;
      case "D": this.column = Math.max(0, this.column - count); break;
      case "G": this.column = count - 1; this.columnReliable = true; break;
      case "d": this.row = count - 1; break;
      case "J": {
        const mode = values[0] ?? 0;
        // ED3 removes saved scrollback only; the visible grid and its evidence do not change.
        if (mode === 3) break;
        if (mode === 2 || (mode === 0 && this.row === 0 && this.column === 0)) {
          this.restoringBlank = false;
          this.lines = []; this.positions = []; this.uncertainRows = []; this.reliable = true; this.clearedAt = at;
        } else if (mode === 0) {
          this.lines.length = Math.min(this.lines.length, this.row + 1);
          this.positions.length = Math.min(this.positions.length, this.row + 1);
          this.uncertainRows.length = Math.min(this.uncertainRows.length, this.row + 1);
          this.eraseLine(0);
        } else this.reliable = false;
        break;
      }
      case "K": {
        // On resume Antigravity can redraw the first row with EL, followed
        // by ED0 farther down. EL alone never recovers an unknown screen.
        if (this.restoringBlank && this.reliable && this.columnReliable && this.lines.length === 0 &&
            this.row === 0 && this.column === 0 && /^(?:0|2)?$/u.test(parameters)) {
          this.restoringBlank = false; this.clearedAt = at;
        }
        this.eraseLine(values[0] ?? 0);
        break;
      }
      case "Z": { // CBT moves to an earlier eight-column tab stop.
        if (!/^\d*$/u.test(parameters) || !this.columnReliable) { this.reliable = false; break; }
        this.column = Math.max(0, Math.ceil(this.column / 8) - count) * 8;
        break;
      }
      case "P": { // DCH shifts both the remaining text and its original write positions.
        if (!/^\d*$/u.test(parameters) || !this.columnReliable) { this.reliable = false; break; }
        this.lines[this.row]?.splice(this.column, count);
        this.positions[this.row]?.splice(this.column, count);
        break;
      }
      case "X": { // ECH blanks existing cells without moving the cursor.
        if (!/^\d*$/u.test(parameters) || !this.columnReliable) { this.reliable = false; break; }
        this.lines[this.row]?.fill(" ", this.column, this.column + count);
        this.positions[this.row]?.fill(-1, this.column, this.column + count);
        break;
      }
      case "r": this.top = count - 1; this.bottom = (values[1] || 200) - 1; break;
      case "h": if (parameters === "4") this.reliable = false; break;
      case "m": case "n": case "c": case "l": break;
      default: this.reliable = false;
    }
    if (this.row > 199 || this.column > 511 || this.bottom > 199 || this.top > this.bottom) {
      this.reliable = false;
      this.row = Math.min(199, this.row); this.column = Math.min(511, this.column);
    }
  }

  private eraseLine(mode: number): void {
    const line = this.lines[this.row];
    if (line === undefined) return;
    const positions = this.positions[this.row]!;
    if (mode === 0) {
      line.length = Math.min(line.length, this.column); positions.length = line.length;
      if (this.columnReliable && this.column === 0) this.uncertainRows[this.row] = false;
    }
    else if (mode === 2) { this.lines[this.row] = []; this.positions[this.row] = []; this.uncertainRows[this.row] = false; }
    else if (mode === 1) { line.fill(" ", 0, this.column + 1); positions.fill(-1, 0, this.column + 1); }
    else this.reliable = false;
  }
}
