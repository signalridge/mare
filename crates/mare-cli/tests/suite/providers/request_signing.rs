//! Request signing: an endpoint's `sign(wire)` runs on every dispatch, after the body and headers
//! are final, so a signature (SigV4, HMAC gateways) covers the exact request that goes out; a
//! signing error fails the send and nothing is sent unsigned.

use super::*;

/// A provider over `wire_name` whose endpoint signs each request: `sign` records what it saw and
/// adds `x-signature` (the SHA-256 of the encoded body) and `x-sign-n` (its call count).
/// `SIGN_ERROR` makes it raise instead (only on its first call with `SIGN_ERROR_ONCE`). A
/// `provider/request` listener changes a header and the body after encoding, so a signature taken
/// any earlier would not match what is sent; with `THINKING_OFF` it also sends thinking disabled.
const SIGNED_PROVIDER: &str = r#"
local base, wire_name, path = ...
SIGNED = {}
local key = "stale-key"
C.cordis:on("provider/request", function(w, next)
  if w.provider == "signed" then
    w.headers["x-late"] = "from-provider-request"
    w.body.user = "late-body-field"
    if THINKING_OFF then
      w.body.thinking = { type = "disabled" }
    end
  end
  return next(w)
end)
LLM:register_provider({
  provider = "signed",
  replace = true,
  route = "chat",
  is_configured = function() return true end,
  models = { { model_id = "m", name = "M" } },
  stream = function(req, sink)
    return LLM:wire(wire_name)(function()
      return {
        provider = "signed",
        label = "Signed",
        url = base .. path,
        key = key,
        auth = "bearer",
        transport = "http",
        on_unauthorized = function()
          key = "fresh-key"
          return true
        end,
        sign = function(w)
          SIGNED[#SIGNED + 1] = { late = w.headers["x-late"], auth = w.headers["authorization"] }
          if SIGN_ERROR and (not SIGN_ERROR_ONCE or #SIGNED == 1) then
            error(SIGN_ERROR, 0)
          end
          w.headers["x-signature"] = mare.crypto.sha256(mare.json.encode(w.body))
          w.headers["x-sign-n"] = tostring(#SIGNED)
        end,
      }
    end, req, sink)
  end,
})
local msg = LLM:stream({ model = assert(LLM:resolve("signed/m")), no_fallback = true,
  messages = { { role = "user", content = { { type = "text", text = "hi" } } } } }, function() end)
return mare.json.encode({ msg = msg, signed = SIGNED })
"#;

async fn signed_call(h: &Host, base: &str, wire: &str, path: &str) -> Value {
    let f = h.lua().load(SIGNED_PROVIDER).set_name("=test").into_function().unwrap();
    let out: String = f.call_async((base.to_string(), wire.to_string(), path.to_string())).await.unwrap();
    serde_json::from_str(&out).unwrap()
}

fn sha256_hex(text: &str) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(text.as_bytes()))
}

/// `sign` runs on every dispatch (the first request, the 401 credential refresh re-send, and the
/// retry after a 500), after `provider/request`, and what it adds is on the wire: each request's
/// `x-signature` is the hash of exactly the body the server received. Ported from Codex
/// codex-api/src/endpoint/session.rs:102-107 (auth is applied inside the per-attempt retry
/// closure), model-provider/src/amazon_bedrock/auth.rs:319-341 (SigV4 over the prepared final body
/// bytes) and aws-auth/src/lib_tests.rs:45-71 (signed headers added, existing headers kept).
#[tokio::test]
async fn endpoint_sign_covers_the_sent_bytes_on_every_dispatch() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/signed",
            vec![
                Resp::status(401, r#"{"error":{"message":"expired"}}"#),
                Resp::status(500, r#"{"error":{"message":"boom"}}"#),
                Resp::sse(compat_events(&[compat_text("signed ok"), compat_stop()])),
            ],
        );
        let h = provider_host(&mut env, &server, json!({})).await;
        expose(&h);
        let out = signed_call(&h, &server.base, "openai-chat", "/signed/chat/completions").await;
        assert_eq!(text_of(&out["msg"]), "signed ok", "{out}");
        let reqs = server.requests();
        assert_eq!(reqs.len(), 3, "{out}");
        for (i, req) in reqs.iter().enumerate() {
            assert_eq!(req.header("x-sign-n"), Some((i + 1).to_string().as_str()), "request {i} unsigned");
            assert_eq!(req.header("x-signature"), Some(sha256_hex(&req.body).as_str()), "request {i}: {}", req.body);
            assert_eq!(req.json()["user"], "late-body-field", "request {i}");
            assert_eq!(req.header("x-late"), Some("from-provider-request"), "request {i}");
        }
        // the refresh re-send is signed with the refreshed credentials, after re-encoding
        let signed = out["signed"].as_array().unwrap();
        assert_eq!(signed.len(), 3, "{out}");
        assert_eq!(signed[0]["auth"], "Bearer stale-key");
        assert_eq!(signed[1]["auth"], "Bearer fresh-key");
        assert!(signed.iter().all(|s| s["late"] == "from-provider-request"), "sign ran before provider/request: {out}");
        h.shutdown().await;
    })
    .await
}

