use super::*;
use crate::tty::{KeyCode, KeyEvent, KeyEventKind, Modifiers};

#[test]
fn csi_u_preserves_base_layout_key_in_single_and_split_reads() {
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    // Cyrillic `Ctrl+с`: primary 1089 ('с'), shifted empty, base layout 99 ('c'), Ctrl (5).
    dec.feed(b"\x1b[1089::99;5u", false, &mut out);
    assert_eq!(out.len(), 1);
    let Event::Key(k) = out[0] else { panic!("expected key event, got {:?}", out[0]) };
    assert_eq!(k.code, KeyCode::Char('с'));
    assert_eq!(k.modifiers, Modifiers::CONTROL);
    assert_eq!(k.kind, KeyEventKind::Press);
    assert_eq!(k.base_layout_key, Some('c'));
    assert!(crate::keys::is_ctrl_c(&k));

    // Same sequence split across two raw reads.
    out.clear();
    dec.feed(b"\x1b[1089:", true, &mut out);
    assert!(out.is_empty());
    dec.feed(b":99;5u", false, &mut out);
    assert_eq!(out.len(), 1);
    let Event::Key(k2) = out[0] else { panic!("expected key event") };
    assert_eq!(k2.base_layout_key, Some('c'));
    assert!(crate::keys::is_ctrl_c(&k2));
}

#[test]
fn bracketed_paste_followed_by_csi_u_in_same_chunk() {
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    dec.feed(b"\x1b[200~hello\x1b[1089::99;5u\x1b[201~\x1b[1089::99;5u", false, &mut out);
    assert_eq!(out.len(), 2);
    assert!(matches!(&out[0], Event::Paste(p) if p == "hello\x1b[1089::99;5u"));
    let Event::Key(k) = out[1] else { panic!("expected trailing key event, got {:?}", out[1]) };
    assert_eq!(k.base_layout_key, Some('c'));
    assert!(crate::keys::is_ctrl_c(&k));
}

#[test]
fn split_esc_before_bracketed_paste_start_decodes_as_paste() {
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    let t0 = std::time::Instant::now();
    dec.feed_at(b"abc\x1b", false, t0, &mut out);
    assert_eq!(out.len(), 3, "trailing lone ESC must wait for follow-up bytes: {out:?}");
    assert!(dec.esc_deadline().is_some());

    dec.feed_at(b"[200~text\x1b[201~", false, t0 + std::time::Duration::from_millis(2), &mut out);
    assert_eq!(out.len(), 4, "expected 3 chars + 1 paste event, got {out:?}");
    assert!(matches!(&out[3], Event::Paste(p) if p == "text"), "expected Paste(\"text\"), got {:?}", out[3]);
    assert!(dec.esc_deadline().is_none());

    // Split right after ESC before CSI-u still preserves base_layout_key, and double ESC does
    // not swallow or corrupt the following bracketed paste.
    out.clear();
    dec.feed_at(b"\x1b", false, t0, &mut out);
    dec.feed_at(b"[1089::99;5u", false, t0 + std::time::Duration::from_millis(1), &mut out);
    assert_eq!(out.len(), 1);
    let Event::Key(k) = out[0] else { panic!("expected key event, got {:?}", out[0]) };
    assert_eq!(k.base_layout_key, Some('c'));

    out.clear();
    dec.feed_at(b"\x1b", false, t0, &mut out);
    dec.feed_at(b"\x1b[200~pasted\x1b[201~", false, t0 + std::time::Duration::from_millis(1), &mut out);
    assert_eq!(out.len(), 2, "expected Esc + Paste, got {out:?}");
    assert!(matches!(out[0], Event::Key(k) if k.code == KeyCode::Escape));
    assert!(matches!(&out[1], Event::Paste(p) if p == "pasted"));
}

