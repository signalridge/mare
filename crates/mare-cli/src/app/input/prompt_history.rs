//! Prompt history: the history file, Ctrl+R search, a cleared draft kept.

use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};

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
const COMPACT_READ_CAP_BYTES: usize = 2 * 1024 * 1024;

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

fn history_path() -> std::path::PathBuf {
    mare_shared::paths::state_dir().join("history.jsonl")
}

fn history_lock_path(path: &std::path::Path) -> std::path::PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "history.jsonl".into());
    path.with_file_name(format!("{name}.lock"))
}

struct TailPage {
    entries: Vec<String>,
    older_end_offset: u64,
    file_id: Option<FileIdentity>,
    bytes_scanned: usize,
}

/// Read up to `max_entries` newest JSONL prompt entries ending at `end_offset` (or EOF when
/// `None`) without scanning earlier bytes of the file.
fn read_tail_page(
    path: &std::path::Path,
    end_offset: Option<u64>,
    expected_id: Option<FileIdentity>,
    max_entries: usize,
    max_bytes: usize,
) -> TailPage {
    let empty = TailPage { entries: Vec::new(), older_end_offset: 0, file_id: None, bytes_scanned: 0 };
    let Ok(mut file) = std::fs::File::open(path) else {
        return empty;
    };
    let Ok(meta) = file.metadata() else {
        return empty;
    };
    let id = file_identity(&meta);
    if let Some(prev_id) = expected_id
        && prev_id != id
    {
        return empty;
    }
    let file_len = meta.len();
    let mut cursor_end = match end_offset {
        Some(end) if end <= file_len => end,
        Some(_) => return empty,
        None => file_len,
    };
    if cursor_end == 0 {
        return TailPage { entries: Vec::new(), older_end_offset: 0, file_id: Some(id), bytes_scanned: 0 };
    }

    let mut total_scanned = 0usize;
    while cursor_end > 0 && total_scanned < SEARCH_SCAN_BYTES.max(max_bytes) {
        let mut window = max_bytes.min(cursor_end as usize);
        let mut start = cursor_end - window as u64;
        let mut buf = Vec::new();
        loop {
            buf.resize(window, 0);
            if file.seek(SeekFrom::Start(start)).is_err() || file.read_exact(&mut buf).is_err() {
                return empty;
            }
            if start == 0 || buf.contains(&b'\n') || window >= MAX_SINGLE_ENTRY_SCAN {
                break;
            }
            let next_window = (window.saturating_mul(2)).min(MAX_SINGLE_ENTRY_SCAN).min(cursor_end as usize);
            if next_window == window {
                break;
            }
            window = next_window;
            start = cursor_end - window as u64;
        }
        total_scanned = total_scanned.saturating_add(buf.len());

        let first_complete = if start == 0 {
            0
        } else {
            match buf.iter().position(|&b| b == b'\n') {
                Some(nl) => nl + 1,
                None => {
                    cursor_end = start;
                    continue;
                }
            }
        };

        let mut parsed: Vec<(u64, String)> = Vec::new();
        let mut rel = first_complete;
        for raw_line in buf[first_complete..].split(|&b| b == b'\n') {
            let line_start = start + rel as u64;
            rel += raw_line.len() + 1;
            let trimmed = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(text) = serde_json::from_slice::<String>(trimmed) {
                parsed.push((line_start, text));
            }
        }

        if !parsed.is_empty() {
            let older_end = if parsed.len() > max_entries {
                let drop_n = parsed.len() - max_entries;
                let cut_off = parsed[drop_n].0;
                parsed.drain(..drop_n);
                cut_off
            } else {
                start + first_complete as u64
            };
            return TailPage {
                entries: parsed.into_iter().map(|(_, s)| s).collect(),
                older_end_offset: older_end,
                file_id: Some(id),
                bytes_scanned: total_scanned,
            };
        }

        cursor_end = start + first_complete as u64;
        if start == 0 {
            break;
        }
    }

    TailPage { entries: Vec::new(), older_end_offset: 0, file_id: Some(id), bytes_scanned: total_scanned }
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
    // Bound the compaction read on pathologically large files while retaining the newest unique entries.
    let page =
        read_tail_page(path, None, None, COMPACT_THRESHOLD_LINES.max(MAX_PERSISTED_ENTRIES), COMPACT_READ_CAP_BYTES);
    let mut seen = std::collections::HashSet::new();
    let mut kept_rev = Vec::with_capacity(page.entries.len().min(MAX_PERSISTED_ENTRIES));
    for entry in page.entries.into_iter().rev() {
        if seen.insert(entry.clone()) {
            kept_rev.push(entry);
            if kept_rev.len() >= MAX_PERSISTED_ENTRIES {
                break;
            }
        }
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

fn append_history_at(path: &std::path::Path, s: &str) {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty())
        && mare_shared::private::create_dir_all(dir).is_err()
    {
        return;
    }
    let lock_path = history_lock_path(path);
    let _guard = mare_shared::private::lock_file_blocking(
        &lock_path,
        Some(Duration::from_secs(2)),
        Duration::from_millis(5),
        true,
        None,
    )
    .ok();
    if let Ok(mut f) = mare_shared::private::open(std::fs::OpenOptions::new().create(true).append(true), path) {
        let _ = writeln!(f, "{}", serde_json::to_string(s).unwrap_or_default());
    }
    if _guard.is_some() {
        compact_history_locked(path);
    }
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
        h.record("prompt-5001");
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
        assert!(entries.len() <= MAX_PERSISTED_ENTRIES + 400, "file stayed bounded: {}", entries.len());
        for worker in 0..4 {
            assert!(
                entries.iter().any(|e| e == &format!("worker-{worker}-msg-99")),
                "final entry from worker {worker} must survive concurrent compaction"
            );
        }
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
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
    older_end_offset: u64,
    file_id: Option<FileIdentity>,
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

    fn load_from(path: std::path::PathBuf) -> Self {
        let page = read_tail_page(&path, None, None, STARTUP_PAGE_ENTRIES, STARTUP_PAGE_BYTES);
        Self {
            path,
            entries: page.entries,
            older_end_offset: page.older_end_offset,
            file_id: page.file_id,
            cursor: None,
            draft: String::new(),
        }
    }

    fn load_older_page(&mut self, max_entries: usize, max_bytes: usize) -> (usize, usize) {
        if self.older_end_offset == 0 {
            return (0, 0);
        }
        let page = read_tail_page(&self.path, Some(self.older_end_offset), self.file_id, max_entries, max_bytes);
        if page.entries.is_empty() {
            self.older_end_offset = 0;
            return (0, page.bytes_scanned);
        }
        let added = page.entries.len();
        self.older_end_offset = page.older_end_offset;
        self.entries.splice(0..0, page.entries);
        if let Some(c) = self.cursor.as_mut() {
            *c += added;
        }
        (added, page.bytes_scanned)
    }

    /// `text` as the newest entry (and in the history file), unless it already is.
    pub(super) fn record(&mut self, text: &str) {
        if self.entries.last().map(String::as_str) != Some(text) {
            self.entries.push(text.to_string());
            append_history_at(&self.path, text);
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
            self.history.record(&text);
        }
        self.history.reset();
        self.bump_draft_generation();
        self.ed().clear_undoable();
        self.sync_editor_state();
    }

    /// Ctrl+R: reverse history search. Reuses the filterable select popup:
    /// type to filter, Enter puts the entry in the editor.
    pub(super) fn history_search(&mut self) {
        if self.history.is_empty() {
            self.push_notice(("No history yet".into(), "info".into(), Instant::now()));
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
            title: "Search history (type to filter)".into(),
            title_right: vec![],
            split: Default::default(),
            items,
            filter: String::new(),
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
