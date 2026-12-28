use super::*;

#[test]
fn a_failed_write_never_leaves_synchronized_output_on() {
    use std::io::{Error, ErrorKind};
    let frame = b"\x1b[?2026h0123456789abcdef\x1b[?2026l".to_vec();
    // EAGAIN twice, then the rest goes through: the whole frame arrives
    let mut out = Vec::new();
    let mut fails = 2;
    write_frame(
        |c| {
            if fails > 0 {
                fails -= 1;
                return Err(Error::from(ErrorKind::WouldBlock));
            }
            let n = c.len().min(5);
            out.extend_from_slice(&c[..n]);
            Ok(n)
        },
        &frame,
    );
    assert_eq!(out, frame);
    // a hard error halfway: the closing ?2026l is still written
    let mut out = Vec::new();
    let mut calls = 0;
    write_frame(
        |c| {
            calls += 1;
            if calls == 2 {
                return Err(Error::from(ErrorKind::BrokenPipe));
            }
            let n = c.len().min(10);
            out.extend_from_slice(&c[..n]);
            Ok(n)
        },
        &frame,
    );
    assert!(out.starts_with(b"\x1b[?2026h"));
    assert!(out.ends_with(b"\x1b[?2026l"), "{:?}", String::from_utf8_lossy(&out));
    // EINTR is retried transparently
    let mut out = Vec::new();
    let mut intr = true;
    write_frame(
        |c| {
            if std::mem::take(&mut intr) {
                return Err(Error::from(ErrorKind::Interrupted));
            }
            out.extend_from_slice(c);
            Ok(c.len())
        },
        &frame,
    );
    assert_eq!(out, frame);
}

fn g(b: &str, o: Origin) -> (String, usize) {
    let (out, n) = guard(b.as_bytes(), o);
    (String::from_utf8(out).unwrap(), n)
}

#[test]
fn frames_keep_render_sequences_and_drop_everything_else() {
    let frame = "\x1b[?2026h\x1b[1;8r\x1b7\x1b[8;1H\x1b[31mhi\x1b[0m\x1b[K\x1b8\x1b]8;;https://x.test\x1b\\l\x1b]8;;\x1b\\\r\n\x1b[?2026l";
    assert_eq!(g(frame, Origin::Frame), (frame.to_string(), 0));
    // OSC 52, a title, a non-http link, DCS, a bare BEL, C1 and DEL never leave a frame
    let (out, n) = g(
        "a\x1b]52;c;ZXZpbA==\x07b\x1b]2;pwned\x07c\x1b]8;;javascript:x\x1b\\d\x1bPq\x1b\\e\x07f\u{9b}2Jg\x7f",
        Origin::Frame,
    );
    // the C1 CSI introducer is dropped, its parameters stay plain text
    assert_eq!((out.as_str(), n), ("abcdef2Jg", 7));
}

#[test]
fn own_writes_allow_their_sequences_with_clean_payloads_only() {
    for ok in [
        "\x1b]2;mare\x07",
        "\x1b[>1u\x1b[?u\x1b[6n\x1b[c\x1b[?2026$p",
        "\x1b[>q\x1b[16t",
        "\x1bP+q524742\x1b\\",
        "\x1bPtmux;\x1b\x1b]9;done\x07\x1b\\",
        "\x1b]11;?\x1b\\",
    ] {
        assert_eq!(g(ok, Origin::Own), (ok.to_string(), 0), "{ok:?}");
    }
    // a control byte inside an own payload is still untrusted content
    assert_eq!(g("\x1b]2;a\u{9b}b\x07", Origin::Own).1, 1);
    assert_eq!(g("\x1bPtmux;\x1b\x1b]2;x\x1b\x1bPq\x1b\x1b\\\x1b\\", Origin::Own).1, 1);
    // frames can't use own-only forms
    assert_eq!(g("\x1b[6n", Origin::Frame).1, 1);
    for query in ["\x1b[>q", "\x1b[16t"] {
        assert_eq!(g(query, Origin::Frame).1, 1);
    }
    for operation in ["\x1b[8;40;100t", "\x1b[2q"] {
        assert_eq!(g(operation, Origin::Own).1, 1);
    }
}

#[test]
fn own_sequences_carry_only_cleaned_content() {
    let s = notification_sequence("mare", "done\x1b]52;c;ZXZpbA==\x07 \u{202E}x", "osc9");
    assert_eq!(s.matches('\x1b').count(), 1, "{s:?}");
    assert!(s.contains("done x"), "{s:?}");
    assert_eq!(base64_encode(b"hi!"), "aGkh");
    assert_eq!(base64_encode(b"h"), "aA==");
    assert_eq!(osc52(&"x".repeat(OSC52_MAX + 1)), mare_shared::ui::Osc52Status::TooLarge);
}

