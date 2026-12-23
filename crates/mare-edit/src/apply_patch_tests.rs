use super::*;
use std::fs;

fn wrap(body: &str) -> String {
    format!("*** Begin Patch\n{body}\n*** End Patch")
}

#[test]
fn later_hunks_see_earlier_ones() {
    // Hunks apply one after another; two updates of one file must both land
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n").unwrap();
    let p = wrap(
        "*** Update File: a.txt\n@@\n-one\n+ONE\n*** Update File: a.txt\n@@\n-three\n+THREE\n\
             *** Add File: b.txt\n+x\n*** Update File: b.txt\n@@\n-x\n+y",
    );
    let ch = compute_changes(&p, dir.path()).unwrap();
    assert_eq!(ch.len(), 4);
    assert_eq!(ch[1].new.as_deref(), Some("ONE\ntwo\nTHREE\n"));
    assert_eq!(ch[3].new.as_deref(), Some("y\n"));
}

#[test]
fn blank_line_between_chunks_after_eof_marker() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), "a\nb\n").unwrap();
    let p = wrap("*** Update File: a.txt\n@@\n-b\n+B\n*** End of File\n\n@@\n+last");
    let ch = compute_changes(&p, dir.path()).unwrap();
    assert_eq!(ch[0].new.as_deref(), Some("a\nB\nlast\n"));
}

#[test]
fn parse_all_kinds() {
    let p = wrap(
        "*** Add File: a.txt\n+x\n+y\n*** Delete File: d.txt\n*** Update File: u.py\n*** Move to: v.py\n@@ def f():\n-    pass\n+    return 1",
    );
    let h = parse_patch(&p).unwrap();
    assert_eq!(h[0], Hunk::Add { path: "a.txt".into(), contents: "x\ny\n".into() });
    assert_eq!(h[1], Hunk::Delete { path: "d.txt".into() });
    assert_eq!(
        h[2],
        Hunk::Update {
            path: "u.py".into(),
            move_to: Some("v.py".into()),
            chunks: vec![UpdateChunk {
                context: Some("def f():".into()),
                old_lines: vec!["    pass".into()],
                new_lines: vec!["    return 1".into()],
                is_end_of_file: false
            }]
        }
    );
}

#[test]
fn parse_errors() {
    assert!(matches!(parse_patch("bad"), Err(PatchError::Invalid(_))));
    assert!(matches!(parse_patch("*** Begin Patch\nbad"), Err(PatchError::Invalid(_))));
    assert!(matches!(parse_patch(&wrap("*** Frobnicate: x")), Err(PatchError::InvalidHunk { .. })));
    assert!(matches!(parse_patch(&wrap("*** Update File: x")), Err(PatchError::InvalidHunk { .. })));
}

#[test]
fn heredoc_lenient() {
    let p = format!("<<'EOF'\n{}\nEOF", wrap("*** Add File: a\n+1"));
    assert_eq!(parse_patch(&p).unwrap().len(), 1);
}

#[test]
fn add_update_delete_move() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    fs::write(d.join("u.txt"), "one\ntwo\nthree\n").unwrap();
    fs::write(d.join("gone.txt"), "bye\n").unwrap();
    fs::write(d.join("m.txt"), "a\nb\n").unwrap();
    let p = wrap(
        "*** Add File: sub/new.txt\n+hello\n*** Update File: u.txt\n@@\n one\n-two\n+TWO\n three\n*** Delete File: gone.txt\n*** Update File: m.txt\n*** Move to: moved/m2.txt\n@@\n-a\n+A",
    );
    let ch = compute_changes(&p, d).unwrap();
    assert_eq!(ch[0].kind, ChangeKind::Add);
    assert_eq!(ch[0].new.as_deref(), Some("hello\n"));
    assert_eq!(ch[1].new.as_deref(), Some("one\nTWO\nthree\n"));
    assert_eq!(ch[2].kind, ChangeKind::Delete);
    assert_eq!(ch[3].move_to, Some(d.join("moved/m2.txt")));
    assert_eq!(ch[3].new.as_deref(), Some("A\nb\n"));
    let s = summarize(&ch);
    assert!(s.contains("A ") && s.contains("M ") && s.contains("D "));
}

