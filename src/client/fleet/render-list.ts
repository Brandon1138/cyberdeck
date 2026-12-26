import { prepared } from "./frame-cache.js";
import { basename } from "node:path";
import { displayWidth } from "../display-width.js";
import { pullRequestLabel } from "../pr-status.js";
import { PULL_REQUEST_CELL_WIDTH, WORKTREE_TAG_WIDTH } from "./constants.js";
import { scrollFocusedRowIntoView } from "./list-groups.js";
import { fleetListRows, isTerminalSession, orderedThreads, threadFocusInert } from "./list-rows.js";
import { composerCwd, friendlyEffort, friendlyModel } from "./model-labels.js";
import { clampRowWidth, contextLine, fit, renderComposerLines } from "./render-composer.js";
import { renderFolderRow, renderHistoryRow, renderLifecycleRow, renderLifecycleItem, renderUnconfirmedRow, renderUpdateRow, renderViewControls, renderShowMoreRow, renderThreadRow, renderWorkerCoordinationRow, rowGutter, threadListScrollbar } from "./render-rows.js";
import { renderSelectedDetail, wrapDetailText } from "./render-detail.js";
import { isUnreadThread } from "./visit-state.js";
import { isLiveThread, isHistoricalThread, threadRuntimePresence } from "./runtime-presence.js";
import { ResolvedFleetRenderOptions } from "./runtime-options.js";
import { paint, renderNotice, shortPath } from "./slash-commands.js";
import { FleetSnapshot, FleetState, FleetThread, ShellModeState, ThreadStatus } from "./state.js";
import { threadStatus } from "./transport.js";

/** Tree rows lay out their own cells. Only the legacy tabular view has shared columns. */
export function listColumnWidths(snapshot: FleetSnapshot, rows: ReturnType<typeof fleetListRows>, options: ResolvedFleetRenderOptions) {
  if (snapshot.currentLayout === "sessions") {
    return { pullRequestWidth: 0, leaseBadgeWidth: 0, worktreeWidth: 0, ownerSigilWidth: 0 };
  }
  const threads = orderedThreads(snapshot);
  // The column only exists once some thread actually has a pull request, so a
  // fleet without `gh` — or without PRs — never pays for it, and it is only ever
  // as wide as the longest number on screen.
  const pullRequestWidth = threads.reduce((widest, { record }) => {
    const summary = options.pullRequests.get(record.id);
    return summary === undefined
      ? widest
      : Math.max(widest, Math.min(PULL_REQUEST_CELL_WIDTH, pullRequestLabel(summary).length));
  }, 0);
  // Same bargain as the pull-request column: a fleet whose leases are all healthy — or whose
  // groups all rolled up — never pays for the column, and it is only as wide as it must be.
  const leaseBadgeWidth = rows.reduce(
    (widest, row) => row.kind === "thread" && row.leaseBadge !== undefined
      ? Math.max(widest, row.leaseBadge.label.length)
      : widest,
    0,
  );
  // Same bargain again: a fleet whose workers all sit at their project roots — no worktrees
  // folded in — never pays for the column at all.
  const worktreeWidth = rows.reduce(
    (widest, row) => row.kind === "thread" && row.worktree !== undefined
      ? Math.max(widest, Math.min(WORKTREE_TAG_WIDTH, row.worktree.length))
      : widest,
    0,
  );
  // And again: a fleet the operator dispatched entirely by hand has no sigil to show, so the
  // column is absent rather than a blank cell every row pays for. Measured with `displayWidth`
  // because the lettered fallback grows past one cell once the glyph alphabet is spent.
  const ownerSigilWidth = rows.reduce(
    (widest, row) => row.kind === "thread" && row.ownerSigil !== undefined
      ? Math.max(widest, displayWidth(row.ownerSigil))
      : widest,
    0,
  );
  return { pullRequestWidth, leaseBadgeWidth, worktreeWidth, ownerSigilWidth };
}

