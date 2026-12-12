import { stripTerminalControl } from "../../domain/terminal-replay.js";
import { paint } from "./slash-commands.js";

/** A picker row, or a thunk that formats it only if it lands in the visible window. */
export type PickerLine = string | (() => string);
function pickerText(line: PickerLine): string { return typeof line === "string" ? line : line(); }

export function pickerRow(value: string, selected: boolean, color: boolean): string {
  return `${paint(selected ? "›" : "·", selected ? "bold" : "dim", color)} ${selected ? paint(value, "bold", color) : value}`;
}

/**
 * A cursorless picker still needs a visible interaction anchor in a very short pane.
 *
 * Every selected picker row — including the directed-handoff draft — starts with `›`. Keep that
 * row inside the body window, and when the footer itself would consume the pane, spend the first
 * physical row on the selection before retaining as many trailing hints as still fit. This is a
 * visual anchor only; it never turns a picker into a terminal caret owner.
 */
export function renderCursorlessPickerFrame(
  lines: readonly PickerLine[],
  footer: readonly string[],
  height: number,
  priorityFooterRows = 0,
): string {
  const frameHeight = Math.max(1, height);
  // Lazy rows are never the selection (the selected row is always formatted eagerly), so only
  // string rows are scanned for the anchor; offscreen lazy rows are never formatted.
  const selectedIndex = lines.findLastIndex((line) =>
    typeof line === "string" && stripTerminalControl(line).startsWith("› "));
  const fallbackIndex = selectedIndex !== -1 ? -1 : lines.findLastIndex((line) => stripTerminalControl(pickerText(line)).trim() !== "");
  const anchorIndex = Math.max(0, selectedIndex === -1 ? fallbackIndex : selectedIndex);

  if (frameHeight <= footer.length) {
    const footerCapacity = frameHeight - 1;
    const priorityFooter = footer.slice(0, Math.min(priorityFooterRows, footerCapacity));
    const trailingCapacity = footerCapacity - priorityFooter.length;
    const trailingFooter = trailingCapacity === 0
      ? []
      : footer.slice(priorityFooterRows).slice(-trailingCapacity);
    const visibleFooter = [...priorityFooter, ...trailingFooter];
    return [pickerText(lines[anchorIndex] ?? footer.at(-1) ?? ""), ...visibleFooter].join("\n");
  }

  const bodyHeight = frameHeight - footer.length;
  const firstBodyRow = Math.max(
    0,
    Math.min(anchorIndex - bodyHeight + 1, lines.length - bodyHeight),
  );
  const body = lines.slice(firstBodyRow, firstBodyRow + bodyHeight).map(pickerText);
  while (body.length < bodyHeight) body.push("");
  return [...body, ...footer].join("\n");
}