#[test]
fn multiple_chunks_and_context() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("f.py");
    fs::write(&f, "def a():\n    x = 1\n\ndef b():\n    x = 1\n").unwrap();
    let p = wrap("*** Update File: f.py\n@@ def a():\n-    x = 1\n+    x = 2\n@@ def b():\n-    x = 1\n+    x = 3");
    let ch = compute_changes(&p, dir.path()).unwrap();
    assert_eq!(ch[0].new.as_deref(), Some("def a():\n    x = 2\n\ndef b():\n    x = 3\n"));
}

#[test]
fn bom_is_kept_and_ignored_for_matching() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("f"), "\u{feff}a\r\nb\r\n").unwrap();
    let ch = compute_changes("*** Begin Patch\n*** Update File: f\n@@\n-a\n+A\n*** End Patch", dir.path()).unwrap();
    assert_eq!(ch[0].new.as_deref(), Some("\u{feff}A\r\nb\r\n"));
}

#[test]
fn line_endings_preserved() {
    // CRLF stays CRLF (the patch itself is LF), LF files stay LF
    let dir = tempfile::tempdir().unwrap();
    let (w, u) = (dir.path().join("w.txt"), dir.path().join("u.txt"));
    fs::write(&w, "a\r\nb\r\nc\r\n").unwrap();
    fs::write(&u, "a\nb\nc\n").unwrap();
    let p = wrap("*** Update File: w.txt\n@@\n a\n-b\n+B\n*** Update File: u.txt\n@@\n a\n-b\n+B");
    let ch = compute_changes(&p, dir.path()).unwrap();
    assert_eq!(ch[0].new.as_deref(), Some("a\r\nB\r\nc\r\n"));
    assert_eq!(ch[1].new.as_deref(), Some("a\nB\nc\n"));
}

#[test]
fn end_of_file_marker() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("f.txt");
    fs::write(&f, "x\ny\nx\n").unwrap();
    let p = wrap("*** Update File: f.txt\n@@\n-x\n+z\n*** End of File");
    let ch = compute_changes(&p, dir.path()).unwrap();
    assert_eq!(ch[0].new.as_deref(), Some("x\ny\nz\n"));
}

#[test]
fn fuzzy_whitespace() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("f.txt");
    fs::write(&f, "  foo   \n\u{201C}q\u{201D}\n").unwrap();
    let p = wrap("*** Update File: f.txt\n@@\n-foo\n-\"q\"\n+bar");
    let ch = compute_changes(&p, dir.path()).unwrap();
    assert_eq!(ch[0].new.as_deref(), Some("bar\n"));
}

#[test]
fn missing_lines_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("f.txt");
    fs::write(&f, "a\n").unwrap();
    let p = wrap("*** Add File: n.txt\n+x\n*** Update File: f.txt\n@@\n-zzz\n+y");
    let e = compute_changes(&p, dir.path()).unwrap_err();
    assert!(e.to_string().contains("failed to find expected lines"));
    assert!(!dir.path().join("n.txt").exists());
}

/// an `*** End of File` hunk matches at the end only, never mid-file
#[test]
fn eof_hunks_match_only_at_the_end() {
    let lines: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
    assert_eq!(seek_sequence(&lines, &["a".to_string()], 0, true), None);
    assert_eq!(seek_sequence(&lines, &["c".to_string()], 0, true), Some(2));
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f.txt"), "x\nend\nx\n").unwrap();
    let p = "*** Begin Patch\n*** Update File: f.txt\n@@\n-end\n+END\n*** End of File\n*** End Patch";
    assert!(compute_changes(p, dir.path()).is_err(), "the mid-file 'end' must not match an EOF hunk");
}

/// a pure addition goes before a trailing empty line
#[test]
fn pure_additions_go_before_a_trailing_empty_line() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f.txt"), "a\n\n").unwrap();
    let p = "*** Begin Patch\n*** Update File: f.txt\n@@\n+b\n*** End Patch";
    let ch = compute_changes(p, dir.path()).unwrap();
    assert_eq!(ch[0].new.as_deref(), Some("a\nb\n\n"));
}

