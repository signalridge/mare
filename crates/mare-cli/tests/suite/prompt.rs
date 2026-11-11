//! System prompt assembly (SPEC §3.3, §5.5): the assembled prompt for each configuration is
//! compared byte for byte with a golden file (`tests/fixtures/prompt/<case>.txt`) captured from the
//! pre-registry code, so moving sections between plugins can't change what the model sees.
//! `MARE_BLESS_PROMPTS=1` rewrites the golden files instead of comparing.
#![cfg(unix)]

use crate::common::*;
use serde_json::{Value, json};

fn write(path: &std::path::Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// Machine-specific parts replaced by placeholders: the workspace, MARE_HOME, this crate's
/// directory, the OS and shell lines, and the sandbox's writable roots (temp dirs differ).
fn normalize(env: &TestEnv, text: &str) -> String {
    let home = env.home.path().to_string_lossy().to_string();
    let home_canon = dunce::canonicalize(env.home.path()).unwrap().to_string_lossy().to_string();
    let mut out = text
        .replace(&env.cwd.to_string_lossy().to_string(), "<CWD>")
        .replace(&home_canon, "<HOME>")
        .replace(&home, "<HOME>")
        .replace(env!("CARGO_MANIFEST_DIR"), "<CRATE>");
    out = out
        .split('\n')
        .map(|l| {
            if l.starts_with("OS: ") {
                "OS: <OS>".to_string()
            } else if l.starts_with("Shell for commands: ") {
                "Shell for commands: <SHELL>".to_string()
            } else if l.starts_with("- writing inside: ") {
                "- writing inside: <ROOTS>".to_string()
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    out
}

fn golden(case: &str, actual: &str) {
    let path = format!("{}/tests/fixtures/prompt/{case}.txt", env!("CARGO_MANIFEST_DIR"));
    if std::env::var_os("MARE_BLESS_PROMPTS").is_some() {
        write(std::path::Path::new(&path), actual);
        return;
    }
    let want = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    assert!(want == actual, "{case}: the assembled system prompt changed\n--- want\n{want}\n--- got\n{actual}");
}

/// `HOME` pointed at the test's own home for one assembly, restored afterwards: the default
/// `skill_dirs` (`~/.config/mare/skills`, `~/.agents/skills`) and other `~` paths must not pick
/// up this machine's files. Callers hold the environment lock through their `TestEnv`.
struct HomeGuard(Option<std::ffi::OsString>);

impl HomeGuard {
    fn new(env: &TestEnv) -> Self {
        let old = std::env::var_os("HOME");
        // SAFETY: the caller's TestEnv holds the global environment lock
        unsafe { std::env::set_var("HOME", env.home.path()) };
        Self(old)
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        // SAFETY: as in `new`
        unsafe {
            match self.0.take() {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
        }
    }
}

/// The prompt as `context:system_prompt(model)` assembles it (`model_lua`: a Lua expression).
/// The workspace is a project root of its own (`.git`), so no instruction file above the temp
/// dir is picked up.
async fn assembled(env: &TestEnv, trust: &str, cfg: Value, model_lua: &str) -> String {
    let _home = HomeGuard::new(env);
    std::fs::create_dir_all(env.cwd.join(".git")).unwrap();
    let mut b = env.host().faux(json!([])).config(cfg).args(json!({ "no_session": true, "trust": trust }));
    b.opts.project_trusted = trust == "trusted";
    let h = b.build().await;
    global(&h, "X", h.service_table("context").unwrap());
    let text: String = eval(&h, &format!("return (X:system_prompt(nil, {model_lua}))")).await;
    h.shutdown().await;
    normalize(env, &text)
}

/// User and project prompt files, AGENTS.md (user and project) and a project skill.
fn project_files(env: &TestEnv) {
    write(&env.config_dir().join("SYSTEM.md"), "USER SYSTEM PROMPT\nsecond line\n");
    write(&env.config_dir().join("APPEND_SYSTEM.md"), "USER APPEND\n");
    write(&env.config_dir().join("AGENTS.md"), "USER AGENTS DOC");
    write(&env.cwd.join(".mare/SYSTEM.md"), "PROJECT SYSTEM PROMPT\n");
    write(&env.cwd.join(".mare/APPEND_SYSTEM.md"), "PROJECT APPEND");
    write(&env.cwd.join("AGENTS.md"), "PROJECT AGENTS DOC\n");
    write(
        &env.cwd.join(".mare/skills/proj-skill/SKILL.md"),
        "---\nname: proj-skill\ndescription: a project skill\n---\nbody",
    );
}

#[tokio::test]
async fn default_config() {
    local(async {
        let env = TestEnv::new().await;
        golden("default", &assembled(&env, "none", json!({}), "nil").await);
    })
    .await
}

#[tokio::test]
async fn user_system_md_replaces_the_preamble() {
    local(async {
        let env = TestEnv::new().await;
        write(&env.config_dir().join("SYSTEM.md"), "USER SYSTEM PROMPT\nsecond line\n");
        golden("user_system", &assembled(&env, "none", json!({}), "nil").await);
    })
    .await
}

#[tokio::test]
async fn user_append_system_md_is_the_addendum() {
    local(async {
        let env = TestEnv::new().await;
        write(&env.config_dir().join("APPEND_SYSTEM.md"), "USER APPEND\n");
        golden("user_append", &assembled(&env, "none", json!({}), "nil").await);
    })
    .await
}

#[tokio::test]
async fn trusted_project_files_take_precedence() {
    local(async {
        let env = TestEnv::new().await;
        project_files(&env);
        golden("trusted_project", &assembled(&env, "trusted", json!({}), "nil").await);
    })
    .await
}

#[tokio::test]
async fn untrusted_project_files_are_ignored() {
    local(async {
        let env = TestEnv::new().await;
        project_files(&env);
        golden("untrusted_project", &assembled(&env, "untrusted", json!({}), "nil").await);
    })
    .await
}

/// Files are passed through verbatim: a literal `{{x}}` (or Go-template syntax) is not a variable.
#[tokio::test]
async fn literal_braces_in_files_pass_through() {
    local(async {
        let env = TestEnv::new().await;
        write(&env.config_dir().join("SYSTEM.md"), "USER {{x}} and {{ .Name }} and {{model}}\n");
        write(&env.config_dir().join("AGENTS.md"), "USER AGENTS {{x}}");
        write(&env.cwd.join(".mare/APPEND_SYSTEM.md"), "PROJECT APPEND {{x}} {{");
        write(&env.cwd.join("AGENTS.md"), "PROJECT AGENTS {{ .Name }}");
        golden("literal_braces", &assembled(&env, "trusted", json!({}), "nil").await);
    })
    .await
}

/// The `system` / `append` / `rules` options are passed through verbatim too.
#[tokio::test]
async fn config_system_append_and_rules_pass_through() {
    local(async {
        let env = TestEnv::new().await;
        write(&env.config_dir().join("SYSTEM.md"), "NOT USED: cfg.system wins\n");
        write(&env.config_dir().join("APPEND_SYSTEM.md"), "FILE APPEND");
        let cfg = json!({ "plugins": { "context": {
            "system": "CFG SYSTEM {{model}}", "append": "CFG APPEND {{x}}", "rules": ["extra rule {{x}}"]
        } } });
        golden("config_options", &assembled(&env, "none", cfg, "nil").await);
    })
    .await
}

/// `mare.prompt.section` / `mare.prompt.remove` (user layer): a new section that sorts beside a
/// built-in one, an override of the preamble by its historical name, and a removal.
#[tokio::test]
async fn user_sections_add_override_and_remove() {
    local(async {
        let env = TestEnv::new().await;
        write(&env.config_dir().join("APPEND_SYSTEM.md"), "USER APPEND");
        let cfg = json!({
            "prompt_sections": {
                "custom": { "name": "custom", "order": 800, "text": "USER SECTION {{x}}" },
                "early": { "name": "early", "order": 0, "text": "EARLY" },
                "preamble": { "name": "preamble", "text": "MY PREAMBLE" }
            },
            "prompt_removed": { "cwd": true }
        });
        golden("user_sections", &assembled(&env, "none", cfg, "nil").await);
    })
    .await
}

#[tokio::test]
async fn gpt_models_get_apply_patch_and_gpt_rules() {
    local(async {
        let env = TestEnv::new().await;
        let model = r#"{ id = "gpt-5.5", provider = "openai", ref = "openai/gpt-5.5", name = "GPT-5.5" }"#;
        golden("gpt", &assembled(&env, "none", json!({}), model).await);
    })
    .await
}

/// One line per MCP server; a deferred server is listed without connecting, and its description
/// (third-party text) passes through verbatim.
#[tokio::test]
async fn mcp_servers_are_listed() {
    local(async {
        let env = TestEnv::new().await;
        let cfg = json!({ "plugins": { "mcp": { "files": false, "servers": {
            "docs": { "url": "https://example.invalid/mcp", "description": "Docs {{x}} server" }
        } } } });
        golden("mcp", &assembled(&env, "none", cfg, "nil").await);
    })
    .await
}

#[tokio::test]
async fn skills_are_listed() {
    local(async {
        let env = TestEnv::new().await;
        let dir = format!("{}/tests/fixtures/skills", env!("CARGO_MANIFEST_DIR"));
        let cfg = json!({ "plugins": { "context": { "skill_dirs": [dir] } } });
        golden("skills", &assembled(&env, "none", cfg, "nil").await);
    })
    .await
}

/// The sandbox section, per preset. The project is trusted: an untrusted one always starts in
/// `untrusted_preset` (read-only), whatever `permission` says. The text only depends on the
/// policy (level, normalized roots, network), not on the backend, so it is the same on macOS and
/// Linux.
#[tokio::test]
async fn sandbox_section_per_preset() {
    local(async {
        for preset in ["auto", "read-only", "full-access"] {
            let env = TestEnv::new().await;
            let cfg = json!({ "permission": preset, "plugins": { "permissions": { "enabled": true } } });
            golden(&format!("sandbox_{preset}"), &assembled(&env, "trusted", cfg, "nil").await);
        }
    })
    .await
}
