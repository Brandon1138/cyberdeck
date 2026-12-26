use super::*;
use crate::jsjson;
use serde_json::{Value, json};
use std::hint::black_box;

#[test]
fn antigravity_resumes_with_a_line_erase_only_over_known_empty_primary() {
    let reset = "\x1b[?1049h\x1b[H\x1b[2JSign in\r\nWait\x1b[?1049l";
    let paint =
        "\r\x1b[9A\x1b[K\r\nLoaded\r\n\x1b[J> \r\n? for shortcuts auto · Gemini Neon · high";
    for (prefix, extra, ready) in [
        ("", "", true),
        ("draft\r", "", false),
        ("", "\x1b[1@", false),
        ("", "\x1b[?1049l", false),
    ] {
        let mut digest = ReplayDigest::new(65536);
        for byte in format!("{prefix}{reset}{extra}{paint}").bytes() {
            digest.append_bytes(&[byte]);
        }
        let p = "antigravity";
        assert_eq!(
            digest.composer(p, digest.activity(p)).input_ready,
            Some(ready)
        );
    }
}

#[test]
fn codex_prompt_is_ready_under_an_id_or_display_name_footer() {
    let read = |footer: &str| {
        let frame = format!(
            "\x1b]0;x\x07\x1b[2J\x1b[H› \x1b[2mAsk Codex to do anything\x1b[22m\r\n────────\r\n  {footer}\r\n  ← for agents · ? for shortcuts       ∞ Persistent · ⚠ 2 warnings · f2 to view"
        );
        let mut digest = ReplayDigest::new(65536);
        digest.append(&frame);
        let activity = digest.activity("codex");
        assert_eq!(activity, provider_terminal_activity("codex", &frame));
        (activity, digest.composer("codex", activity).input_ready)
    };
    let ready = (ProviderTerminalActivity::AwaitingInput, Some(true));
    for footer in [
        "gpt-5.6-sol high · ~/work",
        "o3 low · /work",
        "GPT-6.3 Astra persistent · /Users/x",
        "GPT-6.3 Astra Mini default · /Users/x",
    ] {
        assert_eq!(read(footer), ready, "{footer}");
    }
    for footer in [
        "GPT-6.3 Astra persistent",
        "GPT-6.3 Astra persistent /Users/x · y",
        "GPT-6.3 Astra (new) persistent · /Users/x",
        "GPT-6.3 is the best model at high · /Users/x",
        "Astra persistent · /Users/x",
    ] {
        assert_ne!(read(footer), ready, "{footer}");
    }
}

#[test]
fn redraw_deletes_shift_cell_positions_and_back_tabs_visit_prior_stops() {
    let mut screen = InputScreen::new();
    screen.append("01234567--ABC");
    let pos = screen.snapshot().unwrap().written_at(10, 11);
    screen.append("\x1b[Z\x1b[P\x1b[0P");
    assert_eq!(screen.text(), "01234567ABC");
    assert_eq!(screen.snapshot().unwrap().written_at(8, 9), pos);
    screen.append("\x1b[Z!\x1b[18G\x1b[2Z?\x1b[99Z\x1b[2P");
    assert_eq!(screen.text(), "234567?BC");
    screen.append("\x1b[1;2P");
    assert!(screen.snapshot().is_none());
}

#[test]
fn antigravity_restores_the_primary_cursor_and_clears_the_input_field() {
    let mut digest = ReplayDigest::new(65536);
    let p = "antigravity";
    for byte in b"\x1b[?2026$p\x1b[?2027$p\x1b[?1049h\x1b[H\x1b[2JSigning in\r\nWait\x1b[?1049l" {
        digest.append_bytes(&[*byte]);
    }
    assert!(digest.current_screen().is_none());
    let prompt = "\x1b[>5u\x1b[?u\x1b[0 q\r\x1b[J>\x20Auto mode: edits & safe commands auto-approved (shift+tab to cycle)\r\n? for shortcuts\x1b[40X\x1b[40Cauto · Gemini Neon · high\r\x1b[1A\x1b[2C\x1b[?25h";
    for part in prompt.as_bytes().chunks(3) {
        digest.append_bytes(part);
    }
    assert_eq!(
        digest.composer(p, digest.activity(p)).input_ready,
        Some(true)
    );
    digest.append("\x1b[?5W\r\x1b[K> \r\n? for shortcuts auto · Gemini Neon · high");
    assert_eq!(
        digest.composer(p, digest.activity(p)).input_ready,
        Some(true)
    );
    digest.append("\x1b[?7W");
    assert_eq!(
        digest.composer(p, digest.activity(p)).input_ready,
        Some(false)
    );
    let mut screen = InputScreen::new();
    screen.append("first\r\nuntouched\x1b[?1049h\x1b[H\x1b[2J\x1b[?1049l\r\x1b[J");
    assert!(
        screen.snapshot().is_none(),
        "ED0 on the second row cannot establish a full clear"
    );
    screen.append("\x1b[H\x1b[2JABCDEF\x1b[2G\x1b[3X");
    assert_eq!(screen.text(), "A   EF");
    assert_eq!(screen.snapshot().unwrap().written_at(1, 4), -1);
    screen.append("Z");
    assert_eq!(screen.text(), "AZ  EF");
}