/// mixed line endings: untouched lines keep theirs, new lines take the replaced line's;
/// a file without a final newline gets one (CRLF files get CRLF)
#[test]
fn line_endings_follow_the_edited_line() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("m.txt"), "one\r\ntwo\nthree\r\n").unwrap();
    let p = "*** Begin Patch\n*** Update File: m.txt\n@@\n one\n-two\n+TWO\n+2b\n three\n*** End Patch";
    let ch = compute_changes(p, dir.path()).unwrap();
    assert_eq!(ch[0].new.as_deref(), Some("one\r\nTWO\n2b\nthree\r\n"));
    std::fs::write(dir.path().join("n.txt"), "a\nb").unwrap();
    std::fs::write(dir.path().join("w.txt"), "a\r\nb").unwrap();
    let p = |f: &str| format!("*** Begin Patch\n*** Update File: {f}\n@@\n a\n-b\n+B\n*** End Patch");
    assert_eq!(compute_changes(&p("n.txt"), dir.path()).unwrap()[0].new.as_deref(), Some("a\nB\n"));
    assert_eq!(compute_changes(&p("w.txt"), dir.path()).unwrap()[0].new.as_deref(), Some("a\r\nB\r\n"));
}

/// two sections for the same path chain in memory (the second sees the first's result)
#[test]
fn same_path_sections_chain() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f.txt"), "a\nb\nc\n").unwrap();
    let p = "*** Begin Patch\n*** Update File: f.txt\n@@\n-a\n+A\n*** Update File: f.txt\n@@\n-c\n+C\n*** End Patch";
    let ch = compute_changes(p, dir.path()).unwrap();
    assert_eq!(ch.len(), 2);
    assert_eq!(ch[1].old.as_deref(), Some("A\nb\nc\n"));
    assert_eq!(ch[1].new.as_deref(), Some("A\nb\nC\n"));
}

/// a non-UTF-8 text file is a typed `not_text` refusal
#[test]
fn non_utf8_files_are_not_text() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("l.txt"), b"caf\xe9\n").unwrap();
    let p = "*** Begin Patch\n*** Update File: l.txt\n@@\n-x\n+y\n*** End Patch";
    let e = compute_changes(p, dir.path()).unwrap_err().to_string();
    assert!(e.contains("not_text"), "{e}");
}

#[cfg(unix)]
#[test]
fn non_regular_and_oversized_files_are_rejected_without_blocking() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("pipe.txt");
    let status = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(status.success(), "mkfifo failed");
    let p_fifo = "*** Begin Patch\n*** Update File: pipe.txt\n@@\n-x\n+y\n*** End Patch";
    let err_fifo = compute_changes(p_fifo, dir.path()).unwrap_err().to_string();
    assert!(err_fifo.contains("not a regular file"), "{err_fifo}");

    let big = dir.path().join("big.txt");
    let f = std::fs::File::create(&big).unwrap();
    f.set_len(DEFAULT_FILE_MAX_BYTES + 1).unwrap();
    let p_big = "*** Begin Patch\n*** Update File: big.txt\n@@\n-x\n+y\n*** End Patch";
    let err_big = compute_changes(p_big, dir.path()).unwrap_err().to_string();
    assert!(err_big.contains("too_large"), "{err_big}");
}

#[test]
fn invalid_hunks_and_missing_context_fail_with_structured_errors() {
    // Empty patch contains no file operations.
    let dir = tempfile::tempdir().unwrap();
    let err = compute_changes("*** Begin Patch\n\n*** End Patch", dir.path()).unwrap_err().to_string();
    assert!(err.contains("no file operations"), "{err}");

    // Second chunk missing @@ marker must error.
    let missing_at = wrap("*** Update File: a.txt\n@@\n-a\n+b\nbad_line");
    assert!(matches!(parse_patch(&missing_at), Err(PatchError::InvalidHunk { .. })));

    // Update chunk with no +/-/context lines must error.
    let empty_chunk = wrap("*** Update File: a.txt\n@@\n*** End Patch");
    assert!(matches!(parse_patch(&empty_chunk), Err(PatchError::InvalidHunk { .. })));
    let empty_eof = wrap("*** Update File: a.txt\n@@\n*** End of File");
    assert!(matches!(parse_patch(&empty_eof), Err(PatchError::InvalidHunk { .. })));

    // Unexpected prefix in first line of update chunk must error.
    let bad_prefix = wrap("*** Update File: a.txt\n@@\n?unexpected");
    assert!(matches!(parse_patch(&bad_prefix), Err(PatchError::InvalidHunk { .. })));

    // Empty blank line inside an update chunk counts as context line.
    fs::write(dir.path().join("blank.txt"), "a\n\nb\n").unwrap();
    let blank_ctx = wrap("*** Update File: blank.txt\n@@\n a\n\n-b\n+B");
    assert_eq!(compute_changes(&blank_ctx, dir.path()).unwrap()[0].new.as_deref(), Some("a\n\nB\n"));

    // Missing @@ context target returns PatchError::Apply.
    let missing_ctx = wrap("*** Update File: blank.txt\n@@ fn nonexistent()\n-a\n+A");
    let err = compute_changes(&missing_ctx, dir.path()).unwrap_err().to_string();
    assert!(err.contains("failed to find context"), "{err}");

    // Deleting a file then updating it in the same patch fails with NotFound.
    let del_then_upd = wrap("*** Delete File: blank.txt\n*** Update File: blank.txt\n@@\n-a\n+A");
    assert!(compute_changes(&del_then_upd, dir.path()).is_err());

    // Overwriting an existing file via Add File after Delete File in the same patch works.
    let del_then_add = wrap("*** Delete File: blank.txt\n*** Add File: blank.txt\n+fresh");
    let ch = compute_changes(&del_then_add, dir.path()).unwrap();
    assert_eq!(ch.len(), 2);
    assert_eq!(ch[1].new.as_deref(), Some("fresh\n"));

    // seek_sequence handles empty pattern and oversized pattern cleanly.
    let lines = vec!["one".to_string(), "two".to_string()];
    assert_eq!(seek_sequence(&lines, &[], 1, false), Some(1));
    assert_eq!(seek_sequence(&lines, &["a".into(), "b".into(), "c".into()], 0, false), None);

    // Trailing empty line in pattern falls back cleanly when file has no extra blank line.
    fs::write(dir.path().join("tail.txt"), "first\nsecond\n").unwrap();
    let tail_patch = wrap("*** Update File: tail.txt\n@@\n-second\n+SECOND\n ");
    assert_eq!(compute_changes(&tail_patch, dir.path()).unwrap()[0].new.as_deref(), Some("first\nSECOND\n"));
}

