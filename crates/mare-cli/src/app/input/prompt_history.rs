//! Prompt history: the history file, Ctrl+R search, a cleared draft kept.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};

use mare_store::reverse::{ReverseLines, ScanLimitExceeded};
use sha2::{Digest, Sha256};

use crate::app::*;

const STARTUP_PAGE_ENTRIES: usize = 256;
const STARTUP_PAGE_BYTES: usize = 64 * 1024;
const OLDER_PAGE_ENTRIES: usize = 128;
const OLDER_PAGE_BYTES: usize = 64 * 1024;
const MAX_SINGLE_ENTRY_SCAN: usize = 4 * 1024 * 1024;
const SEARCH_HISTORY_LIMIT: usize = 500;
const SEARCH_SCAN_BYTES: usize = 1024 * 1024;
const MAX_PERSISTED_ENTRIES: usize = 2000;
const COMPACT_THRESHOLD_LINES: usize = 4000;
const COMPACT_MIN_CHECK_BYTES: u64 = 16 * 1024;
const COMPACT_MAX_BYTES: u64 = 2 * 1024 * 1024;
const COMPACT_READ_CAP_BYTES: usize = 4 * 1024 * 1024;
const LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(unix)]
type FileIdentity = (u64, u64);
#[cfg(not(unix))]
type FileIdentity = ();

fn file_identity(meta: &std::fs::Metadata) -> FileIdentity {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
    }
}

