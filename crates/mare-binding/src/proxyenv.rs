//! Proxy settings for `mare.http` and for child processes.
//!
//! - Supported: HTTP(S) proxies from `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` (either casing)
//!   with `NO_PROXY`, read by reqwest itself. SOCKS proxies and PAC files are not supported:
//!   when one is the proxy a request would use, that is a clear error, never a silent direct
//!   connection. A variable the request would not read (e.g. a SOCKS `ALL_PROXY` next to an
//!   `HTTPS_PROXY`) does not fail it.
//! - Child processes inherit the proxy variables exactly as the user wrote them, in the user's
//!   casing; when a proxy is set but no
//!   `NO_PROXY` is, the loopback defaults are added.

pub const PROXY_VARS: &[&str] = &["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"];
pub const DEFAULT_NO_PROXY: &str = "localhost,127.0.0.1,::1";

/// Err with a readable message when the proxy a request to `url` would use is something
/// mare.http can't use. The proxy is picked by hyper-util's matcher (the one reqwest uses), fed
/// the same variables: `HTTP_PROXY` for `http://` / `ws://`, `HTTPS_PROXY` for `https://` /
/// `wss://` (the first set name, uppercase first), `ALL_PROXY` when that value does not parse as a
/// proxy URL, and none for a `NO_PROXY` host. Each value it would read is tested on its raw text,
/// so a SOCKS or PAC value it can't parse is refused too instead of meaning a direct connection.
pub fn check_supported(url: &url::Url, env: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
    judge(url, env, true)
}

/// For a client whose requests mare can't check one by one (rmcp's loopback OAuth discovery):
/// [`check_supported`] for both schemes as if for any host, without the `NO_PROXY` bypass, so it
/// is never looser than the per-request check. Pass the raw environment, as reqwest reads it.
pub fn check_any_host(env: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
    ["http://h/", "https://h/"].into_iter().try_for_each(|u| judge(&url::Url::parse(u).unwrap(), env, false))
}

