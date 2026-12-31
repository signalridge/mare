//! The user's preferred UI languages from the OS behind `mare.env.languages()`:
//! `GetUserPreferredUILanguages` on Windows, `NSLocale.preferredLanguages` on macOS, empty elsewhere.

/// The user's preferred UI languages from the OS, most preferred first, as BCP 47 tags.
/// Queried at most once per process; empty on platforms other than Windows and macOS or when the OS
/// call fails.
pub fn os_languages() -> &'static [String] {
    static LANGUAGES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LANGUAGES.get_or_init(query_os_languages)
}

#[cfg(any(windows, test))]
fn decode_multi_sz(units: &[u16]) -> Vec<String> {
    let mut out = Vec::new();
    for segment in units.split(|&u| u == 0) {
        if segment.is_empty() {
            break;
        }
        if let Ok(tag) = String::from_utf16(segment) {
            out.push(tag);
        }
    }
    out
}

#[cfg(any(windows, test))]
fn query_preferred_ui_languages(mut call: impl FnMut(&mut u32, Option<&mut [u16]>, &mut u32) -> bool) -> Vec<String> {
    let mut num_languages = 0u32;
    let mut buf_len = 0u32;
    if !call(&mut num_languages, None, &mut buf_len) || num_languages == 0 || buf_len == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u16; buf_len as usize];
    if !call(&mut num_languages, Some(&mut buf), &mut buf_len) || num_languages == 0 {
        return Vec::new();
    }
    let used = (buf_len as usize).min(buf.len());
    decode_multi_sz(&buf[..used])
}

#[cfg(windows)]
fn query_os_languages() -> Vec<String> {
    use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};
    query_preferred_ui_languages(|num, buf, len| {
        let ptr = buf.map_or(std::ptr::null_mut(), |b| b.as_mut_ptr());
        // SAFETY: When `ptr` is null, `*len` is 0 and Win32 only writes the required count and
        // UTF-16 length. When `ptr` is non-null, it points to a writable buffer of `*len` UTF-16
        // code units allocated from the first call.
        unsafe { GetUserPreferredUILanguages(MUI_LANGUAGE_NAME, num, ptr, len) != 0 }
    })
}

#[cfg(target_os = "macos")]
fn query_os_languages() -> Vec<String> {
    // `NSLocale.preferredLanguages` is thread-safe (no main-thread requirement) and returns a
    // `Retained<NSArray<NSString>>` managed by objc2's ownership type.
    objc2::rc::autoreleasepool(|_| {
        objc2_foundation::NSLocale::preferredLanguages()
            .iter()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .collect()
    })
}

#[cfg(not(any(windows, target_os = "macos")))]
fn query_os_languages() -> Vec<String> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::{decode_multi_sz, query_preferred_ui_languages};

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn decode_multi_sz_splits_stops_at_double_nul_and_skips_invalid_utf16() {
        assert!(decode_multi_sz(&[]).is_empty());
        assert!(decode_multi_sz(&[0]).is_empty());
        assert!(decode_multi_sz(&[0, 0]).is_empty());
        assert_eq!(decode_multi_sz(&utf16("ja-JP\0\0")), vec!["ja-JP"]);
        assert_eq!(decode_multi_sz(&utf16("ja-JP\0en-US\0\0")), vec!["ja-JP", "en-US"]);
        assert_eq!(decode_multi_sz(&utf16("ja-JP\0\0en-US\0\0")), vec!["ja-JP"]);
        assert_eq!(decode_multi_sz(&utf16("zh-Hans-CN\0zh-Hant-TW")), vec!["zh-Hans-CN", "zh-Hant-TW"]);
        let mut with_surrogate = vec![0xD800, 0];
        with_surrogate.extend(utf16("ja-JP\0\0"));
        assert_eq!(decode_multi_sz(&with_surrogate), vec!["ja-JP"]);
    }

    #[test]
    fn query_preferred_ui_languages_uses_two_calls_and_returns_empty_on_failure() {
        // First call fails.
        assert!(query_preferred_ui_languages(|_, _, _| false).is_empty());
        // First call reports empty count or empty length.
        assert!(
            query_preferred_ui_languages(|num, _, len| {
                *num = 0;
                *len = 4;
                true
            })
            .is_empty()
        );
        assert!(
            query_preferred_ui_languages(|num, _, len| {
                *num = 1;
                *len = 0;
                true
            })
            .is_empty()
        );
        // Second call fails.
        assert!(
            query_preferred_ui_languages(|num, buf, len| {
                if buf.is_none() {
                    *num = 1;
                    *len = 8;
                    return true;
                }
                false
            })
            .is_empty()
        );
        // Second call reports zero languages.
        assert!(
            query_preferred_ui_languages(|num, buf, len| {
                if buf.is_none() {
                    *num = 1;
                    *len = 8;
                    return true;
                }
                *num = 0;
                true
            })
            .is_empty()
        );
        // Happy path plus second call returning a shorter written length than allocated.
        let payload = utf16("ja-JP\0en-US\0\0");
        let mut calls = 0usize;
        let got = query_preferred_ui_languages(|num, buf, len| {
            calls += 1;
            match buf {
                None => {
                    assert_eq!(*len, 0);
                    *num = 2;
                    *len = (payload.len() + 4) as u32;
                    true
                }
                Some(out) => {
                    assert_eq!(out.len(), payload.len() + 4);
                    out[..payload.len()].copy_from_slice(&payload);
                    out[payload.len()..].copy_from_slice(&utf16("xx\0\0"));
                    *num = 2;
                    *len = payload.len() as u32;
                    true
                }
            }
        });
        assert_eq!(calls, 2);
        assert_eq!(got, vec!["ja-JP", "en-US"]);
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    #[test]
    fn os_languages_is_empty_on_other_platforms() {
        assert!(super::os_languages().is_empty());
    }
}
