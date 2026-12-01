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

#[test]
fn fuzzy_replace_long_single_line_multi_match_is_linear_time_and_bounded_alloc() {
    use std::time::Instant;

    // Build ~0.4-1 MiB single lines with 100k matches: `"tok;\t"` misses exact matching on the
    // ASCII line (entering `find_fuzzy_ranges` with `kept.len() == norm_line.len()` O(1) identity),
    // and `"\"tok\";"` misses exact matching on the Unicode line (entering dual `LinePosCursor`).
    let repeats = 100_000usize;
    let mut ascii_line = "tok;tok;".repeat(repeats / 2);
    ascii_line.push_str("   \n");

    let mut unicode_line = "\u{201C}tok\u{201D};".repeat(repeats);
    unicode_line.push_str("   \n");

    let expected_replaced = format!("{}   \n", "X;".repeat(repeats));

    for (label, doc, needle) in
        [("ascii-identity", ascii_line.as_str(), "tok;\t"), ("unicode-cursor", unicode_line.as_str(), "\"tok\";")]
    {
        let t0 = Instant::now();
        let before_cur = CURRENT.load(Ordering::SeqCst);
        reset_stats();
        let out = mare_edit::replace::replace(doc, needle, "X;", true).unwrap();
        let elapsed = t0.elapsed();
        let peak_delta = PEAK.load(Ordering::SeqCst).saturating_sub(before_cur);
        let total_alloc = TOTAL.load(Ordering::SeqCst);
        assert_eq!(out, expected_replaced, "full output mismatch for {label}");
        eprintln!(
            "long single-line {label} ({repeats} matches, len={} B): elapsed={:.2}ms, peak_delta={peak_delta} B, total_alloc={total_alloc} B",
            doc.len(),
            elapsed.as_secs_f64() * 1000.0,
        );
        assert!(elapsed.as_secs_f64() < 2.0, "expected linear-time execution for {label}, took {elapsed:?}");
        assert!(
            peak_delta <= doc.len() * 2 + repeats * 32 + 256 * 1024,
            "excessive peak allocation for {label}: peak_delta={peak_delta}, len={}",
            doc.len()
        );
        assert!(
            total_alloc <= doc.len() * 3 + repeats * 64 + 512 * 1024,
            "excessive total allocation for {label}: total_alloc={total_alloc}, len={}",
            doc.len()
        );
    }

    // Also test `!replace_all` ambiguity scan on genuine fuzzy ASCII (`"tok;\t"`) with 100k matches
    // (must fail Ambiguous with zero `splice` output allocation).
    let before_cur = CURRENT.load(Ordering::SeqCst);
    reset_stats();
    let t0 = Instant::now();
    let ascii_ambig = mare_edit::replace::replace(&ascii_line, "tok;\t", "X;", false).unwrap_err();
    let elapsed_ascii = t0.elapsed();
    let peak_ascii_ambig = PEAK.load(Ordering::SeqCst).saturating_sub(before_cur);
    let total_ascii_ambig = TOTAL.load(Ordering::SeqCst);
    assert!(
        matches!(ascii_ambig, mare_edit::replace::ReplaceError::Ambiguous { count: 100_000, .. }),
        "{ascii_ambig:?}"
    );
    assert!(elapsed_ascii.as_secs_f64() < 1.0, "ascii ambiguity took {elapsed_ascii:?}");
    assert!(
        total_ascii_ambig <= ascii_line.len() * 2 + repeats * 64 + 512 * 1024,
        "ascii ambiguity alloc={total_ascii_ambig}, peak={peak_ascii_ambig}"
    );

    // Also test `!replace_all` ambiguity scan on overlapping patterns in a 50k-char Unicode line.
    let overlap_line = format!("{}   \n", "\u{201C}".repeat(50_000));
    let t0 = Instant::now();
    let err = mare_edit::replace::replace(&overlap_line, "\"\"", "X", false).unwrap_err();
    let elapsed = t0.elapsed();
    assert!(matches!(err, mare_edit::replace::ReplaceError::Ambiguous { count: 49_999, .. }), "{err:?}");
    assert!(elapsed.as_secs_f64() < 1.0, "overlapping ambiguity scan must be linear, took {elapsed:?}");
}
