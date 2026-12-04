use super::*;

fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
}

#[test]
fn detection_follows_env_then_probe() {
    assert_eq!(detect(&env(&[("KITTY_WINDOW_ID", "1")]), None, &[]), Protocol::Kitty);
    // tmux / Zellij off even inside kitty; herdr/rex and TERM_PROGRAM win over leaked iTerm variables
    assert_eq!(detect(&env(&[("KITTY_WINDOW_ID", "1"), ("TMUX", "x")]), None, &[]), Protocol::None);
    assert_eq!(detect(&env(&[("ZELLIJ", "0")]), None, &[4]), Protocol::None);
    assert_eq!(detect(&env(&[("TERM_PROGRAM", "herdr"), ("ITERM_SESSION_ID", "w")]), None, &[]), Protocol::Kitty);
    assert_eq!(detect(&env(&[("TERM_PROGRAM", "rex"), ("ITERM_SESSION_ID", "w")]), None, &[]), Protocol::Kitty);
    assert_eq!(detect(&env(&[("TERM_PROGRAM", "kitty"), ("ITERM_SESSION_ID", "w")]), None, &[]), Protocol::Kitty);
    assert_eq!(detect(&env(&[("TERM_PROGRAM", "iTerm.app")]), None, &[]), Protocol::Iterm2);
    // unknown terminal: XTVERSION, then DA1 attribute 4 (sixel)
    assert_eq!(detect(&env(&[]), Some("WezTerm 20240203"), &[]), Protocol::Kitty);
    assert_eq!(detect(&env(&[]), Some("foot(1.16)"), &[62, 4, 22]), Protocol::Sixel);
    assert_eq!(detect(&env(&[]), None, &[62, 22]), Protocol::None);
}

#[test]
fn fit_keeps_aspect_and_limits() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    set_cell_px(9, 18);
    // 90×90 px at 9×18 cells: 10 cols × 5 rows
    assert_eq!(fit(90, 90, 80, 20), (10, 5));
    // wide image limited by columns, tall image by rows
    assert_eq!(fit(9000, 900, 40, 20).0, 40);
    assert_eq!(fit(90, 9000, 40, 10).1, 10);
}

fn tiny() -> Vec<u8> {
    let mut img = image::RgbaImage::new(4, 4);
    for (x, y, p) in img.enumerate_pixels_mut() {
        *p = image::Rgba([(x * 60) as u8, (y * 60) as u8, 128, 255]);
    }
    png_bytes(&DynamicImage::ImageRgba8(img)).unwrap()
}

#[test]
fn kitty_chunks_and_ids() {
    let png = tiny();
    let one = encode_kitty(&png, 2, 1, 7);
    assert_eq!(one.len(), 1);
    assert!(one[0].starts_with("\x1b_Ga=T,f=100,q=2,C=1,c=2,r=1,i=7,p=1;") && one[0].ends_with("\x1b\\"));
    let big = vec![0u8; 10_000];
    let chunks = encode_kitty(&big, 3, 2, 9);
    assert!(chunks.len() > 1);
    assert!(chunks[0].contains(",m=1;") && chunks.last().unwrap().starts_with("\x1b_Gm=0;"));
    assert_eq!(image_id(&png), image_id(&png));
}

#[test]
fn placeholder_without_protocol_and_rows_with_one() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("t.png");
    std::fs::write(&p, tiny()).unwrap();
    let src = Source::Path(p.to_string_lossy().to_string());
    set_protocol(Protocol::None);
    let ph = render_when_ready(&src, 10, 40);
    assert_eq!(ph.len(), 1);
    assert_eq!(ph[0].plain(), "[image: t.png 4×4]");
    let bytes_ph = render(&Source::Bytes(tiny().into()), 10, 40, 40, &t);
    assert_eq!(bytes_ph.len(), 1);
    assert!(
        bytes_ph[0].plain().starts_with("[image: ") && bytes_ph[0].plain().ends_with(" 4×4]"),
        "bytes placeholder should include dimensions: {:?}",
        bytes_ph[0].plain()
    );
    set_cell_px(2, 2); // a 4×4 image → 2×2 cells
    set_protocol(Protocol::Kitty);
    let lines = {
        let _b = blocking();
        render(&src, 10, 40, 40, &t)
    };
    assert_eq!(lines.len(), 2);
    let raw = lines[1].raw.as_deref().unwrap();
    assert!(raw.starts_with("\r\x1b[1A\x1b_G") && raw.ends_with("\x1b\\\x1b[1B"), "{raw:?}");
    assert!(super::super::out::image_allowed(&raw.as_bytes()[5..raw.len() - 4]));
    set_protocol(Protocol::None);
    set_cell_px(9, 18);
}

/// Byte snapshots of what each protocol writes for a fixed 4×4 picture in 2×2 cells: cursor
/// moves, the sequence itself, and the move back.
#[test]
fn protocol_bytes_snapshots() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    set_cell_px(2, 2);
    let src = Source::Bytes(tiny().into());
    for proto in [Protocol::Kitty, Protocol::Iterm2, Protocol::Sixel] {
        set_protocol(proto);
        let lines = {
            let _b = blocking();
            render(&src, 10, 40, 40, &t)
        };
        assert_eq!(lines.len(), 2, "{proto:?}: 2 rows reserved");
        assert!(lines[0].raw.is_none() && lines[0].plain().is_empty());
        let raw = lines[1].raw.as_deref().unwrap();
        insta::assert_snapshot!(format!("bytes_{}", proto.name()), format!("{raw:?}"));
    }
    set_protocol(Protocol::None);
    set_cell_px(9, 18);
}

#[test]
fn kitty_ids_are_read_back_from_placements_only() {
    let png = tiny();
    let seqs = encode_kitty(&png, 2, 1, 42).concat();
    assert_eq!(kitty_ids(&format!("\r\x1b[1A{seqs}\x1b[1B")).collect::<Vec<_>>(), [42]);
    assert_eq!(kitty_ids(&kitty_delete(42)).count(), 0);
    let chunked = encode_kitty(&vec![0u8; 10_000], 3, 2, 9).concat();
    assert_eq!(kitty_ids(&chunked).collect::<Vec<_>>(), [9]);
}

/// Wait (bounded) until the queue has prepared `src` at this size: draw frames the way the UI
/// loop does after [`ready`] until the placeholder is gone.
fn render_when_ready(src: &Source, max_rows: usize, max_cols: usize) -> Vec<Line> {
    let t = Theme::default();
    let end = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let before = waited();
        let lines = render(src, max_rows, max_cols, max_cols, &t);
        if waited() == before {
            return lines;
        }
        assert!(std::time::Instant::now() < end, "never prepared");
        std::thread::yield_now();
    }
}

// ---- a controllable worker: pictures tagged `gated` wait in `prepare` until the gate opens

static GATE: Mutex<bool> = Mutex::new(false);
static GATE_CV: std::sync::Condvar = std::sync::Condvar::new();
static GATE_ENTERED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static GATE_THREAD: Mutex<Option<std::thread::ThreadId>> = Mutex::new(None);

static HEADER_GATE: Mutex<bool> = Mutex::new(false);
static HEADER_GATE_CV: std::sync::Condvar = std::sync::Condvar::new();
static HEADER_GATE_ENTERED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static HEADER_GATE_THREAD: Mutex<Option<std::thread::ThreadId>> = Mutex::new(None);

static META_GATE: Mutex<bool> = Mutex::new(false);
static META_GATE_CV: std::sync::Condvar = std::sync::Condvar::new();
static META_GATE_ENTERED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

static RECHECK_GATE: Mutex<bool> = Mutex::new(false);
static RECHECK_GATE_CV: std::sync::Condvar = std::sync::Condvar::new();
static RECHECK_GATE_ENTERED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

static SAMPLE_GATE: Mutex<bool> = Mutex::new(false);
static SAMPLE_GATE_CV: std::sync::Condvar = std::sync::Condvar::new();
static SAMPLE_GATE_ENTERED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TestEvent {
    HeaderDone,
    HeaderTransient(u8),
    HeaderDropped,
    HeaderRecheckDone(RevalidateResult),
    EncodeDone,
    EncodeTransient(u8),
    EncodeDropped,
    EncodeRecheckDone(RevalidateResult),
}

type PathSubList = Vec<(u64, std::sync::mpsc::Sender<TestEvent>)>;
type PathEventSubs = Mutex<std::collections::HashMap<String, PathSubList>>;
type WakeSubs = Mutex<Vec<(u64, std::sync::mpsc::Sender<()>)>>;

static PATH_EVENT_SUBS: LazyLock<PathEventSubs> = LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));
static PATH_SUB_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) struct PathEventRx {
    path: String,
    id: u64,
    rx: std::sync::mpsc::Receiver<TestEvent>,
}

impl PathEventRx {
    pub(crate) fn recv_until(&self, pred: impl Fn(&TestEvent) -> bool, timeout: std::time::Duration) -> TestEvent {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for path event on {}", self.path);
            let ev =
                self.rx.recv_timeout(rem).unwrap_or_else(|e| panic!("path event wait failed on {}: {e}", self.path));
            if pred(&ev) {
                return ev;
            }
        }
    }
}

impl Drop for PathEventRx {
    fn drop(&mut self) {
        let mut g = PATH_EVENT_SUBS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(vec) = g.get_mut(&self.path) {
            vec.retain(|(id, _)| *id != self.id);
            if vec.is_empty() {
                g.remove(&self.path);
            }
        }
    }
}

pub(crate) fn subscribe_path_events(path: &str) -> PathEventRx {
    let (tx, rx) = std::sync::mpsc::channel();
    let id = PATH_SUB_ID.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    PATH_EVENT_SUBS.lock().unwrap_or_else(|e| e.into_inner()).entry(path.to_string()).or_default().push((id, tx));
    PathEventRx { path: path.to_string(), id, rx }
}

pub(crate) fn emit_path_event(path: &str, event: TestEvent) {
    let subs = PATH_EVENT_SUBS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(list) = subs.get(path) {
        for (_, tx) in list {
            let _ = tx.send(event);
        }
    }
}

static DELAYED_WAKE_SUBS: LazyLock<WakeSubs> = LazyLock::new(|| Mutex::new(Vec::new()));

pub(crate) struct DelayedWakeRx {
    id: u64,
    rx: std::sync::mpsc::Receiver<()>,
}

impl DelayedWakeRx {
    pub(crate) fn recv_timeout(&self, timeout: std::time::Duration) {
        self.rx.recv_timeout(timeout).expect("timed out waiting for delayed wake notification");
    }
}

impl Drop for DelayedWakeRx {
    fn drop(&mut self) {
        DELAYED_WAKE_SUBS.lock().unwrap_or_else(|e| e.into_inner()).retain(|(id, _)| *id != self.id);
    }
}

pub(crate) fn subscribe_delayed_wake() -> DelayedWakeRx {
    let (tx, rx) = std::sync::mpsc::channel();
    let id = PATH_SUB_ID.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    DELAYED_WAKE_SUBS.lock().unwrap_or_else(|e| e.into_inner()).push((id, tx));
    DelayedWakeRx { id, rx }
}

pub(super) fn emit_delayed_wake() {
    let subs = DELAYED_WAKE_SUBS.lock().unwrap_or_else(|e| e.into_inner());
    for (_, tx) in subs.iter() {
        let _ = tx.send(());
    }
}

fn wait_gate(gate: &Mutex<bool>, cv: &std::sync::Condvar, entered: &std::sync::atomic::AtomicUsize) {
    let g = gate.lock().unwrap_or_else(|e| e.into_inner());
    if *g {
        entered.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        cv.notify_all();
    }
    drop(cv.wait_while(g, |closed| *closed).unwrap_or_else(|e| e.into_inner()));
}

/// Called by `prepare` before decoding (tests only).
pub(super) fn gate(src: &Source) {
    if matches!(src, Source::Bytes(b) if b.ends_with(b"gated"))
        || matches!(src, Source::Path(p) if p.ends_with("-gated.png") || p.contains("-allgated"))
    {
        *GATE_THREAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::thread::current().id());
        wait_gate(&GATE, &GATE_CV, &GATE_ENTERED);
    }
}

/// Called by `image_header::probe_path_dimensions` (tests only).
pub(crate) fn gate_header(path: &str) {
    if path.ends_with("-hdrgated.png") || path.contains("-allgated") {
        *HEADER_GATE_THREAD.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::thread::current().id());
        wait_gate(&HEADER_GATE, &HEADER_GATE_CV, &HEADER_GATE_ENTERED);
    }
}

