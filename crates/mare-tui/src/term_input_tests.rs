use super::*;
use crate::tty::{KeyCode, Modifiers};

#[test]
fn decode_typed_keys() {
    // "hi", Left, Ctrl+Right, Alt+b, Delete, Ctrl+a, Ctrl+7 (0x1f), Enter
    let ks = decode_keys(b"hi\x1b[D\x1b[1;5C\x1bb\x1b[3~\x01\x1f\r");
    let got: Vec<(KeyCode, Modifiers)> = ks.iter().map(|k| (k.code, k.modifiers)).collect();
    assert_eq!(
        got,
        vec![
            (KeyCode::Char('h'), Modifiers::NONE),
            (KeyCode::Char('i'), Modifiers::NONE),
            (KeyCode::Left, Modifiers::NONE),
            (KeyCode::Right, Modifiers::CONTROL),
            (KeyCode::Char('b'), Modifiers::ALT),
            (KeyCode::Delete, Modifiers::NONE),
            (KeyCode::Char('a'), Modifiers::CONTROL),
            (KeyCode::Char('7'), Modifiers::CONTROL),
            (KeyCode::Enter, Modifiers::NONE),
        ]
    );
}

#[test]
fn probe_replies_are_parsed_and_stripped_from_typed_keys() {
    let buf = b"h\x1b[?2026;2$y\x1b[?2027;0$y\x1bP1+r524742=382F382F38\x1b\\i\x1b[?1u\x1b[12;1R\x1b[D\x1bP>|foot(1.16.2)\x1b\\\x1b[6;20;10t\x1b[?62;4;22c";
    let p = parse_probe(buf);
    assert_eq!(
        p,
        Probe {
            sync: Some(true),
            grapheme: Some(false),
            grapheme_set: Some(false),
            truecolor: Some(true),
            kitty: Some(1),
            cursor_row: Some(12),
            xtversion: Some("foot(1.16.2)".into()),
            da1: vec![62, 4, 22],
            cell_px: Some((10, 20)),
            theme_dark: None,
        }
    );
    // typed `h`, `i` and the Left arrow survive; every reply is gone
    assert_eq!(strip_replies(buf), b"hi\x1b[D");
    assert_eq!(parse_probe(b"\x1b[3;7R\x1b[?62c").kitty, None, "no kitty answer: legacy keys");
    // mode 2027: 1 / 3 = on (clusters measured), 2 = known but off
    let on = parse_probe(b"\x1b[?2027;1$y\x1b[?62c");
    assert_eq!((on.grapheme, on.grapheme_set), (Some(true), Some(true)));
    let off = parse_probe(b"\x1b[?2027;2$y\x1b[?62c");
    assert_eq!((off.grapheme, off.grapheme_set), (Some(true), Some(false)));
}

#[test]
fn decode_events_preserves_bracketed_paste_and_focus_without_splitting_lines() {
    let events = decode_events(b"a\x1b[200~line1\rline2\x1b[201~\x1b[O\x1b[I");
    assert!(
        matches!(
            events.as_slice(),
            [
                crate::tty::Event::Key(k),
                crate::tty::Event::Paste(p),
                crate::tty::Event::FocusOut,
                crate::tty::Event::FocusIn
            ] if k.code == KeyCode::Char('a') && p == "line1\rline2"
        ),
        "unexpected decoded events: {events:?}"
    );
}

