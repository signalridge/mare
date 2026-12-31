//! Interface translations: an owned string-table registry with a fallback chain and `{name}`
//! interpolation, held by [`crate::ui::UiShared`].
//!
//! The English source text is the key, so text without a translation shows as written. Rust chrome
//! reads the store on every draw; Lua fills it through `mare.i18n` (`preset/i18n.lua`), which also
//! runs the lazy loaders, so nothing here ever calls Lua. Which languages exist and which one is
//! active is the business of the plugin that calls `mare.i18n.use`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::RwLock;

/// Namespace of the text drawn by Rust.
pub const CORE_NS: &str = "core";

type Dict = HashMap<String, String>;

#[derive(Default)]
pub struct Store {
    inner: RwLock<Inner>,
}

#[derive(Default)]
struct Inner {
    /// The active locale, then its fallbacks; never contains `en`, the language of the keys.
    chain: Vec<String>,
    /// namespace -> locale -> registrations, oldest first
    catalogs: HashMap<String, HashMap<String, Vec<(u64, Dict)>>>,
}

impl Inner {
    /// Per locale of the chain, the newest registration that has the key.
    fn lookup(&self, ns: &str, english: &str) -> Option<&str> {
        if self.chain.is_empty() {
            return None;
        }
        let locales = self.catalogs.get(ns)?;
        self.chain
            .iter()
            .filter_map(|code| locales.get(code))
            .find_map(|entries| entries.iter().rev().find_map(|(_, dict)| dict.get(english)))
            .map(String::as_str)
    }
}

impl Store {
    /// Set the active locale followed by its fallbacks.
    pub fn set_chain(&self, chain: Vec<String>) {
        self.inner.write().unwrap().chain = chain;
    }

    /// The active locale; `None` is English.
    pub fn locale(&self) -> Option<String> {
        self.inner.read().unwrap().chain.first().cloned()
    }

    /// Add the dictionary `id` (English -> translation) for a namespace and locale.
    pub fn put(&self, id: u64, ns: &str, code: &str, dict: Dict) {
        let mut inner = self.inner.write().unwrap();
        inner.catalogs.entry(ns.to_owned()).or_default().entry(code.to_owned()).or_default().push((id, dict));
    }

    /// Remove the dictionary `id`; the ones it covered show again.
    pub fn remove(&self, id: u64) {
        let mut inner = self.inner.write().unwrap();
        for entries in inner.catalogs.values_mut().flat_map(HashMap::values_mut) {
            entries.retain(|(entry, _)| *entry != id);
        }
    }

    /// `english` in the active locale, else in its fallbacks, else as written.
    pub fn tr<'a>(&self, ns: &str, english: &'a str) -> Cow<'a, str> {
        match self.inner.read().unwrap().lookup(ns, english) {
            Some(text) => Cow::Owned(text.to_owned()),
            None => Cow::Borrowed(english),
        }
    }

    /// [`Self::tr`], then each `{name}` of `vars` filled in; other braces stay as written.
    pub fn trf(&self, ns: &str, english: &str, vars: &[(&str, &str)]) -> String {
        interpolate(&self.tr(ns, english), vars)
    }

    /// The store with the namespace fixed.
    pub fn bind<'s>(&'s self, ns: &'s str) -> Bound<'s> {
        Bound { store: self, ns }
    }
}

/// A [`Store`] seen from one namespace.
#[derive(Clone, Copy)]
pub struct Bound<'s> {
    store: &'s Store,
    ns: &'s str,
}

impl Bound<'_> {
    pub fn locale(&self) -> Option<String> {
        self.store.locale()
    }

    pub fn tr<'a>(&self, english: &'a str) -> Cow<'a, str> {
        self.store.tr(self.ns, english)
    }

    pub fn trf(&self, english: &str, vars: &[(&str, &str)]) -> String {
        self.store.trf(self.ns, english, vars)
    }
}

/// One pass over the text, so a value that itself contains `{name}` is never filled in again.
fn interpolate(text: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        rest = &rest[open..];
        let var = vars.iter().find(|(name, _)| rest[1..].strip_prefix(name).is_some_and(|r| r.starts_with('}')));
        match var {
            Some((name, value)) => {
                out.push_str(value);
                rest = &rest[name.len() + 2..];
            }
            None => {
                out.push('{');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
#[path = "i18n_tests.rs"]
mod tests;
