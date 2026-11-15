//! `@path` prompt attachment expansion with per-file and total byte limits.

const MAX_ATTACHMENT_BYTES: u64 = 100 * 1024;
const MAX_TOTAL_ATTACHMENT_BYTES: u64 = 256 * 1024;

enum BoundedRead {
    Ok(String),
    TooLarge(u64),
}

/// Read at most `limit + 1` bytes from `file` so a file that grows after `metadata()` cannot cause
/// unbounded allocation, then validate UTF-8.
fn read_file_bounded(file: std::fs::File, limit: u64, size_hint: u64) -> Option<BoundedRead> {
    use std::io::Read;
    let mut buf = Vec::with_capacity(size_hint.min(limit).saturating_add(1) as usize);
    file.take(limit.saturating_add(1)).read_to_end(&mut buf).ok()?;
    let len = buf.len() as u64;
    if len > limit {
        return Some(BoundedRead::TooLarge(len));
    }
    let content = String::from_utf8(buf).ok()?;
    Some(BoundedRead::Ok(content))
}

fn expand_one_attachment(p: &str, cwd: &std::path::Path, remaining: &mut u64) -> Option<String> {
    let path = cwd.join(p);
    let is_image = matches!(
        path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp")
    );
    if is_image {
        return None;
    }
    let file = std::fs::File::open(&path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    if meta.len() > MAX_ATTACHMENT_BYTES {
        return Some(format!(
            "[@{p} not attached: {} bytes, over the {MAX_ATTACHMENT_BYTES}-byte limit per file — use the read tool if it is needed]",
            meta.len()
        ));
    }
    if meta.len() > *remaining {
        return Some(format!(
            "[@{p} not attached: the attachments of this message would exceed {MAX_TOTAL_ATTACHMENT_BYTES} bytes — use the read tool if it is needed]"
        ));
    }
    let limit = MAX_ATTACHMENT_BYTES.min(*remaining);
    let content = match read_file_bounded(file, limit, meta.len())? {
        BoundedRead::Ok(content) => content,
        BoundedRead::TooLarge(len) => {
            if len > MAX_ATTACHMENT_BYTES {
                return Some(format!(
                    "[@{p} not attached: {len} bytes, over the {MAX_ATTACHMENT_BYTES}-byte limit per file — use the read tool if it is needed]"
                ));
            }
            return Some(format!(
                "[@{p} not attached: the attachments of this message would exceed {MAX_TOTAL_ATTACHMENT_BYTES} bytes — use the read tool if it is needed]"
            ));
        }
    };
    *remaining -= content.len() as u64;
    Some(format!("<file path=\"{p}\">\n{content}\n</file>"))
}

/// `@path` prompt arguments: text files within size limits are attached inline; oversized files
/// emit a skip note; anything else stays as written.
pub(crate) fn expand_attachments(args: &[String], cwd: &std::path::Path) -> String {
    let mut text = vec![];
    let mut files = vec![];
    let mut remaining = MAX_TOTAL_ATTACHMENT_BYTES;
    for a in args {
        if let Some(p) = a.strip_prefix('@')
            && let Some(block) = expand_one_attachment(p, cwd, &mut remaining)
        {
            files.push(block);
            continue;
        }
        text.push(a.clone());
    }
    let mut out = text.join(" ");
    if !files.is_empty() {
        out = format!("{out}\n\n{}", files.join("\n\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{BoundedRead, MAX_ATTACHMENT_BYTES, MAX_TOTAL_ATTACHMENT_BYTES, expand_attachments, read_file_bounded};

    #[test]
    fn read_file_bounded_rejects_oversized_without_unbounded_read() {
        let dir = tempfile::tempdir().unwrap();
        let exact = dir.path().join("exact.txt");
        let over = dir.path().join("over.txt");
        let bad_utf8 = dir.path().join("bad_utf8.bin");
        std::fs::write(&exact, "a".repeat(64)).unwrap();
        std::fs::write(&over, "b".repeat(4096)).unwrap();
        std::fs::write(&bad_utf8, [0xff, 0xfe, 0xfd]).unwrap();

        match read_file_bounded(std::fs::File::open(&exact).unwrap(), 64, 64) {
            Some(BoundedRead::Ok(s)) => assert_eq!(s.len(), 64),
            other => panic!("expected BoundedRead::Ok, got {}", other.is_some()),
        }

        // Even with a small size_hint (simulating file growth after metadata), reading stops at limit + 1.
        match read_file_bounded(std::fs::File::open(&over).unwrap(), 64, 16) {
            Some(BoundedRead::TooLarge(n)) => assert_eq!(n, 65),
            other => panic!("expected BoundedRead::TooLarge(65), got {}", other.is_some()),
        }

        assert!(read_file_bounded(std::fs::File::open(&bad_utf8).unwrap(), 64, 3).is_none());
    }

    #[test]
    fn expand_attachments_caps_per_file_and_total_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small.txt");
        let big = dir.path().join("big.txt");
        std::fs::write(&small, "hello").unwrap();
        std::fs::write(&big, "x".repeat(MAX_ATTACHMENT_BYTES as usize + 1)).unwrap();

        let args = vec!["read".into(), "@small.txt".into(), "@big.txt".into(), "@missing.txt".into()];
        let out = expand_attachments(&args, dir.path());
        assert!(out.starts_with("read @missing.txt\n\n"), "{out}");
        assert!(out.contains("<file path=\"small.txt\">\nhello\n</file>"), "{out}");
        assert!(out.contains("[@big.txt not attached:"), "{out}");
        assert!(out.contains("over the 102400-byte limit per file"), "{out}");
        assert!(!out.contains(&"x".repeat(1000)), "oversized file must not be attached");

        let chunk = "y".repeat(MAX_ATTACHMENT_BYTES as usize);
        std::fs::write(dir.path().join("a.txt"), &chunk).unwrap();
        std::fs::write(dir.path().join("b.txt"), &chunk).unwrap();
        std::fs::write(dir.path().join("c.txt"), &chunk).unwrap();
        let out = expand_attachments(&["@a.txt".into(), "@b.txt".into(), "@c.txt".into()], dir.path());
        assert!(out.contains("<file path=\"a.txt\">"));
        assert!(out.contains("<file path=\"b.txt\">"));
        assert!(!out.contains("<file path=\"c.txt\">"));
        assert!(out.contains(&format!("exceed {MAX_TOTAL_ATTACHMENT_BYTES} bytes")), "{out}");
    }
}