export function renderFleetList(
  snapshot: FleetSnapshot,
  state: FleetState,
  options: ResolvedFleetRenderOptions,
): string {
  const threads = orderedThreads(snapshot);
  const header = [...renderHeader(threads, state, options, snapshot.currentLayout), ""];

  const footer = renderFleetFooter(snapshot, state, options);
  const bodyHeight = Math.max(0, options.height - footer.length);
  const threadListViewportHeight = Math.max(0, bodyHeight - header.length);
  // Shell output takes the list's room while the mode is on. It is the only thing the operator is
  // reading, it is the one surface long enough to hold a `git log`, and esc gives the fleet back.
  if (state.shellMode !== undefined) {
    const transcript = renderShellTranscript(state.shellMode, threadListViewportHeight, options);
    const shellBody = [...header.slice(0, bodyHeight), ...transcript];
    while (shellBody.length < bodyHeight) shellBody.push("");
    return [...shellBody, ...footer].map((line) => clampRowWidth(line, options.width)).join("\n");
  }
  const rows = fleetListRows(snapshot, state);
  const { pullRequestWidth, leaseBadgeWidth, worktreeWidth, ownerSigilWidth } = listColumnWidths(snapshot, rows, options);
  const viewportState = scrollFocusedRowIntoView(
    state,
    rows,
    threadListViewportHeight,
  );
  const offset = viewportState.threadListScrollOffset;
  const truncated = rows.length > threadListViewportHeight;
  const visibleRows = rows.slice(offset, offset + threadListViewportHeight);
  const lastVisibleRow = visibleRows.at(-1);
  // A folder header on the last visible line whose contents start below the fold reads as an empty
  // project. Its role heading is part of those contents, so it counts as spilled content too.
  const nextRowKind = rows[offset + visibleRows.length]?.kind;
  const hideOrphanedFolder = lastVisibleRow?.kind === "folder"
    && (nextRowKind === "thread" || nextRowKind === "section" || nextRowKind === "history")
    && viewportState.focusedFolderCwd !== lastVisibleRow.cwd;
  // Every composed row is clamped to the pane, because a row wider than the pane is soft-wrapped
  // by the terminal into an orphaned fragment line the viewport never counted.
  const listLines = rows.length === 0
    ? renderEmptyFleet(threadListViewportHeight, options)
    : visibleRows.map((row, visibleIndex) => {
      const indicator = truncated
        ? threadListScrollbar(
          visibleIndex,
          offset,
          rows.length,
          threadListViewportHeight,
        )
        : undefined;
      if (hideOrphanedFolder && visibleIndex === visibleRows.length - 1) {
        return indicator === undefined
          ? ""
          : rowGutter(false, options.color, indicator).trimEnd();
      }
      if (row.kind === "folder") {
        return renderFolderRow(
          row.cwd,
          row.threadCount,
          row.label,
          viewportState,
          options,
          indicator,
          row,
        );
      }
      if (row.kind === "views") return renderViewControls(viewportState, options);
      if (row.kind === "history") return renderHistoryRow(row.cwd, row.threadCount, row.expanded, viewportState, options, indicator);
      if (row.kind === "lifecycle") return renderLifecycleRow(row.cwd, row.threads, row.expanded, viewportState, options, indicator);
      if (row.kind === "lifecycle-item") return renderLifecycleItem(row.thread, viewportState, options, indicator);
      if (row.kind === "unconfirmed") return renderUnconfirmedRow(row.cwd, row.threads.length, row.expanded, viewportState, options, indicator);
      if (row.kind === "update") return renderUpdateRow(row.thread, viewportState, options, indicator);
      if (row.kind === "thread") {
        return renderThreadRow(
          row.thread,
          viewportState,
          options,
          pullRequestWidth,
          leaseBadgeWidth,
          row.leaseBadge,
          worktreeWidth,
          row.worktree,
          indicator,
          ownerSigilWidth,
          row.ownerSigil,
          row.outsideLens ?? false,
          row.tree,
        );
      }
      if (row.kind === "show-more") {
        return renderShowMoreRow(row.cwd, row.hiddenCount, viewportState, options, indicator);
      }
      if (row.kind === "section") {
        return `${rowGutter(false, options.color, indicator)}${paint(row.label, "dim", options.color)}`;
      }
      if (row.kind === "ownership") {
        return renderWorkerCoordinationRow(row.coordination, options, indicator);
      }
      return indicator === undefined
        ? ""
        : rowGutter(false, options.color, indicator).trimEnd();
    });
  const body = [...header.slice(0, bodyHeight), ...listLines];
  while (body.length < bodyHeight) body.push("");
  return [...body, ...footer].map((line) => clampRowWidth(line, options.width)).join("\n");
}

/**
 * The tail of the shell transcript, anchored to the bottom: the newest output is the output the
 * operator is waiting for, so a command that overruns the pane scrolls off the top, never the end.
 * An open final row that is still empty is not shown — it is the shell's cursor, not a blank line.
 */
