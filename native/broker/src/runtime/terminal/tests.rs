use super::*;
use crate::jsjson;
use serde_json::{Value, json};
use std::hint::black_box;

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