#[test]
fn compute_changes_with_max_bytes_enforces_limit_per_file() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.txt"), "alpha-01234567890123456789\n").unwrap(); // 27 bytes
    fs::write(dir.path().join("b.txt"), "bravo-01234567890123456789\n").unwrap(); // 27 bytes
    fs::write(dir.path().join("big.txt"), "0123456789".repeat(6) + "\n").unwrap(); // 61 bytes

    // Sum is 54 bytes (> 40), but each file is 27 bytes (<= 40), so dry-run succeeds.
    let both = wrap(
        "*** Update File: a.txt\n@@\n-alpha-01234567890123456789\n+ALPHA\n*** Update File: b.txt\n@@\n-bravo-01234567890123456789\n+BRAVO",
    );
    let changes = compute_changes_with_max_bytes(&both, dir.path(), 40).unwrap();
    assert_eq!(changes.len(), 2);

    // Single file > 40 bytes fails with too_large without mutating disk.
    let too_big = wrap("*** Update File: big.txt\n@@\n-0123456789\n+X");
    let err = compute_changes_with_max_bytes(&too_big, dir.path(), 40).unwrap_err().to_string();
    assert!(err.contains("(too_large)"), "{err}");
}

#[test]
fn preserves_unterminated_eof_when_other_lines_are_edited_lf_and_crlf() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("lf.txt"), "a\nb").unwrap();
    fs::write(dir.path().join("crlf.txt"), "a\r\nb").unwrap();
    fs::write(dir.path().join("three.txt"), "a\nb\nc").unwrap();

    let p = wrap(
        "*** Update File: lf.txt\n@@\n-a\n+A\n b\n\
             *** Update File: crlf.txt\n@@\n-a\n+A\n b\n\
             *** Update File: three.txt\n@@\n-a\n+A",
    );
    let ch = compute_changes(&p, dir.path()).unwrap();
    assert_eq!(ch[0].new.as_deref(), Some("A\nb"));
    assert_eq!(ch[1].new.as_deref(), Some("A\r\nb"));
    assert_eq!(ch[2].new.as_deref(), Some("A\nb\nc"));
}

#[test]
fn equivalent_path_move_preserves_file_and_chains_hunks() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    fs::create_dir_all(d.join("sub")).unwrap();
    fs::write(d.join("a.txt"), "one\ntwo\n").unwrap();

    let p = wrap(
        "*** Update File: a.txt\n*** Move to: ./a.txt\n@@\n-one\n+ONE\n\
             *** Update File: sub/../a.txt\n@@\n-two\n+TWO",
    );
    let ch = compute_changes(&p, d).unwrap();
    assert_eq!(ch[1].old.as_deref(), Some("ONE\ntwo\n"));
    assert_eq!(ch[1].new.as_deref(), Some("ONE\nTWO\n"));
}