export function renderShellTranscript(
  shell: ShellModeState,
  viewportHeight: number,
  options: ResolvedFleetRenderOptions,
): string[] {
  if (viewportHeight <= 0) return [];
  const lines = shell.transcript.at(-1) === ""
    ? shell.transcript.slice(0, -1)
    : shell.transcript;
  if (lines.length === 0) {
    return [paint(fit("No output yet.", options.width), "dim", options.color)];
  }
  return lines
    .slice(Math.max(0, lines.length - viewportHeight))
    .map((line) => clampRowWidth(
      line.startsWith("! ")
        ? `${paint("!", "red", options.color)}${line.slice(1)}`
        : line,
      options.width,
    ));
}

/** The first transcript row visible in the bottom-anchored shell viewport. */
export function shellTranscriptScrollOffset(shell: ShellModeState, viewportHeight: number): number {
  const lineCount = shell.transcript.length - (shell.transcript.at(-1) === "" ? 1 : 0);
  return Math.max(0, lineCount - Math.max(0, viewportHeight));
}

export function renderFleetFooter(
  snapshot: FleetSnapshot,
  state: FleetState,
  options: ResolvedFleetRenderOptions,
): string[] {
  return prepared([snapshot, state, options, "renderFleetFooter"], () => {
    const threads = orderedThreads(snapshot);
    const selected = threadFocusInert(state) ? undefined : threads.find(({ record }) => record.id === state.selectedSessionId);
    const terminal = selected !== undefined && isTerminalSession(selected.record);
    const stopAcknowledged = selected !== undefined
      && state.stopAcknowledgement?.sessionId === selected.record.id;
    const destructiveHint = terminal && stopAcknowledged ? "ctrl+x delete thread" : "ctrl+x stop agent";
    const cwd = composerCwd(state, snapshot);
    const profile = state.launchProfiles[cwd];
    const composerLines = renderComposerLines(
      state.rename?.draft ?? state.projectPrompt?.draft ?? state.shellMode?.draft ?? state.draft,
      state.rename !== undefined
        ? "rename"
        : state.projectPrompt !== undefined
          ? "project"
          : state.shellMode !== undefined ? "shell" : selected?.strigoi?.canonical ? "strigoi" : "task",
      options,
    );
    const launchContext = state.shellMode !== undefined
      ? contextLine(
        `▶ ${shellName()} -lc${state.shellMode.running === true ? " · running" : ""}`,
        shortPath(cwd, options.home),
        `enter runs · ${state.shellMode.running === true ? "ctrl+g stops and leaves" : "esc or ctrl+g leaves"}`,
        options.width,
      )
      : selected?.strigoi?.canonical
        ? contextLine(`▶ Strigoi #${selected.strigoi.incarnation} · ${selected.strigoi.readiness}`, "durable resident input", "/strigoi status", options.width)
        : profile === undefined
        ? contextLine(
          `▶ /model required · ${selected?.record.sandbox ?? "read-only"}`,
          shortPath(cwd, options.home),
          "ctrl+s change",
          options.width,
        )
        : contextLine(
          `▶ ${friendlyModel(profile.provider, profile.model)} · ${friendlyEffort(profile.effort ?? "provider-managed")} · ${profile.provider === "claude" ? "workspace-write · Auto" : selected?.record.sandbox ?? "read-only"}`,
          shortPath(cwd, options.home),
          "ctrl+s change",
          options.width,
        );
    const allHelp = state.helpOpen === true ? shortcutHelp(options.width, terminal && stopAcknowledged ? "delete" : "stop") : [];
    const helpCapacity = Math.max(1, options.height - composerLines.length - 12);
    const helpOffset = Math.min(Math.max(0, state.helpScrollOffset ?? 0), Math.max(0, allHelp.length - helpCapacity));
    const helpLines = allHelp.length === 0 ? [] : [
      `Shortcuts ${helpOffset + 1}–${Math.min(allHelp.length, helpOffset + helpCapacity)}/${allHelp.length} · ↑↓ scroll`,
      ...allHelp.slice(helpOffset, helpOffset + helpCapacity),
    ];
    const noticeHint = state.focusedLifecycleCwd !== undefined ? "enter expand notices · /ack acknowledge focused group"
      : state.focusedLifecycleSessionId !== undefined ? "enter inspect history · /ack acknowledge notice"
        : state.focusedUnconfirmedCwd !== undefined ? "enter inspect unconfirmed runtimes"
          : state.focusedLifecycleOccurrences !== undefined ? "/ack acknowledge session notice" : undefined;
    const notice = state.notice === undefined
      ? undefined
      : renderNotice(state.notice, state.noticeTone, options.width, options.color);
    const footer = [
      ...(noticeHint === undefined ? [] : [paint(fit(noticeHint, options.width), "muted", options.color)]),
      ...(notice === undefined ? [] : [notice]),
      paint("─".repeat(options.width), "dim", options.color),
      ...composerLines.map((line) => clampRowWidth(line, options.width)),
      paint("─".repeat(options.width), "dim", options.color),
      ...helpLines.map((line) => paint(fit(line, options.width), "dim", options.color)),
      paint(fit(launchContext, options.width), "dim", options.color),
      paint(fit(options.width < 80 ? "←→ fold · enter open · ? more"
        : `↑↓ · ←→ fold · pgup/dn · home/end · enter open/start · ctrl+] detach/reattach · ctrl+n nvim · ? more · ${destructiveHint}`, options.width), "dim", options.color),
    ];
    if (footer.length <= options.height) {
      const detail = renderSelectedDetail(snapshot, state, options, Math.max(0, Math.min(10, options.height - footer.length - 8)));
      return [...detail, ...footer];
    }

    // In a pane shorter than the fixed footer, interaction content outranks its chrome and hints.
    // The active composer always owns one row. A fresh notice owns the next row when one exists;
    // height one deliberately keeps the editor because hiding it would make typed interaction blind.
    const noticeRows = notice === undefined || options.height === 1 ? [] : [notice];
    const visibleComposerRows = composerLines.slice(
      -Math.max(1, options.height - noticeRows.length),
    );
    return [...noticeRows, ...visibleComposerRows].slice(-options.height);
  });
}