#[derive(Clone, PartialEq, Eq)]
struct PageAnchor {
    file_id: FileIdentity,
    offset: u64,
    line_len: usize,
    sha256: [u8; 32],
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn make_anchor(file_id: FileIdentity, offset: u64, line_bytes: &[u8]) -> PageAnchor {
    PageAnchor { file_id, offset, line_len: line_bytes.len(), sha256: sha256_bytes(line_bytes) }
}

fn anchor_matches(path: &std::path::Path, anchor: &PageAnchor) -> bool {
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if file_identity(&meta) != anchor.file_id {
        return false;
    }
    let Some(end) = anchor.offset.checked_add(anchor.line_len as u64) else {
        return false;
    };
    if meta.len() < end {
        return false;
    }
    let mut buf = vec![0u8; anchor.line_len];
    if file.seek(SeekFrom::Start(anchor.offset)).is_err() || file.read_exact(&mut buf).is_err() {
        return false;
    }
    sha256_bytes(&buf) == anchor.sha256
}

fn history_path() -> std::path::PathBuf {
    mare_shared::paths::state_dir().join("history.jsonl")
}

fn history_lock_path(path: &std::path::Path) -> std::path::PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "history.jsonl".into());
    path.with_file_name(format!("{name}.lock"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TailOutcome {
    Complete,
    BudgetReached,
    ReadError,
}

struct TailPage {
    entries: Vec<String>,
    older_end_offset: u64,
    anchor: Option<PageAnchor>,
    bytes_scanned: usize,
    outcome: TailOutcome,
}

fn parse_jsonl_entry(raw: &[u8]) -> Option<String> {
    let trimmed = raw.strip_suffix(b"\r").unwrap_or(raw);
    if trimmed.iter().all(|b| b.is_ascii_whitespace()) {
        return None;
    }
    serde_json::from_slice::<String>(trimmed).ok()
}

/// Read up to `max_entries` newest JSONL prompt entries ending at `end_offset` (or EOF when
/// `None`) using `mare_store::reverse::ReverseLines`.
fn read_tail_page(
    path: &std::path::Path,
    end_offset: Option<u64>,
    max_entries: usize,
    max_bytes: usize,
    scan_cap_bytes: usize,
) -> TailPage {
    let err_page = |outcome: TailOutcome| TailPage {
        entries: Vec::new(),
        older_end_offset: 0,
        anchor: None,
        bytes_scanned: 0,
        outcome,
    };
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return err_page(TailOutcome::Complete),
        Err(_) => return err_page(TailOutcome::ReadError),
    };
    let Ok(meta) = file.metadata() else {
        return err_page(TailOutcome::ReadError);
    };
    let file_id = file_identity(&meta);
    let file_len = meta.len();
    drop(file);

    let mut lines = match end_offset {
        Some(end) if end <= file_len => match ReverseLines::open_at(path, end) {
            Ok(r) => r,
            Err(_) => return err_page(TailOutcome::ReadError),
        },
        Some(_) => return err_page(TailOutcome::ReadError),
        None => match ReverseLines::open(path) {
            Ok(r) => r,
            Err(_) => return err_page(TailOutcome::ReadError),
        },
    }
    .with_max_scan_bytes(scan_cap_bytes.max(max_bytes) as u64);

    let mut entries_rev: Vec<String> = Vec::with_capacity(max_entries.min(256));
    let mut oldest_kept: Option<(u64, Vec<u8>)> = None;
    let mut consumed_bytes = 0usize;
    let mut outcome = TailOutcome::Complete;

    while let Some(item) = lines.next_with_offset() {
        match item {
            Ok((line_start, raw)) => {
                if let Some(text) = parse_jsonl_entry(&raw) {
                    if !entries_rev.is_empty() && (entries_rev.len() >= max_entries || consumed_bytes >= max_bytes) {
                        outcome = TailOutcome::BudgetReached;
                        break;
                    }
                    consumed_bytes = consumed_bytes.saturating_add(raw.len() + 1);
                    oldest_kept = Some((line_start, raw));
                    entries_rev.push(text);
                    if entries_rev.len() >= max_entries && line_start > 0 {
                        outcome = TailOutcome::BudgetReached;
                        break;
                    }
                }
            }
            Err(e) => {
                outcome = if e.downcast_ref::<ScanLimitExceeded>().is_some() {
                    TailOutcome::BudgetReached
                } else {
                    TailOutcome::ReadError
                };
                break;
            }
        }
    }

    if outcome == TailOutcome::ReadError {
        return TailPage {
            entries: Vec::new(),
            older_end_offset: 0,
            anchor: None,
            bytes_scanned: lines.bytes_read() as usize,
            outcome,
        };
    }

    let (older_end_offset, anchor) = match (outcome, oldest_kept) {
        (TailOutcome::Complete, _) => (0, None),
        (TailOutcome::BudgetReached, Some((offset, raw))) => (offset, Some(make_anchor(file_id, offset, &raw))),
        (TailOutcome::BudgetReached, None) => (0, None),
        (TailOutcome::ReadError, _) => unreachable!(),
    };
    entries_rev.reverse();
    TailPage { entries: entries_rev, older_end_offset, anchor, bytes_scanned: lines.bytes_read() as usize, outcome }
}

fn count_lines_and_bytes(path: &std::path::Path) -> std::io::Result<(usize, u64)> {
    let file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    if len < COMPACT_MIN_CHECK_BYTES {
        return Ok((0, len));
    }
    let mut reader = BufReader::new(file);
    let mut lines = 0usize;
    let mut buf = Vec::new();
    while reader.read_until(b'\n', &mut buf)? > 0 {
        lines += 1;
        buf.clear();
    }
    Ok((lines, len))
}

fn compact_history_locked(path: &std::path::Path) {
    let Ok((lines, len)) = count_lines_and_bytes(path) else {
        return;
    };
    if lines <= COMPACT_THRESHOLD_LINES && len <= COMPACT_MAX_BYTES {
        return;
    }
    // Bound the compaction scan while preserving newest unique entries; never overwrite on read error
    // or when the scan budget yields no valid entries for a non-empty file.
    let page = read_tail_page(
        path,
        None,
        COMPACT_THRESHOLD_LINES.max(MAX_PERSISTED_ENTRIES),
        COMPACT_READ_CAP_BYTES,
        COMPACT_READ_CAP_BYTES.max(MAX_SINGLE_ENTRY_SCAN),
    );
    if page.outcome == TailOutcome::ReadError || page.entries.is_empty() {
        return;
    }
    let mut seen = HashSet::new();
    let mut kept_rev = Vec::with_capacity(page.entries.len().min(MAX_PERSISTED_ENTRIES));
    for entry in page.entries.into_iter().rev() {
        if seen.insert(entry.clone()) {
            kept_rev.push(entry);
            if kept_rev.len() >= MAX_PERSISTED_ENTRIES {
                break;
            }
        }
    }
    if kept_rev.is_empty() {
        return;
    }
    kept_rev.reverse();

    let mut out = String::new();
    for entry in &kept_rev {
        if let Ok(line) = serde_json::to_string(entry) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    let _ = mare_shared::paths::write_atomic(path, out.as_bytes(), mare_shared::paths::WriteMode::Private);
}

fn append_history_at_with_timeout(path: &std::path::Path, s: &str, timeout: Duration) -> bool {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty())
        && mare_shared::private::create_dir_all(dir).is_err()
    {
        return false;
    }
    let lock_path = history_lock_path(path);
    let Ok(_guard) =
        mare_shared::private::lock_file_blocking(&lock_path, Some(timeout), Duration::from_millis(5), true, None)
    else {
        tracing::warn!("prompt history: failed to acquire lock on {}, skipping append", lock_path.display());
        return false;
    };
    let Ok(mut f) = mare_shared::private::open(std::fs::OpenOptions::new().create(true).append(true), path) else {
        return false;
    };
    let Ok(encoded) = serde_json::to_string(s) else {
        return false;
    };
    if writeln!(f, "{encoded}").is_err() {
        return false;
    }
    compact_history_locked(path);
    true
}

fn append_history_at(path: &std::path::Path, s: &str) {
    let _ = append_history_at_with_timeout(path, s, LOCK_WAIT_TIMEOUT);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn prompt_history_creates_a_private_file_in_an_existing_directory() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.jsonl");
        append_history_at(&path, "a private prompt");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "\"a private prompt\"\n");
    }

    #[test]
    fn prompt_history_creates_a_private_parent() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("state");
        let path = dir.join("history.jsonl");
        append_history_at(&path, "a private prompt");
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn repro_239_prompt_history_bounds_startup_load_and_file_growth() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.jsonl");
        use std::fmt::Write as _;
        let mut raw = String::new();
        for i in 1..=5000 {
            let _ = writeln!(raw, "\"prompt-{i:04}\"");
        }
        std::fs::write(&path, raw).unwrap();

        // 1. Startup load is bounded to the recent tail window, not all 5,000 lines.
        let mut h = PromptHistory::load_from(path.clone());
        assert_eq!(h.entries.len(), STARTUP_PAGE_ENTRIES);
        assert_eq!(h.entries.last().map(String::as_str), Some("prompt-5000"));
        assert!(h.older_end_offset > 0, "older entries remain on disk for on-demand paging");

        // 2. Pressing Up past the startup window pages older entries on demand all the way to prompt-0001.
        let mut last_recalled = String::new();
        for _ in 0..5000 {
            if let Some(item) = h.prev(String::new) {
                last_recalled = item;
            }
        }
        assert_eq!(last_recalled, "prompt-0001");
        h.reset();

        // 3. Ctrl+R search returns up to 500 unique newest entries.
        let searched = h.search_entries();
        assert_eq!(searched.len(), SEARCH_HISTORY_LIMIT);
        assert_eq!(searched.first().map(String::as_str), Some("prompt-5000"));

        // 4. Appending compacts the oversized file atomically while retaining newest entries and 0600 perms.
        h.record("prompt-5001", true);
        let after_content = std::fs::read_to_string(&path).unwrap();
        let after_lines: Vec<&str> = after_content.lines().collect();
        assert!(
            after_lines.len() <= MAX_PERSISTED_ENTRIES,
            "expected bounded history retention (<= {MAX_PERSISTED_ENTRIES}), got {} lines",
            after_lines.len()
        );
        assert_eq!(serde_json::from_str::<String>(after_lines.last().unwrap()).unwrap(), "prompt-5001");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn prompt_history_concurrent_appenders_survive_compaction_without_corruption() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.jsonl");
        // Seed near compaction threshold so concurrent writers repeatedly cross compaction.
        use std::fmt::Write as _;
        let mut raw = String::new();
        for i in 1..=COMPACT_THRESHOLD_LINES {
            let _ = writeln!(raw, "\"seed-{i:04}\"");
        }
        mare_shared::paths::write_atomic(&path, raw.as_bytes(), mare_shared::paths::WriteMode::Private).unwrap();

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let mut handles = Vec::new();
        for worker in 0..4 {
            let p = path.clone();
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                for i in 0..100 {
                    append_history_at(&p, &format!("worker-{worker}-msg-{i}"));
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let content = std::fs::read_to_string(&path).unwrap();
        let entries: Vec<String> =
            content.lines().map(|l| serde_json::from_str::<String>(l).expect("valid JSONL line")).collect();
        assert!(
            entries.len() <= MAX_PERSISTED_ENTRIES + 400 && entries.len() <= COMPACT_THRESHOLD_LINES,
            "file stayed bounded: {}",
            entries.len()
        );
        let entry_set: HashSet<&str> = entries.iter().map(String::as_str).collect();
        for worker in 0..4 {
            for i in 0..100 {
                let expected = format!("worker-{worker}-msg-{i}");
                assert!(
                    entry_set.contains(expected.as_str()),
                    "appended entry {expected} must survive concurrent compaction"
                );
            }
        }
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn prompt_history_handles_over_64kib_records_and_never_wipes_on_oversized_tail() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.jsonl");
        let huge_tail = format!("tail-{}", "x".repeat(80 * 1024));
        let huge_mid = format!("mid-{}", "y".repeat(72 * 1024));
        use std::fmt::Write as _;
        let mut raw = String::new();
        let _ = writeln!(raw, "\"oldest-1\"");
        let _ = writeln!(raw, "{}", serde_json::to_string(&huge_mid).unwrap());
        for i in 1..=20 {
            let _ = writeln!(raw, "\"small-{i:02}\"");
        }
        let _ = writeln!(raw, "{}", serde_json::to_string(&huge_tail).unwrap());
        std::fs::write(&path, raw).unwrap();

        // Startup must cross the 64 KiB boundary cleanly to return the >64 KiB newest record
        // instead of stalling and returning empty history.
        let mut h = PromptHistory::load_from(path.clone());
        assert_eq!(h.entries.last(), Some(&huge_tail));
        let mut recalled = Vec::new();
        for _ in 0..30 {
            if let Some(item) = h.prev(String::new) {
                recalled.push(item);
            }
        }
        assert_eq!(recalled.first(), Some(&huge_tail));
        assert!(recalled.contains(&huge_mid), "80 KiB / 72 KiB records must both page cleanly");
        assert_eq!(recalled.last().map(String::as_str), Some("oldest-1"));

        // A >4 MiB trailing un-completable record hits ScanLimitExceeded during compaction:
        // compaction must abort without overwriting existing history on disk.
        let path_corrupt = root.path().join("oversized-tail.jsonl");
        let mut raw2 = String::new();
        for i in 1..=COMPACT_THRESHOLD_LINES + 5 {
            let _ = writeln!(raw2, "\"seed-{i:04}\"");
        }
        let giant_unterminated = format!("\"{}", "z".repeat(5 * 1024 * 1024));
        raw2.push_str(&giant_unterminated);
        std::fs::write(&path_corrupt, &raw2).unwrap();
        let before_len = std::fs::metadata(&path_corrupt).unwrap().len();
        compact_history_locked(&path_corrupt);
        assert_eq!(
            std::fs::metadata(&path_corrupt).unwrap().len(),
            before_len,
            "compaction must never truncate/wipe history when tail scan hits scan limit without entries"
        );
    }

    #[test]
    fn prompt_history_lock_timeout_refuses_to_bypass_lock() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.jsonl");
        let lock_path = history_lock_path(&path);
        std::fs::write(&path, "\"existing\"\n").unwrap();

        let _held = mare_shared::private::lock_file_blocking(
            &lock_path,
            Some(Duration::from_secs(1)),
            Duration::from_millis(5),
            true,
            None,
        )
        .unwrap();
        let wrote = append_history_at_with_timeout(&path, "should-not-bypass", Duration::from_millis(40));
        assert!(!wrote, "appender must not write while file lock acquisition times out");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "\"existing\"\n");
    }

    #[test]
    fn prompt_history_reanchors_pagination_after_same_instance_and_concurrent_compaction() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.jsonl");
        use std::fmt::Write as _;
        let mut raw = String::new();
        for i in 1..=5000 {
            let _ = writeln!(raw, "\"prompt-{i:04}\"");
        }
        std::fs::write(&path, raw).unwrap();

        // 1. Same-instance compaction before browsing older history:
        let mut h = PromptHistory::load_from(path.clone());
        assert_eq!(h.entries.len(), STARTUP_PAGE_ENTRIES);
        h.record("prompt-5001", true);
        let mut recalled = Vec::new();
        let mut draft_kept = false;
        for step in 0..2000 {
            if let Some(item) = h.prev(|| {
                draft_kept = true;
                "my-draft".to_string()
            }) {
                recalled.push(item);
                if step == 400 {
                    assert_eq!(h.draft, "my-draft");
                }
            }
        }
        assert!(draft_kept);
        assert_eq!(recalled.first().map(String::as_str), Some("prompt-5001"));
        // Entries older than the initial 256-entry startup page kept by compaction (3002..4744) must be reachable.
        assert!(recalled.contains(&"prompt-4700".to_string()), "older kept history must remain browsable");
        assert_eq!(recalled.last().map(String::as_str), Some("prompt-3002"));
        // Navigating forward with Down restores the draft.
        for _ in 0..recalled.len().saturating_sub(1) {
            assert!(matches!(h.next(), HistNav::Recall(_)));
        }
        assert!(matches!(h.next(), HistNav::Draft(d) if d == "my-draft"));

        // 2. Concurrent instance appends and compacts while this instance holds an earlier cursor:
        let mut inst_a = PromptHistory::load_from(path.clone());
        let expected_a_oldest = inst_a.entries.first().unwrap().clone();
        assert_eq!(inst_a.prev(|| "draft-a".into()).as_deref(), Some("prompt-5001"));

        let mut concurrent_file = String::new();
        for i in 1..=3500 {
            let _ = writeln!(concurrent_file, "\"prompt-{i:04}\"");
        }
        for i in 3501..=5001 {
            let _ = writeln!(concurrent_file, "\"prompt-{i:04}\"");
        }
        mare_shared::paths::write_atomic(&path, concurrent_file.as_bytes(), mare_shared::paths::WriteMode::Private)
            .unwrap();
        // Trigger real lock-guarded compaction from a concurrent appender:
        append_history_at(&path, "concurrent-final");

        // Instance A pages all the way past expected_a_oldest into pre-startup compacted history!
        let mut a_recalled = Vec::new();
        for _ in 0..2000 {
            if let Some(item) = inst_a.prev(String::new) {
                a_recalled.push(item);
            }
        }
        assert!(a_recalled.contains(&expected_a_oldest));
        assert!(a_recalled.contains(&"prompt-4000".to_string()), "concurrent compaction must not break older browsing");
        assert_eq!(a_recalled.last().map(String::as_str), Some("prompt-3003"));

        // 3. Same-inode in-place rewrite (covers platforms without inode identity like Windows):
        let mut inst_win = PromptHistory::load_from(path.clone());
        let win_oldest = inst_win.entries.first().unwrap().clone();
        assert!(inst_win.anchor.is_some());
        let mut truncated = String::new();
        for i in 4500..=5001 {
            let _ = writeln!(truncated, "\"prompt-{i:04}\"");
        }
        truncated.push_str("\"concurrent-final\"\n");
        let mut in_place = std::fs::OpenOptions::new().write(true).truncate(true).open(&path).unwrap();
        in_place.write_all(truncated.as_bytes()).unwrap();
        drop(in_place);
        let mut win_recalled = Vec::new();
        for _ in 0..700 {
            if let Some(item) = inst_win.prev(String::new) {
                win_recalled.push(item);
            }
        }
        assert!(win_recalled.contains(&win_oldest));
        assert_eq!(win_recalled.last().map(String::as_str), Some("prompt-4500"));
    }

    #[test]
    fn prompt_history_interleaved_two_instances_and_compaction_preserve_order_without_duplicates() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.jsonl");
        use std::fmt::Write as _;
        let mut raw = String::new();
        for i in 1..=3999 {
            let _ = writeln!(raw, "\"prompt-{i:04}\"");
        }
        std::fs::write(&path, raw).unwrap();

        let mut inst_a = PromptHistory::load_from(path.clone());
        let mut inst_b = PromptHistory::load_from(path.clone());
        assert_eq!(inst_a.entries.len(), STARTUP_PAGE_ENTRIES);

        // Interleaved submits: B appends before A triggers compaction (4002 > 4000 lines).
        inst_b.record("B-new", true);
        inst_a.record("A-new", true);
        inst_b.record("B-after-compact", true);
        inst_a.record("A-after-compact", true);

        let mut recalled = Vec::new();
        for _ in 0..3000 {
            if inst_a.cursor == Some(0) && inst_a.older_end_offset == 0 {
                break;
            }
            if let Some(item) = inst_a.prev(String::new) {
                recalled.push(item);
            }
        }

        // Exact expected order in A: its own newest appends, its loaded startup window (3999..3744),
        // and pre-startup compacted history (3743..2002) with zero B-interleaved entries and zero duplicates.
        let mut expected = vec!["A-after-compact".to_string(), "A-new".to_string()];
        for i in (2002..=3999).rev() {
            expected.push(format!("prompt-{i:04}"));
        }
        let unique: std::collections::HashSet<&str> = recalled.iter().map(String::as_str).collect();
        assert_eq!(unique.len(), recalled.len(), "older pagination must produce zero duplicates");
        assert_eq!(recalled, expected);
    }

    #[test]
    fn prompt_history_interleaved_duplicate_long_prompts_compaction_preserves_order() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("history.jsonl");
        use std::fmt::Write as _;
        let p = format!("P-{}", "p".repeat(24 * 1024));
        let q = format!("Q-{}", "q".repeat(24 * 1024));
        let r = format!("R-{}", "r".repeat(24 * 1024));

        let mut raw = String::new();
        for i in 1..=3994 {
            let _ = writeln!(raw, "\"prompt-{i:04}\"");
        }
        for long in [&p, &q, &r] {
            let _ = writeln!(raw, "{}", serde_json::to_string(long).unwrap());
        }
        std::fs::write(&path, raw).unwrap();

        let mut inst_a = PromptHistory::load_from(path.clone());
        let mut inst_b = PromptHistory::load_from(path.clone());
        // Bounded by 64 KiB startup budget: loads P, Q, R (not 3994).
        assert_eq!(inst_a.entries, vec![p.clone(), q.clone(), r.clone()]);

        // B submits B-new and re-submits Q and R; then A submits A-new triggering compaction:
        // compacted tail becomes ... -> P -> B-new -> Q -> R -> A-new.
        inst_b.record("B-new", true);
        inst_b.record(&q, true);
        inst_b.record(&r, true);
        inst_a.record("A-new", true);

        let mut recalled = Vec::new();
        for _ in 0..3000 {
            if inst_a.cursor == Some(0) && inst_a.older_end_offset == 0 {
                break;
            }
            if let Some(item) = inst_a.prev(String::new) {
                recalled.push(item);
            }
        }

        let mut expected = vec!["A-new".to_string(), r.clone(), q.clone(), p.clone()];
        for i in (2000..=3994).rev() {
            expected.push(format!("prompt-{i:04}"));
        }
        let unique: std::collections::HashSet<&str> = recalled.iter().map(String::as_str).collect();
        assert_eq!(unique.len(), recalled.len(), "older pagination must produce zero duplicates");
        assert_eq!(recalled, expected);
    }
}