/// Called by revalidation workers only (tests only).
pub(crate) fn gate_recheck(path: &str) {
    if path.contains("-recheckgated") {
        wait_gate(&RECHECK_GATE, &RECHECK_GATE_CV, &RECHECK_GATE_ENTERED);
    }
}

/// Called by metadata recheck workers (tests only).
pub(crate) fn gate_meta(path: &str) {
    if path.contains("-metagated") {
        wait_gate(&META_GATE, &META_GATE_CV, &META_GATE_ENTERED);
    }
}

/// Called by error-sample recheck workers (tests only).
pub(crate) fn gate_sample(path: &str) {
    if path.contains("-samplegated") {
        wait_gate(&SAMPLE_GATE, &SAMPLE_GATE_CV, &SAMPLE_GATE_ENTERED);
    }
}

/// Closes the gate; dropping it opens it again.
struct Closed;
fn close_gate() -> Closed {
    *GATE.lock().unwrap() = true;
    Closed
}
impl Drop for Closed {
    fn drop(&mut self) {
        *GATE.lock().unwrap_or_else(|e| e.into_inner()) = false;
        GATE_CV.notify_all();
    }
}

struct HeaderClosed;
fn close_header_gate() -> HeaderClosed {
    *HEADER_GATE.lock().unwrap() = true;
    HeaderClosed
}
impl Drop for HeaderClosed {
    fn drop(&mut self) {
        *HEADER_GATE.lock().unwrap_or_else(|e| e.into_inner()) = false;
        HEADER_GATE_CV.notify_all();
    }
}

struct MetaClosed;
fn close_meta_gate() -> MetaClosed {
    *META_GATE.lock().unwrap() = true;
    MetaClosed
}
impl Drop for MetaClosed {
    fn drop(&mut self) {
        *META_GATE.lock().unwrap_or_else(|e| e.into_inner()) = false;
        META_GATE_CV.notify_all();
    }
}

struct RecheckClosed;
fn close_recheck_gate() -> RecheckClosed {
    *RECHECK_GATE.lock().unwrap() = true;
    RecheckClosed
}
impl Drop for RecheckClosed {
    fn drop(&mut self) {
        *RECHECK_GATE.lock().unwrap_or_else(|e| e.into_inner()) = false;
        RECHECK_GATE_CV.notify_all();
    }
}

struct SampleClosed;
fn close_sample_gate() -> SampleClosed {
    *SAMPLE_GATE.lock().unwrap() = true;
    SampleClosed
}
impl Drop for SampleClosed {
    fn drop(&mut self) {
        *SAMPLE_GATE.lock().unwrap_or_else(|e| e.into_inner()) = false;
        SAMPLE_GATE_CV.notify_all();
    }
}

fn wait_until_entered(entered: &std::sync::atomic::AtomicUsize, prev: usize) {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while entered.load(std::sync::atomic::Ordering::Acquire) == prev {
        assert!(std::time::Instant::now() < end, "worker never reached closed gate");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// A `w`×`h` PNG of its own (`tag` follows IEND, so no other test has it cached).
fn pic(w: u32, h: u32, tag: &str) -> Source {
    let img = image::RgbaImage::from_fn(w, h, |x, y| {
        image::Rgba([(x as u8).wrapping_mul(9), (y as u8).wrapping_mul(7), 99, 255])
    });
    let mut png = png_bytes(&DynamicImage::ImageRgba8(img)).unwrap();
    png.extend_from_slice(tag.as_bytes());
    Source::Bytes(png.into())
}

/// While a picture is being prepared its final rows are reserved, blank (from the header's
/// size, before any decode); the prepared picture takes exactly those rows, so nothing on
/// screen moves when it arrives.
#[test]
fn the_reserved_rows_are_the_final_rows() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    set_protocol(Protocol::Kitty);
    let cases = [(4, 4, (2, 2), 10, 40), (90, 30, (9, 18), 20, 8), (40, 200, (3, 7), 6, 30), (500, 77, (8, 16), 9, 12)];
    for (n, (w, h, (cw, ch), max_rows, max_cols)) in cases.into_iter().enumerate() {
        set_cell_px(cw, ch);
        let src = pic(w, h, &format!("reserve-{n}-gated"));
        let reserved = {
            let _closed = close_gate();
            let before = waited();
            let r = render(&src, max_rows, max_cols, max_cols, &t);
            assert_eq!(waited(), before + 1, "case {n}: still being prepared");
            r
        };
        assert!(reserved.iter().all(|l| l.raw.is_none() && l.plain().is_empty()), "case {n}: blank");
        let fin = render_when_ready(&src, max_rows, max_cols);
        assert_eq!(reserved.len(), fin.len(), "case {n}: {w}×{h} at {cw}×{ch}");
        assert!(fin.last().unwrap().raw.is_some());
    }
    set_protocol(Protocol::None);
    set_cell_px(9, 18);
}

/// One text line instead of reserved rows when the header can't be read, the room is too
/// narrow, or there's no protocol — none of them waits for anything.
#[test]
fn unreadable_narrow_or_no_protocol_is_one_text_line() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    set_cell_px(2, 2);
    set_protocol(Protocol::Kitty);
    let before = unsettled();
    let garbage = Source::Bytes(b"no header here".to_vec().into());
    let l = render(&garbage, 10, 40, 40, &t);
    assert_eq!((l.len(), l[0].plain().as_str()), (1, "[image: 14 bytes]"));
    let l = render(&pic(40, 40, "narrow"), 10, MIN_COLS - 1, 40, &t);
    assert!(l.len() == 1 && l[0].plain().starts_with("[image: "));
    set_protocol(Protocol::None);
    let l = render(&pic(40, 40, "none"), 10, 40, 40, &t);
    assert!(l.len() == 1 && l[0].plain().starts_with("[image: "));
    assert_eq!(unsettled(), before);
    set_cell_px(9, 18);
}

/// The draw path doesn't decode: once the queue has stored a picture, the next
/// draw has its rows; the same picture at a new cell size is queued again, never the old
/// encoding; the scrollback rebuild waits in place.
#[test]
fn a_picture_is_requeued_at_a_new_cell_size() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    set_cell_px(2, 2);
    set_protocol(Protocol::Kitty);
    let src = pic(4, 4, "resize");
    let lines = render_when_ready(&src, 10, 40);
    assert_eq!(lines.len(), 2, "4×4 px at 2×2 cells");
    assert!(lines[1].raw.as_deref().unwrap().contains("c=2,r=2,"));
    // a cell-size change: a new key, prepared again at the new size
    set_cell_px(4, 4);
    let lines = render_when_ready(&src, 10, 40);
    assert_eq!(lines.len(), 1, "4×4 px at 4×4 cells");
    assert!(lines[0].raw.as_deref().unwrap().contains("c=1,r=1,"));
    set_cell_px(1, 1);
    let before = waited();
    let lines = {
        let _b = blocking();
        render(&src, 10, 40, 40, &t)
    };
    assert_eq!((waited(), lines.len()), (before, 4));
    set_protocol(Protocol::None);
    set_cell_px(9, 18);
}

/// Committing: a block waits for its pictures up to the limit, then is drawn
/// with text for the ones not ready and committed; a picture that fails is text at once.
#[test]
fn a_failed_or_late_picture_is_text_and_the_block_commits() {
    use super::super::image_hold::{Hold, set_wait_limit};
    use std::time::{Duration, Instant};
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    set_cell_px(2, 2);
    set_protocol(Protocol::Kitty);
    // late: the worker is held; under the limit the block stays live with its rows reserved
    let late = pic(4, 4, "late-gated");
    let mut hold = Hold::default();
    let closed = close_gate();
    set_wait_limit(Duration::from_secs(3600));
    let t0 = Instant::now();
    let (l, done) = hold.draw(1, t0, || render(&late, 10, 40, 40, &t));
    assert!(!done && l.len() == 2 && l.iter().all(|l| l.plain().is_empty()));
    let (_, done) = hold.draw(1, t0 + Duration::from_secs(10), || render(&late, 10, 40, 40, &t));
    assert!(!done, "within the limit");
    // past the limit: text, and it may commit
    set_wait_limit(Duration::from_millis(50));
    let (l, done) = hold.draw(1, t0 + Duration::from_secs(10), || render(&late, 10, 40, 40, &t));
    assert!(done, "past the limit");
    assert_eq!(l.len(), 1);
    assert!(l[0].plain().starts_with("[image: "));
    // the wait is per block: another block starts its own
    let (_, done) = hold.draw(2, t0 + Duration::from_secs(10), || render(&late, 10, 40, 40, &t));
    assert!(!done);
    drop(closed);
    // it was still prepared in the background
    assert_eq!(render_when_ready(&late, 10, 40).len(), 2);
    // failed: the header reads, the pixels don't decode — text with the reason, no wait
    let broken = {
        let Source::Bytes(b) = pic(4, 4, "") else { unreachable!() };
        let mut b = b.to_vec();
        let n = b.len();
        for x in &mut b[n - 20..n - 12] {
            *x ^= 0xff;
        }
        Source::Bytes(b.into())
    };
    set_wait_limit(Duration::from_secs(3600));
    let end = Instant::now() + Duration::from_secs(60);
    let l = loop {
        let (l, done) = hold.draw(3, Instant::now(), || render(&broken, 10, 40, 40, &t));
        if done {
            break l;
        }
        assert!(Instant::now() < end, "never failed");
        std::thread::yield_now();
    };
    assert_eq!(l.len(), 1);
    assert!(l[0].plain().starts_with("[image: ") && l[0].plain().contains(" — "), "{:?}", l[0].plain());
    set_wait_limit(Duration::from_secs(5));
    set_protocol(Protocol::None);
    set_cell_px(9, 18);
}

/// More pictures in one block than the encode cache holds keep evicting each other, so the
/// block never has them all at once: the limit still lets it commit.
#[test]
fn a_block_with_more_pictures_than_the_cache_commits() {
    use super::super::image_hold::{Hold, set_wait_limit};
    use std::time::{Duration, Instant};
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    set_cell_px(2, 2);
    set_protocol(Protocol::Kitty);
    let srcs: Vec<Source> = (0..CACHE_MAX.get() + 8).map(|n| pic(4, 4, &format!("many-{n}"))).collect();
    set_wait_limit(Duration::from_millis(200));
    let mut hold = Hold::default();
    let end = Instant::now() + Duration::from_secs(60);
    let lines = loop {
        let (l, done) =
            hold.draw(7, Instant::now(), || srcs.iter().flat_map(|s| render(s, 10, 40, 40, &t)).collect::<Vec<_>>());
        if done {
            break l;
        }
        assert!(Instant::now() < end, "never committed");
        std::thread::yield_now();
    };
    // every picture is there: drawn, or one text line
    let text = lines.iter().filter(|l| l.plain().starts_with("[image: ")).count();
    let drawn = lines.iter().filter(|l| l.raw.is_some()).count();
    assert_eq!(text + drawn, srcs.len());
    set_wait_limit(Duration::from_secs(5));
    set_protocol(Protocol::None);
    set_cell_px(9, 18);
}

/// Many pictures drawn in one frame are all queued, none dropped, and all of them arrive.
#[test]
fn a_burst_of_pictures_all_arrive() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    set_cell_px(2, 2);
    set_protocol(Protocol::Kitty);
    let srcs: Vec<Source> = (0..8).map(|n| pic(4, 4, &format!("burst-{n}"))).collect();
    for s in &srcs {
        render(s, 10, 40, 40, &t);
    }
    for s in &srcs {
        assert_eq!(render_when_ready(s, 10, 40).len(), 2);
    }
    set_protocol(Protocol::None);
    set_cell_px(9, 18);
}

