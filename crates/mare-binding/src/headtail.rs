//! Capped output buffer that keeps the beginning *and* the end of a command's output, dropping the
//! middle (adapted from Codex `core/src/unified_exec/head_tail_buffer.rs`, Apache-2.0 — see
//! THIRD_PARTY_NOTICES.md). The head matters: compilers and test runners often print the first
//! error at the top, and a tail-only buffer loses it.

use std::collections::VecDeque;

/// Room kept for the omission marker so `finish()` stays within `max` bytes.
const MARKER_RESERVE: usize = 48;

pub struct HeadTail {
    head_budget: usize,
    tail_budget: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    omitted: usize,
}

/// Marker inserted where the middle was dropped (Codex `format_output_omission_marker`).
pub fn marker(omitted: usize) -> String {
    format!("\n... {omitted} bytes omitted ...\n")
}

impl HeadTail {
    /// Retain at most `max` bytes (marker included): half head, half tail.
    pub fn new(max: usize) -> Self {
        let usable = if max > MARKER_RESERVE * 4 { max - MARKER_RESERVE } else { max };
        let head_budget = usable / 2;
        Self { head_budget, tail_budget: usable - head_budget, head: Vec::new(), tail: VecDeque::new(), omitted: 0 }
    }

    pub fn push(&mut self, data: &[u8]) {
        let room = self.head_budget.saturating_sub(self.head.len());
        let (h, rest) = data.split_at(room.min(data.len()));
        self.head.extend_from_slice(h);
        if rest.is_empty() {
            return;
        }
        self.tail.extend(rest);
        if self.tail.len() > self.tail_budget {
            let over = self.tail.len() - self.tail_budget;
            self.tail.drain(..over);
            self.omitted += over;
        }
    }

    /// Bytes dropped from the middle so far.
    pub fn omitted(&self) -> usize {
        self.omitted
    }

    /// head + (marker if anything was dropped) + tail.
    pub fn finish(self) -> Vec<u8> {
        let mut out = self.head;
        if self.omitted > 0 {
            out.extend_from_slice(marker(self.omitted).as_bytes());
        }
        out.extend(self.tail);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_head_and_tail_and_marks_the_gap() {
        let mut b = HeadTail::new(1000);
        b.push(b"FIRST ERROR\n");
        for i in 0..10_000 {
            b.push(format!("line {i}\n").as_bytes());
        }
        b.push(b"LAST LINE\n");
        assert!(b.omitted() > 0);
        let out = String::from_utf8(b.finish()).unwrap();
        assert!(out.starts_with("FIRST ERROR\n"), "head lost");
        assert!(out.ends_with("LAST LINE\n"), "tail lost");
        assert!(out.contains("bytes omitted"));
        assert!(out.len() <= 1000, "{} > max", out.len());
    }

    #[test]
    fn small_output_is_untouched() {
        let mut b = HeadTail::new(1000);
        b.push(b"hello ");
        b.push(b"world");
        assert_eq!(b.omitted(), 0);
        assert_eq!(b.finish(), b"hello world");
    }
}