#[test]
fn lone_esc_flushes_after_timeout_and_before_late_followup() {
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    let t0 = std::time::Instant::now();

    dec.feed_at(b"\x1b", false, t0, &mut out);
    assert!(out.is_empty());
    assert!(dec.flush_expired_esc(t0 + std::time::Duration::from_millis(5), &mut out).is_none());
    assert!(out.is_empty());
    assert_eq!(dec.flush_expired_esc(t0 + crate::term_input::ESC_TIMEOUT, &mut out), Some(t0));
    assert_eq!(out.len(), 1);
    assert!(matches!(out[0], Event::Key(k) if k.code == KeyCode::Escape));

    // Follow-up arriving after ESC_TIMEOUT flushes via `flush_expired_esc` with the original
    // `ESC` arrival timestamp before decoding the subsequent bytes.
    out.clear();
    let late = t0 + crate::term_input::ESC_TIMEOUT + std::time::Duration::from_millis(1);
    dec.feed_at(b"\x1b", false, t0, &mut out);
    assert_eq!(dec.flush_expired_esc(late, &mut out), Some(t0));
    dec.feed_at(b"[200~text\x1b[201~", false, late, &mut out);
    assert!(matches!(out[0], Event::Key(k) if k.code == KeyCode::Escape));
    assert!(!out.iter().any(|e| matches!(e, Event::Paste(_))), "late follow-up must not form paste: {out:?}");
}

#[test]
fn same_read_esc_before_bracketed_paste_start_decodes_esc_and_paste() {
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    dec.feed_at(b"\x1b\x1b[200~x\x1b[201~", false, std::time::Instant::now(), &mut out);
    assert_eq!(out.len(), 2, "expected Esc + Paste, got {out:?}");
    assert!(matches!(out[0], Event::Key(k) if k.code == KeyCode::Escape));
    assert!(matches!(&out[1], Event::Paste(p) if p == "x"));
}

#[test]
fn expired_esc_after_incomplete_osc_clears_deadline_without_emitting() {
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    let t0 = std::time::Instant::now();
    dec.feed_at(b"a\x1b]11;rgb:0/0/0\x1b", false, t0, &mut out);
    assert_eq!(out.len(), 1);
    assert!(matches!(out[0], Event::Key(k) if k.code == KeyCode::Char('a')));
    assert!(dec.esc_deadline().is_some());

    out.clear();
    let expired = t0 + crate::term_input::ESC_TIMEOUT;
    assert_eq!(dec.flush_expired_esc(expired, &mut out), Some(t0));
    assert!(out.is_empty(), "incomplete OSC trailing ESC must not emit key: {out:?}");
    assert!(dec.esc_deadline().is_none());
}

#[test]
fn repro_243_incomplete_bracketed_paste_recovers_for_normal_input() {
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    let t0 = std::time::Instant::now();
    // Start bracketed paste without closing `\x1b[201~`.
    dec.feed_at(b"\x1b[200~truncated paste", false, t0, &mut out);
    // Much later, user types normal input `'a'`.
    let later = t0 + std::time::Duration::from_secs(5);
    dec.flush_expired_esc(later, &mut out);
    dec.feed_at(b"a", false, later, &mut out);
    assert!(
        out.iter().any(|e| matches!(e, Event::Key(k) if k.code == KeyCode::Char('a'))),
        "decoder stayed stuck in paste mode and swallowed normal key 'a': {out:?}"
    );
}

#[test]
fn multi_chunk_paste_within_idle_timeout_stays_single_paste() {
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    let t0 = std::time::Instant::now();
    let half = LiveDecoder::PASTE_IDLE_TIMEOUT / 2;
    dec.feed_at(b"\x1b[200~chunk1", true, t0, &mut out);
    assert!(out.is_empty());
    assert!(dec.flush_expired_esc(t0 + half, &mut out).is_none());
    dec.feed_at(b"chunk2", true, t0 + half, &mut out);
    assert!(out.is_empty());
    dec.feed_at(b"chunk3\x1b[201~", false, t0 + half * 2, &mut out);
    assert_eq!(out.len(), 1);
    assert!(matches!(&out[0], Event::Paste(p) if p == "chunk1chunk2chunk3"));
    assert!(dec.paste_deadline().is_none());
}