#[test]
fn parse_escape_event_extracts_late_probe_replies() {
    let mut parser = termina::Parser::default();
    parser.parse(b"\x1b[?1u\x1b[7;1R\x1b[?2026;1$y\x1b[?2027;1$y\x1b]11;rgb:ffff/ffff/ffff\x1b\\\x1b[?62;4c", false);
    let mut got = EscapeProbe::default();
    while let Some(raw) = parser.pop() {
        let ev = crate::tty::Event::from(raw);
        if let Some(ep) = parse_escape_event(&ev) {
            if ep.rgb.is_some() {
                got.rgb = ep.rgb;
            }
            if ep.probe.kitty.is_some() {
                got.probe.kitty = ep.probe.kitty;
            }
            if ep.probe.cursor_row.is_some() {
                got.probe.cursor_row = ep.probe.cursor_row;
            }
            if ep.probe.sync.is_some() {
                got.probe.sync = ep.probe.sync;
            }
            if ep.probe.grapheme.is_some() {
                got.probe.grapheme = ep.probe.grapheme;
            }
            if ep.probe.grapheme_set.is_some() {
                got.probe.grapheme_set = ep.probe.grapheme_set;
            }
            got.saw_da1 |= ep.saw_da1;
        }
    }
    assert_eq!(got.probe.kitty, Some(1));
    assert_eq!(got.probe.cursor_row, Some(7));
    assert_eq!(got.probe.sync, Some(true));
    assert_eq!((got.probe.grapheme, got.probe.grapheme_set), (Some(true), Some(true)));
    assert_eq!(got.rgb, Some([255, 255, 255]));
    assert!(got.saw_da1);

    let cell_ev = crate::tty::Event::from(termina::Event::Csi(termina::escape::csi::Csi::Window(Box::new(
        termina::escape::csi::Window::ReportCellSizePixelsResponse { width: Some(10), height: Some(20) },
    ))));
    assert_eq!(parse_escape_event(&cell_ev).and_then(|e| e.probe.cell_px), Some((10, 20)));
}

/// Replies to an in-band query say as much as those to the startup probe: the sixel attribute, the
/// terminal's name and true color come in sequences the event parser has no content for.
#[test]
fn live_input_keeps_device_attributes_and_control_string_replies() {
    let mut decoder = crate::live_input::LiveDecoder::default();
    let mut events = Vec::new();
    decoder.feed(b"\x1bP>|foot(1.2", false, &mut events);
    decoder.feed(b"6.0)\x1b\\\x1bP1+r524742\x1b\\\x1b[?62;4c", false, &mut events);
    let replies: Vec<_> = events.iter().filter_map(parse_escape_event).collect();
    assert_eq!(replies.len(), events.len(), "{events:?}");
    assert_eq!(replies[0].probe.xtversion.as_deref(), Some("foot(1.26.0)"));
    assert_eq!(replies[1].probe.truecolor, Some(true));
    assert_eq!((&replies[2].probe.da1, replies[2].saw_da1), (&vec![62, 4], true));
}

#[test]
fn the_probe_is_complete_once_the_da1_fence_arrived() {
    assert!(!probe_complete(b"\x1b]11;rgb:0000/0000/0000\x1b\\\x1b[?1u"));
    assert!(!probe_complete(b"\x1b[?2026;2$y"), "a DECRPM is not the fence");
    assert!(probe_complete(b"\x1b[?2026;2$y\x1b[12;1R\x1b[?62;22c"));
}

#[test]
fn typed_bytes_survive_the_query() {
    let buf = b"go\x1b]11;rgb:0000/0000/0000\x1b\\\r\x1b[?62;22c";
    assert_eq!(strip_replies(buf), b"go\r");
}

#[test]
fn split_escape_sequences_are_joined() {
    use std::time::{Duration, Instant};
    let k = |c| KeyEvent::new(c, Modifiers::NONE);
    let t0 = Instant::now();
    let mut j = EscJoin::default();
    // ESC | [ | A across three reads: one Up key
    assert!(j.push(k(KeyCode::Escape), t0).is_empty());
    assert_eq!(j.deadline(), Some(t0 + EscJoin::ESC_TIMEOUT));
    assert!(j.push(k(KeyCode::Char('[')), t0 + Duration::from_millis(2)).is_empty());
    assert_eq!(j.push(k(KeyCode::Char('A')), t0 + Duration::from_millis(3)), vec![k(KeyCode::Up)]);
    assert_eq!(j.deadline(), None);
    // modified arrows: ESC [ 1 ; 5 C
    j.push(k(KeyCode::Escape), t0);
    let mut out = Vec::new();
    for c in "[1;5C".chars() {
        out.extend(j.push(k(KeyCode::Char(c)), t0 + Duration::from_millis(1)));
    }
    assert_eq!(out, vec![KeyEvent::new(KeyCode::Right, Modifiers::CONTROL)]);
    // ESC then a letter within the window: Alt+letter (legacy encoding)
    j.push(k(KeyCode::Escape), t0);
    assert_eq!(j.push(k(KeyCode::Char('b')), t0), vec![KeyEvent::new(KeyCode::Char('b'), Modifiers::ALT)]);
    // a lone Esc settles at its deadline
    j.push(k(KeyCode::Escape), t0);
    assert_eq!(j.flush(), vec![k(KeyCode::Escape)]);
    // Esc followed by a letter typed later: two keys
    j.push(k(KeyCode::Escape), t0);
    assert_eq!(
        j.push(k(KeyCode::Char('x')), t0 + Duration::from_millis(80)),
        vec![k(KeyCode::Escape), k(KeyCode::Char('x'))]
    );
    // Esc followed by another key kind: Esc first, then that key
    j.push(k(KeyCode::Escape), t0);
    assert_eq!(j.push(k(KeyCode::Enter), t0), vec![k(KeyCode::Escape), k(KeyCode::Enter)]);
    // Esc Esc: the first settles, the second waits
    j.push(k(KeyCode::Escape), t0);
    assert_eq!(j.push(k(KeyCode::Escape), t0), vec![k(KeyCode::Escape)]);
    assert_eq!(j.flush(), vec![k(KeyCode::Escape)]);
    // other keys pass straight through
    assert_eq!(j.push(k(KeyCode::Char('q')), t0), vec![k(KeyCode::Char('q'))]);
}