/// Where ↓ goes while browsing the history.
pub(super) enum HistNav {
    /// a newer entry
    Recall(String),
    /// past the newest entry: back to the draft typed before ↑
    Draft(String),
    /// not browsing: nothing to do
    Stay,
}

/// The prompt history and ↑/↓ browsing through it (written only here).
pub(in crate::app) struct PromptHistory {
    path: std::path::PathBuf,
    entries: Vec<String>,
    /// Number of entries at the front of `entries` loaded from `self.path` (never includes
    /// appends via `record` in this process), so re-anchoring ignores later interleaved writes.
    loaded_len: usize,
    older_end_offset: u64,
    anchor: Option<PageAnchor>,
    /// the entry shown while browsing (↑)
    cursor: Option<usize>,
    /// the input as it was before browsing started, put back by ↓ past the newest entry
    draft: String,
}

impl PromptHistory {
    /// The recent tail of the history file; older entries page in on demand.
    pub(in crate::app) fn load() -> Self {
        Self::load_from(history_path())
    }

    pub(in crate::app) fn load_from(path: std::path::PathBuf) -> Self {
        let page = read_tail_page(&path, None, STARTUP_PAGE_ENTRIES, STARTUP_PAGE_BYTES, MAX_SINGLE_ENTRY_SCAN);
        let loaded_len = page.entries.len();
        Self {
            path,
            entries: page.entries,
            loaded_len,
            older_end_offset: page.older_end_offset,
            anchor: page.anchor,
            cursor: None,
            draft: String::new(),
        }
    }