#[test]
fn incomplete_paste_ending_in_partial_escape_recovers_for_keys() {
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    let t0 = std::time::Instant::now();
    dec.feed_at(b"\x1b[200~partial\x1b", false, t0, &mut out);
    let expired = t0 + LiveDecoder::PASTE_IDLE_TIMEOUT;
    dec.feed_at(b"x", false, expired, &mut out);
    assert!(
        out.iter().any(|e| matches!(e, Event::Key(k) if k.code == KeyCode::Char('x'))),
        "expected normal key 'x' after incomplete paste expired: {out:?}"
    );
}

#[test]
fn unterminated_empty_paste_timeout_drops_synthesized_empty_paste_and_resumes_keys() {
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    let t0 = std::time::Instant::now();
    // Start marker alone (no body, no end marker).
    dec.feed_at(b"\x1b[200~", false, t0, &mut out);
    assert!(out.is_empty());
    assert!(dec.paste_deadline().is_some());

    let expired = t0 + LiveDecoder::PASTE_IDLE_TIMEOUT;
    assert_eq!(dec.flush_expired_esc(expired, &mut out), None);
    assert!(out.is_empty(), "timeout on unterminated empty paste must not synthesize Event::Paste(\"\"): {out:?}");
    assert!(dec.paste_deadline().is_none());

    dec.feed_at(b"z", false, expired, &mut out);
    assert!(
        out.iter().any(|e| matches!(e, Event::Key(k) if k.code == KeyCode::Char('z'))),
        "normal keys must decode immediately after empty-paste timeout: {out:?}"
    );
}

#[test]
fn genuine_empty_bracketed_paste_still_emits_empty_paste() {
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    let t0 = std::time::Instant::now();
    dec.feed_at(b"\x1b[200~\x1b[201~", false, t0, &mut out);
    assert_eq!(out.len(), 1, "expected single empty paste event: {out:?}");
    assert!(matches!(&out[0], Event::Paste(p) if p.is_empty()));
    assert!(dec.paste_deadline().is_none());
}

#[test]
fn repro_242_xterm_modified_keys_in_live_decoder() {
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    // xterm modifyOtherKeys: Shift+Tab (`CSI 27 ; 2 ; 9 ~`) and Ctrl+Enter (`CSI 27 ; 5 ; 13 ~`)
    dec.feed(b"\x1b[27;2;9~\x1b[27;5;13~", false, &mut out);
    assert_eq!(out.len(), 2, "expected 2 key events for xterm Shift+Tab and Ctrl+Enter, got {out:?}");
    assert!(
        matches!(out[0], Event::Key(k) if (k.code == KeyCode::BackTab || (k.code == KeyCode::Tab && k.modifiers.contains(Modifiers::SHIFT)))),
        "expected Shift+Tab, got {:?}",
        out[0]
    );
    assert!(
        matches!(out[1], Event::Key(k) if k.code == KeyCode::Enter && k.modifiers.contains(Modifiers::CONTROL)),
        "expected Ctrl+Enter, got {:?}",
        out[1]
    );

    // Split across raw reads (right after ESC and mid-parameter).
    out.clear();
    let t0 = std::time::Instant::now();
    dec.feed_at(b"a\x1b", false, t0, &mut out);
    assert_eq!(out.len(), 1);
    assert!(matches!(out[0], Event::Key(k) if k.code == KeyCode::Char('a')));
    dec.feed_at(b"[27;2;", true, t0 + std::time::Duration::from_millis(1), &mut out);
    assert_eq!(out.len(), 1);
    dec.feed_at(b"13~b", false, t0 + std::time::Duration::from_millis(2), &mut out);
    assert_eq!(out.len(), 3, "expected a + Shift+Enter + b, got {out:?}");
    assert!(
        matches!(out[1], Event::Key(k) if k.code == KeyCode::Enter && k.modifiers == Modifiers::SHIFT),
        "expected split Shift+Enter, got {:?}",
        out[1]
    );
    assert!(matches!(out[2], Event::Key(k) if k.code == KeyCode::Char('b')));
}