#[test]
fn osc11_luminance() {
    assert_eq!(parse_osc11("\x1b]11;rgb:1c1c/1c1c/1c1c\x1b\\\x1b[?62;c"), Some([28, 28, 28]));
    assert!(is_dark([28, 28, 28]));
    assert_eq!(parse_osc11("\x1b]11;rgb:ffff/ffff/f0f0\x07"), Some([255, 255, 240]));
    assert!(!is_dark([255, 255, 240]));
    assert_eq!(parse_osc11("\x1b]11;rgb:fa/fa/fa\x07"), Some([250, 250, 250]));
    assert_eq!(parse_osc11("\x1b[?1;2c"), None, "DA1 only: terminal has no OSC 11");
}

#[test]
fn decodes_csi_u_fkeys_and_discards_unrecognized_csi() {
    // SGR mouse report must be dropped, not injected as text.
    assert!(decode_keys(b"\x1b[<0;12;3M").is_empty());
    // Kitty CSI-u with Cyrillic 'с' (1089) + base_layout_key 'c' (99) + Ctrl (5).
    let ks = decode_keys(b"\x1b[1089::99;5u");
    assert_eq!(ks.len(), 1);
    assert_eq!(ks[0].code, KeyCode::Char('с'));
    assert_eq!(ks[0].modifiers, Modifiers::CONTROL);
    assert_eq!(ks[0].base_layout_key, Some('c'));
    assert!(crate::keys::is_ctrl_c(&ks[0]));

    // F1-F12 across SS3 and CSI ~ forms.
    let fkeys: Vec<KeyCode> = decode_keys(b"\x1bOP\x1b[15~\x1b[24;5~").into_iter().map(|e| e.code).collect();
    assert_eq!(fkeys, vec![KeyCode::Function(1), KeyCode::Function(5), KeyCode::Function(12)]);
}

#[test]
fn lone_esc_respects_esc_timeout_before_seq_timeout() {
    use std::time::{Duration, Instant};
    let k = |c| KeyEvent::new(c, Modifiers::NONE);
    let t0 = Instant::now();
    let mut j = EscJoin::default();
    assert!(j.push(k(KeyCode::Escape), t0).is_empty());
    // Between ESC_TIMEOUT (50 ms) and SEQ_TIMEOUT (100 ms): settles as Esc + 'x', not Alt+x.
    let between = EscJoin::ESC_TIMEOUT + Duration::from_millis(10);
    assert!(between < EscJoin::SEQ_TIMEOUT);
    assert_eq!(j.push(k(KeyCode::Char('x')), t0 + between), vec![k(KeyCode::Escape), k(KeyCode::Char('x'))]);
}

#[test]
fn esc_join_preserves_delayed_csi_fragments_within_esc_timeout() {
    use std::time::{Duration, Instant};
    let k = |c| KeyEvent::new(c, Modifiers::NONE);
    let t0 = Instant::now();
    let mut j = EscJoin::default();
    assert!(j.push(k(KeyCode::Escape), t0).is_empty());
    assert!(j.push(k(KeyCode::Char('[')), t0 + Duration::from_millis(20)).is_empty());
    assert!(j.push(k(KeyCode::Char('5')), t0 + Duration::from_millis(40)).is_empty());
    assert_eq!(j.push(k(KeyCode::Char('~')), t0 + Duration::from_millis(60)), vec![k(KeyCode::PageUp)]);
}