#[test]
fn streaming_markdown_does_not_cache_a_pending_picture_or_failure() {
    use crate::markdown::StreamingMarkdown;
    use std::time::{Duration, Instant};

    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!("mare-stream-image-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let theme = Theme::default();
    set_protocol(Protocol::Kitty);
    set_cell_px(2, 2);
    for broken in [false, true] {
        let mut bytes = tiny();
        if broken {
            let n = bytes.len();
            for byte in &mut bytes[n - 20..n - 12] {
                *byte ^= 0xff;
            }
        }
        let path = dir.join(if broken { "bad-gated.png" } else { "ok-gated.png" });
        std::fs::write(&path, bytes).unwrap();
        let mut md = StreamingMarkdown::new();
        md.set_text(&format!("![picture]({})", path.display().to_string().replace('\\', "/")));
        let initial_generation = generation();
        let closed = close_gate();
        for _ in 0..2 {
            let before = unsettled();
            let lines = md.render(40, &theme);
            assert_eq!(unsettled(), before + 1, "every pending frame must render again");
            assert!(lines.iter().all(|line| line.raw.is_none()));
        }
        drop(closed);
        let deadline = Instant::now() + Duration::from_secs(60);
        let ready = loop {
            let before = unsettled();
            let lines = md.render(40, &theme);
            if unsettled() == before {
                break lines;
            }
            assert!(Instant::now() < deadline, "picture did not complete");
            std::thread::yield_now();
        };
        assert_eq!(generation(), initial_generation, "job completion does not bump image generation");
        if broken {
            assert!(ready.iter().any(|line| line.plain().contains("[image:") && line.plain().contains(" — ")));
        } else {
            assert!(ready.iter().any(|line| line.raw.is_some()), "prepared image placement is drawn");
        }
        assert_eq!(md.render(40, &theme), ready, "completed result stays stable");
    }
    std::fs::remove_dir_all(dir).unwrap();
    set_protocol(Protocol::None);
    set_cell_px(9, 18);
}

#[test]
fn identical_pixels_keep_independent_image_occurrences() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _blocking = blocking();
    let prior = protocol();
    set_protocol(Protocol::Kitty);
    let source = Source::Bytes(tiny().into());
    let theme = Theme::default();
    let a = render_with_id(&source, 8, 40, 80, &theme, 0x01000001);
    let b = render_with_id(&source, 8, 40, 80, &theme, 0x01000002);
    set_protocol(prior);
    let a = a.iter().find_map(|line| line.raw.as_deref()).unwrap();
    let b = b.iter().find_map(|line| line.raw.as_deref()).unwrap();
    assert_eq!(kitty_ids(a).collect::<Vec<_>>(), [0x01000001]);
    assert_eq!(kitty_ids(b).collect::<Vec<_>>(), [0x01000002]);
    assert_eq!(a.split_once(';').unwrap().1, b.split_once(';').unwrap().1);
}

#[test]
fn resource_layout_and_large_document_window_do_not_load_offscreen_images() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    set_protocol(Protocol::Kitty);
    set_cell_px(8, 16);
    let (resolver, mut requests) = mare_shared::image_resource::Resolver::register();
    let reference = mare_shared::image_resource::Reference::new(resolver.id(), "layout-only".into(), 32, 16).unwrap();
    {
        let _measure = measure_only();
        assert_eq!(render(&Source::Resource(reference), 16, 80, 80, &Theme::default()).len(), 1);
    }
    assert!(requests.try_recv().is_err(), "layout measurement queued storage IO");
    let mut nodes = vec![];
    for index in 0..1000 {
        nodes.push(mare_shared::ui::Node::Image {
            image_id: 10000 + index,
            resource: Some(
                mare_shared::image_resource::Reference::new(resolver.id(), format!("source-{index}"), 32, 16).unwrap(),
            ),
            fallback: None,
            path: None,
            bytes: None,
            max_rows: 16,
            max_cols: 80,
        });
        nodes.push(mare_shared::ui::Node::Gap(1));
    }
    let _window = window(1998, 2000);
    let lines = crate::render::render_node(&mare_shared::ui::Node::Lines(nodes), 80, &Theme::default(), 0);
    assert_eq!(lines.len(), 2000);
    assert!(lines.iter().all(|line| line.raw.is_none()));
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let _enter = rt.enter();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    let request = rt
        .block_on(async { tokio::time::timeout_at(deadline, requests.recv()).await })
        .expect("visible image was not queued")
        .expect("resolver request channel closed");
    assert_eq!(request.reference.key.as_ref(), "source-999");
    assert!(requests.try_recv().is_err(), "offscreen images were queued");
    let source = Source::Resource(request.reference.clone());
    resolver.close();
    request.complete(Err("test completed".into()));
    // the worker stores the result before `ready_notify`, whose permit is kept until awaited
    while !matches!(cached(&(source.clone(), 80, 16, Protocol::Kitty, (8, 16)), false), CacheLookup::Hit(_)) {
        rt.block_on(async { tokio::time::timeout_at(deadline, super::ready()).await })
            .expect("image worker did not settle");
    }
    set_protocol(Protocol::None);
}

#[test]
fn sixel_recomputes_rows_and_restores_cursor_safely() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    set_protocol(Protocol::Sixel);
    set_cell_px(8, 16);
    let mut img = image::RgbaImage::new(200, 200);
    for (x, y, p) in img.enumerate_pixels_mut() {
        *p = image::Rgba([(x ^ y) as u8, (x * 3) as u8, (y * 5) as u8, 255]);
    }
    let png = png_bytes(&DynamicImage::ImageRgba8(img)).unwrap();
    let enc = match prepare(&(Source::Bytes(png.into()), 10, 8, Protocol::Sixel, (8, 16))).0 {
        PreparedResult::Ready(r) => r.unwrap(),
        PreparedResult::Transient => panic!("unexpected transient result for bytes source"),
    };
    assert!(enc.rows >= 1 && enc.rows <= 8);
    // Single-row render without trailing graphics newline ends with `\r`, not `\r\x1b[1A`.
    let out = finish_encoded(
        &Encoded { rows: 1, dims: (200, 200), seqs: vec!["\x1bP9;1q#0\x1b\\".into()].into() },
        Protocol::Sixel,
        None,
    );
    let raw = out.last().and_then(|l| l.raw.as_deref()).unwrap();
    assert!(raw.ends_with('\r') && !raw.ends_with("\r\x1b[1A"), "{raw:?}");
    let out_nl = finish_encoded(
        &Encoded { rows: 1, dims: (200, 200), seqs: vec!["\x1bP9;1q#0-\x1b\\".into()].into() },
        Protocol::Sixel,
        None,
    );
    let raw_nl = out_nl.last().and_then(|l| l.raw.as_deref()).unwrap();
    assert!(raw_nl.ends_with("\r\x1b[1A"), "{raw_nl:?}");
    set_protocol(Protocol::None);
}

#[test]
fn path_image_cache_invalidates_on_overwrite_and_recovers_from_partial_write() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let pic = dir.path().join("chart.png");
    let src = Source::Path(pic.to_string_lossy().into_owned());
    let theme = Theme::default();
    set_protocol(Protocol::Kitty);
    set_cell_px(2, 2);

    // 1. Valid PNG header with corrupt pixel payload: header succeeds (4x4), full decode fails (Err).
    let mut corrupt_png =
        png_bytes(&DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(4, 4, image::Rgba([10, 200, 30, 255]))))
            .unwrap();
    let n = corrupt_png.len();
    for b in &mut corrupt_png[n - 20..n - 12] {
        *b ^= 0xff;
    }
    std::fs::write(&pic, &corrupt_png).unwrap();
    let pic_s = pic.to_string_lossy().into_owned();
    let fixed_stamp = source_stamp(&src).expect("corrupt PNG stamp");
    let _stamp_guard = override_stamp_for_test(&pic_s, fixed_stamp);
    assert_eq!(super::super::image_header::dimensions(&src), Some((4, 4)));
    {
        let _blocking = blocking();
        let lines = render(&src, 16, 40, 40, &theme);
        assert!(lines.iter().all(|l| l.raw.is_none()), "corrupt partial file must render placeholder, not graphics");
    }
    let stamp_before = source_stamp(&src).expect("before overwrite stamp");

    // 2. Overwriting the same path with a valid 4x4 PNG under an identical FileStamp must recover
    //    strictly via `err_sample` content-hash invalidation.
    let png_4x4 =
        png_bytes(&DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(4, 4, image::Rgba([10, 200, 30, 255]))))
            .unwrap();
    std::fs::write(&pic, &png_4x4).unwrap();
    let stamp_after = source_stamp(&src).expect("after overwrite stamp");
    assert_eq!(stamp_before, stamp_after, "full FileStamp must stay identical to test sample invalidation");
    assert_eq!(super::super::image_header::dimensions(&src), Some((4, 4)));
    let raw_4x4 = {
        let _blocking = blocking();
        let lines = render(&src, 16, 40, 40, &theme);
        lines.iter().find_map(|l| l.raw.as_deref().map(str::to_string)).expect("valid 4x4 PNG must render Kitty image")
    };
    assert!(raw_4x4.contains("c=2,r=2,"), "expected 2x2 cells for 4x4 at 2x2 cell_px: {raw_4x4:?}");
    drop(_stamp_guard);

    // 3. Overwriting the same path with a 4x16 PNG must update both header dimensions and encoded payload.
    let png_4x16 =
        png_bytes(&DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(4, 16, image::Rgba([220, 40, 180, 255]))))
            .unwrap();
    std::fs::write(&pic, &png_4x16).unwrap();
    assert_eq!(super::super::image_header::dimensions(&src), Some((4, 16)));
    let raw_4x16 = {
        let _blocking = blocking();
        let lines = render(&src, 16, 40, 40, &theme);
        assert_eq!(lines.len(), 8, "4x16 at 2x2 cell_px must reserve 8 rows");
        lines
            .iter()
            .find_map(|l| l.raw.as_deref().map(str::to_string))
            .expect("overwritten 4x16 PNG must render updated Kitty image")
    };
    assert!(raw_4x16.contains("c=2,r=8,"), "expected 2x8 cells for 4x16 at 2x2 cell_px: {raw_4x16:?}");
    assert_ne!(raw_4x16, raw_4x4, "overwritten image must produce a new payload");

    set_protocol(Protocol::None);
    set_cell_px(9, 18);
}

#[test]
fn sixel_encoding_preserves_dimensions_transparency_and_true_color_quantization() {
    assert!(encode_sixel(&DynamicImage::ImageRgba8(image::RgbaImage::new(0, 4))).is_none());
    assert!(encode_sixel(&DynamicImage::ImageRgba8(image::RgbaImage::new(4, 0))).is_none());

    // True-color source (>256 distinct colors) quantizes cleanly to <=256 registers and round-trips.
    let mut grad = image::RgbaImage::new(32, 16);
    for (x, y, p) in grad.enumerate_pixels_mut() {
        *p = image::Rgba([(x * 8) as u8, (y * 16) as u8, ((x + y) * 5) as u8, 255]);
    }
    let grad_sixel = encode_sixel(&DynamicImage::ImageRgba8(grad)).expect("true-color sixel");
    assert!(grad_sixel.starts_with("\x1bP9;1;0q\"1;1;32;16"), "{grad_sixel}");
    assert!(grad_sixel.ends_with("-\x1b\\"));
    let decoded_grad = icy_sixel::SixelImage::decode(grad_sixel.as_bytes()).expect("decode true-color sixel");
    assert_eq!(decoded_grad.width, 32);
    assert!(decoded_grad.height >= 16, "height={}", decoded_grad.height);
    assert_eq!(decoded_grad.aspect_ratio, icy_sixel::PixelAspectRatio::Square);
    assert_eq!(decoded_grad.background_mode, icy_sixel::BackgroundMode::Transparent);
    // Rows 0..16 hold the opaque source gradient; band padding rows 16..height stay transparent.
    for y in 0..decoded_grad.height {
        for x in 0..32 {
            let off = (y * 32 + x) * 4;
            let expected_alpha = if y < 16 { 255 } else { 0 };
            assert_eq!(decoded_grad.pixels[off + 3], expected_alpha, "at ({x},{y})");
        }
    }

    // Transparent regions stay transparent (`P2=1`, alpha == 0) while opaque pixels keep color.
    let mut alpha_img = image::RgbaImage::from_pixel(8, 6, image::Rgba([0, 0, 0, 0]));
    for y in 0..6 {
        for x in 4..8 {
            alpha_img.put_pixel(x, y, image::Rgba([220, 40, 30, 255]));
        }
    }
    let alpha_sixel = encode_sixel(&DynamicImage::ImageRgba8(alpha_img)).expect("transparent sixel");
    assert!(alpha_sixel.starts_with("\x1bP9;1;0q\"1;1;8;6"), "{alpha_sixel}");
    let decoded_alpha = icy_sixel::SixelImage::decode(alpha_sixel.as_bytes()).expect("decode transparent sixel");
    assert_eq!((decoded_alpha.width, decoded_alpha.height), (8, 6));
    assert_eq!(decoded_alpha.background_mode, icy_sixel::BackgroundMode::Transparent);
    for y in 0..6 {
        for x in 0..8 {
            let off = (y * 8 + x) * 4;
            let px = &decoded_alpha.pixels[off..off + 4];
            if x < 4 {
                assert_eq!(px[3], 0, "left half ({x},{y}) must remain transparent");
            } else {
                assert_eq!(px[3], 255, "right half ({x},{y}) must remain opaque");
                assert!(px[0] > 180 && px[1] < 80 && px[2] < 80, "unexpected color at ({x},{y}): {px:?}");
            }
        }
    }

    // All-transparent image encodes without failing.
    let empty_alpha = image::RgbaImage::from_pixel(4, 4, image::Rgba([0, 0, 0, 0]));
    let empty_sixel = encode_sixel(&DynamicImage::ImageRgba8(empty_alpha)).expect("all-transparent sixel");
    let decoded_empty = icy_sixel::SixelImage::decode(empty_sixel.as_bytes()).expect("decode all-transparent");
    assert_eq!(decoded_empty.width, 4);
    assert!(decoded_empty.height >= 4, "height={}", decoded_empty.height);
    assert!(decoded_empty.pixels.as_chunks::<4>().0.iter().all(|px| px[3] == 0));

    // Translucent pixels (alpha in 1..=127) must remain visible rather than dropped as transparent,
    // while alpha == 0 remains transparent.
    let alphas = [0u8, 1, 64, 127, 128, 255];
    let mut translucent = image::RgbaImage::new(alphas.len() as u32, 6);
    for y in 0..6 {
        for (x, &a) in alphas.iter().enumerate() {
            translucent.put_pixel(x as u32, y, image::Rgba([40, 200, 80, a]));
        }
    }
    let translucent_sixel = encode_sixel(&DynamicImage::ImageRgba8(translucent)).expect("translucent sixel");
    let decoded_translucent =
        icy_sixel::SixelImage::decode(translucent_sixel.as_bytes()).expect("decode translucent sixel");
    assert_eq!((decoded_translucent.width, decoded_translucent.height), (alphas.len(), 6));
    for y in 0..6 {
        for (x, &a) in alphas.iter().enumerate() {
            let off = (y * alphas.len() + x) * 4;
            let px = &decoded_translucent.pixels[off..off + 4];
            if a == 0 {
                assert_eq!(px[3], 0, "alpha=0 at ({x},{y}) must stay transparent");
            } else {
                assert_eq!(px[3], 255, "alpha={a} at ({x},{y}) must remain visible");
                assert!(px[1] > 150 && px[0] < 90 && px[2] < 130, "alpha={a} color at ({x},{y}): {px:?}");
            }
        }
    }
}

