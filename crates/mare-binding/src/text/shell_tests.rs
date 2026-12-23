use super::{
    IMAGE_ESTIMATE_BYTES, TokenEstimateHints, approx_tokens, cut, estimate_bytes, estimate_bytes_with_hints,
    is_compound,
};

#[test]
fn token_estimate_counts_bytes_and_images_as_a_constant() {
    assert_eq!(approx_tokens("abcd".len()), 1);
    assert_eq!(approx_tokens("中文".len()), 2, "6 bytes, not 2 characters");
    let img = |data: &str| serde_json::json!([{ "type": "text", "text": "hi" }, { "type": "image", "mime": "image/png", "data": data }]);
    let small = estimate_bytes(&img("eA=="));
    let huge = estimate_bytes(&img(&"A".repeat(2_000_000)));
    assert_eq!(small, huge, "the payload size doesn't matter");
    assert!((IMAGE_ESTIMATE_BYTES..IMAGE_ESTIMATE_BYTES + 100).contains(&small), "{small}");
    let url = serde_json::json!({ "type": "input_image", "image_url": format!("data:image/png;base64,{}", "A".repeat(100_000)) });
    assert!(estimate_bytes(&url) < IMAGE_ESTIMATE_BYTES + 100);
    let mut anthropic_hints = TokenEstimateHints::default();
    anthropic_hints.image_mime_keys.insert("media_type".into());
    let anthropic = serde_json::json!({ "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "A".repeat(50_000) } });
    assert!(estimate_bytes_with_hints(&anthropic, &anthropic_hints) < 2 * IMAGE_ESTIMATE_BYTES);
}

#[test]
fn cut_never_splits_utf8() {
    let s = "a日本🙂b".as_bytes(); // 1 + 3 + 3 + 4 + 1 bytes
    let c = |n, tail, chars| std::str::from_utf8(cut(s, n, tail, chars)).unwrap().to_string();
    assert_eq!(c(5, false, false), "a日"); // byte 5 is inside 本: back off
    assert_eq!(c(7, false, false), "a日本");
    assert_eq!(c(3, true, false), "b"); // the cut lands inside 🙂: move forward
    assert_eq!(c(5, true, false), "🙂b");
    assert_eq!(c(0, false, false), "");
    assert_eq!(c(99, true, false), "a日本🙂b");
    assert_eq!(c(3, false, true), "a日本");
    assert_eq!(c(2, true, true), "🙂b");
    assert_eq!(c(0, true, true), "");
    assert_eq!(c(9, true, true), "a日本🙂b");
    // not UTF-8: code-point units fall back to bytes
    assert_eq!(cut(b"ab\xffcd", 3, false, true), b"ab\xff");
    assert_eq!(cut(b"ab\xffcd", 3, true, true), b"\xffcd");
}

#[test]
fn compound_detection() {
    for c in ["git push; rm -rf /", "a && b", "a | b", "echo $(id)", "echo `id`", "x > f", "a\nb", "echo \"$(id)\""] {
        assert!(is_compound(c), "{c}");
    }
    for c in ["git push origin main", "echo 'a; b | c'", "echo \"a && b\"", "grep -r \\; ."] {
        assert!(!is_compound(c), "{c}");
    }
}