#[test]
fn grok_only_recognizes_the_current_host_marker_across_split_utf8_frames() {
    use ProviderTerminalActivity::*;
    assert_eq!(
        terminal_fallback_result(
            "1. Allow once    2. Deny\n\x1b[2J\x1b[HGrok Build response\r\n  > result 🧭\r\nGrok> "
        ),
        "> result 🧭"
    );
    let mut digest = ReplayDigest::new(65536);
    for (delta, activity, ready) in [
        ("Grok> ", AwaitingInput, true),
        ("\r\x1b[2KGrok> draft", AwaitingInput, false),
        ("\x1b[2J\x1b[HGrok Build working\r\n", Working, false),
        (
            "Grok Build approval 6102011c-3559-4712-9aa4-68a88c4fd5de\r\n  Review file\r\n1. Allow once    2. Deny\r\nGrok Build permission\r\n",
            NeedsInput,
            false,
        ),
        ("\r\nGrok Build working\r\n", Working, false),
        (
            "\r\n  Done 🧭 quoted Grok Build permission\r\nGrok> ",
            AwaitingInput,
            true,
        ),
        ("\r\nGrok Build stopped. Failure\r\n", Unknown, false),
    ] {
        for b in delta.as_bytes().chunks(1) {
            digest.append_bytes(b);
        }
        let frame = digest.frame_text();
        assert_eq!(digest.activity("grok"), activity, "{frame:?}");
        assert_eq!(frame_input_ready("grok", &frame), ready, "{frame:?}");
        if delta.contains("draft") {
            assert!(frame_composer_state("grok", &frame, false).occupied);
        }
    }
}