#[test]
fn hard_linked_hunks_share_buffered_contents_while_delete_unlinks_entry_only() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    fs::write(d.join("h1.txt"), "one\ntwo\n").unwrap();
    fs::hard_link(d.join("h1.txt"), d.join("h2.txt")).unwrap();

    let p = wrap(
        "*** Update File: h1.txt\n@@\n-one\n+ONE\n\
             *** Update File: h2.txt\n@@\n-two\n+TWO",
    );
    let ch = compute_changes(&p, d).unwrap();
    assert_eq!(ch[1].old.as_deref(), Some("ONE\ntwo\n"));
    assert_eq!(ch[1].new.as_deref(), Some("ONE\nTWO\n"));

    // Deleting one hard link removes only that entry; the sibling link remains readable and
    // retains its live buffered content.
    let p_del = wrap(
        "*** Update File: h1.txt\n@@\n-one\n+ONE\n\
             *** Delete File: h1.txt\n\
             *** Update File: h2.txt\n@@\n-two\n+TWO",
    );
    let ch_del = compute_changes(&p_del, d).unwrap();
    assert_eq!(ch_del[2].old.as_deref(), Some("ONE\ntwo\n"));
    assert_eq!(ch_del[2].new.as_deref(), Some("ONE\nTWO\n"));
    let after_del = wrap("*** Delete File: h1.txt\n*** Update File: h1.txt\n@@\n-one\n+ONE");
    assert!(compute_changes(&after_del, d).is_err());
}

#[cfg(unix)]
#[test]
fn symlink_and_target_hunks_share_buffered_contents() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    fs::write(d.join("target.txt"), "one\ntwo\n").unwrap();
    std::os::unix::fs::symlink("target.txt", d.join("link.txt")).unwrap();

    let p = wrap(
        "*** Update File: target.txt\n@@\n-one\n+ONE\n\
             *** Update File: link.txt\n@@\n-two\n+TWO",
    );
    let ch = compute_changes(&p, d).unwrap();
    assert_eq!(ch[1].old.as_deref(), Some("ONE\ntwo\n"));
    assert_eq!(ch[1].new.as_deref(), Some("ONE\nTWO\n"));

    // Moving target away leaves symlink dangling rather than keeping an old path alias, while
    // deleting symlink only removes the link entry and leaves target.txt available.
    let p_del_link = wrap(
        "*** Delete File: link.txt\n\
             *** Update File: target.txt\n@@\n-one\n+ONE",
    );
    let ch_link = compute_changes(&p_del_link, d).unwrap();
    assert_eq!(ch_link[1].new.as_deref(), Some("ONE\ntwo\n"));
}

#[test]
fn eof_hunk_rejects_overlap_with_earlier_hunk() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    fs::write(d.join("overlap.txt"), "a\nb\nc\nd\n").unwrap();

    // Direct seek_sequence boundary: when `start > lines.len() - pattern.len()`, EOF search
    // must not rewind before `start`.
    let lines = vec!["a".to_string(), "b".to_string(), "c".to_string(), "d".to_string()];
    assert_eq!(seek_sequence(&lines, &["c".into(), "d".into()], 3, true), None);

    // First hunk matches lines 0..=2 (advancing cursor to 3); overlapping EOF hunk tries to
    // match lines 2..=3 (`c`, `d`) and must be rejected instead of silently discarding edits.
    let overlapping = wrap(concat!(
        "*** Update File: overlap.txt\n",
        "@@\n",
        " a\n",
        "-b\n",
        "+B\n",
        " c\n",
        "@@\n",
        " c\n",
        "-d\n",
        "+D\n",
        "*** End of File",
    ));
    let err = compute_changes(&overlapping, d).unwrap_err().to_string();
    assert!(err.contains("failed to find expected lines"), "{err}");
}

#[test]
fn eof_hunk_succeeds_after_non_overlapping_earlier_hunk() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    fs::write(d.join("valid.txt"), "a\nb\nc\nd\n").unwrap();

    let non_overlapping = wrap(concat!(
        "*** Update File: valid.txt\n",
        "@@\n",
        "-a\n",
        "+A\n",
        " b\n",
        "@@\n",
        " c\n",
        "-d\n",
        "+D\n",
        "*** End of File",
    ));
    let ch = compute_changes(&non_overlapping, d).unwrap();
    assert_eq!(ch[0].new.as_deref(), Some("A\nb\nc\nD\n"));
}