#[test]
fn legacy_esc_prefixed_arrows_decode_as_alt_arrows() {
    let t0 = std::time::Instant::now();
    for (seq, expected) in [
        (b"\x1b\x1b[A".as_slice(), KeyCode::Up),
        (b"\x1b\x1b[B".as_slice(), KeyCode::Down),
        (b"\x1b\x1b[C".as_slice(), KeyCode::Right),
        (b"\x1b\x1b[D".as_slice(), KeyCode::Left),
        (b"\x1b\x1bOA".as_slice(), KeyCode::Up),
        (b"\x1b\x1bOB".as_slice(), KeyCode::Down),
        (b"\x1b\x1bOC".as_slice(), KeyCode::Right),
        (b"\x1b\x1bOD".as_slice(), KeyCode::Left),
    ] {
        let mut dec = LiveDecoder::default();
        let mut out = Vec::new();
        dec.feed_at(seq, false, t0, &mut out);
        assert_eq!(out, vec![Event::Key(KeyEvent::new(expected, Modifiers::ALT))], "single chunk {seq:?}");
    }

    // Split across reads within the join window (`\x1b` + `\x1b[D` and `\x1b\x1b` + `[D`).
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    dec.feed_at(b"\x1b", false, t0, &mut out);
    dec.feed_at(b"\x1b[D", false, t0 + std::time::Duration::from_millis(2), &mut out);
    assert_eq!(out, vec![Event::Key(KeyEvent::new(KeyCode::Left, Modifiers::ALT))]);

    out.clear();
    dec.feed_at(b"\x1b\x1b", false, t0, &mut out);
    dec.feed_at(b"[C", false, t0 + std::time::Duration::from_millis(2), &mut out);
    assert_eq!(out, vec![Event::Key(KeyEvent::new(KeyCode::Right, Modifiers::ALT))]);
}

#[test]
fn intentional_escape_followed_by_later_arrow_stays_separate() {
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    let t0 = std::time::Instant::now();
    dec.feed_at(b"\x1b", false, t0, &mut out);
    let expired = t0 + crate::term_input::ESC_TIMEOUT;
    assert_eq!(dec.flush_expired_esc(expired, &mut out), Some(t0));
    dec.feed_at(b"\x1b[D", false, expired + std::time::Duration::from_millis(1), &mut out);
    assert_eq!(
        out,
        vec![
            Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Left, Modifiers::NONE)),
        ]
    );
}

#[test]
fn delayed_csi_fragment_after_10ms_still_decodes_as_key() {
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    let t0 = std::time::Instant::now();
    dec.feed_at(b"\x1b", false, t0, &mut out);
    let delayed = t0 + std::time::Duration::from_millis(20);
    assert!(dec.flush_expired_esc(delayed, &mut out).is_none());
    dec.feed_at(b"[5~", false, delayed, &mut out);
    assert_eq!(out, vec![Event::Key(KeyEvent::new(KeyCode::PageUp, Modifiers::NONE))]);

    // Delayed SGR mouse suffix after 20ms also decodes as Mouse without leaking characters.
    out.clear();
    dec.feed_at(b"\x1b", false, t0, &mut out);
    assert!(dec.flush_expired_esc(delayed, &mut out).is_none());
    dec.feed_at(b"[<35;20;5m", false, delayed, &mut out);
    assert_eq!(out.len(), 1);
    assert!(matches!(out[0], Event::Mouse(_)), "expected Mouse event, got {out:?}");
}