#[test]
fn typescript_golden_screens() {
    let mut failures = vec![];
    for (n, line) in include_str!("../../../tests/oracles/rt-spine/terminal.jsonl")
        .lines()
        .enumerate()
    {
        let v = jsjson::parse(line).unwrap();
        let p = v["provider"].as_str().unwrap();
        let replay = v["replay"].as_str().unwrap();
        let mut digest = ReplayDigest::new(v["window"].as_u64().unwrap() as usize);
        for bytes in replay
            .as_bytes()
            .chunks(v["chunk"].as_u64().unwrap() as usize)
        {
            digest.append_bytes(bytes)
        }
        let d = &digest;
        let mut raw = InputScreen::new();
        raw.append(replay);
        let live = d.current_screen();
        let tail = d.stripped_tail(4000);
        let frame = d.frame_text();
        let activity = d.activity(p);
        let mut actual = json!({
            "frame":frame,"tail":tail,"version":d.version(),"activity":activity,"rawActivity":provider_terminal_activity(p,replay),
            "screen":live.map(|s|&s.text),"rawScreen":raw.snapshot().map(|s|&s.text),"cleared":live.map(|s|s.cleared_at),
            "positions":live.map(|s|{
                let mut pos=0;
                s.text.split('\n').map(|line|{let at=pos;pos+=units(line)+1;s.written_at(at,pos-1)}).collect::<Vec<_>>()
            }),
            "cycle":d.codex_work_cycle(),"tokens":d.token_count(),"title":d.last_title(),"titleAt":d.title_position(),
            "waitAt":d.waiting_notification_position(),"braille":d.last_braille_index(),"blocked":d.blocked_prompt_index(p),
            "markers":ACTIVITY_MARKERS.map(|m|[d.last_index_of(m),d.last_raw_index_of(m)]),
            "plain":plain_terminal_text(replay),"stripped":strip_terminal_control(replay),
            "compact":compact_terminal_result(replay,200),"result":compact_frame_result(&frame,200),
            "ready":frame_input_ready(p,d.input_frame_text()),"composer":terminal_composer_state(p,replay,None),
            "current":frame_composer_state(p,live.map_or(&frame,|s|&s.text),activity==ProviderTerminalActivity::NeedsInput),
            "fatal":detect_session_fatal_error_in_tail(&tail),"limit":detect_provider_limit_termination_in_tail(&tail)
        });
        actual.as_object_mut().unwrap().retain(|_, v| !v.is_null());
        let expected = &v["expected"];
        if actual != *expected {
            for key in actual
                .as_object()
                .unwrap()
                .keys()
                .chain(expected.as_object().unwrap().keys())
            {
                if actual[key] != expected[key] {
                    failures.push(format!(
                        "row {} {p} {key} got {:?}, want {:?}",
                        n + 1,
                        actual[key],
                        expected[key]
                    ));
                }
            }
        }
        let encoded = jsjson::to_vec(&actual).unwrap();
        if actual == *expected {
            assert_eq!(
                encoded,
                jsjson::to_vec(expected).unwrap(),
                "ordered JSON row {}",
                n + 1
            );
        }
        let roundtrip: Value = jsjson::parse_slice(&encoded).unwrap();
        assert_eq!(roundtrip, actual);
    }
    failures.dedup();
    assert!(failures.is_empty(), "{}", failures.join("\n"))
}
#[test]
fn carry_bounds_and_reset() {
    let mut d = ReplayDigest::default();
    d.append(&format!(
        "visible\x1b]52;{}\nAPI Error: 401\n",
        "x".repeat(9000)
    ));
    d.append("secret\x1b");
    d.append("\\ok");
    assert_eq!(d.frame_text(), "visibleok");
    assert_eq!(d.stripped_tail(3).text, "eok");
    d.append(&"a".repeat(70000));
    assert_eq!(d.stripped_tail(usize::MAX).text.len(), 32000);
    assert_eq!(d.frame_text().len(), 16000);
    d.reset("");
    assert_eq!(d.version(), 4);
    assert_eq!(d.frame_text(), "");
    d.append_bytes(&[0xe2, 0x80]);
    assert_eq!(d.version(), 4);
    d.append_bytes(&[0xa6]);
    assert_eq!(d.frame_text(), "…");
}
fn thread_seconds() -> f64 {
    let mut stamp = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the OS writes a timespec into the live, aligned local variable.
    let result = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut stamp) };
    assert_eq!(result, 0);
    stamp.tv_sec as f64 + stamp.tv_nsec as f64 / 1e9
}
#[test]
#[ignore = "release ingest micro-benchmark; run explicitly with --ignored --nocapture"]
fn bench_pty_ingest() {
    let chunks: Vec<_> = (0..8000).map(|i| format!(
        "\x1b[2K\r⠋ Working (esc to interrupt) · {} tokens · esc to interrupt\nassistant output line {i} {}\n",
        i*7, "lorem ipsum dolor sit amet ".repeat(4)
    )).collect();
    let mut d = ReplayDigest::default();
    let mut bytes = 0;
    let cpu = thread_seconds();
    let start = std::time::Instant::now();
    for chunk in &chunks {
        bytes += chunk.len();
        d.append_bytes(chunk.as_bytes());
        black_box(d.activity("claude"));
        let tail = d.stripped_tail(TAIL_BYTES);
        black_box(detect_session_fatal_error_in_tail(&tail));
        black_box(detect_provider_limit_termination_in_tail(&tail));
        black_box(frame_composer_state("claude", &d.frame_text(), false));
        black_box((d.token_count(), d.version()));
    }
    let elapsed = start.elapsed().as_secs_f64();
    let cpu = thread_seconds() - cpu;
    assert_eq!(d.token_count(), Some(7999 * 7));
    println!(
        "thread CPU {:.3} us/chunk, {:.3} MB/s",
        cpu * 1e6 / chunks.len() as f64,
        bytes as f64 / cpu / 1e6
    );
    println!(
        "digest {bytes} bytes, {:.3} us/chunk, {:.3} MB/s",
        elapsed * 1e6 / chunks.len() as f64,
        bytes as f64 / elapsed / 1e6
    );
    let mut replay = super::super::PtyReplayBuffer::new(128 * 1024);
    let start = std::time::Instant::now();
    for _ in 0..100 {
        for chunk in &chunks {
            replay.append(black_box(chunk.as_bytes()));
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    assert_eq!(replay.snapshot().len(), 128 * 1024);
    println!("raw replay {:.3} MB/s", 100. * bytes as f64 / elapsed / 1e6);
}
