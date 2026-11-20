//! One buffer line, shared between the buffer and its undo / yank snapshots: cloning it is a
//! reference count, and the first write to a shared line copies just that line (copy on write).
//! A snapshot of an N-line buffer is N pointers, not N strings; reads see a plain `String`.

use std::borrow::Borrow;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub(super) struct TextLine(Arc<String>);

impl Deref for TextLine {
    type Target = String;
    fn deref(&self) -> &String {
        &self.0
    }
}

/// Every mutation goes through here: a line still held by a snapshot is copied first.
impl DerefMut for TextLine {
    fn deref_mut(&mut self) -> &mut String {
        Arc::make_mut(&mut self.0)
    }
}

impl From<String> for TextLine {
    fn from(s: String) -> Self {
        Self(Arc::new(s))
    }
}

/// For `lines.join("\n")`.
impl Borrow<str> for TextLine {
    fn borrow(&self) -> &str {
        &self.0
    }
}