    fn reanchor_older_page(&mut self, max_entries: usize, max_bytes: usize) -> (usize, usize) {
        if self.loaded_len == 0 {
            self.older_end_offset = 0;
            self.anchor = None;
            return (0, 0);
        }
        let Ok(lines) = ReverseLines::open(&self.path) else {
            self.older_end_offset = 0;
            self.anchor = None;
            return (0, 0);
        };
        let mut lines = lines.with_max_scan_bytes(COMPACT_READ_CAP_BYTES.max(MAX_SINGLE_ENTRY_SCAN) as u64);
        let loaded_set: HashSet<&str> = self.entries[..self.loaded_len].iter().map(String::as_str).collect();
        let mut earliest_any_offset: Option<u64> = None;
        let mut outcome = TailOutcome::Complete;

        while let Some(item) = lines.next_with_offset() {
            match item {
                Ok((line_start, raw)) => {
                    let Some(text) = parse_jsonl_entry(&raw) else {
                        continue;
                    };
                    if loaded_set.contains(text.as_str()) {
                        earliest_any_offset = Some(line_start);
                    }
                }
                Err(e) => {
                    outcome = if e.downcast_ref::<ScanLimitExceeded>().is_some() {
                        TailOutcome::BudgetReached
                    } else {
                        TailOutcome::ReadError
                    };
                    break;
                }
            }
        }

        let bytes_scanned = lines.bytes_read() as usize;
        if outcome == TailOutcome::ReadError {
            return (0, bytes_scanned);
        }
        let Some(cut_end_offset) = earliest_any_offset else {
            self.older_end_offset = 0;
            self.anchor = None;
            return (0, bytes_scanned);
        };
        if cut_end_offset == 0 {
            self.older_end_offset = 0;
            self.anchor = None;
            return (0, bytes_scanned);
        }

        let page = read_tail_page(&self.path, Some(cut_end_offset), max_entries, max_bytes, MAX_SINGLE_ENTRY_SCAN);
        let total_scanned = bytes_scanned.saturating_add(page.bytes_scanned);
        if page.outcome == TailOutcome::ReadError {
            return (0, total_scanned);
        }
        if page.entries.is_empty() {
            self.older_end_offset = 0;
            self.anchor = None;
            return (0, total_scanned);
        }
        let added = page.entries.len();
        self.older_end_offset = page.older_end_offset;
        self.anchor = page.anchor;
        self.entries.splice(0..0, page.entries);
        self.loaded_len += added;
        if let Some(c) = self.cursor.as_mut() {
            *c += added;
        }
        (added, total_scanned)
    }

