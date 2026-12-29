use super::*;

fn dict(entries: &[(&str, &str)]) -> Dict {
    entries.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

fn chain(store: &Store, codes: &[&str]) {
    store.set_chain(codes.iter().map(|c| c.to_string()).collect());
}

/// dsh `packages/client/locale/tests/locale.client.spec.ts:58` (active locale -> English -> key).
#[test]
fn text_without_a_translation_is_the_english_source() {
    let store = Store::default();
    store.put(1, "ns", "ja", dict(&[("Hello", "こんにちは")]));
    assert_eq!(store.tr("ns", "Hello"), "Hello", "no chain is English");
    chain(&store, &["ja"]);
    assert_eq!(store.tr("ns", "Hello"), "こんにちは");
    assert_eq!(store.tr("ns", "Bye"), "Bye", "unknown key");
    assert_eq!(store.tr("other", "Hello"), "Hello", "unknown namespace");
}

/// dsh `locale.client.spec.ts:265` (each language's fallback, for every key).
#[test]
fn the_chain_is_walked_key_by_key() {
    let store = Store::default();
    store.put(1, "ns", "zh-CN", dict(&[("a", "简"), ("b", "简")]));
    store.put(2, "ns", "zh-Hant", dict(&[("a", "繁")]));
    chain(&store, &["zh-Hant", "zh-CN"]);
    assert_eq!(store.tr("ns", "a"), "繁");
    assert_eq!(store.tr("ns", "b"), "简");
    assert_eq!(store.tr("ns", "c"), "c");
}

/// dsh `locale.client.spec.ts:92` (unknown placeholders stay), and a value is never filled again.
#[test]
fn interpolation_fills_only_the_given_names_once() {
    let store = Store::default();
    store.put(1, "ns", "ja", dict(&[("{known} and {unknown}", "{known} と {unknown}")]));
    chain(&store, &["ja"]);
    assert_eq!(store.trf("ns", "{known} and {unknown}", &[("known", "A")]), "A と {unknown}");
    assert_eq!(store.trf("ns", "{ {a} {} {a", &[("a", "1")]), "{ 1 {} {a");
    assert_eq!(store.trf("ns", "{a}{b}", &[("a", "{b}"), ("b", "2")]), "{b}2");
}

/// Adapted from dsh `locale.client.spec.ts:106`: mare layers what dsh rejects as a duplicate.
#[test]
fn the_newest_dictionary_wins_per_key_and_removing_it_restores_the_older() {
    let store = Store::default();
    store.put(1, "ns", "ja", dict(&[("a", "1a"), ("b", "1b")]));
    store.put(2, "ns", "ja", dict(&[("a", "2a")]));
    chain(&store, &["ja"]);
    assert_eq!((store.tr("ns", "a"), store.tr("ns", "b")), ("2a".into(), "1b".into()));
    store.remove(2);
    assert_eq!((store.tr("ns", "a"), store.tr("ns", "b")), ("1a".into(), "1b".into()));
}