#[test]
fn resolve_cell_px_prefers_tty_device_pixels_for_iterm2_across_scales() {
    // 1x, 2x Retina, 3x HiDPI, fractional scale: iTerm2 prefers valid TTY device pixels over CSI 16t points.
    assert_eq!(resolve_cell_px(true, Some((10, 25)), Some((10, 25))), Some((10, 25)));
    assert_eq!(resolve_cell_px(true, Some((20, 50)), Some((10, 25))), Some((20, 50)));
    assert_eq!(resolve_cell_px(true, Some((30, 75)), Some((10, 25))), Some((30, 75)));
    assert_eq!(resolve_cell_px(true, Some((15, 37)), Some((10, 25))), Some((15, 37)));

    // Missing or zero TTY pixel dimensions fall back to valid CSI 16t metrics.
    assert_eq!(resolve_cell_px(true, None, Some((10, 25))), Some((10, 25)));
    assert_eq!(resolve_cell_px(true, Some((0, 25)), Some((10, 25))), Some((10, 25)));
    assert_eq!(resolve_cell_px(true, Some((20, 0)), Some((10, 25))), Some((10, 25)));
    assert_eq!(resolve_cell_px(true, None, Some((0, 0))), None);

    // Non-iTerm2 terminals prefer valid CSI 16t metrics and fall back to TTY metrics.
    assert_eq!(resolve_cell_px(false, Some((20, 50)), Some((10, 25))), Some((10, 25)));
    assert_eq!(resolve_cell_px(false, Some((20, 50)), None), Some((20, 50)));
    assert_eq!(resolve_cell_px(false, Some((20, 50)), Some((0, 25))), Some((20, 50)));
}

#[test]
fn iterm2_retina_uses_device_pixels_for_raster_budget_and_natural_cells() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // 2000x1000 image in 80x20 cells at 20x50 device px/cell -> 80x16 cells, 1600x800 PNG raster.
    let big = image::RgbaImage::from_pixel(2000, 1000, image::Rgba([20, 100, 200, 255]));
    let big_png = png_bytes(&DynamicImage::ImageRgba8(big)).unwrap();
    set_protocol(Protocol::Iterm2);
    set_cell_px(20, 50);
    assert_eq!(fit(2000, 1000, 80, 20), (80, 16));
    let lines = render_when_ready(&Source::Bytes(big_png.into()), 20, 80);
    assert_eq!(lines.len(), 16);
    let raw = lines[15].raw.as_deref().unwrap();
    assert!(raw.contains("width=80;height=16;"), "expected cell placement width=80;height=16: {raw:?}");
    let (_, b64_bel) = raw.split_once(':').unwrap();
    let b64 = b64_bel.split('\x07').next().unwrap();
    let decoded = image::load_from_memory(&base64::engine::general_purpose::STANDARD.decode(b64).unwrap()).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (1600, 800));

    // Small 40x50 image at 20x50 device px/cell takes natural 2x1 cells (not 4x2 from 10x25 points).
    assert_eq!(fit(40, 50, 80, 20), (2, 1));
    let small = image::RgbaImage::from_pixel(40, 50, image::Rgba([20, 100, 200, 255]));
    let small_png = png_bytes(&DynamicImage::ImageRgba8(small)).unwrap();
    let small_lines = render_when_ready(&Source::Bytes(small_png.into()), 20, 80);
    assert_eq!(small_lines.len(), 1);
    let small_raw = small_lines[0].raw.as_deref().unwrap();
    assert!(small_raw.contains("width=2;height=1;"), "expected natural 2x1 cells: {small_raw:?}");

    set_protocol(Protocol::None);
    set_cell_px(9, 18);
}

#[test]
fn inherited_outer_markers_reconcile_with_active_term_program_probe_and_mux() {
    // Active non-graphics or embedded TERM_PROGRAM beats inherited outer markers (#620).
    assert_eq!(detect(&env(&[("TERM_PROGRAM", "vscode"), ("KITTY_WINDOW_ID", "1")]), None, &[]), Protocol::None);
    assert_eq!(detect(&env(&[("TERM_PROGRAM", "zed"), ("ITERM_SESSION_ID", "w0t0p0")]), None, &[]), Protocol::None);
    assert_eq!(
        detect(&env(&[("TERM_PROGRAM", "Apple_Terminal"), ("KITTY_WINDOW_ID", "1")]), None, &[]),
        Protocol::None
    );
    assert_eq!(detect(&env(&[("TERM_PROGRAM", "Alacritty"), ("KITTY_WINDOW_ID", "1")]), None, &[]), Protocol::None);
    assert_eq!(detect(&env(&[("TERM_PROGRAM", "iTerm.app"), ("KITTY_WINDOW_ID", "1")]), None, &[]), Protocol::Iterm2);
    // Unknown active TERM_PROGRAM ignores stale outer markers and defers to probe.
    assert_eq!(detect_env(&env(&[("TERM_PROGRAM", "custom-term"), ("KITTY_WINDOW_ID", "1")])), None);
    assert_eq!(detect(&env(&[("TERM_PROGRAM", "custom-term"), ("KITTY_WINDOW_ID", "1")]), None, &[]), Protocol::None);

    // Live XTVERSION / DA1 probe overrides stale inherited outer markers (#620).
    assert_eq!(detect(&env(&[("KITTY_WINDOW_ID", "1")]), Some("libvterm 0.3.3"), &[1, 2]), Protocol::None);
    assert_eq!(detect(&env(&[("KITTY_WINDOW_ID", "1")]), Some("foot(1.16)"), &[62, 4, 22]), Protocol::Sixel);
    assert_eq!(detect(&env(&[("ITERM_SESSION_ID", "w0t0p0")]), Some("kitty(0.35.0)"), &[62, 22]), Protocol::Kitty);
    assert_eq!(
        detect(&env(&[("TERM_PROGRAM", "kitty"), ("KITTY_WINDOW_ID", "1")]), Some("XTerm(388)"), &[62, 22]),
        Protocol::None
    );

    // Positive arbitration matrix: real graphics terminals with probes or conflicting inherited TERM_PROGRAM (#620).
    assert_eq!(
        detect(&env(&[("TERM_PROGRAM", "Apple_Terminal"), ("TERM", "xterm-kitty")]), Some("kitty(0.35.0)"), &[62, 22]),
        Protocol::Kitty
    );
    assert_eq!(
        detect(&env(&[("TERM_PROGRAM", "vscode"), ("TERM", "xterm-kitty")]), Some("kitty(0.35.0)"), &[62, 22]),
        Protocol::Kitty
    );
    assert_eq!(
        detect(&env(&[("TERM_PROGRAM", "Apple_Terminal"), ("TERM", "xterm-kitty")]), None, &[]),
        Protocol::Kitty
    );
    assert_eq!(detect(&env(&[("TERM_PROGRAM", "custom-term"), ("TERM", "xterm-kitty")]), None, &[]), Protocol::Kitty);
    assert_eq!(
        detect(&env(&[("TERM_PROGRAM", "Apple_Terminal"), ("TERM", "xterm-ghostty")]), None, &[]),
        Protocol::Kitty
    );
    assert_eq!(detect(&env(&[("TERM_PROGRAM", "ghostty")]), Some("ghostty 1.0.0"), &[62, 22]), Protocol::Kitty);
    assert_eq!(detect(&env(&[("TERM_PROGRAM", "WezTerm")]), Some("WezTerm 20240203"), &[65, 4, 22]), Protocol::Kitty);
    assert_eq!(detect(&env(&[("TERM_PROGRAM", "iTerm.app")]), Some("iTerm2 3.5.0"), &[1, 2]), Protocol::Iterm2);
    assert_eq!(detect(&env(&[("ITERM_SESSION_ID", "w0")]), Some("iTerm2 3.5.0"), &[1, 2, 4]), Protocol::Iterm2);
    assert_eq!(detect(&env(&[("TERM_PROGRAM", "WarpTerminal")]), None, &[62, 22]), Protocol::Kitty);
    assert_eq!(detect(&env(&[("WARP_SESSION_ID", "1")]), Some("WarpTerminal 1.0"), &[62, 22]), Protocol::Kitty);
    // Missing DA1 sixel attribute never disables Kitty/iTerm2.
    assert_eq!(detect(&env(&[("TERM_PROGRAM", "kitty")]), Some("kitty(0.35.0)"), &[62, 22]), Protocol::Kitty);
    assert_eq!(detect(&env(&[("TERM_PROGRAM", "iTerm.app")]), None, &[1, 2]), Protocol::Iterm2);

    // DA1 vs active TERM vs inherited outer markers (#620).
    assert_eq!(detect(&env(&[("TERM", "alacritty")]), None, &[4]), Protocol::None);
    assert_eq!(detect(&env(&[("ITERM_SESSION_ID", "w0")]), None, &[4]), Protocol::Sixel);
    assert_eq!(detect(&env(&[("KITTY_WINDOW_ID", "1")]), None, &[4]), Protocol::Sixel);
    assert_eq!(detect(&env(&[("TERM", "xterm-kitty"), ("TERM_PROGRAM", "vscode")]), None, &[4]), Protocol::Kitty);

    // Multiplexer and empty-env consistency (#622).
    assert_eq!(detect(&env(&[("KITTY_WINDOW_ID", "")]), None, &[]), Protocol::None);
    assert_eq!(detect(&env(&[("KITTY_WINDOW_ID", "1"), ("TMUX", "")]), None, &[]), Protocol::Kitty);
    assert_eq!(detect(&env(&[("KITTY_WINDOW_ID", "1"), ("ZELLIJ", "")]), None, &[]), Protocol::Kitty);
    assert_eq!(detect(&env(&[("KITTY_WINDOW_ID", "1"), ("TMUX_PANE", "%0")]), None, &[]), Protocol::None);
    assert_eq!(
        detect(&env(&[("TERM", "xterm-kitty"), ("TMUX_PANE", "%0")]), Some("kitty(0.35.0)"), &[]),
        Protocol::None
    );
    assert_eq!(
        detect(&env(&[("KITTY_WINDOW_ID", "1"), ("STY", "123.pts-0"), ("TERM", "xterm-256color")]), None, &[]),
        Protocol::None
    );
}