/// A signing error fails the send: the server receives nothing (no unsigned request), and the
/// error is the request's error, not retried. Ported from Codex
/// codex-api/tests/clients.rs:691-724 (a terminal auth error fails without retry and nothing
/// reaches the transport).
#[tokio::test]
async fn endpoint_sign_error_sends_nothing_and_fails_the_request() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/signed", vec![Resp::sse(compat_events(&[compat_text("never"), compat_stop()]))]);
        let h = provider_host(&mut env, &server, json!({})).await;
        expose(&h);
        global(&h, "SIGN_ERROR", "no signing credentials: run aws configure");
        let out = signed_call(&h, &server.base, "openai-chat", "/signed/chat/completions").await;
        assert_eq!(server.count("/signed"), 0, "an unsigned request went out: {out}");
        assert_eq!(out["msg"]["stop_reason"], "error", "{out}");
        assert!(out["msg"]["error"].as_str().unwrap().contains("no signing credentials"), "{out}");
        assert_eq!(out["signed"].as_array().unwrap().len(), 1, "a signing error is not retried: {out}");
        h.shutdown().await;
    })
    .await
}

/// A wire's own `spec.retry` re-send goes out without re-encoding: the anthropic wire drops a
/// rejected `thinking = disabled` from `wire.body` and dispatches again
/// (provider-anthropic/stream.lua:211-224). The re-send is signed over the changed body, so a
/// signature taken when the request was prepared would be stale. Codex applies auth inside the
/// per-attempt closure (codex-api/src/endpoint/session.rs:102-107); no reference has a test for a
/// wire-level body rewrite (checked Codex codex-api/tests/clients.rs, aws-auth/src/lib_tests.rs,
/// model-provider/src/amazon_bedrock/*_tests.rs; dsh llm-pi-ai tests only catalog Bedrock).
#[tokio::test]
async fn endpoint_sign_covers_a_wire_retry_that_rewrites_the_body() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route(
            "/signed",
            vec![
                Resp::status(
                    400,
                    r#"{"error":{"type":"invalid_request_error","message":"thinking.type: disabled is not supported"}}"#,
                ),
                Resp::sse(fixture("anthropic-text.sse")),
            ],
        );
        let h = provider_host(&mut env, &server, json!({})).await;
        expose(&h);
        global(&h, "THINKING_OFF", true);
        let out = signed_call(&h, &server.base, "anthropic-messages", "/signed/v1/messages").await;
        assert_eq!(text_of(&out["msg"]), "All done.", "{out}");
        let reqs = server.requests();
        assert_eq!(reqs.len(), 2, "{out}");
        assert_eq!(reqs[0].json()["thinking"]["type"], "disabled", "{}", reqs[0].body);
        assert!(reqs[1].json().get("thinking").is_none(), "the wire retry did not rewrite the body: {}", reqs[1].body);
        for (i, req) in reqs.iter().enumerate() {
            assert_eq!(req.header("x-signature"), Some(sha256_hex(&req.body).as_str()), "request {i}: {}", req.body);
        }
        h.shutdown().await;
    })
    .await
}

/// A signing failure the signer marks transient is retried like any retryable send error, and the
/// retry goes out signed. Ported from Codex codex-api/tests/clients.rs:666-688 (a transient auth
/// error is retried and auth is attempted twice).
#[tokio::test]
async fn endpoint_sign_retryable_error_is_retried_and_the_retry_is_signed() {
    local(async {
        let mut env = TestEnv::new().await;
        let server = MockServer::start().await;
        server.route("/signed", vec![Resp::sse(compat_events(&[compat_text("signed ok"), compat_stop()]))]);
        let h = provider_host(&mut env, &server, json!({})).await;
        expose(&h);
        exec(
            &h,
            r#"SIGN_ERROR = { message = "credential refresh timed out", retryable = true }; SIGN_ERROR_ONCE = true"#,
        )
        .await;
        let out = signed_call(&h, &server.base, "openai-chat", "/signed/chat/completions").await;
        assert_eq!(text_of(&out["msg"]), "signed ok", "{out}");
        assert_eq!(out["signed"].as_array().unwrap().len(), 2, "sign was not attempted again: {out}");
        let reqs = server.requests();
        assert_eq!(reqs.len(), 1, "{out}");
        assert_eq!(reqs[0].header("x-signature"), Some(sha256_hex(&reqs[0].body).as_str()), "{}", reqs[0].body);
        h.shutdown().await;
    })
    .await
}
