use bytes::BytesMut;
use cyberdeck_broker::protocol::{
    JsonlDecoder, MAX_FRAME_BYTES, RpcError, ServerFrame, encode_frame,
};
use serde::Deserialize;
use serde_json::json;
use tokio_util::codec::Decoder;

#[derive(Deserialize)]
struct Golden {
    line: String,
    expected: String,
}

// Each expected byte string is encodeFrame(new JsonlDecoder(ClientFrameSchema)
// .push(Buffer.from(line + "\n"))[0]) from Node 24, starting with tests/protocol/jsonl.test.ts.
#[test]
fn typescript_golden_lines_even_split_inside_utf8() {
    let goldens: Vec<Golden> =
        serde_json::from_str(include_str!("fixtures/client-frames.json")).unwrap();
    let mut decoder = JsonlDecoder::default();
    let mut pending = BytesMut::new();
    let mut differences = Vec::new();
    for Golden { line, expected } in goldens {
        for byte in line.as_bytes() {
            pending.extend_from_slice(&[*byte]);
            assert!(decoder.decode(&mut pending).unwrap().is_none());
        }
        pending.extend_from_slice(b"\n");
        let bytes = match decoder.decode(&mut pending).unwrap().unwrap() {
            Ok(frame) => encode_frame(&frame).unwrap(),
            Err(error) => encode_frame(&ServerFrame::ProtocolError(error)).unwrap(),
        };
        let actual = String::from_utf8(bytes).unwrap();
        if actual != expected {
            differences.push(format!("{line:?}: expected {expected}  actual {actual}"));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

#[test]
fn ignores_empty_lines_and_incomplete_eof_recovers_after_invalid_lines() {
    let mut decoder = JsonlDecoder::default();
    let mut bytes = BytesMut::from(
        &b"\nnot-json\n\n{\"type\":\"request\",\"id\":2,\"method\":\"a\xffb\",\"params\":{}}\r\n{}"
            [..],
    );
    let first = decoder.decode(&mut bytes).unwrap().unwrap().unwrap_err();
    assert_eq!(first.code, "INVALID_FRAME");
    let second = decoder.decode_eof(&mut bytes).unwrap().unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(second).unwrap()["method"],
        "a\u{fffd}b"
    );
    assert!(decoder.decode_eof(&mut bytes).unwrap().is_none());
    assert!(bytes.is_empty());
}

#[test]
fn limit_is_inclusive_and_discards_the_entire_oversize_line() {
    let mut decoder = JsonlDecoder::default();
    let valid = br#"{"type":"request","id":0,"method":"a","params":null}"#;
    let mut pending = BytesMut::from(&valid[..]);
    pending.resize(MAX_FRAME_BYTES, b' ');
    assert!(decoder.decode(&mut pending).unwrap().is_none());
    pending.extend_from_slice(b"\n");
    assert!(decoder.decode(&mut pending).unwrap().unwrap().is_ok());
    assert!(pending.capacity() <= 64 * 1024);
    pending.resize(MAX_FRAME_BYTES + 1, b' ');
    assert!(decoder.decode(&mut pending).unwrap().is_none());
    assert!(pending.is_empty());
    assert!(pending.capacity() <= 64 * 1024);
    for _ in 0..2 {
        pending.extend_from_slice(valid);
        pending.extend_from_slice(b"\n");
    }
    let error = decoder.decode(&mut pending).unwrap().unwrap().unwrap_err();
    assert_eq!(error.code, "INVALID_FRAME");
    assert!(decoder.decode(&mut pending).unwrap().unwrap().is_ok());
    assert!(pending.is_empty());

    pending.resize(MAX_FRAME_BYTES + 1, b' ');
    pending.extend_from_slice(b"\n");
    pending.extend_from_slice(valid);
    pending.extend_from_slice(b"\n");
    assert!(decoder.decode(&mut pending).unwrap().unwrap().is_err());
    assert!(pending.capacity() <= 64 * 1024);
    assert!(decoder.decode(&mut pending).unwrap().unwrap().is_ok());
}

#[test]
fn server_frames_keep_typescript_field_order_and_spelling() {
    let session_id = "a001f009-b250-497d-8891-37079cf2d65a";
    let cases = [
        (
            ServerFrame::FleetInvalidated,
            json!({"type":"fleet-invalidated"}),
        ),
        (
            ServerFrame::Response {
                id: 8,
                outcome: Ok(json!(null)),
            },
            json!({"type":"response","id":8,"ok":true,"result":null}),
        ),
        (
            ServerFrame::Response {
                id: 9,
                outcome: Err(RpcError::new(
                    "METHOD_NOT_FOUND",
                    "Unknown method constructor",
                )),
            },
            json!({"type":"response","id":9,"ok":false,"error":{"code":"METHOD_NOT_FOUND","message":"Unknown method constructor"}}),
        ),
        (
            ServerFrame::Output {
                session_id: session_id.into(),
                data: "aGVsbG8=".into(),
            },
            json!({"type":"output","sessionId":session_id,"data":"aGVsbG8="}),
        ),
        (
            ServerFrame::SessionEnded {
                session_id: session_id.into(),
                exit_code: -1,
            },
            json!({"type":"session-ended","sessionId":session_id,"exitCode":-1}),
        ),
        (
            ServerFrame::SessionFailed {
                session_id: session_id.into(),
                code: "OFFLINE".into(),
                message: "Failed".into(),
            },
            json!({"type":"session-failed","sessionId":session_id,"code":"OFFLINE","message":"Failed"}),
        ),
        (
            ServerFrame::Event {
                event: json!({"id":session_id}),
            },
            json!({"type":"event","event":{"id":session_id}}),
        ),
        (
            ServerFrame::LocalWorkerTelemetry {
                snapshot: json!({"version":1}),
            },
            json!({"type":"local-worker-telemetry","snapshot":{"version":1}}),
        ),
    ];
    for (frame, expected) in cases {
        assert_eq!(
            encode_frame(&frame).unwrap(),
            format!("{expected}\n").as_bytes()
        );
    }
}