    fn load_older_page(&mut self, max_entries: usize, max_bytes: usize) -> (usize, usize) {
        if self.older_end_offset == 0 {
            return (0, 0);
        }
        if let Some(anchor) = &self.anchor
            && !anchor_matches(&self.path, anchor)
        {
            return self.reanchor_older_page(max_entries, max_bytes);
        }
        let page =
            read_tail_page(&self.path, Some(self.older_end_offset), max_entries, max_bytes, MAX_SINGLE_ENTRY_SCAN);
        if page.outcome == TailOutcome::ReadError {
            return self.reanchor_older_page(max_entries, max_bytes);
        }
        if page.entries.is_empty() {
            self.older_end_offset = 0;
            self.anchor = None;
            return (0, page.bytes_scanned);
        }
        let added = page.entries.len();
        self.older_end_offset = page.older_end_offset;
        self.anchor = page.anchor;
        self.entries.splice(0..0, page.entries);
        self.loaded_len += added;
        if let Some(c) = self.cursor.as_mut() {
            *c += added;
        }
        (added, page.bytes_scanned)
    }

    /// `text` as the newest entry, unless it already is; also appended to the history file when
    /// `persist` (see [`App::history_persists`]).
    pub(super) fn record(&mut self, text: &str, persist: bool) {
        if self.entries.last().map(String::as_str) != Some(text) {
            self.entries.push(text.to_string());
            if persist {
                append_history_at(&self.path, text);
            }
        }
    }