#[test]
fn render_thread_does_not_block_while_local_header_or_decode_is_stalled() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    fn render_on_thread(src: Source) -> (Vec<Line>, u64) {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let t = Theme::default();
            let before = waited();
            let started = Instant::now();
            let lines = render(&src, 10, 40, 40, &t);
            let elapsed = started.elapsed();
            let _ = tx.send((lines, waited() - before, elapsed));
        });
        let (lines, delta, elapsed) =
            rx.recv_timeout(Duration::from_millis(500)).expect("render thread blocked synchronously");
        assert!(elapsed < Duration::from_millis(200), "render took {elapsed:?} > 200ms");
        (lines, delta)
    }

    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let pic_path = dir.path().join("slow-allgated.png");
    std::fs::write(&pic_path, tiny()).unwrap();
    let src = Source::Path(pic_path.to_string_lossy().into_owned());

    // 1. Header stalled + decode stalled under Kitty: first frame returns immediately while header
    // worker is confirmed blocked inside HEADER_GATE; once header opens, frame with decode stalled
    // in GATE returns immediately with 2 reserved rows.
    set_cell_px(2, 2);
    set_protocol(Protocol::Kitty);
    let decode_closed = close_gate();
    {
        let prev_hdr = HEADER_GATE_ENTERED.load(std::sync::atomic::Ordering::Acquire);
        let _hdr_closed = close_header_gate();
        let (lines, delta) = render_on_thread(src.clone());
        wait_until_entered(&HEADER_GATE_ENTERED, prev_hdr);
        // Second render while worker is pinned inside header gate must still return immediately.
        let (lines2, delta2) = render_on_thread(src.clone());
        assert_eq!(delta, 1, "pending header must increment waited()");
        assert_eq!(delta2, 1);
        assert!(lines.iter().all(|l| l.raw.is_none() && l.plain().is_empty()));
        assert!(lines2.iter().all(|l| l.raw.is_none() && l.plain().is_empty()));
    }
    // Header finishes; decode worker immediately blocks inside GATE.
    let end = Instant::now() + Duration::from_secs(5);
    let prev_dec = GATE_ENTERED.load(std::sync::atomic::Ordering::Acquire);
    let reserved = loop {
        let (lines, delta) = render_on_thread(src.clone());
        if lines.len() == 2 && delta == 1 {
            break lines;
        }
        assert!(Instant::now() < end, "header did not advance to decode stage");
        std::thread::sleep(Duration::from_millis(2));
    };
    wait_until_entered(&GATE_ENTERED, prev_dec);
    let (reserved2, delta2) = render_on_thread(src.clone());
    assert_eq!(delta2, 1);
    assert_eq!(reserved.len(), 2);
    assert_eq!(reserved2.len(), 2);
    assert!(reserved2.iter().all(|l| l.raw.is_none() && l.plain().is_empty()));
    drop(decode_closed);

    let ready = render_when_ready(&src, 10, 40);
    assert_eq!(ready.len(), 2);
    assert!(ready[1].raw.is_some());

    // 2. Under Protocol::None, render() must also return immediately when header probe is stalled.
    let pic_none = dir.path().join("none-hdrgated.png");
    std::fs::write(&pic_none, tiny()).unwrap();
    let src_none = Source::Path(pic_none.to_string_lossy().into_owned());
    set_protocol(Protocol::None);
    {
        let prev_hdr = HEADER_GATE_ENTERED.load(std::sync::atomic::Ordering::Acquire);
        let _hdr_closed = close_header_gate();
        let (ph, delta) = render_on_thread(src_none.clone());
        wait_until_entered(&HEADER_GATE_ENTERED, prev_hdr);
        let (ph2, _) = render_on_thread(src_none.clone());
        assert_eq!(delta, 1, "pending placeholder header must increment waited()");
        assert_eq!(ph[0].plain(), "[image: none-hdrgated.png]");
        assert_eq!(ph2[0].plain(), "[image: none-hdrgated.png]");
    }
    let ph_ready = render_when_ready(&src_none, 10, 40);
    assert_eq!(ph_ready[0].plain(), "[image: none-hdrgated.png 4×4]");

    // 3. Stalled metadata & error-sample rechecks during background revalidation must never block render().
    let recheck_path = dir.path().join("recheck-metagated-samplegated.png");
    let recheck_s = recheck_path.to_string_lossy().into_owned();
    std::fs::write(&recheck_path, b"corrupt-png-payload").unwrap();
    let recheck_src = Source::Path(recheck_s.clone());
    let recheck_rx = subscribe_path_events(&recheck_s);
    let _settled = render_when_ready(&recheck_src, 10, 40);
    std::thread::sleep(Duration::from_millis(25)); // pass initial CHECK_COOLDOWN so next render queues recheck
    {
        let prev_meta = META_GATE_ENTERED.load(std::sync::atomic::Ordering::Acquire);
        let _meta_closed = close_meta_gate();
        let _ = render_on_thread(recheck_src.clone());
        wait_until_entered(&META_GATE_ENTERED, prev_meta);
        let (_lines, _) = render_on_thread(recheck_src.clone());
    }
    // Wait deterministically for this exact path's metadata-phase Unchanged completion before sample phase.
    recheck_rx.recv_until(
        |ev| matches!(ev, TestEvent::HeaderRecheckDone(RevalidateResult::Unchanged)),
        Duration::from_secs(5),
    );
    std::thread::sleep(Duration::from_millis(25)); // pass refreshed verified_at cooldown before sample phase
    {
        let prev_sample = SAMPLE_GATE_ENTERED.load(std::sync::atomic::Ordering::Acquire);
        let _sample_closed = close_sample_gate();
        let _ = render_on_thread(recheck_src.clone());
        wait_until_entered(&SAMPLE_GATE_ENTERED, prev_sample);
        let (_lines, _) = render_on_thread(recheck_src);
    }
    recheck_rx.recv_until(
        |ev| matches!(ev, TestEvent::HeaderRecheckDone(RevalidateResult::Unchanged)),
        Duration::from_secs(5),
    );

    // 4. Valid 4x16 >512 KiB APP1 JPEG (`BudgetExceeded` on header) decodes via QUEUE AND
    //    synchronizes decoded dimensions so `measure_only()` and `window()` match final 8 rows.
    let mut jpg_bytes = std::io::Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(4, 16, image::Rgba([255, 0, 0, 255])))
        .to_rgb8()
        .write_to(&mut jpg_bytes, image::ImageFormat::Jpeg)
        .unwrap();
    let jpg_bytes = jpg_bytes.into_inner();
    let mut big_exif_jpg = vec![0xff, 0xd8];
    for _ in 0..10 {
        let payload = 60 * 1024usize;
        big_exif_jpg.extend_from_slice(&[0xff, 0xe1]);
        big_exif_jpg.extend_from_slice(&((payload + 2) as u16).to_be_bytes());
        big_exif_jpg.resize(big_exif_jpg.len() + payload, b'X');
    }
    big_exif_jpg.extend_from_slice(&jpg_bytes[2..]);
    let big_jpg_path = dir.path().join("big-exif-4x16.jpg");
    std::fs::write(&big_jpg_path, &big_exif_jpg).unwrap();
    let big_jpg_src = Source::Path(big_jpg_path.to_string_lossy().into_owned());
    set_protocol(Protocol::Kitty);
    let rendered_jpg = render_when_ready(&big_jpg_src, 16, 40);
    assert_eq!(rendered_jpg.len(), 8, "4x16 JPEG at 2x2 cell_px must render 8 rows");
    assert!(rendered_jpg[7].raw.is_some(), "BudgetExceeded header must still render full image via QUEUE");
    let measured = {
        let _m = measure_only();
        render(&big_jpg_src, 16, 40, 40, &Theme::default())
    };
    assert_eq!(measured.len(), rendered_jpg.len(), "measure_only rows must match decoded rows after BudgetExceeded");
    let sup_before = suppressed();
    let offscreen = {
        let _w = window(10, 20);
        let _o = row_offset(0);
        render(&big_jpg_src, 16, 40, 40, &Theme::default())
    };
    assert_eq!(offscreen.len(), 8);
    assert!(offscreen.iter().all(|l| l.raw.is_none()));
    assert_eq!(suppressed(), sup_before + 1, "offscreen BudgetExceeded image must be suppressed after decode");

    // 5. blocking() replay mode delegates both header probe and decode/encode to background worker
    //    threads rather than running synchronously on the calling replay thread.
    let replay_path = dir.path().join("replay-allgated.png");
    std::fs::write(&replay_path, tiny()).unwrap();
    let replay_src = Source::Path(replay_path.to_string_lossy().into_owned());
    let prev_hdr = HEADER_GATE_ENTERED.load(std::sync::atomic::Ordering::Acquire);
    let prev_enc = GATE_ENTERED.load(std::sync::atomic::Ordering::Acquire);
    let hdr_closed = close_header_gate();
    let enc_closed = close_gate();
    let (r_tx, r_rx) = mpsc::channel();
    let replay_handle = std::thread::spawn(move || {
        let caller_tid = std::thread::current().id();
        let _b = blocking();
        let lines = render(&replay_src, 10, 40, 40, &Theme::default());
        let _ = r_tx.send((caller_tid, lines));
    });
    wait_until_entered(&HEADER_GATE_ENTERED, prev_hdr);
    let hdr_worker_tid =
        HEADER_GATE_THREAD.lock().unwrap_or_else(|e| e.into_inner()).expect("worker entered HEADER_GATE");
    assert_ne!(
        hdr_worker_tid,
        replay_handle.thread().id(),
        "blocking() replay must run header probe off replay thread"
    );
    drop(hdr_closed);
    wait_until_entered(&GATE_ENTERED, prev_enc);
    let enc_worker_tid = GATE_THREAD.lock().unwrap_or_else(|e| e.into_inner()).expect("worker entered GATE");
    assert_ne!(enc_worker_tid, replay_handle.thread().id(), "blocking() replay must run encode off replay thread");
    drop(enc_closed);
    let (caller_tid, replay_lines) = r_rx.recv_timeout(Duration::from_secs(5)).expect("blocking replay timed out");
    assert_ne!(hdr_worker_tid, caller_tid);
    assert_ne!(enc_worker_tid, caller_tid);
    assert_eq!(replay_lines.len(), 2);
    assert!(replay_lines[1].raw.is_some());

    set_protocol(Protocol::None);
    set_cell_px(9, 18);
}