/** Resolve End's sentinel to a real offset before the next arrow key changes it. */
export function normalizeHelpScroll(state: FleetState, snapshot: FleetSnapshot, options: ResolvedFleetRenderOptions): FleetState {
  if (state.helpOpen !== true) return state;
  const selected = threadFocusInert(state) ? undefined : snapshot.threads.find(({ record }) => record.id === state.selectedSessionId);
  const destructive = selected !== undefined && isTerminalSession(selected.record)
    && state.stopAcknowledgement?.sessionId === selected.record.id ? "delete" : "stop";
  const all = shortcutHelp(options.width, destructive);
  const composerRows = renderComposerLines(state.draft, "task", options).length;
  const capacity = Math.max(1, options.height - composerRows - 12);
  const offset = Math.max(0, Math.min(state.helpScrollOffset ?? 0, Math.max(0, all.length - capacity)));
  return offset === state.helpScrollOffset ? state : { ...state, helpScrollOffset: offset };
}

/** What `!` mode runs the operator's lines through, named so the footer is never a guess. */
export function shellName(): string {
  const shell = process.env.SHELL;
  return shell === undefined || shell === "" ? "shell" : basename(shell);
}

/** The native mascot lives in the header; the empty list keeps its explanatory sentence. */
export function renderEmptyFleet(
  viewportHeight: number,
  options: ResolvedFleetRenderOptions,
): string[] {
  const caption = "No durable agent threads yet.";
  return [paint(fit(caption, options.width), "dim", options.color)].slice(0, viewportHeight);
}

