#[path = "candidate.rs"]
mod sse;

use sse::{ServerSentEvent, SseDecoder};

fn event(name: Option<&str>, data: &str) -> ServerSentEvent {
    ServerSentEvent {
        event: name.map(str::to_owned),
        data: data.to_owned(),
    }
}

#[test]
fn complete_cr_event_is_available_before_finish() {
    let mut decoder = SseDecoder::new();
    let mut out = Vec::new();
    decoder.push(b"event: item\rdata: x\r", &mut out);
    assert!(out.is_empty());
    decoder.push(b"\r", &mut out);
    assert_eq!(out, [event(Some("item"), "x")]);
    decoder.finish(&mut out);
    assert_eq!(out, [event(Some("item"), "x")]);
}

#[test]
fn split_crlf_does_not_dispatch_or_add_a_line() {
    let mut decoder = SseDecoder::new();
    let mut out = Vec::new();
    decoder.push(b"event: delta\r", &mut out);
    decoder.push(b"", &mut out);
    decoder.push(b"\ndata: left\r", &mut out);
    decoder.push(b"\ndata: right\n", &mut out);
    assert!(out.is_empty());
    decoder.push(b"\r", &mut out);
    assert_eq!(out, [event(Some("delta"), "left\nright")]);
    decoder.push(b"\ndata: next\n\n", &mut out);
    assert_eq!(
        out,
        [event(Some("delta"), "left\nright"), event(None, "next")]
    );
}

#[test]
fn finish_preserves_tail_without_a_blank_line() {
    for (wire, expected) in [
        ("data: tail\r", "tail"),
        ("data: tail", "tail"),
        ("data: \r", ""),
    ] {
        let mut decoder = SseDecoder::new();
        let mut out = Vec::new();
        decoder.push(wire.as_bytes(), &mut out);
        assert!(out.is_empty());
        decoder.finish(&mut out);
        assert_eq!(out, [event(None, expected)]);
        decoder.finish(&mut out);
        assert_eq!(out, [event(None, expected)]);
    }
}

#[test]
fn initial_bom_and_multibyte_data_at_every_boundary() {
    let wire = "\u{feff}data: 🐈\r\n\r\ndata: é\n\n".as_bytes();
    let expected = [event(None, "🐈"), event(None, "é")];
    for i in 0..=wire.len() {
        for j in i..=wire.len() {
            let mut decoder = SseDecoder::new();
            let mut out = Vec::new();
            for chunk in [&wire[..i], &wire[i..j], &wire[j..]] {
                decoder.push(chunk, &mut out);
            }
            assert_eq!(out, expected, "split at {i}, {j}");
        }
    }
}

#[test]
fn suppress_exactly_one_bom_and_only_at_stream_start() {
    for (wire, expected) in [
        ("\u{feff}\u{feff}data: ignored\ndata: kept\n\n", "kept"),
        ("\n\u{feff}data: ignored\ndata: kept\n\n", "kept"),
        ("data: \u{feff}content\n\n", "\u{feff}content"),
        ("\u{feff}data: at eof", "at eof"),
    ] {
        let mut decoder = SseDecoder::new();
        let mut out = Vec::new();
        for byte in wire.as_bytes() {
            decoder.push(core::slice::from_ref(byte), &mut out);
        }
        decoder.finish(&mut out);
        assert_eq!(out, [event(None, expected)]);
    }
}

#[test]
fn long_fragmented_line_and_large_batch_stay_intact() {
    let mut decoder = SseDecoder::new();
    let mut out = Vec::new();
    decoder.push(b"data: ", &mut out);
    for _ in 0..(256 * 1024) {
        decoder.push(b"a", &mut out);
    }
    assert!(out.is_empty());
    decoder.push(b"\n\n", &mut out);
    assert_eq!(out, [event(None, &"a".repeat(256 * 1024))]);
    decoder.push(b"data: b\n\n".repeat(4096).as_slice(), &mut out);
    assert_eq!(out.len(), 4097);
    assert!(out[1..].iter().all(|decoded| decoded == &event(None, "b")));
}

#[test]
fn one_push_with_many_short_events_stays_linear() {
    let mut decoder = SseDecoder::new();
    let mut out = Vec::new();
    let batch = b"event: item\ndata: b\n\n".repeat(750_000);
    decoder.push(&batch, &mut out);
    decoder.finish(&mut out);
    let expected = event(Some("item"), "b");
    assert_eq!(out.len(), 750_000);
    assert!(out.iter().all(|decoded| decoded == &expected));
}