    /// Stop browsing.
    pub(in crate::app) fn reset(&mut self) {
        self.cursor = None;
    }

    /// ↑ was pressed and an entry is shown.
    pub(in crate::app) fn browsing(&self) -> bool {
        self.cursor.is_some()
    }

    /// ↑: the next older entry (the newest when browsing starts, keeping `current_raw()` as the
    /// draft); None with no history.
    pub(super) fn prev(&mut self, current_raw: impl FnOnce() -> String) -> Option<String> {
        if self.entries.is_empty() && self.load_older_page(OLDER_PAGE_ENTRIES, OLDER_PAGE_BYTES).0 == 0 {
            return None;
        }
        let idx = match self.cursor {
            None => {
                self.draft = current_raw();
                self.entries.len() - 1
            }
            Some(0) => {
                let (added, _) = self.load_older_page(OLDER_PAGE_ENTRIES, OLDER_PAGE_BYTES);
                if added > 0 { added - 1 } else { 0 }
            }
            Some(i) => i - 1,
        };
        self.cursor = Some(idx);
        Some(self.entries[idx].clone())
    }

    /// ↓: the next newer entry, or the draft past the newest one.
    pub(super) fn next(&mut self) -> HistNav {
        let Some(i) = self.cursor else { return HistNav::Stay };
        if i + 1 < self.entries.len() {
            self.cursor = Some(i + 1);
            HistNav::Recall(self.entries[i + 1].clone())
        } else {
            self.cursor = None;
            HistNav::Draft(std::mem::take(&mut self.draft))
        }
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.older_end_offset == 0
    }