#[test]
fn notifications_ring_the_bell_only_when_asked() {
    let osc = notify_bytes("mare", "done", "osc9", false);
    // one BEL (the OSC terminator), no extra ring; tmux / screen passthrough may wrap it
    assert_eq!(osc, notification_sequence("mare", "done", "osc9").into_bytes());
    assert_eq!(osc.iter().filter(|b| **b == 0x07).count(), 1, "{osc:?}");
    assert_eq!(notify_bytes("mare", "done", "osc777", true).last(), Some(&0x07));
    assert_eq!(notify_bytes("mare", "done", "osc777", false).last(), Some(&b'\\'));
    assert_eq!(notify_bytes("mare", "done", "bel", false), b"\x07");
    // all of them pass the write exit as mare's own output
    for b in [osc, notify_bytes("mare", "done", "bel", false), notify_bytes("m", "d", "osc99", true)] {
        let s = String::from_utf8(b).unwrap();
        assert_eq!(g(&s, Origin::Own), (s.clone(), 0), "{s:?}");
    }
}

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let pairs: Vec<(String, String)> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    move |k: &str| pairs.iter().find(|(name, _)| name == k).map(|(_, v)| v.clone())
}

/// "auto" sends OSC 9 only to terminals known to show it; one that would drop it silently
/// (Apple Terminal, Alacritty, VS Code, Konsole, Windows Terminal, an unknown one) gets a bell.
/// Same terminal lists as Codex tui/src/notifications/mod.rs:91-121.
#[test]
fn auto_notification_protocol_falls_back_to_the_bell_for_terminals_without_osc9() {
    let cases: &[(&[(&str, &str)], &str)] = &[
        (&[("TERM_PROGRAM", "Apple_Terminal"), ("TERM", "xterm-256color")], "bel"),
        (&[("TERM_PROGRAM", "vscode"), ("TERM", "xterm-256color")], "bel"),
        (&[("TERM", "alacritty")], "bel"),
        (&[("KONSOLE_VERSION", "230804"), ("TERM", "xterm-256color")], "bel"),
        (&[("WT_SESSION", "0f7c")], "bel"),
        (&[], "bel"),
        (&[("TERM_PROGRAM", "iTerm.app")], "osc9"),
        (&[("TERM_PROGRAM", "WezTerm")], "osc9"),
        (&[("TERM_PROGRAM", "ghostty")], "osc9"),
        (&[("TERM_PROGRAM", "WarpTerminal")], "osc9"),
        (&[("TERM_PROGRAM", "tmux"), ("LC_TERMINAL", "iTerm2"), ("TMUX", "/tmp/t,1,0")], "osc9"),
        (&[("TERM", "xterm-ghostty")], "osc9"),
        (&[("KITTY_WINDOW_ID", "1")], "osc99"),
        (&[("TERM", "foot")], "osc777"),
        (&[("VTE_VERSION", "7600")], "osc777"),
    ];
    for (env, want) in cases {
        assert_eq!(notification_protocol_for(&env_of(env)), *want, "{env:?}");
    }
}

/// An "auto" notification on a terminal without OSC 9 is exactly one BEL: not doubled by
/// `bell`, and not wrapped in a tmux passthrough (tmux forwards a plain BEL itself).
#[test]
fn auto_notification_on_an_unknown_terminal_is_one_plain_bell() {
    let env = env_of(&[("TERM", "tmux-256color"), ("TMUX", "/tmp/t,1,0"), ("TERM_PROGRAM", "tmux")]);
    for bell in [false, true] {
        assert_eq!(notify_bytes_in("mare", "done", "auto", bell, &env), b"\x07", "bell={bell}");
    }
    let kitty = notify_bytes_in("mare", "done", "auto", false, &env_of(&[("KITTY_WINDOW_ID", "1")]));
    assert_eq!(kitty, notification_sequence("mare", "done", "osc99").into_bytes());
}

#[test]
fn image_sequences_pass_only_when_core_built_them() {
    let kitty = "\x1b_Ga=T,f=100,q=2;AAAA\x1b\\";
    let iterm = "\x1b]1337;File=inline=1:AAAA\x07";
    let sixel = "\x1bP9;1q#0;2;0;0;0#0~$\x1b\\";
    // from model / tool / file text (not registered): dropped, frames and own writes alike
    for seq in [kitty, iterm, sixel] {
        let framed = format!("a{seq}b");
        assert_eq!(g(&framed, Origin::Frame), ("ab".to_string(), 1), "{seq:?}");
        assert_eq!(g(&framed, Origin::Own).0, "ab", "{seq:?}");
    }
    // built by the image primitive: registered, so exactly these bytes pass
    for seq in [kitty, iterm, sixel] {
        allow_image(seq.as_bytes());
        let framed = format!("a{seq}b");
        assert_eq!(g(&framed, Origin::Frame), (framed.clone(), 0), "{seq:?}");
    }
    // a different payload of the same kind still doesn't
    assert_eq!(g("\x1b_Ga=T,f=100,q=2;BBBB\x1b\\", Origin::Frame).1, 1);
}

