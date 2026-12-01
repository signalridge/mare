use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct TrackingAlloc;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static TOTAL: AtomicUsize = AtomicUsize::new(0);

fn update_peak(cur: usize) {
    let mut prev = PEAK.load(Ordering::Relaxed);
    while cur > prev {
        match PEAK.compare_exchange_weak(prev, cur, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(p) => prev = p,
        }
    }
}

unsafe impl GlobalAlloc for TrackingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let cur = CURRENT.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            update_peak(cur);
            TOTAL.fetch_add(layout.size(), Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            if new_size >= layout.size() {
                let delta = new_size - layout.size();
                let cur = CURRENT.fetch_add(delta, Ordering::Relaxed) + delta;
                update_peak(cur);
                TOTAL.fetch_add(delta, Ordering::Relaxed);
            } else {
                CURRENT.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        new_ptr
    }
}

#[global_allocator]
static ALLOC: TrackingAlloc = TrackingAlloc;

fn reset_stats() {
    let cur = CURRENT.load(Ordering::SeqCst);
    PEAK.store(cur, Ordering::SeqCst);
    TOTAL.store(0, Ordering::SeqCst);
}

fn measure_fuzzy_replace(size_bytes: usize) -> (usize, usize, usize) {
    let line = "const item = \u{201C}alpha\u{201D}; // filler text for benchmark line padding\n";
    let mut doc = String::with_capacity(size_bytes + 256);
    while doc.len() + line.len() < size_bytes {
        doc.push_str(line);
    }
    let target = "let target = \u{201C}needle\u{201D};   \nsecond_line\n";
    let insert_at = doc.len() / 2;
    let split = doc[..insert_at].rfind('\n').map_or(0, |i| i + 1);
    doc.insert_str(split, target);

    let before_cur = CURRENT.load(Ordering::SeqCst);
    reset_stats();
    let res = mare_edit::replace::replace(
        &doc,
        "let target = \"needle\";\nsecond_line",
        "let target = \"updated\";\nsecond_line",
        false,
    )
    .unwrap();
    let peak_delta = PEAK.load(Ordering::SeqCst).saturating_sub(before_cur);
    let total = TOTAL.load(Ordering::SeqCst);
    assert!(res.contains("updated"));
    (doc.len(), peak_delta, total)
}

#[test]
fn fuzzy_replace_peak_allocations_1m_5m_10m() {
    let mut results = Vec::new();
    for mb in [1usize, 5, 10] {
        let (input_len, peak_delta, total) = measure_fuzzy_replace(mb * 1024 * 1024);
        eprintln!(
            "fuzzy_replace {mb} MiB (input={input_len} B): peak_delta={peak_delta} B ({:.2}x), total_alloc={total} B",
            peak_delta as f64 / input_len as f64
        );
        results.push((mb, input_len, peak_delta));
    }
    for (mb, input_len, peak_delta) in results {
        // After fix, peak allocation delta during fuzzy replace should stay bounded near the
        // single output string (~1x input) + small overhead, nowhere near 17x.
        assert!(
            peak_delta <= input_len * 3 / 2 + 256 * 1024,
            "excessive peak allocation for {mb} MiB input: peak_delta={peak_delta}, input_len={input_len}"
        );
    }
}

#[test]
fn seek_sequence_fuzzy_pass_does_not_allocate_per_line() {
    let n_lines = 10_000;
    let lines: Vec<String> = (0..n_lines)
        .map(|i| {
            if i == n_lines - 2 {
                "  target \u{201C}value\u{201D}  ".to_string()
            } else {
                format!("  line_{i} = \u{201C}filler\u{201D}  ")
            }
        })
        .collect();
    let pattern = vec!["target \"value\"".to_string()];

    let before_cur = CURRENT.load(Ordering::SeqCst);
    reset_stats();
    let found = mare_edit::apply_patch::seek_sequence(&lines, &pattern, 0, false);
    let peak_delta = PEAK.load(Ordering::SeqCst).saturating_sub(before_cur);
    let total = TOTAL.load(Ordering::SeqCst);
    assert_eq!(found, Some(n_lines - 2));
    eprintln!("seek_sequence 10k lines: peak_delta={peak_delta} B, total_alloc={total} B");
    assert_eq!(total, 0, "fuzzy seek_sequence pass should not allocate per comparison");
}