    /// Ctrl+R's list: newest first, each entry once, at most 500.
    fn search_entries(&mut self) -> Vec<String> {
        let mut scanned = 0usize;
        while self.older_end_offset > 0 && scanned < SEARCH_SCAN_BYTES {
            let unique = self.entries.iter().collect::<std::collections::HashSet<_>>().len();
            if unique >= SEARCH_HISTORY_LIMIT {
                break;
            }
            let (added, bytes) = self.load_older_page(OLDER_PAGE_ENTRIES, OLDER_PAGE_BYTES);
            scanned = scanned.saturating_add(bytes.max(1));
            if added == 0 {
                break;
            }
        }
        let mut seen = std::collections::HashSet::new();
        self.entries.iter().rev().filter(|h| seen.insert((*h).clone())).take(SEARCH_HISTORY_LIMIT).cloned().collect()
    }
}

impl App {
    /// Ctrl+C on a draft:
    /// the draft goes into the history first and the editor's undo (Ctrl+_) brings it back.
    pub(super) fn clear_draft(&mut self) {
        let text = self.ed().text();
        // a bare `!` / `!!` (shell mode, nothing typed) is no entry worth keeping
        if !matches!(text.trim(), "" | "!" | "!!") {
            let persist = self.history_persists();
            self.history.record(&text, persist);
        }
        self.history.reset();
        self.bump_draft_generation();
        self.ed().clear_undoable();
        self.sync_editor_state();
    }