#[test]
fn screen_passthrough_chunks_at_252_and_guard_validates_reassembled_dcs() {
    let long_body = "x".repeat(300);
    let osc = format!("\x1b]9;{long_body}\x1b\\");
    let wrapped = screen_passthrough(&osc);
    // Inner ST became BEL and every DCS payload chunk is <= 252 bytes.
    let mut chunks = Vec::new();
    for part in wrapped.split("\x1b\\") {
        if part.is_empty() {
            continue;
        }
        let body = part.strip_prefix("\x1bP").expect("screen DCS prefix");
        assert!(body.len() <= SCREEN_DCS_CHUNK, "chunk len {} > 252", body.len());
        assert!(!body.contains("\x1b\\"));
        chunks.push(body);
    }
    assert!(chunks.len() >= 2);
    assert_eq!(g(&wrapped, Origin::Own), (wrapped.clone(), 0));

    // Splitting an unsafe sequence across two <=252-byte screen DCS chunks is still caught.
    let smuggled = screen_passthrough("\x1b]2;safe\x1bPq\x07");
    assert_eq!(g(&smuggled, Origin::Own).1, 1);
}

#[test]
fn osc52_is_suppressed_while_handed_off() {
    let _g = test_lock();
    capture(true);
    crate::modes::enter();
    crate::modes::leave();
    let _ = capture(true);
    assert_eq!(osc52("secret"), mare_shared::ui::Osc52Status::HandedOff);
    let while_handed_off = capture(true);
    assert!(while_handed_off.is_empty(), "osc52 must not write while handed off: {while_handed_off:?}");
    crate::modes::resume();
    let _ = capture(true);
    assert_eq!(osc52("ok"), mare_shared::ui::Osc52Status::Written);
    let after_resume = String::from_utf8(capture(false)).unwrap();
    assert!(after_resume.contains("\x1b]52;c;"), "osc52 must work after resume: {after_resume:?}");
    crate::modes::leave();
    capture(false);
}

