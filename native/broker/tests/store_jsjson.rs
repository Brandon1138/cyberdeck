use bytes::BytesMut;
use cyberdeck_broker::jsjson::*;
use cyberdeck_broker::protocol::{ClientFrame, JsonlDecoder, ServerFrame, encode_frame};
use serde_json::{Value, json};
use tokio_util::codec::Decoder;

#[test]
fn literal_marker_escaped_backslashes_and_surrogates_are_distinct() {
    let source =
        r#"{"\ud83d":"\ud83D\ude80","a":"\uFDD0d800","b":"\\ud800","c":"\ud800\n\udFFF","0":-0.0}"#;
    let value = parse(source).unwrap();
    let expected = "{\"0\":0,\"\\ud83d\":\"🚀\",\"a\":\"\u{fdd0}d800\",\"b\":\"\\\\ud800\",\"c\":\"\\ud800\\n\\udfff\"}";
    assert_eq!(stringify(&value).unwrap(), expected);
    assert_eq!(parse(expected).unwrap(), value);
    assert_eq!(utf16_len(value["a"].as_str().unwrap()), 5);
    assert_eq!(utf16_len(value["c"].as_str().unwrap()), 3);
    assert!(parse(r#""\uD8x0""#).is_err());
    assert!(parse(r#""\ud800" false"#).is_err());
    let original = "a🚀b";
    let high = utf16_slice(original, 1, Some(2));
    let low = utf16_slice(original, -2, Some(-1));
    assert_eq!(
        stringify(&json!([high, low])).unwrap(),
        r#"["\ud83d","\ude80"]"#
    );
    assert_eq!(stringify(&json!(high + &low)).unwrap(), r#""🚀""#);
    assert_eq!(utf16_slice(original, -20, Some(20)), original);
    assert_eq!(utf16_slice(original, -1, Some(0)), "");
}

#[test]
fn frame_uses_js_bytes_and_keeps_raw_params() {
    let raw = r#"{"x":"\ud83d","s":"\ufdd0d800","z":1.0,"3":2.5e-7,"1":1e0}"#;
    let mut pending = BytesMut::from(
        format!(r#"{{"type":"request","id":9,"method":"\udc00","params":{raw}}}"#).as_bytes(),
    );
    pending.extend_from_slice(b"\n");
    let frame = JsonlDecoder::default()
        .decode(&mut pending)
        .unwrap()
        .unwrap()
        .unwrap();
    let ClientFrame::Request(request) = &frame else {
        panic!()
    };
    assert_eq!(request.params.get(), raw);
    let params = parse(request.params.get()).unwrap();
    let encoded = stringify(&params).unwrap();
    assert_eq!(
        encoded,
        "{\"1\":1,\"3\":2.5e-7,\"x\":\"\\ud83d\",\"s\":\"\u{fdd0}d800\",\"z\":1}"
    );
    let outcome = ServerFrame::Response {
        id: 9,
        outcome: Ok(params),
    };
    assert_eq!(
        encode_frame(&outcome).unwrap(),
        format!("{{\"type\":\"response\",\"id\":9,\"ok\":true,\"result\":{encoded}}}\n").as_bytes()
    );
    assert_eq!(
        encode_frame(&frame).unwrap(),
        format!("{{\"type\":\"request\",\"id\":9,\"method\":\"\\udc00\",\"params\":{encoded}}}\n")
            .as_bytes()
    );
}

#[test]
fn stack_growth_covers_parse_clone_emit_discard_and_errors() {
    let array = format!(
        "{}{}{}",
        "[".repeat(8192),
        r#"{"\udfff":1}"#,
        "]".repeat(8192)
    );
    let doc = document(&array).unwrap();
    let copied = clone_value(&doc);
    assert_eq!(stringify(&copied).unwrap(), array);
    discard(copied);
    assert!(document(&format!("[{array},]")).is_err());
    assert!(document(&format!("{array}x")).is_err());
    assert_eq!(
        parse(&format!(r#"{{"a":{array},"a":2}}"#)).unwrap(),
        json!({"a":2})
    );
}

#[test]
fn js_indices_and_iso_observations() {
    for s in ["1", "1.0", "1e0"] {
        assert_eq!(js_number_to_index(&parse(s).unwrap()), Some(1));
    }
    for value in [
        json!(-1),
        json!(1.125),
        json!(9007199254740992_u64),
        json!("1"),
        Value::Null,
    ] {
        assert_eq!(js_number_to_index(&value), None);
    }
    assert_eq!(
        js_number_to_index(&json!(9007199254740991_u64)),
        Some(MAX_SAFE_INTEGER)
    );
    for (date, ms) in [
        ("1970-01-01", 0),
        ("1970-01-01T00:00Z", 0),
        ("1969-12-31T23:59:59.9999Z", -1),
        ("1970-01-01T02:30:01.2+02:30", 1200),
        ("1969-12-31T19:00-0500", 0),
        ("1970-01-01T00:00:00.0123456789Z", 12),
        ("1969-12-31T24:00:00Z", 0),
    ] {
        assert_eq!(date_parse_ms(date), Some(ms), "{date}");
    }
    for date in [
        "bad",
        "2026-99-01",
        "2026-12-15T12:61Z",
        "2026-12-15T12:00:60Z",
        "2026-12-15T12:00+24:00",
    ] {
        assert_eq!(date_parse_ms(date), None);
    }
    let mut roots = ["/é", "/abc-", "/z", "/abc_"];
    roots.sort_by(|a, b| locale_compare(a, b));
    assert_eq!(roots, ["/abc_", "/abc-", "/é", "/z"]);
    assert!(locale_compare("/a", "/A").is_lt());
    assert!(locale_compare("/e", "/é").is_lt());
    assert!(locale_compare("é", "e\u{301}").is_eq());
}

#[test]
fn raw_params_and_ignored_lone_surrogate_key_survive_dispatch_and_reencode_as_js() {
    let line = r#"{"type":"request","id":9,"\udc00":0,"method":"broker.status","params":[1e400,-3e987,"1e400","\ud800",{"\udfff":-0}]}"#;
    let mut pending = BytesMut::from(line.as_bytes());
    pending.extend_from_slice(b"\n");
    let frame = JsonlDecoder::default()
        .decode(&mut pending)
        .unwrap()
        .unwrap()
        .unwrap();
    let ClientFrame::Request(request) = &frame else {
        panic!()
    };
    assert_eq!(
        request.params.get(),
        r#"[1e400,-3e987,"1e400","\ud800",{"\udfff":-0}]"#
    );
    let expected = r#"{"type":"request","id":9,"method":"broker.status","params":[null,null,"1e400","\ud800",{"\udfff":0}]}"#;
    assert_eq!(
        encode_frame(&frame).unwrap(),
        format!("{expected}\n").as_bytes()
    );
}

#[test]
fn plain_utf8_hashes_use_node_replacement_bytes_while_json_preserves_escapes() {
    use cyberdeck_broker::store::transcript_lines::codex_launch_fingerprint;
    use sha2::{Digest, Sha256};
    let text = parse(r#""\ufdd0\ud800x\ude80""#).unwrap();
    let actual = text.as_str().unwrap();
    let expected = "\u{fdd0}�x�";
    assert_eq!(node_utf8(actual), expected);
    assert_eq!(
        codex_launch_fingerprint(actual),
        hex::encode(Sha256::digest(expected))
    );
    assert_eq!(stringify(&text).unwrap(), "\"\u{fdd0}\\ud800x\\ude80\"");
}
