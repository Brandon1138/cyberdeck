import { describe, expect, it } from "vitest";
import { InputScreen } from "../../src/domain/terminal-screen.js";
import { WorkerTurnObservationAdapter } from "../../src/runtime/worker-turn-observation-adapter.js";
import { PROVIDER_SCREENS, redraw } from "./provider-screen-fixtures.js";

describe("WorkerTurnObservationAdapter", () => {
  it("accepts a first-row erase on an empty restored screen only", () => {
    const reset = "\x1b[?1049h\x1b[H\x1b[2JSign in\r\nWait\x1b[?1049l";
    const paint = "\r\x1b[9A\x1b[K\r\nLoaded\r\n\x1b[J> \r\n? for shortcuts auto · Gemini Neon · high";
    const adapter = new WorkerTurnObservationAdapter();
    for (const [prefix, extra, ready] of [
      ["", "", true], ["draft\r", "", false], ["", "\x1b[1@", false], ["", "\x1b[?1049l", false],
    ] as const) {
      const replay = adapter.createReplay(128 * 1024);
      for (const byte of Buffer.from(prefix + reset + extra + paint)) replay.appendBytes(Buffer.of(byte));
      expect(adapter.composer("antigravity", replay).inputReady).toBe(ready);
    }
  });

  it("shifts write positions on deletion and respects backward tab stops during a redraw", () => {
    const screen = new InputScreen();
    screen.append("01234567--ABC");
    const pos = screen.snapshot()?.writtenAt(10, 11);
    screen.append("\x1b[Z\x1b[P\x1b[0P");
    expect(screen.text()).toBe("01234567ABC");
    expect(screen.snapshot()?.writtenAt(8, 9)).toBe(pos);
    screen.append("\x1b[Z!\x1b[18G\x1b[2Z?\x1b[99Z\x1b[2P");
    expect(screen.text()).toBe("234567?BC");
    screen.append("\x1b[1;2P");
    expect(screen.snapshot()).toBeUndefined();
  });

  it("recognizes the Antigravity sign-in redraw only after the restored origin is cleared", () => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    for (const byte of Buffer.from("\x1b[?2026$p\x1b[?2027$p\x1b[?1049h\x1b[H\x1b[2JSigning in\r\nWait\x1b[?1049l")) {
      replay.appendBytes(Buffer.of(byte));
    }
    expect(adapter.composer("antigravity", replay).inputReady).toBe(false);
    const prompt = "\x1b[>5u\x1b[?u\x1b[0 q\r\x1b[J> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\r\n" +
      "? for shortcuts\x1b[40X\x1b[40Cauto · Gemini Neon · high\r\x1b[1A\x1b[2C\x1b[?25h";
    for (const byte of Buffer.from(prompt)) replay.appendBytes(Buffer.of(byte));
    expect(adapter.composer("antigravity", replay).inputReady).toBe(true);
    replay.appendBytes(Buffer.from("\x1b[?5W\r\x1b[K> \r\n? for shortcuts auto · Gemini Neon · high"));
    expect(adapter.composer("antigravity", replay).inputReady).toBe(true);
    replay.appendBytes(Buffer.from("\x1b[?7W"));
    expect(adapter.composer("antigravity", replay).inputReady).toBe(false);

    const screen = new InputScreen();
    screen.append("first\r\nuntouched\x1b[?1049h\x1b[H\x1b[2J\x1b[?1049l\r\x1b[J");
    expect(screen.snapshot()).toBeUndefined();
    screen.append("\x1b[H\x1b[2JABCDEF\x1b[2G\x1b[3X");
    expect(screen.text()).toBe("A   EF");
    expect(screen.snapshot()?.writtenAt(1, 4)).toBe(-1);
    screen.append("Z");
    expect(screen.text()).toBe("AZ  EF");
  });

  it("distinguishes Codex MCP startup from model work and ready prompts", () => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    replay.appendBytes(Buffer.from(redraw(["• Starting MCP servers (5/10): blender, headroom", "(0s • esc to interrupt)", "› Ask Codex to do anything"])));
    expect(adapter.starting("codex", replay)).toBe(true);
    expect(adapter.starting("claude", replay)).toBe(false);
    replay.appendBytes(Buffer.from(redraw(["• Working (esc to interrupt)", "› Ask Codex to do anything"])));
    expect(adapter.starting("codex", replay)).toBe(false);
    replay.appendBytes(Buffer.from(redraw(["› Ask Codex to do anything", "GPT-6.1-Sol high · /tmp/repo"])));
    expect(adapter.starting("codex", replay)).toBe(false);
  });

  it("reads a Codex idle/draft/idle cycle after scrollback clearing and wide output scrolls away", () => {
    for (const size of [1, 7, 4096]) {
      const adapter = new WorkerTurnObservationAdapter();
      const replay = adapter.createReplay(128 * 1024);
      const append = (text: string) => {
        const bytes = Buffer.from(text);
        for (let at = 0; at < bytes.length; at += size) replay.appendBytes(bytes.subarray(at, at + size));
      };
      append("\u001b[H\u001b[2J\u001b[3J\u001b[1;3r\u001b[1;1HMaximum classical terseness. Fully 文言文");
      expect(adapter.composer("codex", replay).inputReady).toBe(false);
      append("\u001b[3;1H\r\n\u001b[r\u001b[4;1H› Ask Codex to do anything\u001b[K\u001b[6;1HGPT-6-Luna low · /tmp/worker · ⚠ 5 warnings · f2 to view");
      expect(adapter.activity("codex", replay)).toBe("awaiting-input");
      expect(adapter.composer("codex", replay)).toMatchObject({ occupied: false, inputReady: true });
      append("\u001b[4;1H\u001b[K› operator draft");
      expect(adapter.composer("codex", replay)).toMatchObject({ occupied: true, inputReady: false });
      append("\u001b[4;1H\u001b[K› Ask Codex to do anything");
      expect(adapter.composer("codex", replay)).toMatchObject({ occupied: false, inputReady: true });
    }
  });

  it("reads Cursor Plan and Run Everything footers without inventing completion or readiness", () => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    const plan = ["Plan (shift+tab to cycle)", "Claude Opus 5.5 300K High · 41%", "~/project ·", "branch/name"];
    const observe = (rows: string[]) => {
      replay.appendBytes(Buffer.from(redraw(rows)));
      return { activity: adapter.activity("cursor", replay), ...adapter.composer("cursor", replay) };
    };
    for (const path of [["~/project · main"], ["~/project ·", "branch/name"]]) {
      expect(observe(["Reply text", "→ Add a follow-up", ...plan.slice(0, 2), ...path]))
        .toMatchObject({ activity: "awaiting-input", inputReady: true, occupied: false });
    }
    expect(observe(["⠠⠜ Working  1 token", "→ Add a follow-up", ...plan]))
      .toMatchObject({ activity: "working", inputReady: false });
    expect(observe(["→ operator draft", ...plan])).toMatchObject({ occupied: true, inputReady: false });
    expect(observe(["→ Add a follow-up       ctrl+c to stop", "1 task",
      "Claude Opus 5.5 300K High · 69.8% · 19 files edited      Run Everything", "~/project · main"]))
      .toMatchObject({ activity: "working", occupied: false, inputReady: false });
    expect(observe(["→ Add a follow-up", ...plan, "unexpected dialog"])).toMatchObject({ inputReady: false });
    expect(observe(["Add a follow-up"])).toMatchObject({ activity: "unknown", inputReady: false });
    expect(observe(["│ ▶ [a] Trust this workspace    │", "│   [q] Quit                    │"]))
      .toMatchObject({ activity: "needs-input", inputReady: false });
    expect(observe([...PROVIDER_SCREENS.find(x => x.provider === "cursor")!.modal, "→ Add a follow-up", ...plan]))
      .toMatchObject({ activity: "needs-input", inputReady: false });
  });

  it("reports Grok's build decision and the wrapped Run Everything composer", () => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    const observe = (lines: string[]) => {
      replay.appendBytes(Buffer.from("\x1b[2J\x1b[H" + lines.join("\r\n")));
      return { activity: adapter.activity("cursor", replay), ...adapter.composer("cursor", replay) };
    };
    expect(observe(["│ Ready to build?  │", "│                  │", "│ → 1. Yes, build locally (b) │",
      "│   2. Yes, build in cloud (c) │", "│   3. No, propose changes (p or Esc) │"]))
      .toMatchObject({ activity: "needs-input", modalOpen: true, inputReady: false });
    const footer = ["Grok 4.7 256K·   11.8%·   1 file     Run Everything", "Low                     edited",
      "~/code/personal/cyberdeck · main"];
    expect(observe(["→ Add a follow-up       ctrl+c to stop", ...footer]))
      .toMatchObject({ activity: "working", occupied: false, inputReady: false });
    expect(observe(["Progress event accepted.", "→ Add a follow-up", ...footer]))
      .toMatchObject({ activity: "awaiting-input", occupied: false, inputReady: true });
  });

  it("keeps Claude's composer readable after Kitty keyboard mode changes", () => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    const frame = "\u001b[<u\u001b[>1u\u001b[=1u\u001b[1;1HClaude Code v2.1.280\u001b[4;1H❯ \u001b[5;1H────────────────\u001b[6;1H⏵⏵ auto mode on (shift+tab to cycle) ◈ max · /effort";
    for (const byte of Buffer.from(frame)) replay.appendBytes(Buffer.from([byte]));
    expect(adapter.composer("claude", replay)).toMatchObject({ inputReady: true, occupied: false });
  });

  it("reads Codex's repainted empty composer after submitting a wrapped draft", () => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    replay.appendBytes(Buffer.from("\u001b[1;1H› Reply with exactly SECOND_ACK. Do not use tools\u001b[2;1H  or make changes.\u001b[4;1HGPT-6.1-Sol high · /tmp/repo"));
    expect(adapter.composer("codex", replay).occupied).toBe(true);
    replay.appendBytes(Buffer.from("\u001b[1;1H\u001b[J› Reply with exactly SECOND_ACK. Do not use tools\u001b[2;1H  or make changes.\u001b[4;1H• SECOND_ACK\u001b[6;1H› Ask Codex to do anything\u001b[8;1HGPT-6.1-Sol high · /tmp/repo"));
    expect(adapter.composer("codex", replay)).toMatchObject({ inputReady: true, occupied: false });
  });

  it.each(PROVIDER_SCREENS)("projects indented $provider busy/permission controls without homing an ED2 clear", ({ provider, modal, working }) => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    replay.appendBytes(Buffer.from("\u001b[8;11Hprevious screen\u001b[2J" + modal.map((row) => `   ${row}`).join("\r\n")));
    expect(adapter.activity(provider, replay)).toBe("needs-input");
    expect(adapter.composer(provider, replay)).toMatchObject({ modalOpen: true, inputReady: false });
    replay.appendBytes(Buffer.from("\u001b]0;⠹ busy\u0007\u001b[2J" + working.map((row) => `   ${row}`).join("\r\n")));
    expect(adapter.activity(provider, replay)).toBe("working");
    expect(adapter.composer(provider, replay).modalOpen).toBe(false);
  });

  it.each(["界", "e\u0301", "👩‍💻"])("does not authorize a cursor-addressed prompt after unmodeled glyph widths %j", (glyph) => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    replay.appendBytes(Buffer.from(redraw([`Answer ${glyph}`, "› ", "? for shortcuts"])));
    expect(adapter.activity("codex", replay)).toBe("unknown");
    expect(adapter.composer("codex", replay).inputReady).toBe(false);
    replay.appendBytes(Buffer.from(redraw(["Answer", "› ", "? for shortcuts"])));
    expect(adapter.composer("codex", replay).inputReady).toBe(true);
  });

  it.each(["\u001b[?1047h", "\u001b[1;2;3;4$z", "\u001b7"])("fails closed on unmodeled screen control %j", (control) => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    replay.appendBytes(Buffer.from(redraw(["› ", "? for shortcuts"]) + control));
    expect(adapter.activity("codex", replay)).toBe("unknown");
    expect(adapter.composer("codex", replay).inputReady).toBe(false);
  });

  it.each(PROVIDER_SCREENS)("removes a $provider modal via row erasure without a frame clear", ({ provider, modal, working }) => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    replay.appendBytes(Buffer.from(redraw(modal)));
    const eraseRows = modal.map((_, index) => `\u001b[${index + 1};1H\u001b[2K`).join("");
    replay.appendBytes(Buffer.from(eraseRows + redraw(working, "")));
    expect(adapter.activity(provider, replay)).toBe("working");
    expect(adapter.composer(provider, replay).modalOpen).toBe(false);
  });

  it.each(PROVIDER_SCREENS)("tracks $provider redraws without historical modal or composer evidence", ({ provider, modal, working, idle, draft }) => {
    for (const chunkSize of [1, 3, 7, 4096]) {
      const adapter = new WorkerTurnObservationAdapter();
      const replay = adapter.createReplay(128 * 1024);
      const append = (text: string) => {
        const bytes = Buffer.from(text);
        for (let index = 0; index < bytes.length; index += chunkSize) replay.appendBytes(bytes.subarray(index, index + chunkSize));
      };
      append(redraw(modal));
      expect(adapter.activity(provider, replay)).toBe("needs-input");
      expect(adapter.composer(provider, replay)).toMatchObject({ modalOpen: true, inputReady: false });
      append(redraw(working));
      expect(adapter.activity(provider, replay)).toBe("working");
      expect(adapter.composer(provider, replay).modalOpen).toBe(false);
      append(redraw(draft));
      expect(adapter.composer(provider, replay)).toMatchObject({ occupied: true, content: "operator's unsent draft", inputReady: false });
      // Row replacement and EL erase the draft without any display clear/frame boundary.
      append(redraw(idle, ""));
      expect(adapter.activity(provider, replay)).toBe("awaiting-input");
      expect(adapter.composer(provider, replay)).toMatchObject({ modalOpen: false, occupied: false, inputReady: true });
    }
  });

  it.each(["codex", "claude", "cursor", "antigravity"])("returns unknown activity after unsupported %s editing", (provider) => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    replay.appendBytes(Buffer.from(redraw(["Working", "esc to interrupt"]) + "\u001b[1@"));
    expect(adapter.activity(provider, replay)).toBe("unknown");
    expect(adapter.composer(provider, replay).inputReady).toBe(false);
  });

  it("orders Cursor notifications against a newer redraw and ignores clipboard payloads", () => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    replay.appendBytes(Buffer.from("\u001b]777;notify;Cursor;Cursor is waiting for you\u0007"));
    expect(adapter.activity("cursor", replay)).toBe("awaiting-input");
    replay.appendBytes(Buffer.from(redraw(["Composing 12 tokens", "ctrl+c to stop"])));
    expect(adapter.activity("cursor", replay)).toBe("working");
    replay.appendBytes(Buffer.from("\u001b]52;c;Cursor is waiting for you\u0007"));
    expect(adapter.activity("cursor", replay)).toBe("working");
  });

  it("does not let a working composer's repaint imply an idle transition", () => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    replay.appendBytes(Buffer.from(redraw(["Working… (esc to interrupt)", "› ", "? for shortcuts  98% context left"])));
    expect(adapter.activity("codex", replay)).toBe("working");
  });

  it.each([
    ["codex", "› \n? for shortcuts  100% context left\n"],
    ["codex", "› Ask Codex to do anything\n100% context left\n"],
    ["claude", "─────────────────\n❯ \n─────────────────\n? for shortcuts\n"],
    ["claude", "❯ \n⏵⏵ bypass permissions on (shift+tab to cycle)\n"],
    ["claude", "❯ \n⏵⏵ auto mode on (shift+tab to cycle)\n"],
    ["claude", "❯ Try \"write a test for cli.ts\"\n────────────────────\n⏸ plan mode on (shift+tab to cycle)\n"],
    ["cursor", "→ Plan, search, build anything\n"],
    ["cursor", "→ Add a follow-up\n"],
    ["antigravity", "│ > Ask Gemini about this codebase │\n? for shortcuts\n"],
    ["claude", "│ > │\n"],
  ])("recognizes the empty %s input surface without borrowing an idle title", (provider, frame) => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    // Exercise incremental UTF-8 decoding, including a split in the prompt glyph.
    for (const byte of Buffer.from(frame)) replay.appendBytes(Buffer.from([byte]));
    expect(adapter.composer(provider!, replay)).toMatchObject({
      inputReady: true, occupied: false, modalOpen: false,
    });
  });

  it.each([
    ["codex", ""],
    ["claude", "\u001b]0;Claude\u0007Loading…\n"],
    ["codex", "› \nSelect a model\n  1. gpt-6.1-sol\n"],
    ["codex", "› \nA sentence quoting ? for shortcuts · more prose\n"],
    ["claude", "❯ operator draft\n? for shortcuts\n"],
    ["cursor", "→ /\n/run-everything Toggle Run Everything (currently enabled)\n"],
    ["codex", "› \n\u001b[2JLoading a replacement screen\n"],
    ["claude", "❯ \nDo you trust the contents of this project?\nEnter to confirm\n"],
    ["future-provider", "│ > │\n"],
  ])("keeps %s unknown screens, drafts, menus and modals unready", (provider, frame) => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    replay.appendBytes(Buffer.from(frame!));
    expect(adapter.composer(provider!, replay).inputReady).toBe(false);
  });

  it("keeps severed-tail provenance attached to the replay that produced it", () => {
    const adapter = new WorkerTurnObservationAdapter();
    const fatalText = "API Error: 401 authentication_error";
    const oversized = adapter.createReplay(128 * 1024);
    oversized.appendBytes(Buffer.from(`${"continuation ".repeat(400)}${fatalText}`));
    const severedTail = oversized.strippedTail(fatalText.length);
    expect(severedTail).toEqual({ text: fatalText, truncated: true });

    // Another session can be observed before this verdict is requested. Its tail must not replace
    // the truncation fact carried by the first replay and turn a severed fragment into a fatal line.
    const other = adapter.createReplay(128 * 1024);
    other.appendBytes(Buffer.from("healthy provider output\n"));
    other.strippedTail(4_000);

    expect(adapter.fatalTermination(severedTail, "2026-08-20T10:00:00.000Z"))
      .toBeUndefined();
  });

  it("reads Codex's positioned startup composer, not concatenated output or a loading frame", () => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    replay.appendBytes(Buffer.from("\u001b[?2026h\u001b[1;1H\u001b[J\u001b[3;6Hloading\u001b[6;1H› Ask Codex to do anything\u001b[?2026l"));
    expect(adapter.composer("codex", replay).inputReady).toBe(false);
    // Captured Codex 0.162.0 shape: rows are addressed rather than separated with LF. An idle
    // title alone, a half-painted synchronized frame, and the startup composer are not readiness.
    replay.appendBytes(Buffer.from("\u001b]0;workspace\u0007\u001b[?2026h\u001b[1;1H\u001b[J\u001b[11;1H/review - review any changes and find issues\u001b[14;1H› Ask Codex to do anything\u001b[16;1HGPT-6.1-Sol high · /tmp/workspace · ← f…"));
    expect(adapter.composer("codex", replay).inputReady).toBe(false);
    for (const byte of Buffer.from("\u001b[14;3H\u001b[?25h\u001b[?2026l")) replay.appendBytes(Buffer.from([byte]));
    expect(adapter.composer("codex", replay)).toMatchObject({ inputReady: true, occupied: false });
    // Replacing the screen with a picker erases readiness even without a CSI 2J.
    replay.appendBytes(Buffer.from("\u001b[1;1H\u001b[JSelect a model\u001b[3;1H❯ gpt-6.1-sol"));
    expect(adapter.composer("codex", replay).inputReady).toBe(false);
  });

  it("does not mistake a partial Claude trust selection for an empty composer", () => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    replay.appendBytes(Buffer.from("Quick safety check: Is this a project you created or one you trust?\n❯ "));
    expect(adapter.composer("claude", replay)).toMatchObject({ inputReady: false, modalOpen: true });
    replay.appendBytes(Buffer.from("No, exit\nYes, I trust this folder\nEnter to confirm · Esc to cancel\n"));
    expect(adapter.composer("claude", replay)).toMatchObject({ inputReady: false, modalOpen: true });
  });

  it("recognizes Claude's real cursor-positioned trust wording as a modal", () => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    replay.appendBytes(Buffer.from("Quick\u001b[8Gsafety\u001b[15Gcheck:\u001b[22GIs\u001b[25Gthis\u001b[30Ga\u001b[32Gproject\u001b[40Gyou\u001b[44Gcreated\u001b[52Gor\u001b[55Gone\u001b[59Gyou\u001b[63Gtrust?\n❯\u001b[3GNo,\u001b[7Gexit\nYes,\u001b[6GI\u001b[8Gtrust\u001b[14Gthis\u001b[19Gfolder\nEnter\u001b[7Gto\u001b[10Gconfirm\n"));
    expect(adapter.activity("claude", replay)).toBe("needs-input");
    expect(adapter.composer("claude", replay)).toMatchObject({ inputReady: false, modalOpen: true });
  });

  it("fails closed after unsupported screen edits until a full redraw, and resets per process", () => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    replay.appendBytes(Buffer.from("› \n? for shortcuts\n\u001b[1@"));
    expect(adapter.composer("codex", replay).inputReady).toBe(false);
    replay.appendBytes(Buffer.from("\u001b[1;1H\u001b[J› \n? for shortcuts\n"));
    expect(adapter.composer("codex", replay).inputReady).toBe(true);
    replay.reset("");
    expect(adapter.composer("codex", replay).inputReady).toBe(false);
  });

  it("preserves the occupied-composer hold when startup screen projection is unsupported", () => {
    const adapter = new WorkerTurnObservationAdapter();
    const replay = adapter.createReplay(128 * 1024);
    replay.appendBytes(Buffer.from("\u001b[1@│ > operator's unsent draft │\n? for shortcuts\n"));
    expect(adapter.composer("claude", replay)).toMatchObject({
      inputReady: false, occupied: true, content: "operator's unsent draft",
    });
  });
});