    /// Ctrl+R: reverse history search. Reuses the filterable select popup:
    /// type to filter, Enter puts the entry in the editor.
    pub(super) fn history_search(&mut self) {
        let ui = self.ui.clone();
        let tr = ui.i18n.bind(mare_shared::i18n::CORE_NS);
        if self.history.is_empty() {
            self.push_notice((tr.tr("No history yet").into_owned(), "info".into(), Instant::now()));
            return;
        }
        let entries: Vec<String> = self.history.search_entries();
        let items =
            entries.iter().map(|h| SelectItem { label: h.replace('\n', " ⏎ "), ..Default::default() }).collect();
        let (tx, rx) = oneshot::channel();
        if self.select.active() {
            self.leave_select_mode();
        }
        self.reset_select_row_failures();
        self.set_modal(Some(Modal::Select {
            title: tr.tr("Search history (type to filter)").into_owned(),
            title_right: vec![],
            split: Default::default(),
            items,
            filter: crate::app::view::modal::search_editor(""),
            selected: 0,
            multi: false,
            accept_label: None,
            allow_search: true,
            tabs: vec![],
            tab: 0,
            kind: "list".into(),
            keys: vec![],
            body: vec![],
            body_scroll: 0,
            body_scroll_max: None,
            preview_scroll: 0,
            preview_scroll_max: None,
            preview_hidden: false,
            searching: true,
            vim: false,
            count: 0,
            highlight: None,
            last_hl: None,
            reply: Some(tx),
            token: 0,
            modal_id: 0,
            list_rev: 0,
            filter_cache: SelectFilterCache::default(),
            approval: false,
            approval_subagent_id: None,
            drawn: false,
        }));
        let app_tx = self.app_tx.clone();
        tokio::task::spawn_local(async move {
            if let Ok(Ok(r)) = rx.await
                && let Some(text) = entries.get(r.index)
            {
                let _ = app_tx.send(AppMsg::SetEditor(text.clone()));
            }
        });
    }
}