#[cfg(unix)]
#[test]
fn write_fd_bounded_times_out_on_full_blocking_pipe_and_restores_flags() {
    let mut fds = [-1; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let (rfd, wfd) = (fds[0], fds[1]);

    // Fill the pipe buffer completely using temporary O_NONBLOCK, then restore blocking mode.
    let orig_flags = unsafe { libc::fcntl(wfd, libc::F_GETFL) };
    assert!(orig_flags >= 0 && (orig_flags & libc::O_NONBLOCK) == 0);
    assert_eq!(unsafe { libc::fcntl(wfd, libc::F_SETFL, orig_flags | libc::O_NONBLOCK) }, 0);
    let chunk = [b'x'; 4096];
    let mut filled = 0usize;
    loop {
        let n = unsafe { libc::write(wfd, chunk.as_ptr().cast(), chunk.len()) };
        if n > 0 {
            filled += n as usize;
        } else {
            assert_eq!(std::io::Error::last_os_error().kind(), std::io::ErrorKind::WouldBlock);
            break;
        }
    }
    assert!(filled > 0);
    // Put the write fd back into blocking mode before calling write_fd_bounded.
    assert_eq!(unsafe { libc::fcntl(wfd, libc::F_SETFL, orig_flags) }, 0);

    let started = Instant::now();
    let wrote = write_fd_bounded(wfd, b"\x1b[<1u\x1b[?2004l", Duration::from_millis(40));
    let elapsed = started.elapsed();
    assert!(!wrote, "full blocking pipe must time out without blocking indefinitely");
    assert!(elapsed < Duration::from_millis(500), "timeout bound exceeded: {elapsed:?}");

    let flags_after = unsafe { libc::fcntl(wfd, libc::F_GETFL) };
    assert_eq!(flags_after & libc::O_NONBLOCK, 0, "original blocking fd flags must be restored");

    // Drain the pipe and verify a subsequent bounded write delivers every byte intact.
    let mut drain = vec![0u8; filled];
    let mut drained = 0usize;
    while drained < filled {
        let n = unsafe { libc::read(rfd, drain[drained..].as_mut_ptr().cast(), filled - drained) };
        assert!(n > 0);
        drained += n as usize;
    }
    let payload = b"\x1b[<1u\x1b[?2004l";
    assert!(write_fd_bounded(wfd, payload, Duration::from_millis(100)));
    let mut got = vec![0u8; payload.len()];
    let n = unsafe { libc::read(rfd, got.as_mut_ptr().cast(), got.len()) };
    assert_eq!(n as usize, payload.len());
    assert_eq!(got, payload);

    unsafe {
        libc::close(rfd);
        libc::close(wfd);
    }
}

#[cfg(unix)]
#[test]
fn repro_296_screen_passthrough_detects_sty_with_custom_term() {
    const CHILD: &str = "MARE_TEST_OUT_296_SCREEN";
    if std::env::var_os(CHILD).is_some() {
        let _g = test_lock();
        capture(true);
        assert_eq!(osc52("hi"), mare_shared::ui::Osc52Status::Written);
        let captured = String::from_utf8(capture(false)).unwrap();
        assert_eq!(
            captured, "\x1bP\x1b]52;c;aGk=\x07\x1b\\",
            "osc52 must wrap for GNU screen when STY is set even with custom TERM, got {captured:?}"
        );
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "out::tests::repro_296_screen_passthrough_detects_sty_with_custom_term", "--nocapture"])
        .env(CHILD, "1")
        .env("STY", "12345.pts-0.host")
        .env("TERM", "xterm-256color")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "isolated child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn osc52_preserves_raw_sequence_when_only_term_tmux_is_set() {
    const CHILD: &str = "MARE_TEST_OUT_TERM_TMUX";
    if std::env::var_os(CHILD).is_some() {
        let _g = test_lock();
        capture(true);
        assert_eq!(osc52("hi"), mare_shared::ui::Osc52Status::Written);
        let captured = String::from_utf8(capture(false)).unwrap();
        assert_eq!(
            captured, "\x1b]52;c;aGk=\x07",
            "bare TERM=tmux-256color without TMUX/TMUX_PANE must emit raw OSC 52, got {captured:?}"
        );
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "out::tests::osc52_preserves_raw_sequence_when_only_term_tmux_is_set", "--nocapture"])
        .env(CHILD, "1")
        .env("TERM", "tmux-256color")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove("STY")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "isolated child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn osc52_preserves_raw_sequence_when_only_term_screen_is_set() {
    const CHILD: &str = "MARE_TEST_OUT_TERM_SCREEN";
    if std::env::var_os(CHILD).is_some() {
        let _g = test_lock();
        capture(true);
        assert_eq!(osc52("hi"), mare_shared::ui::Osc52Status::Written);
        let captured = String::from_utf8(capture(false)).unwrap();
        assert_eq!(
            captured, "\x1b]52;c;aGk=\x07",
            "bare TERM=screen-256color without STY must emit raw OSC 52, got {captured:?}"
        );
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "out::tests::osc52_preserves_raw_sequence_when_only_term_screen_is_set", "--nocapture"])
        .env(CHILD, "1")
        .env("TERM", "screen-256color")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove("STY")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "isolated child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
fn notification_passthrough_treats_empty_tmux_as_unset_and_wraps_tmux_pane() {
    const CHILD: &str = "MARE_TEST_OUT_NOTIFY_MUX";
    if let Ok(mode) = std::env::var(CHILD) {
        let seq = "\x1b]9;hi\x07";
        let wrapped = super::passthrough(seq);
        match mode.as_str() {
            "empty" => assert_eq!(wrapped, seq),
            "pane" => assert_eq!(wrapped, "\x1bPtmux;\x1b\x1b]9;hi\x07\x1b\\"),
            other => panic!("unexpected mode {other}"),
        }
        return;
    }
    let empty = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "out::tests::notification_passthrough_treats_empty_tmux_as_unset_and_wraps_tmux_pane",
            "--nocapture",
        ])
        .env(CHILD, "empty")
        .env("TMUX", "")
        .env("TERM", "xterm-256color")
        .env_remove("TMUX_PANE")
        .env_remove("STY")
        .output()
        .unwrap();
    assert!(empty.status.success(), "empty TMUX failed: {}", String::from_utf8_lossy(&empty.stderr));

    let pane = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "out::tests::notification_passthrough_treats_empty_tmux_as_unset_and_wraps_tmux_pane",
            "--nocapture",
        ])
        .env(CHILD, "pane")
        .env("TMUX", "")
        .env("TMUX_PANE", "%0")
        .env("TERM", "xterm-256color")
        .env_remove("STY")
        .output()
        .unwrap();
    assert!(pane.status.success(), "TMUX_PANE failed: {}", String::from_utf8_lossy(&pane.stderr));

    let zellij_screen_term = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "out::tests::notification_passthrough_treats_empty_tmux_as_unset_and_wraps_tmux_pane",
            "--nocapture",
        ])
        .env(CHILD, "empty")
        .env("ZELLIJ", "0")
        .env("TERM", "screen-256color")
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove("STY")
        .output()
        .unwrap();
    assert!(
        zellij_screen_term.status.success(),
        "ZELLIJ + TERM=screen-256color failed: {}",
        String::from_utf8_lossy(&zellij_screen_term.stderr)
    );
}