#[test]
fn seeded_incomplete_replies_complete_without_leaking_text_and_recover_on_timeout() {
    let t0 = std::time::Instant::now();

    // 1) Seeded partial XTVERSION DCS completes cleanly and preserves following text.
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    dec.seed_handoff(b"\x1bP>|Wez", t0, &mut out);
    assert!(out.is_empty());
    dec.feed_at(b"Term 2024\x1b\\hello", false, t0 + std::time::Duration::from_millis(10), &mut out);
    let chars: String = out
        .iter()
        .filter_map(|e| match e {
            Event::Key(KeyEvent { code: KeyCode::Char(c), .. }) => Some(*c),
            _ => None,
        })
        .collect();
    assert_eq!(chars, "hello");

    // 2) Seeded partial CSI DA1 / cell-size reply keeps reply out of user text.
    let mut dec_csi = LiveDecoder::default();
    let mut out_csi = Vec::new();
    dec_csi.seed_handoff(b"\x1b[?62;", t0, &mut out_csi);
    assert!(out_csi.is_empty());
    dec_csi.feed_at(b"22chello", false, t0 + std::time::Duration::from_millis(10), &mut out_csi);
    assert!(out_csi[0].is_escape(), "expected completed CSI DA1 reply: {out_csi:?}");
    let text_csi: String = out_csi[1..]
        .iter()
        .filter_map(|e| match e {
            Event::Key(KeyEvent { code: KeyCode::Char(c), .. }) => Some(*c),
            _ => None,
        })
        .collect();
    assert_eq!(text_csi, "hello");

    let mut dec_cell = LiveDecoder::default();
    let mut out_cell = Vec::new();
    dec_cell.seed_handoff(b"\x1b[6;20;", t0, &mut out_cell);
    dec_cell.feed_at(b"10thello", false, t0 + std::time::Duration::from_millis(10), &mut out_cell);
    let text_cell: String = out_cell
        .iter()
        .filter_map(|e| match e {
            Event::Key(KeyEvent { code: KeyCode::Char(c), .. }) => Some(*c),
            _ => None,
        })
        .collect();
    assert_eq!(text_cell, "hello");

    // 3) Unterminated seeded DCS recovers after CONTROL_REPLY_TIMEOUT so later input is not trapped.
    let mut dec_timeout = LiveDecoder::default();
    let mut out_timeout = Vec::new();
    dec_timeout.seed_handoff(b"\x1bP>|Wez", t0, &mut out_timeout);
    assert!(dec_timeout.control_deadline().is_some());
    let later = t0 + CONTROL_REPLY_TIMEOUT;
    dec_timeout.flush_expired_esc(later, &mut out_timeout);
    assert!(dec_timeout.control_deadline().is_none());
    dec_timeout.feed_at(b"hi", false, later, &mut out_timeout);
    assert_eq!(
        out_timeout,
        vec![
            Event::Key(KeyEvent::new(KeyCode::Char('h'), Modifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('i'), Modifiers::NONE)),
        ]
    );
}

