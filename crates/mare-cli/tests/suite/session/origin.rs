//! Session origin (#1164): a new session records what created it, and the interactive UI
//! continues and lists the sessions started there by default.

use super::*;
use mare_shared::ui::Mode;

fn header_origin(path: &std::path::Path) -> Value {
    let text = std::fs::read_to_string(path).unwrap();
    let header: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    header["origin"].clone()
}

/// A headless run here must not become the target of the TUI's `-c` or show in its picker
/// (Ctrl+B shows it), while a headless `-c` still continues it. Codex keeps TUI resume and its
/// latest-session lookup to interactive sources unless asked
/// (codex-rs/tui/src/lib.rs:763-771, 925-940; test
/// codex-rs/tui/src/lib_tests.rs:1058-1078 `latest_session_lookup_params_can_include_non_interactive_sources`),
/// and `codex exec resume` searches every source (codex-rs/exec/src/lib.rs:2443-2450). A
/// session file without an origin (written before origins were recorded) counts as interactive.
#[tokio::test]
async fn tui_continue_and_picker_skip_headless_sessions_that_headless_continue_finds() {
    local(async {
        let env = TestEnv::new().await;
        let legacy = env.write_session(
            "2026-01-01T00-00-00_legacy.jsonl",
            &[
                msg("m1", None, "user", "older interactive work"),
                msg("m2", Some("m1"), "assistant", "done"),
                json!({ "type": "state", "state": "closed" }),
            ],
        );

        let h = env.host().build_exposed().await;
        h.prompt("scripted run", json!({})).await.unwrap();
        let scripted = std::path::PathBuf::from(eval::<String>(&h, "return S:info().path").await);
        h.shutdown().await;
        assert_eq!(header_origin(&scripted), json!("headless"), "a headless run records its origin");

        let mut tui = env.host().resume();
        tui.opts.mode = Mode::Tui;
        let h = tui.build_exposed().await;
        // the TUI frontend emits app/ready itself once it is up
        h.emit_app_ready().await;
        let resumed: String = eval(&h, "return S:info().path").await;
        assert_eq!(std::path::Path::new(&resumed), legacy, "the TUI's -c skips the newer headless session");
        fake_ui(&h).await;
        global(&h, "CM", h.service_table("commands").unwrap());
        exec(
            &h,
            r#"LISTS = {}
               mare.ui.select = function(o)
                 local items = o.items or o.tabs[o.tab or 1].items
                 local labels = {}
                 for _, item in ipairs(items) do
                   labels[#labels + 1] = type(item) == 'table' and (item.label .. ' ' .. (item.detail or '')) or item
                 end
                 LISTS[#LISTS + 1] = table.concat(labels, '\n')
                 if #LISTS == 1 then return nil, o.tab or 1, 'ctrl+b' end
                 return nil
               end
               CM:run("/resume")"#,
        )
        .await;
        wait_until(WAIT_SECS, "the picker after Ctrl+B", || {
            let h = h.clone();
            async move { eval::<i64>(&h, "return #LISTS").await >= 2 }
        })
        .await;
        let (first, second): (String, String) = eval(&h, "return LISTS[1], LISTS[2]").await;
        assert!(first.contains("older interactive work") && !first.contains("scripted run"), "{first}");
        assert!(second.contains("scripted run"), "Ctrl+B lists the headless session: {second}");
        h.shutdown().await;

        let h = env.host().resume().build_exposed().await;
        let resumed: String = eval(&h, "return S:info().path").await;
        assert_eq!(std::path::Path::new(&resumed), scripted, "a headless -c matches every origin");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn session_info_exposes_origin_for_new_resumed_and_legacy_sessions() {
    local(async {
        let env = TestEnv::new().await;
        let legacy = env.write_session(
            "2026-01-01T00-00-00_legacy.jsonl",
            &[
                msg("m1", None, "user", "legacy"),
                msg("m2", Some("m1"), "assistant", "done"),
                json!({ "type": "state", "state": "closed" }),
            ],
        );

        let h = env.host().build_exposed().await;
        let fresh_origin: Option<String> = eval(&h, "return S:info().origin").await;
        assert_eq!(fresh_origin.as_deref(), Some("headless"));
        h.prompt("created headless", json!({})).await.unwrap();
        let scripted = std::path::PathBuf::from(eval::<String>(&h, "return S:info().path").await);
        h.shutdown().await;

        let mut tui = env.host().resume();
        tui.opts.mode = Mode::Tui;
        let h = tui.build_exposed().await;
        h.emit_app_ready().await;
        let resumed_legacy: String = eval(&h, "return S:info().path").await;
        assert_eq!(std::path::Path::new(&resumed_legacy), legacy);
        let legacy_origin: Option<String> = eval(&h, "return S:info().origin").await;
        assert_eq!(legacy_origin, None, "legacy session without header origin must report nil");
        let load_script = format!("S:load({{ path = {:?} }}); return S:info().origin", scripted.to_string_lossy());
        let loaded_origin: Option<String> = eval(&h, &load_script).await;
        assert_eq!(
            loaded_origin.as_deref(),
            Some("headless"),
            "resumed session must report its header origin, not the host mode"
        );
        h.shutdown().await;
    })
    .await
}
