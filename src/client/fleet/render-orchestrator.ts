import { isTerminalSession, orderedThreads } from "./list-rows.js";
import {
  existingOrchestrators, orchestratorFocusIndex, orchestratorPickerLine, orchestratorSelection,
  pickerRow, providerManagedOnly, renderCursorlessPickerFrame, visibleOrchestratorModels, type PickerLine,
} from "./picker-orchestrator.js";
import { fit } from "./render-composer.js";
import { renderHeader } from "./render-list.js";
import { pickerScrollOffset } from "./render-rows.js";
import type { ResolvedFleetRenderOptions } from "./runtime-options.js";
import { paint, renderNotice } from "./slash-commands.js";
import type { FleetSnapshot, FleetState } from "./state.js";

export function renderOrchestratorPicker(
  snapshot: FleetSnapshot,
  state: FleetState,
  options: ResolvedFleetRenderOptions,
): string {
  const picker = state.orchestratorPicker!;
  const choices = state.workerModels.orchestratorChoices;
  const selection = picker.step !== "target" ? orchestratorSelection(picker, choices) : undefined;
  const focusedChoice = picker.step === "target"
    ? (picker.focus.kind === "profile" ? choices[picker.focus.modelIndex] : undefined)
    : choices[picker.modelIndex];
  const skipsEffort = providerManagedOnly(focusedChoice);
  const hasProjects = (snapshot.projects?.length ?? 0) > 0 || picker.step === "project";
  const totalSteps = 1 + (skipsEffort ? 0 : 1) + (hasProjects ? 1 : 0);
  const stepNumber = picker.step === "target" ? 1 : picker.step === "effort" ? 2 : skipsEffort ? 2 : 3;
  const lines: PickerLine[] = [
    ...renderHeader(orderedThreads(snapshot), state, options),
    "",
    paint(`Orchestrator  ${stepNumber} of ${totalSteps}`, "dim", options.color),
    "",
  ];

  // Set only when the focused row is an existing orchestrator, never a "New orchestrator"
  // profile — that row has nothing for ctrl+x to target, so the hint stays silent on it.
  let destructiveHint: string | undefined;
  let range = "";
  if (picker.step === "target") {
    const existing = existingOrchestrators(snapshot);
    const focusIndex = orchestratorFocusIndex(picker.focus, existing);
    lines.push(pickerRow(
      `${picker.existingExpanded ? "▾" : "▸"} Existing orchestrators (${existing.length})`,
      picker.focus.kind === "existing-group", options.color,
    ), "");
    if (existing.length === 0) {
      lines.push(paint("  No interactive orchestrators", "dim", options.color));
    } else if (picker.existingExpanded) {
      lines.push(...existing.map((record, index) =>
        orchestratorPickerLine(record, index === focusIndex, options.color)));
    }
    const filter = picker.filter ?? "";
    lines.push("", filter.trim() === "" ? "New orchestrator" : `New orchestrator · ${filter}`, "");
    const announced = new Set<string>();
    for (const choice of choices) {
      const reason = choice.provider.fallbackReason;
      if (reason === undefined || announced.has(choice.provider.provider)) continue;
      announced.add(choice.provider.provider);
      lines.push(paint(
        fit(`~ ${choice.provider.label} models are a stored list — ${reason}`, options.width),
        "muted",
        options.color,
      ));
    }
    if (announced.size > 0) lines.push("");
    const visible = visibleOrchestratorModels(choices, filter);
    const footerRows = (state.notice === undefined ? 0 : 1) + 2;
    const visibleRows = Math.max(1, options.height - footerRows - lines.length);
    const focusedModel = picker.focus.kind === "profile" ? picker.focus.modelIndex : undefined;
    const selectedSlot = focusedModel === undefined
      ? 0
      : visible.findIndex((row) => row.modelIndex === focusedModel);
    const offset = pickerScrollOffset(Math.max(0, selectedSlot), visible.length, visibleRows);
    lines.push(...visible.slice(offset, offset + visibleRows).map((row) =>
      pickerRow(
        `${row.choice.label}  ${paint(row.choice.provider.label, "dim", options.color)}`,
        focusedModel === row.modelIndex,
        options.color,
      )));
    if (visible.length === 0) {
      lines.push(paint(`No model matches ${filter.trim()}`, "muted", options.color));
    }
    if (visible.length > visibleRows) {
      range = ` · ${offset + 1}-${Math.min(visible.length, offset + visibleRows)} of ${visible.length}`;
    }
    const selectedExisting = existing[focusIndex];
    if (selectedExisting !== undefined) {
      destructiveHint = isTerminalSession(selectedExisting)
        && picker.stopAcknowledgement?.sessionId === selectedExisting.id
        ? "ctrl+x delete"
        : "ctrl+x stop";
    }
  } else if (picker.step === "project") {
    lines.push("New Orc · choose its home", "",
      pickerRow("No project (Fleet)", picker.projectRoot === undefined, options.color));
    for (const root of snapshot.projects ?? []) {
      lines.push(pickerRow(fit(root, Math.max(1, options.width - 2)), root === picker.projectRoot, options.color));
    }
  } else {
    lines.push(`${selection!.provider.label} effort`, "");
    lines.push(...selection!.provider.efforts.map((effort, index) =>
      pickerRow(effort === "native-default" ? "Provider managed" : effort, index === picker.effortIndex, options.color)));
  }

  const targetHint = `${picker.step === "target" && picker.focus.kind === "existing-group"
    ? "↑↓ select · enter expand/collapse · ←→ fold/unfold · esc back"
    : destructiveHint === undefined
    ? "↑↓ select · enter focus/next · esc back"
    : `↑↓ select · enter focus/next · ${destructiveHint} · esc back`} · type to filter${range}`;
  const footer = [
    ...(state.notice === undefined ? [] : [renderNotice(state.notice, state.noticeTone, options.width, options.color)]),
    paint("─".repeat(options.width), "dim", options.color),
    ...(selection === undefined
      ? []
      : [paint(fit(`${selection.provider.label} · ${selection.model} · ${selection.effort ?? "Provider managed"}`, options.width), "muted", options.color)]),
    paint(
      fit(picker.step === "effort" && snapshot.projects?.length
        ? "↑↓ select · enter choose project · esc back"
        : picker.step !== "target" ? "↑↓ select · enter create in cockpit · esc back"
        : targetHint, options.width),
      "dim",
      options.color,
    ),
  ];
  return renderCursorlessPickerFrame(
    lines,
    footer,
    options.height,
    state.notice === undefined ? 0 : 1,
  );
}