#[test]
fn overlong_control_reply_stays_discarding_until_st_or_timeout_without_leaking_keys() {
    let t0 = std::time::Instant::now();

    // 1) >1024-byte DCS across multiple chunks stays discarded until ST `\x1b\\`.
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    let mut body = b"\x1bP>|".to_vec();
    body.resize(MAX_CONTROL_LEN + 200, b'x');
    body.extend_from_slice(b"\x07tail");
    dec.feed_at(&body[..600], true, t0, &mut out);
    dec.feed_at(&body[600..], false, t0 + std::time::Duration::from_millis(5), &mut out);
    assert!(out.is_empty(), "oversized DCS must not leak remainder bytes before ST: {out:?}");
    dec.feed_at(b"more\x1b\\ok", false, t0 + std::time::Duration::from_millis(10), &mut out);
    assert_eq!(
        out,
        vec![
            Event::Key(KeyEvent::new(KeyCode::Char('o'), Modifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('k'), Modifiers::NONE)),
        ]
    );

    // 2) >1024-byte OSC terminated by BEL (`0x07`) drops cleanly and resumes input.
    let mut dec_osc = LiveDecoder::default();
    let mut out_osc = Vec::new();
    let mut osc = b"\x1b]52;c;".to_vec();
    osc.resize(MAX_CONTROL_LEN + 100, b'A');
    osc.push(0x07);
    osc.extend_from_slice(b"hi");
    dec_osc.feed_at(&osc, false, t0, &mut out_osc);
    assert_eq!(
        out_osc,
        vec![
            Event::Key(KeyEvent::new(KeyCode::Char('h'), Modifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('i'), Modifiers::NONE)),
        ]
    );

    // 3) >1024-byte probe tail seeded through `strip_replies_with_tail` discards remainder.
    let mut probe = b"\x1b[?62;22c\x1bP>|".to_vec();
    probe.resize(probe.len() + MAX_CONTROL_LEN + 50, b'z');
    let (typed, tail) = crate::term_input::strip_replies_with_tail(&probe);
    assert!(typed.is_empty());
    let mut dec_seed = LiveDecoder::default();
    let mut out_seed = Vec::new();
    dec_seed.seed_handoff(&tail, t0, &mut out_seed);
    assert!(out_seed.is_empty());
    dec_seed.feed_at(b"rest\x1b\\go", false, t0 + std::time::Duration::from_millis(5), &mut out_seed);
    assert_eq!(
        out_seed,
        vec![
            Event::Key(KeyEvent::new(KeyCode::Char('g'), Modifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('o'), Modifiers::NONE)),
        ]
    );

    // 4) CAN (`0x18`) aborts an overflowed control string immediately.
    let mut dec_can = LiveDecoder::default();
    let mut out_can = Vec::new();
    dec_can.feed_at(&osc[..MAX_CONTROL_LEN + 10], true, t0, &mut out_can);
    assert!(out_can.is_empty());
    dec_can.feed_at(b"\x18ab", false, t0 + std::time::Duration::from_millis(5), &mut out_can);
    assert_eq!(
        out_can,
        vec![
            Event::Key(KeyEvent::new(KeyCode::Char('a'), Modifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('b'), Modifiers::NONE)),
        ]
    );

    // 5) ESC + non-`\` while overflowed stays in discard mode until ST (`\x1b\\`).
    let mut dec_esc = LiveDecoder::default();
    let mut out_esc = Vec::new();
    let mut overlong_osc = b"\x1b]0;".to_vec();
    overlong_osc.resize(MAX_CONTROL_LEN + 20, b'A');
    overlong_osc.extend_from_slice(b"\x1bXleaked\x1b\\done");
    dec_esc.feed_at(&overlong_osc, false, t0, &mut out_esc);
    assert_eq!(
        out_esc,
        vec![
            Event::Key(KeyEvent::new(KeyCode::Char('d'), Modifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('o'), Modifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('n'), Modifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('e'), Modifiers::NONE)),
        ]
    );

    // 6) Cross-handoff SUB (`0x1a`) after seeded partial reply cancels cleanly and preserves keys.
    let (typed_cancel, tail_cancel) =
        crate::term_input::strip_replies_with_tail(b"\x1bP>|old\x18hi\x1b[?62;22c\x1bP>|Wez");
    assert_eq!(typed_cancel, b"hi");
    let mut dec_handoff_cancel = LiveDecoder::default();
    let mut out_handoff_cancel = Vec::new();
    dec_handoff_cancel.seed_handoff(&tail_cancel, t0, &mut out_handoff_cancel);
    assert!(out_handoff_cancel.is_empty());
    dec_handoff_cancel.feed_at(b"Term\x1a!", false, t0 + std::time::Duration::from_millis(5), &mut out_handoff_cancel);
    assert_eq!(out_handoff_cancel, vec![Event::Key(KeyEvent::new(KeyCode::Char('!'), Modifiers::NONE))]);
}