#[test]
fn delayed_stale_recheck_never_evicts_newer_sibling_cache_entry() {
    use std::time::Duration;

    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    set_protocol(Protocol::Kitty);
    set_cell_px(2, 2);

    // Direction A: stale `HEADER_CHECK_QUEUE` (`popped == true`) triggers `invalidate_path_cache_if_stamp`
    // while `CACHE` already holds a newer `stamp_v2` entry at another size key.
    let path = dir.path().join("stale-hdr-recheckgated.png");
    let path_s = path.to_string_lossy().into_owned();
    let src = Source::Path(path_s.clone());
    std::fs::write(&path, tiny()).unwrap();
    let stamp_v1 = source_stamp(&src).unwrap();
    let ready_v1 = render_when_ready(&src, 16, 30);
    assert_eq!(ready_v1.len(), 2);
    assert!(super::super::image_header::has_cached_header_stamp(&path_s, Some(stamp_v1)));
    assert!(has_cached_path_stamp(&path_s, Some(stamp_v1)));

    std::thread::sleep(Duration::from_millis(25));
    let prev_recheck = RECHECK_GATE_ENTERED.load(std::sync::atomic::Ordering::Acquire);
    let recheck_closed = close_recheck_gate();
    assert_eq!(
        super::super::image_header::lookup_nonblocking(&src),
        super::super::image_header::Lookup::Ready(Some((4, 4)))
    );
    wait_until_entered(&RECHECK_GATE_ENTERED, prev_recheck);

    // Overwrite with v2 (4x8) and populate CACHE at max_cols=40 directly via encode() under blocking()
    // WITHOUT probing SIZES via lookup_nonblocking(), so SIZES retains v1's expected_seq (`popped == true`).
    let png_v2 =
        png_bytes(&DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(4, 8, image::Rgba([20, 40, 220, 255]))))
            .unwrap();
    std::fs::write(&path, &png_v2).unwrap();
    let stamp_v2 = source_stamp(&src).unwrap();
    assert_ne!(stamp_v1, stamp_v2);
    let enc_v2 = {
        let _b = blocking();
        encode(&src, 40, 16, Protocol::Kitty).expect("v2 encode must complete").unwrap()
    };
    assert_eq!(enc_v2.rows, 4);
    assert!(has_cached_path_stamp(&path_s, Some(stamp_v2)));
    assert!(super::super::image_header::has_cached_header_stamp(&path_s, Some(stamp_v1)));

    let rx = subscribe_path_events(&path_s);
    drop(recheck_closed);
    rx.recv_until(|ev| matches!(ev, TestEvent::HeaderRecheckDone(RevalidateResult::Changed)), Duration::from_secs(5));
    assert!(!super::super::image_header::has_cached_header_stamp(&path_s, Some(stamp_v1)), "SIZES v1 must be popped");
    assert!(!has_cached_path_stamp(&path_s, Some(stamp_v1)), "CACHE v1 must be evicted by stale stamp invalidation");
    assert!(has_cached_path_stamp(&path_s, Some(stamp_v2)), "CACHE v2 must be spared by stamp check");

    // Direction B: stale `SAMPLE_QUEUE` (`popped == true`) triggers `invalidate_path_if_stamp`
    // while `SIZES` already holds a newer `stamp_v2` entry.
    let path2 = dir.path().join("stale-enc-recheckgated.png");
    let path2_s = path2.to_string_lossy().into_owned();
    let src2 = Source::Path(path2_s.clone());
    std::fs::write(&path2, tiny()).unwrap();
    let stamp2_v1 = source_stamp(&src2).unwrap();
    assert_eq!(render_when_ready(&src2, 16, 30).len(), 2);
    assert!(super::super::image_header::has_cached_header_stamp(&path2_s, Some(stamp2_v1)));
    assert!(has_cached_path_stamp(&path2_s, Some(stamp2_v1)));

    std::thread::sleep(Duration::from_millis(25));
    let prev_recheck2 = RECHECK_GATE_ENTERED.load(std::sync::atomic::Ordering::Acquire);
    let recheck_closed2 = close_recheck_gate();
    assert!(encode(&src2, 30, 16, Protocol::Kitty).is_some());
    wait_until_entered(&RECHECK_GATE_ENTERED, prev_recheck2);

    // Overwrite with v2 and update SIZES directly via image_header::dimensions() without touching CACHE key (30, 16).
    std::fs::write(&path2, &png_v2).unwrap();
    let stamp2_v2 = source_stamp(&src2).unwrap();
    assert_ne!(stamp2_v1, stamp2_v2);
    assert_eq!(super::super::image_header::dimensions(&src2), Some((4, 8)));
    assert!(super::super::image_header::has_cached_header_stamp(&path2_s, Some(stamp2_v2)));
    assert!(has_cached_path_stamp(&path2_s, Some(stamp2_v1)));

    let rx2 = subscribe_path_events(&path2_s);
    drop(recheck_closed2);
    rx2.recv_until(|ev| matches!(ev, TestEvent::EncodeRecheckDone(RevalidateResult::Changed)), Duration::from_secs(5));
    assert!(!has_cached_path_stamp(&path2_s, Some(stamp2_v1)), "CACHE v1 must be popped by SAMPLE_QUEUE");
    assert!(
        super::super::image_header::has_cached_header_stamp(&path2_s, Some(stamp2_v2)),
        "SIZES v2 must be spared by stamp check"
    );

    set_protocol(Protocol::None);
    set_cell_px(9, 18);
}

#[test]
fn sixel_layout_rows_match_measure_and_window_for_odd_height_and_shrunk_encode() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let theme = Theme::default();

    // 1. Non-divisible 5x6 image at 2x2 cell_px under Sixel: pending, draw, measure_only, and window
    //    must all agree on 3 rows (never fit_in's 4 rows).
    set_protocol(Protocol::Sixel);
    set_cell_px(2, 2);
    let odd_png =
        png_bytes(&DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(5, 6, image::Rgba([40, 120, 220, 255]))))
            .unwrap();
    let odd_path = dir.path().join("odd-5x6-sixel-gated.png");
    let odd_s = odd_path.to_string_lossy().into_owned();
    std::fs::write(&odd_path, &odd_png).unwrap();
    let odd_src = Source::Path(odd_s.clone());
    assert_eq!(super::super::image_header::dimensions(&odd_src), Some((5, 6)));

    let prev_gate = GATE_ENTERED.load(std::sync::atomic::Ordering::Acquire);
    let gate_closed = close_gate();
    let odd_rx = subscribe_path_events(&odd_s);
    let pending = render(&odd_src, 10, 40, 40, &theme);
    wait_until_entered(&GATE_ENTERED, prev_gate);
    assert_eq!(pending.len(), 3, "Sixel 5x6 pending reserved rows must already match 3 final rows");
    drop(gate_closed);
    odd_rx.recv_until(|ev| matches!(ev, TestEvent::EncodeDone), std::time::Duration::from_secs(5));

    let drawn = render(&odd_src, 10, 40, 40, &theme);
    assert_eq!(drawn.len(), 3);
    assert!(drawn[2].raw.is_some());
    let measured = {
        let _m = measure_only();
        render(&odd_src, 10, 40, 40, &theme)
    };
    assert_eq!(measured.len(), drawn.len(), "measure_only must match Sixel 5x6 drawn row count");
    let sup0 = suppressed();
    let windowed = {
        let _w = window(10, 20);
        let _o = row_offset(0);
        render(&odd_src, 10, 40, 40, &theme)
    };
    assert_eq!(windowed.len(), drawn.len(), "window() must match Sixel 5x6 drawn row count");
    assert_eq!(suppressed(), sup0 + 1);

    // 2. Large noisy Sixel image that exceeds MAX_BYTES on initial pass and halves pixel height
    //    during encode must still keep measure_only() == window() == final drawn rows.
    set_cell_px(8, 16);
    let mut noisy = image::RgbaImage::new(1024, 608);
    for (x, y, p) in noisy.enumerate_pixels_mut() {
        let r = ((x.wrapping_mul(197) ^ y.wrapping_mul(311)) & 0xff) as u8;
        let g = ((x.wrapping_mul(383) + y.wrapping_mul(113)) & 0xff) as u8;
        let b = (((x + 17).wrapping_mul(251) ^ y.wrapping_mul(419)) & 0xff) as u8;
        *p = image::Rgba([r, g, b, 255]);
    }
    let noisy_png = png_bytes(&DynamicImage::ImageRgba8(noisy)).unwrap();
    let noisy_src = Source::Bytes(noisy_png.into());
    let fit_rows = fit_in(1024, 608, 128, 38, (8, 16)).1;
    assert_eq!(fit_rows, 38);
    let drawn_noisy = {
        let _b = blocking();
        render(&noisy_src, 38, 128, 128, &theme)
    };
    assert!(
        drawn_noisy.len() < fit_rows && drawn_noisy.last().and_then(|l| l.raw.as_ref()).is_some(),
        "noisy Sixel exceeding MAX_BYTES must downscale rows ({} < {fit_rows})",
        drawn_noisy.len()
    );
    let measured_noisy = {
        let _m = measure_only();
        render(&noisy_src, 38, 128, 128, &theme)
    };
    assert_eq!(measured_noisy.len(), drawn_noisy.len(), "measure_only must match size-shrunk Sixel drawn rows");
    let sup1 = suppressed();
    let offscreen_noisy = {
        let _w = window(100, 140);
        let _o = row_offset(0);
        render(&noisy_src, 38, 128, 128, &theme)
    };
    assert_eq!(offscreen_noisy.len(), drawn_noisy.len(), "window() must match size-shrunk Sixel drawn rows");
    assert_eq!(suppressed(), sup1 + 1);

    // 3. Width-limited Sixel downscale (100x41 at max_cols=10, max_rows=20, 2x2 cell_px):
    //    fit_in predicts (10, 5), while aspect-preserving resize to 20px wide scales height to 8px
    //    (4 rows). Pending reserved, drawn, measure_only, and window must all agree on 4 rows.
    set_cell_px(2, 2);
    let wide_png =
        png_bytes(&DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(100, 41, image::Rgba([20, 180, 90, 255]))))
            .unwrap();
    let wide_path = dir.path().join("wide-100x41-sixel-gated.png");
    let wide_s = wide_path.to_string_lossy().into_owned();
    std::fs::write(&wide_path, &wide_png).unwrap();
    let wide_src = Source::Path(wide_s.clone());
    assert_eq!(super::super::image_header::dimensions(&wide_src), Some((100, 41)));
    assert_eq!(fit_in(100, 41, 10, 20, (2, 2)), (10, 5));

    let prev_gate_w = GATE_ENTERED.load(std::sync::atomic::Ordering::Acquire);
    let gate_closed_w = close_gate();
    let wide_rx = subscribe_path_events(&wide_s);
    let wide_pending = render(&wide_src, 20, 10, 10, &theme);
    wait_until_entered(&GATE_ENTERED, prev_gate_w);
    assert_eq!(wide_pending.len(), 4, "width-limited Sixel pending rows must already match 4 scaled rows");
    let wide_measured_pending = {
        let _m = measure_only();
        render(&wide_src, 20, 10, 10, &theme)
    };
    assert_eq!(wide_measured_pending.len(), 4, "width-limited Sixel measure_only before encode must match 4 rows");
    drop(gate_closed_w);
    wide_rx.recv_until(|ev| matches!(ev, TestEvent::EncodeDone), std::time::Duration::from_secs(5));

    let wide_drawn = render(&wide_src, 20, 10, 10, &theme);
    assert_eq!(wide_drawn.len(), 4);
    assert!(wide_drawn[3].raw.is_some());
    let wide_measured = {
        let _m = measure_only();
        render(&wide_src, 20, 10, 10, &theme)
    };
    assert_eq!(wide_measured.len(), wide_drawn.len());
    let sup2 = suppressed();
    let wide_windowed = {
        let _w = window(10, 20);
        let _o = row_offset(0);
        render(&wide_src, 20, 10, 10, &theme)
    };
    assert_eq!(wide_windowed.len(), wide_drawn.len());
    assert_eq!(suppressed(), sup2 + 1);

    set_protocol(Protocol::None);
    set_cell_px(9, 18);
}

#[test]
fn multiple_transient_backoff_deadlines_and_spawn_failure_recover_via_notifications() {
    use std::io::ErrorKind;
    use std::time::Duration;

    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _wake_reset = DelayedWakeResetGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let timeout = Duration::from_secs(5);

    // 1. Delayed-wake spawn failure (including concurrent callers) leaves `active` unset so the
    //    subsequent or concurrent caller spawns and delivers all queued wakeups cleanly.
    {
        let wake_rx = subscribe_delayed_wake();
        FAIL_NEXT_DELAYED_WAKE_SPAWN.store(true, std::sync::atomic::Ordering::Release);
        schedule_delayed_notify(Duration::from_millis(5));
        assert!(!DELAYED_WAKE.lock().unwrap_or_else(|e| e.into_inner()).active, "spawn failure must clear active flag");
        schedule_delayed_notify(Duration::from_millis(5));
        wake_rx.recv_timeout(timeout);
        if !DELAYED_WAKE.lock().unwrap_or_else(|e| e.into_inner()).deadlines.is_empty() {
            wake_rx.recv_timeout(timeout);
        }
        assert!(DELAYED_WAKE.lock().unwrap_or_else(|e| e.into_inner()).deadlines.is_empty());
    }
    reset_delayed_wake_for_test();

    {
        let wake_rx = subscribe_delayed_wake();
        FAIL_NEXT_DELAYED_WAKE_SPAWN.store(true, std::sync::atomic::Ordering::Release);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let b1 = barrier.clone();
        let h1 = std::thread::spawn(move || {
            b1.wait();
            schedule_delayed_notify(Duration::from_millis(5));
        });
        let h2 = std::thread::spawn(move || {
            barrier.wait();
            schedule_delayed_notify(Duration::from_millis(8));
        });
        h1.join().unwrap();
        h2.join().unwrap();
        wake_rx.recv_timeout(timeout);
        if !DELAYED_WAKE.lock().unwrap_or_else(|e| e.into_inner()).deadlines.is_empty() {
            wake_rx.recv_timeout(timeout);
        }
        assert!(DELAYED_WAKE.lock().unwrap_or_else(|e| e.into_inner()).deadlines.is_empty());
    }
    reset_delayed_wake_for_test();

    // 2. Multi-deadline retention: firing an earlier deadline never drops a later deadline in DELAYED_WAKE.
    {
        let wake_rx = subscribe_delayed_wake();
        let now = std::time::Instant::now();
        schedule_delayed_notify_at(now + Duration::from_millis(10));
        schedule_delayed_notify_at(now + Duration::from_secs(30));
        wake_rx.recv_timeout(timeout);
        assert!(
            !DELAYED_WAKE.lock().unwrap_or_else(|e| e.into_inner()).deadlines.is_empty(),
            "earlier delayed wake must retain later unexpired deadlines"
        );
    }
    reset_delayed_wake_for_test();

    // 3. Two independent images with distinct backoff deadlines both recover via delayed-wake
    //    notifications with zero extra UI triggers, regardless of OS scheduling order.
    let wake_rx = subscribe_delayed_wake();
    let path_a = dir.path().join("backoff-a.png");
    let path_b = dir.path().join("backoff-b.png");
    let path_a_s = path_a.to_string_lossy().into_owned();
    let path_b_s = path_b.to_string_lossy().into_owned();
    std::fs::write(&path_a, tiny()).unwrap();
    std::fs::write(&path_b, tiny()).unwrap();
    let src_a = Source::Path(path_a_s.clone());
    let src_b = Source::Path(path_b_s.clone());
    let rx_a = subscribe_path_events(&path_a_s);
    let rx_b = subscribe_path_events(&path_b_s);

    for expected in 1..=4u8 {
        if expected == 4 {
            wake_rx.recv_timeout(timeout);
        }
        fail_next_open_with(&path_b_s, ErrorKind::PermissionDenied);
        assert_eq!(super::super::image_header::lookup_nonblocking(&src_b), super::super::image_header::Lookup::Pending);
        assert_eq!(
            rx_b.recv_until(|ev| matches!(ev, TestEvent::HeaderTransient(_)), timeout),
            TestEvent::HeaderTransient(expected)
        );
    }
    for expected in 1..=3u8 {
        fail_next_open_with(&path_a_s, ErrorKind::PermissionDenied);
        assert_eq!(super::super::image_header::lookup_nonblocking(&src_a), super::super::image_header::Lookup::Pending);
        assert_eq!(
            rx_a.recv_until(|ev| matches!(ev, TestEvent::HeaderTransient(_)), timeout),
            TestEvent::HeaderTransient(expected)
        );
    }
    assert_eq!(super::super::image_header::header_backoff_state(&path_a_s).map(|(n, _)| n), Some(3));
    assert_eq!(super::super::image_header::header_backoff_state(&path_b_s).map(|(n, _)| n), Some(4));

    let deadline = std::time::Instant::now() + timeout;
    let (mut done_a, mut done_b) = (false, false);
    while !(done_a && done_b) {
        let rem = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(!rem.is_zero(), "A/B did not both recover via delayed wakeups (done_a={done_a}, done_b={done_b})");
        wake_rx.recv_timeout(rem);
        for (done, path_s, src, rx) in
            [(&mut done_a, &path_a_s, &src_a, &rx_a), (&mut done_b, &path_b_s, &src_b, &rx_b)]
        {
            if !*done && super::super::image_header::header_backoff_state(path_s).is_none() {
                match super::super::image_header::lookup_nonblocking(src) {
                    super::super::image_header::Lookup::Ready(Some((4, 4))) => *done = true,
                    super::super::image_header::Lookup::Pending => {
                        rx.recv_until(|ev| matches!(ev, TestEvent::HeaderDone), timeout);
                        assert_eq!(
                            super::super::image_header::lookup_nonblocking(src),
                            super::super::image_header::Lookup::Ready(Some((4, 4)))
                        );
                        *done = true;
                    }
                    other => panic!("unexpected lookup state during backoff recovery for {path_s}: {other:?}"),
                }
            }
        }
    }
}

