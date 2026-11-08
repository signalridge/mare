pub mod apply_patch;
pub mod hashline;
pub mod replace;

/// (added, removed) line counts between two texts.
pub fn diff_stats(old: &str, new: &str) -> (usize, usize) {
    use similar::{ChangeTag, TextDiff};
    let d = TextDiff::from_lines(old, new);
    let (mut a, mut r) = (0, 0);
    for c in d.iter_all_changes() {
        match c.tag() {
            ChangeTag::Insert => a += 1,
            ChangeTag::Delete => r += 1,
            ChangeTag::Equal => {}
        }
    }
    (a, r)
}