#[test]
fn flush_expired_esc_returns_timestamp_for_bare_control_prefix_and_clears_stale_trailing_esc() {
    let t0 = std::time::Instant::now();

    // 1) Bare `ESC ]` returns `Some(t0)` with `Alt+]` on CONTROL_REPLY_TIMEOUT.
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    dec.feed_at(b"\x1b]", false, t0, &mut out);
    assert!(out.is_empty());
    assert_eq!(dec.flush_expired_esc(t0 + CONTROL_REPLY_TIMEOUT, &mut out), Some(t0));
    assert_eq!(out, vec![Event::Key(KeyEvent::new(KeyCode::Char(']'), Modifiers::ALT))]);

    // 2) Expired trailing ESC inside an OSC body does NOT allow a late `\` to match ST.
    let mut dec_esc = LiveDecoder::default();
    let mut out_esc = Vec::new();
    dec_esc.feed_at(b"\x1b]11;rgb:0/0/0\x1b", false, t0, &mut out_esc);
    let esc_expired = t0 + crate::term_input::ESC_TIMEOUT;
    assert_eq!(dec_esc.flush_expired_esc(esc_expired, &mut out_esc), Some(t0));
    assert!(out_esc.is_empty());
    dec_esc.feed_at(b"\\late", false, esc_expired + std::time::Duration::from_millis(5), &mut out_esc);
    assert!(out_esc.is_empty(), "late backslash must not close OSC after trailing ESC expired: {out_esc:?}");
    assert!(dec_esc.control_deadline().is_some());

    // 3) Simultaneous trailing_esc + CONTROL_REPLY_TIMEOUT expiry stamps with started_at / drops cleanly.
    let mut dec_both = LiveDecoder::default();
    let mut out_both = Vec::new();
    dec_both.feed_at(b"\x1b]", false, t0, &mut out_both);
    dec_both.feed_at(b"\x1b", false, t0 + std::time::Duration::from_millis(210), &mut out_both);
    assert_eq!(dec_both.flush_expired_esc(t0 + std::time::Duration::from_millis(260), &mut out_both), None);
    assert!(out_both.is_empty());
    assert!(dec_both.next_deadline().is_none());
}

#[test]
fn incomplete_csi_and_double_esc_csi_flush_after_seq_timeout_and_recover() {
    let t0 = std::time::Instant::now();

    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    dec.feed_at(b"\x1b[", false, t0, &mut out);
    assert!(out.is_empty());
    assert!(dec.csi_deadline().is_some());
    assert!(dec.flush_expired_esc(t0 + crate::term_input::ESC_TIMEOUT, &mut out).is_none());
    let expired = t0 + crate::term_input::SEQ_TIMEOUT;
    assert_eq!(dec.flush_expired_esc(expired, &mut out), Some(t0));
    assert_eq!(
        out,
        vec![
            Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('['), Modifiers::NONE)),
        ]
    );
    assert!(dec.next_deadline().is_none());
    out.clear();
    dec.feed_at(b"\x1b[D", false, expired, &mut out);
    assert_eq!(out, vec![Event::Key(KeyEvent::new(KeyCode::Left, Modifiers::NONE))]);

    let mut dec2 = LiveDecoder::default();
    let mut out2 = Vec::new();
    dec2.feed_at(b"\x1b\x1b[", false, t0, &mut out2);
    assert_eq!(dec2.flush_expired_esc(expired, &mut out2), Some(t0));
    assert_eq!(
        out2,
        vec![
            Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('['), Modifiers::NONE)),
        ]
    );
}

#[test]
fn split_multibyte_utf8_across_short_reads_decodes_cleanly() {
    let mut dec = LiveDecoder::default();
    let mut out = Vec::new();
    dec.feed(b"\xf0\x9f", false, &mut out);
    assert!(out.is_empty());
    dec.feed(b"\x98\x80", false, &mut out);
    assert_eq!(out, vec![Event::Key(KeyEvent::new(KeyCode::Char('😀'), Modifiers::NONE))]);

    out.clear();
    dec.feed(b"\xe3\x81", false, &mut out);
    assert!(out.is_empty());
    dec.feed(b"\x82", false, &mut out);
    assert_eq!(out, vec![Event::Key(KeyEvent::new(KeyCode::Char('あ'), Modifiers::NONE))]);
}

#[test]
fn pending_ss3_alt_with_non_arrow_or_esc_does_not_corrupt_following_csi() {
    let mut dec_same = LiveDecoder::default();
    let mut out_same = Vec::new();
    dec_same.feed(b"\x1b\x1bO\x1b[D", false, &mut out_same);
    assert_eq!(
        out_same,
        vec![
            Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('O'), Modifiers::SHIFT)),
            Event::Key(KeyEvent::new(KeyCode::Left, Modifiers::NONE)),
        ]
    );

    let t0 = std::time::Instant::now();
    let mut dec_split = LiveDecoder::default();
    let mut out_split = Vec::new();
    dec_split.feed_at(b"\x1b\x1bO", false, t0, &mut out_split);
    assert!(out_split.is_empty());
    dec_split.feed_at(b"\x1b[D", false, t0 + std::time::Duration::from_millis(2), &mut out_split);
    assert_eq!(out_split, out_same);
}