#[test]
fn blocking_replay_marks_replay_pending_and_recovers_after_transient_and_dropped_failures() {
    use std::io::ErrorKind;
    use std::time::Duration;

    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _wake_reset = DelayedWakeResetGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let timeout = Duration::from_secs(5);
    let theme = Theme::default();
    set_protocol(Protocol::Kitty);
    set_cell_px(2, 2);
    let _ = take_replay_pending();

    // 1. Header transient failure during blocking() replay marks REPLAY_PENDING and recovers.
    let p1 = dir.path().join("replay-hdr-transient.png");
    let p1_s = p1.to_string_lossy().into_owned();
    std::fs::write(&p1, tiny()).unwrap();
    let src1 = Source::Path(p1_s.clone());
    let rx1 = subscribe_path_events(&p1_s);
    fail_next_open_with(&p1_s, ErrorKind::PermissionDenied);
    {
        let _b = blocking();
        let before = waited();
        let lines = render(&src1, 10, 40, 40, &theme);
        assert_eq!(waited(), before + 1);
        assert!(lines.iter().all(|l| l.raw.is_none()));
    }
    assert!(take_replay_pending(), "blocking() header transient failure must set REPLAY_PENDING");
    rx1.recv_until(|ev| matches!(ev, TestEvent::HeaderTransient(1)), timeout);
    reset_delayed_wake_for_test();
    let ok1 = {
        let _b = blocking();
        render(&src1, 10, 40, 40, &theme)
    };
    assert!(!take_replay_pending());
    assert_eq!(ok1.len(), 2);
    assert!(ok1[1].raw.is_some());

    // 2. Header Poll::Dropped during blocking() replay marks REPLAY_PENDING and recovers.
    let p2 = dir.path().join("replay-hdr-dropped.png");
    let p2_s = p2.to_string_lossy().into_owned();
    std::fs::write(&p2, tiny()).unwrap();
    let src2 = Source::Path(p2_s.clone());
    let rx2 = subscribe_path_events(&p2_s);
    super::super::image_header::wait_header_idle_for_test();
    super::super::image_header::fail_next_header_spawn_for_test();
    {
        let _b = blocking();
        let before = waited();
        let lines = render(&src2, 10, 40, 40, &theme);
        assert_eq!(waited(), before + 1);
        assert!(lines.iter().all(|l| l.raw.is_none()));
    }
    assert!(take_replay_pending(), "blocking() header dropped job must set REPLAY_PENDING");
    rx2.recv_until(|ev| matches!(ev, TestEvent::HeaderDropped), timeout);
    reset_delayed_wake_for_test();
    let ok2 = {
        let _b = blocking();
        render(&src2, 10, 40, 40, &theme)
    };
    assert!(!take_replay_pending());
    assert_eq!(ok2.len(), 2);
    assert!(ok2[1].raw.is_some());

    // 3. Encode LoadOutcome::Transient during blocking() replay marks REPLAY_PENDING and recovers.
    let p3 = dir.path().join("replay-enc-transient.png");
    let p3_s = p3.to_string_lossy().into_owned();
    std::fs::write(&p3, tiny()).unwrap();
    let src3 = Source::Path(p3_s.clone());
    assert_eq!(super::super::image_header::dimensions(&src3), Some((4, 4)));
    let rx3 = subscribe_path_events(&p3_s);
    fail_next_encode_open_with(&p3_s, ErrorKind::PermissionDenied);
    {
        let _b = blocking();
        let before = waited();
        let lines = render(&src3, 10, 40, 40, &theme);
        assert_eq!(waited(), before + 1);
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|l| l.raw.is_none()));
    }
    assert!(take_replay_pending(), "blocking() encode transient failure must set REPLAY_PENDING");
    rx3.recv_until(|ev| matches!(ev, TestEvent::EncodeTransient(1)), timeout);
    reset_delayed_wake_for_test();
    let ok3 = {
        let _b = blocking();
        render(&src3, 10, 40, 40, &theme)
    };
    assert!(!take_replay_pending());
    assert_eq!(ok3.len(), 2);
    assert!(ok3[1].raw.is_some());

    // 4. Encode Poll::Dropped during blocking() replay marks REPLAY_PENDING and recovers.
    let p4 = dir.path().join("replay-enc-dropped.png");
    let p4_s = p4.to_string_lossy().into_owned();
    std::fs::write(&p4, tiny()).unwrap();
    let src4 = Source::Path(p4_s.clone());
    assert_eq!(super::super::image_header::dimensions(&src4), Some((4, 4)));
    let rx4 = subscribe_path_events(&p4_s);
    QUEUE.wait_idle();
    QUEUE.fail_next_spawn();
    {
        let _b = blocking();
        let before = waited();
        let lines = render(&src4, 10, 40, 40, &theme);
        assert_eq!(waited(), before + 1);
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|l| l.raw.is_none() && !l.plain().contains("unavailable")));
    }
    assert!(take_replay_pending(), "blocking() encode dropped job must set REPLAY_PENDING");
    rx4.recv_until(|ev| matches!(ev, TestEvent::EncodeDropped), timeout);
    reset_delayed_wake_for_test();
    let ok4 = {
        let _b = blocking();
        render(&src4, 10, 40, 40, &theme)
    };
    assert!(!take_replay_pending());
    assert_eq!(ok4.len(), 2);
    assert!(ok4[1].raw.is_some());

    // 5. Resource Poll::Dropped during blocking() replay marks REPLAY_PENDING and recovers.
    let (resolver, mut requests) = mare_shared::image_resource::Resolver::register();
    let reference = mare_shared::image_resource::Reference::new(resolver.id(), "dropped-res".into(), 4, 4).unwrap();
    let src_res = Source::Resource(reference);
    let res_rx = subscribe_path_events("resource:dropped-res");
    QUEUE.wait_idle();
    QUEUE.fail_next_spawn();
    {
        let _b = blocking();
        let before = waited();
        let lines = render(&src_res, 10, 40, 40, &theme);
        assert_eq!(waited(), before + 1);
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|l| l.raw.is_none()));
    }
    assert!(take_replay_pending(), "blocking() Resource Poll::Dropped must set REPLAY_PENDING");
    res_rx.recv_until(|ev| matches!(ev, TestEvent::EncodeDropped), timeout);
    reset_delayed_wake_for_test();
    {
        let _b = blocking();
        let _ = render(&src_res, 10, 40, 40, &theme);
        assert!(take_replay_pending());
    }
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let req = rt
        .block_on(async { tokio::time::timeout(timeout, requests.recv()).await })
        .expect("resource request timed out")
        .expect("resource channel closed");
    req.complete(Ok(tiny()));
    res_rx.recv_until(|ev| matches!(ev, TestEvent::EncodeDone), timeout);
    let ok_res = {
        let _b = blocking();
        render(&src_res, 10, 40, 40, &theme)
    };
    assert!(!take_replay_pending());
    assert_eq!(ok_res.len(), 2);
    assert!(ok_res[1].raw.is_some());
    resolver.close();

    set_protocol(Protocol::None);
    set_cell_px(9, 18);
}