fn judge(url: &url::Url, env: &dyn Fn(&str) -> Option<String>, no_proxy: bool) -> Result<(), String> {
    use hyper_util::client::proxy::matcher::Matcher;
    let (scheme, scheme_vars) = match url.scheme() {
        "http" | "ws" => ("http", ["HTTP_PROXY", "http_proxy"]),
        "https" | "wss" => ("https", ["HTTPS_PROXY", "https_proxy"]),
        _ => return Ok(()),
    };
    let mut target = url.clone();
    let Ok(()) = target.set_scheme(scheme) else { return Ok(()) };
    let Ok(uri) = target.as_str().parse::<http::Uri>() else { return Ok(()) };
    let first_set = |names: [&'static str; 2]| names.into_iter().find_map(|k| env(k).map(|v| (k, v)));
    let no = first_set(["NO_PROXY", "no_proxy"]).map(|(_, v)| v).filter(|_| no_proxy).unwrap_or_default();
    if Matcher::builder().http("http://p").https("http://p").no(no).build().intercept(&uri).is_none() {
        return Ok(());
    }
    let parses = |v: &str| Matcher::builder().http(v).https(v).build().intercept(&uri).is_some();
    let chosen = first_set(scheme_vars);
    let all = chosen.as_ref().is_none_or(|(_, v)| !parses(v)).then(|| first_set(["ALL_PROXY", "all_proxy"]));
    for (k, v) in chosen.into_iter().chain(all.flatten()).filter(|(_, v)| !v.trim().is_empty()) {
        let lower = v.trim().to_ascii_lowercase();
        let shown = mare_shared::redact::redact_str(&v);
        if lower.starts_with("socks") {
            return Err(format!(
                "{k}={shown}: SOCKS proxies are not supported — set an HTTP or HTTPS proxy (e.g. http://host:port)"
            ));
        }
        if lower.ends_with(".pac") || lower.starts_with("pac+") || lower.contains(".pac?") {
            return Err(format!(
                "{k}={shown}: PAC files are not supported — set the proxy URL itself (e.g. http://host:port)"
            ));
        }
    }
    Ok(())
}

/// [`check_supported`] for a request to `raw_url`, with the variables read from the process
/// environment as reqwest reads them (a set but empty variable still hides its other casing). An
/// unparseable URL is left to the request itself to reject.
pub fn check_url(raw_url: &str) -> Result<(), String> {
    match url::Url::parse(raw_url) {
        Ok(url) => check_supported(&url, &|k| std::env::var(k).ok()),
        Err(_) => Ok(()),
    }
}

/// Variables to add to a child process's environment: nothing when no proxy is configured;
/// otherwise the loopback `NO_PROXY` defaults if neither casing of `NO_PROXY` is set. The proxy
/// variables themselves are inherited unchanged (callers keep the parent's values).
pub fn child_overlay(env: &dyn Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    let has_proxy = PROXY_VARS.iter().any(|k| env(k).is_some());
    if !has_proxy || env("NO_PROXY").is_some() || env("no_proxy").is_some() {
        return vec![];
    }
    vec![("NO_PROXY".into(), DEFAULT_NO_PROXY.into()), ("no_proxy".into(), DEFAULT_NO_PROXY.into())]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let m: Vec<(String, String)> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |k: &str| m.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
    }

    fn check(raw_url: &str, pairs: &[(&str, &str)]) -> Result<(), String> {
        check_supported(&url::Url::parse(raw_url).unwrap(), &env(pairs))
    }

    #[test]
    fn socks_and_pac_are_refused_with_a_clear_message() {
        assert!(check("https://api.example.com/", &[("HTTPS_PROXY", "http://proxy:3128")]).is_ok());
        let e = check("https://api.example.com/", &[("ALL_PROXY", "socks5://127.0.0.1:1080")]).unwrap_err();
        assert!(e.contains("SOCKS proxies are not supported"), "{e}");
        let e = check("https://api.example.com/", &[("HTTPS_PROXY", "socks5://127.0.0.1:1080")]).unwrap_err();
        assert!(e.contains("SOCKS proxies are not supported"), "{e}");
        let e = check("https://api.example.com/", &[("https_proxy", "http://wpad/proxy.pac")]).unwrap_err();
        assert!(e.contains("PAC files are not supported"), "{e}");
        let e = check("wss://api.example.com/", &[("all_proxy", "http://wpad/proxy.pac")]).unwrap_err();
        assert!(e.contains("PAC files are not supported"), "{e}");
    }

    /// #1199: the Clash / V2Ray shell setup exports a SOCKS `all_proxy` next to HTTP
    /// `http_proxy` / `https_proxy`; no request ever goes through the SOCKS value.
    #[test]
    fn only_the_proxy_the_request_would_use_is_judged() {
        let clash = [
            ("https_proxy", "http://127.0.0.1:7890"),
            ("http_proxy", "http://127.0.0.1:7890"),
            ("all_proxy", "socks5://127.0.0.1:7890"),
        ];
        for url in ["https://api.example.com/", "http://api.example.com/", "wss://api.example.com/", "ws://h/"] {
            assert!(check(url, &clash).is_ok(), "{url}");
        }
        // a blank scheme variable is unset, and a set uppercase name hides the lowercase one
        let blank = [("HTTPS_PROXY", ""), ("https_proxy", "http://127.0.0.1:7890"), ("ALL_PROXY", "socks5://h:1")];
        assert!(check("https://api.example.com/", &blank).is_err());
        // a SOCKS ALL_PROXY a NO_PROXY host never reaches
        let bypass = [("ALL_PROXY", "socks5://127.0.0.1:1080"), ("NO_PROXY", "internal.example,localhost")];
        assert!(check("https://svc.internal.example/", &bypass).is_ok());
        assert!(check("https://api.example.com/", &bypass).is_err());
        // PAC chosen for http, while https has its own HTTP proxy
        let pac = [("HTTPS_PROXY", "http://proxy:3128"), ("HTTP_PROXY", "http://wpad/proxy.pac")];
        assert!(check("https://api.example.com/", &pac).is_ok());
        assert!(check("http://api.example.com/", &pac).unwrap_err().contains("PAC files are not supported"));
    }

    /// reqwest still sends these requests through the SOCKS `ALL_PROXY`, so they must get the
    /// SOCKS error: its NoProxy reads `host:port` as a domain that never matches, and a scheme
    /// value it cannot parse falls back to `ALL_PROXY`.
    #[test]
    fn the_proxy_is_judged_as_reqwest_picks_it() {
        let e =
            check("https://api.example.com/", &[("ALL_PROXY", "socks5://h:1"), ("NO_PROXY", "api.example.com:443")]);
        assert!(e.unwrap_err().contains("ALL_PROXY=socks5://h:1: SOCKS proxies are not supported"));
        for bad in ["ftp://p:1", "http://bad host:1"] {
            let e = check("https://a.b/", &[("HTTPS_PROXY", bad), ("ALL_PROXY", "socks5://p:1")]).unwrap_err();
            assert!(e.contains("ALL_PROXY=socks5://p:1: SOCKS"), "{bad}: {e}");
        }
        // a PAC value hyper-util can't parse would otherwise mean a silent direct connection
        let e = check("https://a.b/", &[("HTTPS_PROXY", "pac+http://wpad/x")]).unwrap_err();
        assert!(e.contains("PAC files are not supported"), "{e}");
    }

    /// rmcp's loopback metadata discovery is not checked per URL: whatever either scheme would
    /// read is judged for any host, including SOCKS forms hyper-util drops (a direct connection).
    #[test]
    fn a_client_checked_once_judges_both_schemes_for_any_host() {
        let e = check_any_host(&env(&[("HTTP_PROXY", "pac+http://127.0.0.1:1/proxy")])).unwrap_err();
        assert!(e.contains("HTTP_PROXY=pac+http://127.0.0.1:1/proxy: PAC files are not supported"), "{e}");
        for bad in ["socks://127.0.0.1:1080/", "SOCKS5://h:1"] {
            assert!(check_any_host(&env(&[("https_proxy", bad), ("NO_PROXY", "*")])).is_err(), "{bad}");
        }
        // reqwest takes the blank HTTP_PROXY, so http falls back to the SOCKS ALL_PROXY
        let blank = [
            ("HTTPS_PROXY", "http://p:1"),
            ("HTTP_PROXY", ""),
            ("http_proxy", "http://p:1"),
            ("ALL_PROXY", "socks://x:1"),
        ];
        assert!(check_any_host(&env(&blank)).is_err());
        let clash = [("HTTPS_PROXY", "http://p:1"), ("HTTP_PROXY", "http://p:1"), ("ALL_PROXY", "socks5://p:1")];
        assert!(check_any_host(&env(&clash)).is_ok());
    }

    #[test]
    fn proxy_credentials_are_redacted_in_the_error() {
        let e = check("https://a.b/", &[("HTTPS_PROXY", "socks5h://u:secretpw@s:1")]).unwrap_err();
        assert!(!e.contains("secretpw"), "{e}");
    }

    #[test]
    fn children_get_loopback_no_proxy_only_when_a_proxy_is_set_without_one() {
        assert!(child_overlay(&env(&[])).is_empty());
        assert!(child_overlay(&env(&[("HTTPS_PROXY", "http://p:1"), ("no_proxy", "corp")])).is_empty());
        let o = child_overlay(&env(&[("https_proxy", "http://p:1")]));
        assert!(o.contains(&("NO_PROXY".into(), DEFAULT_NO_PROXY.into())), "{o:?}");
    }
}