#[test]
fn incomplete_ss3_prefixes_recover_under_esc_timeout() {
    let t0 = std::time::Instant::now();
    let expired = t0 + crate::term_input::ESC_TIMEOUT;

    // 1) Direct `\x1bO` without trailing byte sets `esc_deadline` and flushes on timeout.
    let mut dec1 = LiveDecoder::default();
    let mut out1 = Vec::new();
    dec1.feed_at(b"\x1bO", false, t0, &mut out1);
    assert!(out1.is_empty(), "bare ESC O must wait within ESC_TIMEOUT: {out1:?}");
    assert!(dec1.esc_deadline().is_some(), "bare ESC O must arm esc_deadline");
    assert_eq!(dec1.flush_expired_esc(expired, &mut out1), Some(t0));
    assert_eq!(
        out1,
        vec![
            Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('O'), Modifiers::SHIFT)),
        ]
    );
    assert!(dec1.next_deadline().is_none());
    // Subsequent normal input must not be swallowed or corrupted.
    out1.clear();
    dec1.feed_at(b"x", false, expired, &mut out1);
    assert_eq!(out1, vec![Event::Key(KeyEvent::new(KeyCode::Char('x'), Modifiers::NONE))]);

    // 2) Split `\x1b` followed by `O` also tracks `esc_deadline` and recovers on timeout.
    let mut dec2 = LiveDecoder::default();
    let mut out2 = Vec::new();
    dec2.feed_at(b"\x1b", false, t0, &mut out2);
    dec2.feed_at(b"O", false, t0 + std::time::Duration::from_millis(2), &mut out2);
    assert!(out2.is_empty(), "split ESC + O must wait within ESC_TIMEOUT: {out2:?}");
    assert!(dec2.esc_deadline().is_some(), "split ESC + O must arm esc_deadline");
    assert!(dec2.flush_expired_esc(expired + std::time::Duration::from_millis(2), &mut out2).is_some());
    assert_eq!(
        out2,
        vec![
            Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('O'), Modifiers::SHIFT)),
        ]
    );
    out2.clear();
    dec2.feed_at(b"y", false, expired + std::time::Duration::from_millis(2), &mut out2);
    assert_eq!(out2, vec![Event::Key(KeyEvent::new(KeyCode::Char('y'), Modifiers::NONE))]);

    // 3) Split `\x1bO` followed by `P` (F1) within timeout still decodes as F1.
    let mut dec3 = LiveDecoder::default();
    let mut out3 = Vec::new();
    dec3.feed_at(b"\x1bO", false, t0, &mut out3);
    dec3.feed_at(b"P", false, t0 + std::time::Duration::from_millis(2), &mut out3);
    assert_eq!(out3, vec![Event::Key(KeyEvent::new(KeyCode::Function(1), Modifiers::NONE))]);

    // 4) Split `\x1bO` followed by non-SS3 `\x1b[D` within timeout flushes Esc+O and decodes Left.
    let mut dec4 = LiveDecoder::default();
    let mut out4 = Vec::new();
    dec4.feed_at(b"\x1bO", false, t0, &mut out4);
    dec4.feed_at(b"\x1b[D", false, t0 + std::time::Duration::from_millis(2), &mut out4);
    assert_eq!(
        out4,
        vec![
            Event::Key(KeyEvent::new(KeyCode::Escape, Modifiers::NONE)),
            Event::Key(KeyEvent::new(KeyCode::Char('O'), Modifiers::SHIFT)),
            Event::Key(KeyEvent::new(KeyCode::Left, Modifiers::NONE)),
        ]
    );
}