#[test]
fn strip_replies_with_tail_carries_incomplete_sequences_within_budget() {
    assert_eq!(strip_replies_with_tail(b"hi\x1b[?62;22c\x1bP>|Wez"), (b"hi".to_vec(), b"\x1bP>|Wez".to_vec()));
    assert_eq!(strip_replies_with_tail(b"\x1b[?62;22c\x1b]11;rgb:1c1c/"), (Vec::new(), b"\x1b]11;rgb:1c1c/".to_vec()));
    assert_eq!(strip_replies_with_tail(b"\x1b[?62;22c\x1b[6;20;"), (Vec::new(), b"\x1b[6;20;".to_vec()));
    assert_eq!(strip_replies_with_tail(b"\x1b[?62;22c\x1b"), (Vec::new(), b"\x1b".to_vec()));
    assert_eq!(strip_replies_with_tail(b"\x1b[?62;22c\x1b\x1b"), (Vec::new(), b"\x1b\x1b".to_vec()));
    assert_eq!(strip_replies_with_tail(b"\x1b[?62;22c\x1b\x1bO"), (Vec::new(), b"\x1b\x1bO".to_vec()));
    assert_eq!(strip_replies_with_tail(b"\x1b[?62;22c\x1b\x1b["), (Vec::new(), b"\x1b\x1b[".to_vec()));
    assert_eq!(strip_replies_with_tail(b"\x1b\x1b[?62;22c"), (b"\x1b".to_vec(), Vec::new()));
    assert_eq!(strip_replies_with_tail(b"\x1b\x1b[?2026;2$y"), (b"\x1b".to_vec(), Vec::new()));
    assert_eq!(strip_replies_with_tail(b"\x1b\x1b[1;5R"), (b"\x1b".to_vec(), Vec::new()));
    assert_eq!(strip_replies_with_tail(b"\x1b\x1b[A"), (b"\x1b\x1b[A".to_vec(), Vec::new()));
    assert_eq!(strip_replies_with_tail(b"\x1bP>|partial\x18typed\x1b[?62;22c"), (b"typed".to_vec(), Vec::new()));
    assert_eq!(strip_replies_with_tail(b"\x1b]11;part\x1aok\x1b[?62;22c"), (b"ok".to_vec(), Vec::new()));
    let mut overlong = b"\x1bP>|".to_vec();
    overlong.resize(MAX_PROBE_HANDOFF_BYTES + 10, b'x');
    let (typed, tail) = strip_replies_with_tail(&overlong);
    assert!(typed.is_empty());
    assert_eq!(tail.len(), MAX_PROBE_HANDOFF_BYTES);
    assert!(tail.starts_with(b"\x1bP>|"));

    overlong.push(b'\x1b');
    let (typed_esc, tail_esc) = strip_replies_with_tail(&overlong);
    assert!(typed_esc.is_empty());
    assert_eq!(tail_esc.len(), MAX_PROBE_HANDOFF_BYTES);
    assert!(tail_esc.ends_with(b"\x1b"));

    let mut overlong_csi = b"\x1b[".to_vec();
    overlong_csi.resize(MAX_PROBE_HANDOFF_BYTES + 10, b'1');
    assert_eq!(strip_replies_with_tail(&overlong_csi), (Vec::new(), Vec::new()));
}

#[test]
fn decode_keys_maps_legacy_esc_prefixed_arrows_to_alt_arrows() {
    assert_eq!(
        decode_keys(b"\x1b\x1b[D\x1b\x1b[C\x1b\x1bOA\x1b\x1bOB"),
        vec![
            KeyEvent::new(KeyCode::Left, Modifiers::ALT),
            KeyEvent::new(KeyCode::Right, Modifiers::ALT),
            KeyEvent::new(KeyCode::Up, Modifiers::ALT),
            KeyEvent::new(KeyCode::Down, Modifiers::ALT),
        ]
    );
}