export function renderHeader(
  threads: readonly FleetThread[],
  state: FleetState,
  options: ResolvedFleetRenderOptions,
  layout?: FleetSnapshot["currentLayout"],
): string[] {
  return prepared([threads, state, options, layout, "renderHeader"], () => {
    const liveView = layout === "sessions" && (state.listView ?? "live") === "live";
    const live = threads.filter(isLiveThread);
    const current = liveView ? live : threads.filter(thread => threadRuntimePresence(thread) !== "absent");
    const statuses = current.map(threadStatus);
    const count = (status: ThreadStatus) => statuses.filter((candidate) => candidate === status).length;
    // Process liveness is a separate fact from current activity and verified task outcomes.
    const primary = [
      `${live.length} live`,
      `${count("Working")} working`, `${count("Needs you")} needs you`,
      ...(current.some(t => threadRuntimePresence(t) === "unknown") ? [`${current.filter(t => threadRuntimePresence(t) === "unknown").length} runtime unconfirmed`] : []),
      ...(liveView ? [] : [`${threads.filter(({ record }) => isUnreadThread(state, record.id)).length} unread`]),
    ];
    const contextThreads = liveView ? live : threads;
    const orchestrator = contextThreads.find(({ record }) =>
      record.kind === "orchestrator" && record.orchestratorScope === "fleet")?.record
      ?? contextThreads.find(({ record }) =>
        record.kind === "orchestrator" && record.cwd === state.fallbackCwd)?.record
      ?? contextThreads.find(({ record }) => record.kind === "orchestrator")?.record;
    const scope = orchestrator?.orchestratorScope === "fleet"
      ? "fleet"
      : shortPath(orchestrator?.cwd ?? state.fallbackCwd, options.home);
    const observedOrc = threads.find((thread) => thread.record.id === orchestrator?.id)?.record;
    const context = orchestrator === undefined
      ? `No orchestrator · ctrl+o to choose · ${shortPath(state.fallbackCwd, options.home)}`
      : `${friendlyModel(orchestrator.provider, observedOrc?.observedModel?.model ?? orchestrator.model)} · ${friendlyEffort(observedOrc?.observedModel?.effort ?? orchestrator.effort ?? "provider-managed")} · ${scope}`;
    const mark = options.color ? options.mascot : undefined;
    const markWidth = mark?.columns ?? 0;
    const showsMark = mark !== undefined && options.width >= markWidth + 2 + 32;
    const textWidth = Math.max(1, options.width - (showsMark ? markWidth + 2 : 0));
    const countPrefix = state.connectionStale ? "Last confirmed: " : "";
    const countWidth = Math.max(1, textWidth - displayWidth(countPrefix));
    const countLines: string[] = [];
    for (const entry of primary) {
      const last = countLines.at(-1);
      if (last !== undefined && displayWidth(`${last} · ${entry}`) <= countWidth) countLines[countLines.length - 1] = `${last} · ${entry}`;
      else countLines.push(entry);
    }
    // Include quiet and held sessions even in the live split-pane header.
    // Use only spare space so the primary counts always stay visible.
    const supplementary = (["Message held", "Quiet", "Input unknown"] as const).flatMap(status => {
      const n = count(status);
      return n ? [`${n} ${status === "Message held" ? "held" : status.toLowerCase()}`] : [];
    });
    if (!liveView && textWidth >= 100) supplementary.push(
      `${threads.filter(isHistoricalThread).length} history`,
      ...(["Starting", "Idle", "Stalled", "Provider limit", "Unavailable", "Stopping", "Stopped", "Exited", "Done", "Interrupted", "Failed"] as const)
        .flatMap((status) => count(status) === 0 ? [] : [`${count(status)} ${status.toLowerCase()}`]),
    );
    for (const entry of supplementary) {
      const last = countLines.at(-1)!;
      if (displayWidth(`${last} · ${entry}`) <= countWidth) countLines[countLines.length - 1] = `${last} · ${entry}`;
      else if (countLines.length < 2 && displayWidth(entry) <= countWidth) countLines.push(entry);
    }
    const textLines = [
      paint(state.connectionStale ? "Cyberdeck · cached view" : "Cyberdeck", "bold", options.color),
      paint(fit(context, textWidth), "dim", options.color),
      ...countLines.map((line) => paint(fit(`${countPrefix}${line}`, textWidth), "muted", options.color)),
    ];
    while (textLines.length < 4) textLines.push("");
    if (!showsMark) return textLines;
    return Array.from(
      { length: Math.max(mark.rows.length, textLines.length) },
      (_, index) => `${mark.rows[index] ?? " ".repeat(markWidth)}  ${textLines[index] ?? ""}`,
    );
  });
}

export function shortcutHelp(width: number, destructive: "stop" | "delete"): string[] {
  const entries = [
    "pgup/dn page", "alt+k/j half", "home/end", "shift+↑↓ reorder", "←→ fold project",
    "a add project", "d remove project", "ctrl+w diagnostics", "/view live|unread|history", "/read inspect · * unread", "/ack session notices", "←→ fold/parent · enter open/inspect",
    "@ mention", "alt+1–9 open", "esc back/clear",
    "ctrl+r rename", "ctrl+j/opt+enter newline", "ctrl+v paste image", "ctrl+] detach/reattach", "ctrl+n nvim (folder: main checkout)", "! shell", "ctrl+s shell popup", "ctrl+t pin to top", "ctrl+d mark for handoff", "/handoff give marked to an orc", "ctrl+l lease detail", `ctrl+x ${destructive}`, "? close",
  ];
  // Wrapping by a count rather than fixed slices is what keeps the last row from silently
  // swallowing every entry added since: a new shortcut costs a row, never another key's visibility.
  const rows: string[] = [];
  for (const entry of entries) {
    const last = rows.at(-1);
    if (last !== undefined && displayWidth(`${last}   ${entry}`) <= width) rows[rows.length - 1] = `${last}   ${entry}`;
    else rows.push(...wrapDetailText(entry, width));
  }
  return rows;
}

/**
 * Why a worker cannot be handed off, wherever the operator names one.
 *
 * Ctrl+D and the /handoff fallback are the same claim about the same worker, so they answer it the
 * same way rather than letting one gesture accept what the other refuses.
 */