#[test]
fn streaming_markdown_recovers_from_dropped_and_transient_exhausted_images() {
    use std::io::ErrorKind;
    use std::time::Duration;

    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _wake_reset = DelayedWakeResetGuard::new();
    let dir = tempfile::tempdir().unwrap();
    let timeout = Duration::from_secs(5);
    let theme = Theme::default();
    set_protocol(Protocol::Kitty);
    set_cell_px(2, 2);

    // 1. Header Poll::Dropped keeps StreamingMarkdown unsettled and recovers on next frame.
    let drop_hdr_path = dir.path().join("drop-hdr.png");
    let drop_hdr_s = drop_hdr_path.to_string_lossy().replace('\\', "/");
    std::fs::write(&drop_hdr_path, tiny()).unwrap();
    let drop_hdr_rx = subscribe_path_events(&drop_hdr_s);
    let mut sm_hdr_drop = super::super::markdown::StreamingMarkdown::new();
    sm_hdr_drop.push(&format!("![img]({drop_hdr_s})\n"));

    super::super::image_header::wait_header_idle_for_test();
    super::super::image_header::fail_next_header_spawn_for_test();
    let u0 = unsettled();
    let _ = sm_hdr_drop.render_from(40, &theme, 0);
    assert!(unsettled() > u0, "dropped header probe must leave StreamingMarkdown unsettled");
    drop_hdr_rx.recv_until(|ev| matches!(ev, TestEvent::HeaderDropped), timeout);

    // Next render_from (without external invalidation) must re-submit and eventually render Kitty image.
    let mut settled_lines = Vec::new();
    for _ in 0..8 {
        let u = unsettled();
        let lines = sm_hdr_drop.render_from(40, &theme, 0);
        if unsettled() == u && lines.iter().any(|l| l.raw.is_some()) {
            settled_lines = lines;
            break;
        }
        drop_hdr_rx.recv_until(|ev| matches!(ev, TestEvent::HeaderDone | TestEvent::EncodeDone), timeout);
    }
    assert!(settled_lines.iter().any(|l| l.raw.is_some()), "StreamingMarkdown must recover from dropped header");

    // 2. >6 consecutive transient header errors (8 failures) never settle to permanent Invalid.
    let exhaust_path = dir.path().join("exhaust-transient.png");
    let exhaust_s = exhaust_path.to_string_lossy().replace('\\', "/");
    std::fs::write(&exhaust_path, tiny()).unwrap();
    let exhaust_src = Source::Path(exhaust_s.clone());
    let exhaust_rx = subscribe_path_events(&exhaust_s);
    let mut sm_exhaust = super::super::markdown::StreamingMarkdown::new();
    sm_exhaust.push(&format!("![img]({exhaust_s})\n"));

    for attempt in 1..=8u8 {
        while super::super::image_header::header_backoff_state(&exhaust_s).is_some() {
            std::thread::sleep(Duration::from_millis(20));
        }
        fail_next_open_with(&exhaust_s, ErrorKind::PermissionDenied);
        let u = unsettled();
        let _ = sm_exhaust.render_from(40, &theme, 0);
        assert!(unsettled() > u, "attempt {attempt} must keep StreamingMarkdown unsettled");
        let ev = exhaust_rx.recv_until(|e| matches!(e, TestEvent::HeaderTransient(_)), timeout);
        assert_eq!(ev, TestEvent::HeaderTransient(attempt));
    }
    assert_eq!(
        super::super::image_header::lookup_nonblocking(&exhaust_src),
        super::super::image_header::Lookup::Pending
    );
    while super::super::image_header::header_backoff_state(&exhaust_s).is_some() {
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = sm_exhaust.render_from(40, &theme, 0);
    exhaust_rx.recv_until(|e| matches!(e, TestEvent::HeaderDone), timeout);
    let _ = sm_exhaust.render_from(40, &theme, 0);
    exhaust_rx.recv_until(|e| matches!(e, TestEvent::EncodeDone), timeout);
    let u = unsettled();
    let recovered_exhaust = sm_exhaust.render_from(40, &theme, 0);
    assert_eq!(unsettled(), u);
    assert!(recovered_exhaust.iter().any(|l| l.raw.is_some()), "header must recover after >6 transient failures");

    // 3. Encode Poll::Dropped + load_with_meta transient open failures stay unsettled and recover.
    let enc_path = dir.path().join("drop-and-transient-enc.png");
    let enc_s = enc_path.to_string_lossy().replace('\\', "/");
    std::fs::write(&enc_path, tiny()).unwrap();
    let mut sm_enc = super::super::markdown::StreamingMarkdown::new();
    sm_enc.push(&format!("![img]({enc_s})\n"));

    // First settle header cleanly via `image_header::dimensions` so `render_from` cannot preemptively
    // enqueue into `QUEUE` before `fail_next_spawn()` runs.
    assert_eq!(super::super::image_header::dimensions(&Source::Path(enc_s.clone())), Some((4, 4)));
    super::super::image_header::wait_header_idle_for_test();
    let enc_rx = subscribe_path_events(&enc_s);

    // Drop encode job via QUEUE spawn failure: must stay unsettled (no frozen `"image worker unavailable"`).
    QUEUE.wait_idle();
    QUEUE.fail_next_spawn();
    let u_drop = unsettled();
    let dropped_lines = sm_enc.render_from(40, &theme, 0);
    assert!(unsettled() > u_drop, "dropped encode job must keep StreamingMarkdown unsettled");
    assert!(
        dropped_lines.iter().all(|l| !l.plain().contains("unavailable")),
        "dropped encode must reserve/wait instead of rendering fatal error placeholder"
    );
    enc_rx.recv_until(|e| matches!(e, TestEvent::EncodeDropped), timeout);

    // Inject 3 transient open errors scoped to encode (`load_with_meta`) -> enters ENCODE_BACKOFF,
    // never caches Err and never stolen by `HEADER_CHECK_QUEUE` even past CHECK_COOLDOWN.
    for attempt in 1..=3u8 {
        fail_next_encode_open_with(&enc_s, ErrorKind::PermissionDenied);
        let u_tr = unsettled();
        let _ = sm_enc.render_from(40, &theme, 0);
        assert!(unsettled() > u_tr, "transient encode error must keep StreamingMarkdown unsettled");
        let ev = enc_rx.recv_until(|e| matches!(e, TestEvent::EncodeTransient(_)), timeout);
        assert_eq!(ev, TestEvent::EncodeTransient(attempt));
    }
    let key = (Source::Path(enc_s.clone()), 40usize, 16usize, Protocol::Kitty, (2u32, 2u32));
    assert!(ENCODE_BACKOFF.pending_deadline(&key).is_some(), "encode must remain in backoff after attempt 3");
    while ENCODE_BACKOFF.pending_deadline(&key).is_some() {
        std::thread::sleep(Duration::from_millis(15));
    }
    let _ = sm_enc.render_from(40, &theme, 0);
    enc_rx.recv_until(|e| matches!(e, TestEvent::EncodeDone), timeout);
    let u_done = unsettled();
    let enc_recovered = sm_enc.render_from(40, &theme, 0);
    assert_eq!(unsettled(), u_done);
    assert!(
        enc_recovered.iter().any(|l| l.raw.is_some()),
        "StreamingMarkdown must recover from dropped & transient encode"
    );

    // 4. SAMPLE_QUEUE Poll::Dropped during CACHE error recheck keeps encode unsettled until recheck runs.
    let recheck_drop_path = dir.path().join("drop-sample-recheck.png");
    let recheck_drop_s = recheck_drop_path.to_string_lossy().replace('\\', "/");
    let valid_png = tiny();
    let mut corrupt = valid_png.clone();
    let cn = corrupt.len();
    for b in &mut corrupt[cn - 20..cn - 12] {
        *b ^= 0xff;
    }
    std::fs::write(&recheck_drop_path, &corrupt).unwrap();
    let recheck_drop_src = Source::Path(recheck_drop_s.clone());
    let fixed_drop_stamp = source_stamp(&recheck_drop_src).expect("corrupt stamp");
    let _drop_stamp_guard = override_stamp_for_test(&recheck_drop_s, fixed_drop_stamp);
    let recheck_drop_rx = subscribe_path_events(&recheck_drop_s);
    assert_eq!(render_when_ready(&recheck_drop_src, 16, 40).len(), 1);
    std::fs::write(&recheck_drop_path, &valid_png).unwrap();
    std::thread::sleep(CACHE_CHECK_COOLDOWN + Duration::from_millis(5));

    SAMPLE_QUEUE.wait_idle();
    SAMPLE_QUEUE.fail_next_spawn();
    let mut sm_recheck_drop = super::super::markdown::StreamingMarkdown::new();
    sm_recheck_drop.push(&format!("![img]({recheck_drop_s})\n"));
    let u_rd = unsettled();
    let _ = sm_recheck_drop.render_from(40, &theme, 0);
    assert!(unsettled() > u_rd, "dropped error recheck must keep StreamingMarkdown unsettled");
    recheck_drop_rx.recv_until(|e| matches!(e, TestEvent::EncodeDropped), timeout);

    let deadline = std::time::Instant::now() + timeout;
    let rd_lines = loop {
        let u = unsettled();
        let lines = sm_recheck_drop.render_from(40, &theme, 0);
        if unsettled() == u && lines.iter().any(|l| l.raw.is_some()) {
            break lines;
        }
        let rem = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(!rem.is_zero(), "StreamingMarkdown did not recover after dropped error recheck");
        recheck_drop_rx.recv_until(
            |e| matches!(e, TestEvent::EncodeRecheckDone(_) | TestEvent::HeaderDone | TestEvent::EncodeDone),
            rem,
        );
    };
    assert!(rd_lines.iter().any(|l| l.raw.is_some()), "StreamingMarkdown must recover after dropped error recheck");

    set_protocol(Protocol::None);
    set_cell_px(9, 18);
}

#[cfg(unix)]
#[test]
fn non_regular_local_paths_do_not_block_or_probe() {
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;
    use std::time::Duration;

    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("pipe.png");
    let c_fifo = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    let sock = dir.path().join("sock.png");
    let _listener = UnixListener::bind(&sock).unwrap();
    let subdir = dir.path().join("dir.png");
    std::fs::create_dir(&subdir).unwrap();

    let fifo_s = fifo.to_string_lossy().into_owned();
    let sock_s = sock.to_string_lossy().into_owned();
    let dir_s = subdir.to_string_lossy().into_owned();

    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        set_protocol(Protocol::Kitty);
        let t = Theme::default();

        // source_stamp must reject non-regular files.
        assert!(source_stamp(&Source::Path(fifo_s.clone())).is_none(), "FIFO must have no stamp");
        assert!(source_stamp(&Source::Path(sock_s.clone())).is_none(), "socket must have no stamp");
        assert!(source_stamp(&Source::Path(dir_s.clone())).is_none(), "dir must have no stamp");
        assert!(source_stamp(&Source::Path("/dev/null".into())).is_none(), "char device must have no stamp");

        // image_header::dimensions, path_sample_hash, Source::load, and render must not block.
        assert_eq!(super::super::image_header::dimensions(&Source::Path(fifo_s.clone())), None);
        assert_eq!(super::super::image_header::dimensions(&Source::Path(sock_s.clone())), None);
        assert_eq!(super::super::image_header::dimensions(&Source::Path("/dev/null".into())), None);
        assert_eq!(path_sample_hash(&fifo_s), None);
        assert!(matches!(Source::Path(fifo_s.clone()).load_with_meta().0, LoadOutcome::DeterministicErr(_)));
        assert!(matches!(Source::Path("/dev/zero".into()).load_with_meta().0, LoadOutcome::DeterministicErr(_)));

        let lines = render(&Source::Path(fifo_s), 10, 40, 40, &t);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].plain(), "[image: pipe.png]");
        set_protocol(Protocol::None);
        let _ = tx.send(());
    });

    rx.recv_timeout(Duration::from_secs(2)).expect("non-regular image path blocked or failed");
}

#[test]
fn viewport_rows_clamps_tall_images_for_kitty_iterm2_and_sixel_and_strips_clipped_raw() {
    let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let t = Theme::default();
    set_cell_px(8, 16);
    let mut tall = image::RgbaImage::new(320, 1600);
    for (x, y, p) in tall.enumerate_pixels_mut() {
        *p = image::Rgba([(x & 255) as u8, (y & 255) as u8, 200, 255]);
    }
    let src = Source::Bytes(png_bytes(&image::DynamicImage::ImageRgba8(tall)).unwrap().into());
    for proto in [Protocol::Kitty, Protocol::Iterm2, Protocol::Sixel] {
        set_protocol(proto);
        let lines = {
            let _b = blocking();
            let _vp = viewport_rows(12);
            render(&src, 200, 80, 80, &t)
        };
        assert!(lines.len() <= 12, "{proto:?} exceeded viewport_rows=12 (got {})", lines.len());
        let raw = lines.last().unwrap().raw.as_deref().expect("placed image raw");
        let up = raw
            .strip_prefix("\r\x1b[")
            .and_then(|r| r.split_once('A'))
            .and_then(|(n, _)| n.parse::<usize>().ok())
            .unwrap_or(0);
        assert!(up < lines.len(), "{proto:?} cursor-up {up} >= {}", lines.len());
        if proto == Protocol::Kitty {
            let r_val: usize = raw
                .split(',')
                .find_map(|f| f.strip_prefix("r="))
                .and_then(|s| s.split([',', ';']).next())
                .and_then(|n| n.parse().ok())
                .unwrap();
            assert!(r_val <= 12, "Kitty r={r_val} exceeded 12 rows: {raw:?}");
        } else if proto == Protocol::Iterm2 {
            let h_val: usize =
                raw.split(';').find_map(|f| f.strip_prefix("height=")).and_then(|n| n.parse().ok()).unwrap();
            assert!(h_val <= 12, "iTerm2 height={h_val} exceeded 12 rows: {raw:?}");
        }

        // Labeled node (`render_with_label`) includes caption while keeping total lines <= 12.
        let mut labeled = {
            let _b = blocking();
            let _vp = viewport_rows(12);
            render_with_label(&src, 200, 80, 80, &t, 77, Some("diagram.png"))
        };
        assert!(labeled.len() <= 12, "{proto:?} labeled exceeded viewport_rows=12 (got {})", labeled.len());
        assert_eq!(labeled.last().unwrap().plain(), "[image: diagram.png 320×1600]");

        // Trimming top rows must invalidate oversized cursor-up sequences safely.
        labeled.drain(..2);
        strip_clipped_raw_images(&mut labeled);
        assert!(labeled.iter().all(|l| l.raw.is_none()), "clipped image must drop stale cursor-up raw");
    }

    // Partially clipped windowed images must drop `.raw` AND increment `suppressed()`.
    set_protocol(Protocol::Kitty);
    let sup_before = suppressed();
    let partially_clipped = {
        let _b = blocking();
        let _vp = viewport_rows(12);
        let _w = window(2, 20);
        let _o = row_offset(0);
        render(&src, 200, 80, 80, &t)
    };
    assert!(partially_clipped.iter().all(|l| l.raw.is_none()), "clipped windowed image must drop raw payload");
    assert_eq!(suppressed(), sup_before + 1, "clipped windowed image must increment suppressed()");

    set_protocol(Protocol::None);
    set_cell_px(9, 18);
}
