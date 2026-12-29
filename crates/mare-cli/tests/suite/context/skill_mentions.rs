//! `$name` skill mentions (context/skill_mentions.lua): `$` at the start or after whitespace plus
//! the longest run of letters, digits, `_` and `-` attaches the enabled skill of exactly that name
//! once, in first-mention order, after the user's words; anything else stays as written. The
//! source rule is file-ref's: a peer's or untrusted message never expands.

use super::write;
use crate::common::*;
use serde_json::json;

/// A host with the given skills (`(name, body)`) and the permissions service up, so a message
/// with a host-assigned `source` (schedule) is under file-ref's rule.
async fn mention_host(env: &TestEnv, skills: &[(&str, &str)]) -> std::sync::Arc<mare_host::Host> {
    let dir = env.home.path().join("mention-skills");
    for (name, body) in skills {
        write(
            &dir.join(format!("{name}/SKILL.md")),
            format!("---\nname: {name}\ndescription: skill {name}\n---\n{body}\n"),
        );
    }
    let cfg = json!({ "plugins": {
        "context": { "skill_dirs": [dir.display().to_string()] },
        "permissions": { "enabled": true, "preset": "auto" },
    } });
    let mut b = env.host().faux(json!(vec![json!({ "text": "ok" }); 16])).config(cfg);
    b.opts.project_trusted = true;
    let h = b.build().await;
    expose(&h);
    global(&h, "CMD", h.service_table("commands").unwrap());
    exec(
        &h,
        r#"
        function LAST_USER()
            local msgs = A:list_messages().data
            for i = #msgs, 1, -1 do
                if msgs[i].role == "user" then return msgs[i] end
            end
        end
        -- the skill blocks of the last user message, by name, in order
        function ATTACHED()
            local names = {}
            for _, b in ipairs(LAST_USER().content) do
                if b.type == "text" then
                    for attrs in b.text:gmatch("<skill ([^>]*)>") do
                        names[#names + 1] = attrs:match('name="([^"]*)"')
                    end
                end
            end
            return names
        end"#,
    )
    .await;
    h
}

async fn attached_after(h: &mare_host::Host, text: &str, opts: serde_json::Value) -> Vec<String> {
    let res = h.prompt(text, opts).await.unwrap();
    assert!(res["error"].is_null(), "{res}");
    eval(h, "return ATTACHED()").await
}

/// Kimi inline-skill-tokens.test.ts:61 (repeats deduped), dsh tool-skill.spec.ts:1378 (the
/// mention stays in the user's words, the skill comes after them).
#[tokio::test]
async fn mentioned_skills_attach_once_each_in_first_mention_order_after_the_words() {
    local(async {
        let env = TestEnv::new().await;
        let h = mention_host(&env, &[("alpha", "ALPHA-BODY"), ("beta", "BETA-BODY")]).await;
        let said = "use $beta then $alpha, then $beta and $alpha again";
        assert_eq!(attached_after(&h, said, json!({})).await, ["beta", "alpha"]);
        let first: String = eval(&h, "return LAST_USER().content[1].text").await;
        assert_eq!(first, said, "the user's words stay as written");
        let last: String = eval(&h, "local c = LAST_USER().content return c[#c].text").await;
        assert!(last.contains("BETA-BODY") && last.contains("ALPHA-BODY"), "{last}");
        h.shutdown().await;
    })
    .await
}

/// Codex skills/src/mentions_tests.rs:58 (stops_at_non_name_chars) and :76
/// (requires_exact_name_boundaries); Kimi inline-skill-tokens.test.ts:49, :55 (mid-word and
/// unknown names stay literal).
#[tokio::test]
async fn a_mention_is_an_exact_name_at_a_word_start_and_ends_at_a_non_name_character() {
    local(async {
        let env = TestEnv::new().await;
        let h = mention_host(&env, &[("alpha", "A"), ("beta_extra", "B"), ("notion-research-doc", "N")]).await;
        assert_eq!(
            attached_after(&h, "use $alpha.skill and $beta_extra, then $notion-research-doc.", json!({})).await,
            ["alpha", "beta_extra", "notion-research-doc"]
        );
        let none = "not $notion-research-docs or $notion-research-doc_extra, x$alpha, $beta, $HOME, $5 or $unknown";
        assert!(attached_after(&h, none, json!({})).await.is_empty());
        h.shutdown().await;
    })
    .await
}

/// file-ref's source rule (file-ref.lua `mention_only`): a scheduled prompt the user wrote
/// expands, a peer's or untrusted message never pulls a local skill body into the prompt.
#[tokio::test]
async fn scheduled_prompts_expand_mentions_and_peer_or_untrusted_messages_do_not() {
    local(async {
        let env = TestEnv::new().await;
        let h = mention_host(&env, &[("alpha", "ALPHA-SECRET")]).await;
        assert_eq!(attached_after(&h, "run $alpha", json!({ "source": "schedule" })).await, ["alpha"]);
        for source in ["peer", "untrusted"] {
            assert!(attached_after(&h, "run $alpha", json!({ "source": source })).await.is_empty(), "{source}");
            let sent: String = eval(&h, "return mare.json.encode(LAST_USER().content)").await;
            assert!(!sent.contains("ALPHA-SECRET"), "{source}: {sent}");
        }
        h.shutdown().await;
    })
    .await
}

/// A skill's own body never expands the mentions in it, whether it came in through `$name` or
/// `/skill:`; a leading `/skill:name args` sends its block as before, and the args are the
/// user's words, so a mention there attaches (a repeat of the loaded skill does not).
#[tokio::test]
async fn skill_bodies_never_cascade_and_a_leading_slash_skill_keeps_its_shape() {
    local(async {
        let env = TestEnv::new().await;
        let h = mention_host(&env, &[("alpha", "ALPHA-BODY uses $beta"), ("beta", "BETA-BODY"), ("gamma", "G")]).await;
        assert_eq!(attached_after(&h, "follow $alpha", json!({})).await, ["alpha"]);

        exec(&h, r#"CMD:run("/skill:alpha go on with $gamma and $alpha")"#).await;
        wait_until(WAIT_SECS, "the /skill: turn", || {
            let h = h.clone();
            async move {
                eval::<bool>(
                    &h,
                    r#"return LAST_USER().content[1].text:find("go on", 1, true) ~= nil and not A:get().busy"#,
                )
                .await
            }
        })
        .await;
        let names: Vec<String> = eval(&h, "return ATTACHED()").await;
        assert_eq!(names, ["alpha", "gamma"]);
        let first: String = eval(&h, "return LAST_USER().content[1].text").await;
        assert!(first.starts_with("<skill location=") && first.contains("ALPHA-BODY uses $beta\n</skill>"), "{first}");
        assert!(first.ends_with("\n\ngo on with $gamma and $alpha"), "{first}");
        h.shutdown().await;
    })
    .await
}

/// Codex skills/src/mentions_tests.rs:89 (handles_many_sigils_without_looping).
#[tokio::test]
async fn many_dollar_signs_neither_loop_nor_mention() {
    local(async {
        let env = TestEnv::new().await;
        let h = mention_host(&env, &[("alpha", "A")]).await;
        let text = format!("{} not-a-mention $$alpha {} $alpha", "$".repeat(256), "$ ".repeat(20_000));
        assert_eq!(attached_after(&h, &text, json!({})).await, ["alpha"]);
        h.shutdown().await;
    })
    .await
}