#[test]
fn esc_join_reassembles_split_osc_dcs_apc_and_cpr_replies_without_leaking_keys() {
    use std::time::{Duration, Instant};
    let k = |c| KeyEvent::new(c, Modifiers::NONE);
    let t0 = Instant::now();
    let mut j = EscJoin::default();
    let run_seq = |j: &mut EscJoin, seq: Vec<(KeyEvent, u64)>| -> (Vec<KeyEvent>, Vec<Vec<u8>>) {
        let mut keys = Vec::new();
        let mut replies = Vec::new();
        for (ev, dt_ms) in seq {
            let out = j.push_with_replies(ev, t0 + Duration::from_millis(dt_ms));
            keys.extend(out.keys);
            replies.extend(out.reply_bytes);
        }
        (keys, replies)
    };

    // 1) Split OSC 11 ending with BEL (termina decodes BEL as Ctrl+G): must become a reply,
    //    never Alt+], never typed text, and never Ctrl+G.
    let mut seq = vec![(k(KeyCode::Escape), 0)];
    for (idx, c) in "]11;rgb:1c1c/1c1c/1c1c".chars().enumerate() {
        seq.push((k(KeyCode::Char(c)), (idx as u64) + 1));
    }
    seq.push((KeyEvent::new(KeyCode::Char('g'), Modifiers::CONTROL), 25));
    let (keys, replies) = run_seq(&mut j, seq);
    assert!(keys.is_empty(), "split OSC 11 leaked keys: {keys:?}");
    assert_eq!(replies, vec![b"\x1b]11;rgb:1c1c/1c1c/1c1c\x07".to_vec()]);
    assert_eq!(parse_osc11(&String::from_utf8_lossy(&replies[0])), Some([28, 28, 28]));

    // 2) Split OSC 11 ending with ST (`ESC` + `\`) and DCS ending with `Alt+\`.
    let mut seq = vec![(k(KeyCode::Escape), 100)];
    for c in "]11;rgb:ffff/ffff/ffff".chars() {
        seq.push((k(KeyCode::Char(c)), 101));
    }
    seq.push((k(KeyCode::Escape), 102));
    seq.push((k(KeyCode::Char('\\')), 103));
    let (keys, replies) = run_seq(&mut j, seq);
    assert!(keys.is_empty(), "split OSC 11 (ST) leaked keys: {keys:?}");
    assert_eq!(replies, vec![b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\".to_vec()]);

    let mut seq = vec![(k(KeyCode::Escape), 200)];
    for c in "P>|foot(1.16.2)".chars() {
        seq.push((k(KeyCode::Char(c)), 201));
    }
    seq.push((KeyEvent::new(KeyCode::Char('\\'), Modifiers::ALT), 202));
    let (keys, replies) = run_seq(&mut j, seq);
    assert!(keys.is_empty(), "split DCS leaked keys: {keys:?}");
    assert_eq!(replies, vec![b"\x1bP>|foot(1.16.2)\x1b\\".to_vec()]);
    assert_eq!(parse_probe(&replies[0]).xtversion.as_deref(), Some("foot(1.16.2)"));

    // 3) Split APC (e.g. Kitty graphics reply).
    let mut seq = vec![(k(KeyCode::Escape), 300)];
    for c in "_Gi=1;OK".chars() {
        seq.push((k(KeyCode::Char(c)), 301));
    }
    seq.push((k(KeyCode::Escape), 302));
    seq.push((k(KeyCode::Char('\\')), 303));
    let (keys, replies) = run_seq(&mut j, seq);
    assert!(keys.is_empty(), "split APC leaked keys: {keys:?}");
    assert_eq!(replies, vec![b"\x1b_Gi=1;OK\x1b\\".to_vec()]);

    // 4) Split CPR on row 1 (`ESC [ 1 ; 5 R`): must route to replies, NEVER decode as F3.
    let mut seq = vec![(k(KeyCode::Escape), 400)];
    for c in "[1;5R".chars() {
        seq.push((k(KeyCode::Char(c)), 401));
    }
    let (keys, replies) = run_seq(&mut j, seq);
    assert!(keys.is_empty(), "split CPR row 1 must not decode as F3: {keys:?}");
    assert_eq!(replies, vec![b"\x1b[1;5R".to_vec()]);
    assert_eq!(parse_probe(&replies[0]).cursor_row, Some(1));

    // 5) Overlong unterminated OSC reply is bounded and dropped without leaking into editor.
    let mut seq = vec![(k(KeyCode::Escape), 500), (k(KeyCode::Char(']')), 501)];
    for _ in 0..(EscJoin::MAX_SEQ_LEN + 10) {
        seq.push((k(KeyCode::Char('a')), 502));
    }
    let (keys, replies) = run_seq(&mut j, seq);
    assert!(keys.is_empty(), "overlong OSC reply leaked keys: {keys:?}");
    assert!(replies.is_empty());

    // 6) Genuine lone `ESC` followed immediately by `]` with no reply body still settles as Alt+].
    let mut j2 = EscJoin::default();
    assert!(j2.push_with_replies(k(KeyCode::Escape), t0).keys.is_empty());
    assert!(j2.push_with_replies(k(KeyCode::Char(']')), t0 + Duration::from_millis(1)).keys.is_empty());
    assert_eq!(j2.flush(), vec![KeyEvent::new(KeyCode::Char(']'), Modifiers::ALT)]);
}

#[test]
fn startup_replay_and_live_decoder_share_xterm_modify_other_keys_decoding() {
    use crate::tty::Event;
    // Same byte sequence containing xterm Shift+Enter, Ctrl+Enter, Shift+Tab, a bracketed paste
    // with literal `\x1b[27;2;13~`, and a terminal DA1 response (`\x1b[?62;c`).
    let bytes = b"\x1b[27;2;13~\x1b[27;5;13~\x1b[27;2;9~\x1b[200~\x1b[27;2;13~\x1b[201~\x1b[?62;c";

    let replay = decode_events(bytes);
    let mut dec = crate::live_input::LiveDecoder::default();
    let mut live = Vec::new();
    dec.feed_at(bytes, false, std::time::Instant::now(), &mut live);
    dec.flush_esc(&mut live);
    let live_non_escape: Vec<_> = live.into_iter().filter(|ev| !ev.is_escape()).collect();

    assert_eq!(replay, live_non_escape, "startup probe replay must match live decoder output");
    assert_eq!(replay.len(), 4, "expected 3 modified keys + 1 paste (DA1 filtered), got {replay:?}");
    assert_eq!(replay[0], Event::Key(KeyEvent::new(KeyCode::Enter, Modifiers::SHIFT)));
    assert_eq!(replay[1], Event::Key(KeyEvent::new(KeyCode::Enter, Modifiers::CONTROL)));
    assert_eq!(replay[2], Event::Key(KeyEvent::new(KeyCode::Tab, Modifiers::SHIFT)));
    assert_eq!(replay[3], Event::Paste("\x1b[27;2;13~".into()));
}

#[test]
fn dec2031_reports_are_parsed_and_stripped() {
    assert_eq!(parse_probe(b"\x1b[?997;1n").theme_dark, Some(true));
    assert_eq!(parse_probe(b"\x1b[?997;2n").theme_dark, Some(false));
    assert_eq!(parse_probe(b"\x1b[?997;3n").theme_dark, None);
    assert_eq!(strip_replies(b"ab\x1b[?997;2ncd"), b"abcd");

    let mut parser = termina::Parser::default();
    parser.parse(b"\x1b[?997;2n", false);
    let ev = crate::tty::Event::from(parser.pop().unwrap());
    let ep = parse_escape_event(&ev).unwrap();
    assert_eq!(ep.probe.theme_dark, Some(false));
    assert_eq!(ep.rgb, Some([255, 255, 255]));
}

#[test]
fn multiplexer_color_scheme_ownership_and_query_follow_zellij() {
    assert!(multiplexer_owns_color_scheme(&|k| (k == "ZELLIJ").then(|| "0".into())));
    assert!(!multiplexer_owns_color_scheme(&|k| (k == "ZELLIJ").then(String::new)));
    assert!(!multiplexer_owns_color_scheme(&|k| (k == "TMUX").then(|| "/tmp/tmux".into())));
    assert!(probe_query(true, false, true).windows(COLOR_SCHEME_QUERY.len()).any(|w| w == COLOR_SCHEME_QUERY));
    assert!(!probe_query(true, false, false).windows(COLOR_SCHEME_QUERY.len()).any(|w| w == COLOR_SCHEME_QUERY));
}
