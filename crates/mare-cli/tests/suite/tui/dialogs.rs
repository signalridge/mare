//! Approval dialogs, exit confirmation, notification cards and Lua-driven selects.

use super::*;

/// The approval dialog (read-only preset, a write needs approval): allowing runs the tool,
/// denying tells the model.
#[tokio::test]
async fn the_approval_dialog_allows_and_denies() {
    local(async {
        let script = json!([
            { "tool_calls": [{ "name": "write", "arguments": { "path": "a.txt", "content": "A" } }] },
            { "text": "wrote a" },
            { "tool_calls": [{ "name": "write", "arguments": { "path": "b.txt", "content": "B" } }] },
            { "text": "done b" }
        ]);
        let cfg =
            json!({ "reduce_motion": true, "plugins": { "permissions": { "enabled": true, "preset": "read-only" } } });
        let mut t = Term::with(script, cfg, 80, 24).await;
        let cwd = t._env.cwd.clone();
        t.submit("write a").await;
        // the dialog and the running turn (spinner, queue placeholder) are separate events
        t.until("the approval dialog over the running turn", |s| {
            s.contains("Allow once") && s.contains("esc to interrupt")
        })
        .await;
        insta::assert_snapshot!("approval_dialog", t.snap().await);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        assert_eq!(
            std::fs::read_to_string(cwd.join("a.txt")).ok().as_deref(),
            Some("A"),
            "the allowed write didn't land in {}; screen:\n{}",
            cwd.display(),
            t.screen()
        );
        t.submit("write b").await;
        t.until("the second dialog", |s| s.contains("Allow once")).await;
        // `n` denies and asks why; the answer reaches the model in the tool result
        t.key(KeyCode::Char('n'), Modifiers::NONE);
        t.until("the reason prompt", |s| s.contains("Tell the model why")).await;
        t.vt.type_str("use the scratch dir");
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        assert!(!cwd.join("b.txt").exists(), "denied write must not run");
        global(&t.vt.host, "AG", t.vt.host.service_table("agent").unwrap());
        let messages: String = eval(&t.vt.host, "return mare.json.encode(AG:list_messages().data)").await;
        assert!(messages.contains("denied by the user: use the scratch dir. Do not retry"), "{messages}");
    })
    .await
}

#[path = "dialogs/approvals_and_select.rs"]
mod approvals_and_select;
#[path = "dialogs/questions_and_child.rs"]
mod questions_and_child;
#[path = "dialogs/ui_override.rs"]
mod ui_override;

/// Select modal keys route through `select` bindings and its hint bar follows rebinds/unbinds
/// (reference: Codex `list_selection_view.rs:3012,2617`).
#[tokio::test]
async fn select_keys_follow_rebinds() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.keymap.set("select", "<C-j>", "select.down")
               mare.task.spawn(function()
                 R1 = { mare.ui.select({ title = "PickOne", items = { "one", "two", "three" } }) }
               end)"#,
        )
        .await;
        t.until("select open", |s| s.contains("PickOne")).await;
        t.key(KeyCode::Char('j'), Modifiers::CONTROL);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("select closed", |s| !s.contains("PickOne")).await;
        assert_eq!(eval::<Option<i64>>(&t.vt.host, "return R1 and R1[1]").await, Some(2));

        exec(
            &t.vt.host,
            r#"mare.keymap.set("select", "<Down>", false)
               mare.task.spawn(function()
                 R2 = { mare.ui.select({ title = "PickTwo", items = { "one", "two", "three" } }) }
               end)"#,
        )
        .await;
        t.until("second select with updated move hint", |s| s.contains("PickTwo") && s.contains("↑/Ctrl+J move")).await;
        t.key(KeyCode::Down, Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("second select closed", |s| !s.contains("PickTwo")).await;
        assert_eq!(eval::<Option<i64>>(&t.vt.host, "return R2 and R2[1]").await, Some(1));
    })
    .await
}

/// Printable keys while typing a search append to the filter instead of running `select` bindings
/// (reference: Codex `list_selection_view.rs:2529`).
#[tokio::test]
async fn printable_keys_search_before_select_bindings() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.keymap.set("select", "x", function() _G.X = true end)
               mare.task.spawn(function()
                 R = { mare.ui.select({ title = "FilterOrBind", items = { "alpha", "xray", "zebra" } }) }
               end)"#,
        )
        .await;
        t.until("select open", |s| s.contains("FilterOrBind") && s.contains("zebra")).await;
        t.key(KeyCode::Char('/'), Modifiers::NONE);
        t.key(KeyCode::Char('x'), Modifiers::NONE);
        t.until("search filtered by x", |s| s.contains("xray") && !s.contains("zebra")).await;
        assert_eq!(eval::<Option<bool>>(&t.vt.host, "return _G.X").await, None);
        // Clear search (`select.back`), then `x` runs the `select` binding.
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("search cleared", |s| s.contains("zebra")).await;
        t.key(KeyCode::Char('x'), Modifiers::NONE);
        t.step().await;
        assert_eq!(eval::<Option<bool>>(&t.vt.host, "return _G.X").await, Some(true));
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("select closed", |s| !s.contains("FilterOrBind")).await;
    })
    .await
}

/// `select.vim` subcontext activates only when `vim = true` and not searching, and obeys unbinds.
#[tokio::test]
async fn vim_select_context() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                 R1 = { mare.ui.select({ title = "VimPick", items = { "alpha", "bravo", "charlie", "delta" }, vim = true }) }
               end)"#,
        )
        .await;
        t.until("vim select open", |s| s.contains("VimPick")).await;
        t.key(KeyCode::Char('2'), Modifiers::NONE);
        t.key(KeyCode::Char('j'), Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("vim select closed", |s| !s.contains("VimPick")).await;
        assert_eq!(eval::<Option<i64>>(&t.vt.host, "return R1 and R1[1]").await, Some(3));

        exec(
            &t.vt.host,
            r#"mare.keymap.set("select.vim", "j", false)
               mare.task.spawn(function()
                 R2 = { mare.ui.select({ title = "VimSearch", items = { "alpha", "juliet" }, vim = true }) }
               end)"#,
        )
        .await;
        t.until("second vim select open", |s| s.contains("VimSearch") && s.contains("alpha")).await;
        t.key(KeyCode::Char('j'), Modifiers::NONE);
        t.until("j filtered to juliet", |s| s.contains("juliet") && !s.contains("alpha")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until("second vim select closed", |s| !s.contains("VimSearch")).await;
        assert_eq!(eval::<Option<i64>>(&t.vt.host, "return R2 and R2[1]").await, Some(2));
    })
    .await
}

/// `confirm` and `info` modal keys are keymap actions in their contexts.
#[tokio::test]
async fn confirm_and_info_keys_are_actions() {
    local(async {
        let mut t = Term::new(json!([]), 80, 14).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare.keymap.set("confirm", "o", "confirm.yes")
               mare.keymap.set("info", "<C-n>", "info.down")"#,
        )
        .await;
        let h = t.vt.host.clone();
        let ans =
            tokio::task::spawn_local(async move { eval::<bool>(&h, "return mare.ui.confirm('ConfirmRebind?')").await });
        t.until("confirm open", |s| s.contains("ConfirmRebind?")).await;
        t.key(KeyCode::Char('o'), Modifiers::NONE);
        t.until("confirm closed", |s| !s.contains("ConfirmRebind?")).await;
        assert!(ans.await.unwrap(), "o bound to confirm.yes should accept");

        exec(
            &t.vt.host,
            r#"local lines = {}
               for i = 1, 30 do lines[i] = string.format("info_row_%02d", i) end
               mare.ui.overlay("InfoScroll", table.concat(lines, "\n"))"#,
        )
        .await;
        t.until("info overlay open", |s| s.contains("InfoScroll") && s.contains("info_row_01")).await;
        t.key(KeyCode::Char('n'), Modifiers::CONTROL);
        t.until("info scrolled down without closing", |s| {
            s.contains("InfoScroll") && !s.contains("info_row_01") && s.contains("info_row_02")
        })
        .await;
        t.key(KeyCode::Char('q'), Modifiers::NONE);
        t.until("unbound key closes info overlay", |s| !s.contains("InfoScroll")).await;
    })
    .await
}

/// Plugin actions named `select.*` bound in `select` execute instead of being swallowed by
/// `modal_action` returning `Some(false)` on unknown ops.
#[tokio::test]
async fn plugin_select_action_runs_inside_select_modal() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"PLUGIN_ACTION_RAN = false
               mare.keymap.action("select.plugin_custom", function()
                 PLUGIN_ACTION_RAN = true
                 mare.ui.notify("plugin select action ok", "info")
               end, { desc = "plugin custom", contexts = { "select" } })
               mare.keymap.set("select", "<C-x>", "select.plugin_custom")
               mare.task.spawn(function()
                 mare.ui.select({ title = "PluginSelectAction", items = { "alpha", "beta" } })
               end)"#,
        )
        .await;
        t.until("select open", |s| s.contains("PluginSelectAction")).await;
        t.key(KeyCode::Char('x'), Modifiers::CONTROL);
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until("select closed and plugin select action notice shown", |s| {
            !s.contains("PluginSelectAction") && s.contains("plugin select action ok")
        })
        .await;
        assert!(eval::<bool>(&t.vt.host, "return PLUGIN_ACTION_RAN == true").await);
    })
    .await
}

/// Disabling `keymap-default` diagnoses unbound accept/cancel actions in `/hotkeys` and still
/// allows `Ctrl+C` to dismiss modals (SPEC §6.6).
#[tokio::test]
async fn disabled_keymap_default_reports_unbound_accept_cancel_and_ctrl_c_still_closes() {
    local(async {
        let mut t = Term::with(json!([]), json!({"plugins": {"keymap-default": {"enabled": false}}}), 120, 45).await;
        expose(&t.vt.host);
        t.until_vt("startup", |t| !t.vt.starting()).await;
        exec(&t.vt.host, r#"C.cordis:get("commands"):run("/hotkeys")"#).await;
        t.until("hotkeys reports unbound accept/cancel", |s| {
            s.contains("Key bindings")
                && s.contains("select.accept")
                && s.contains("select.back")
                && s.contains("confirm.accept")
                && s.contains("confirm.cancel")
                && s.contains("help.accept")
                && s.contains("help.cancel")
        })
        .await;
        t.key(KeyCode::Char('q'), Modifiers::NONE);
        t.until("hotkeys closed", |s| !s.contains("Key bindings")).await;

        exec(
            &t.vt.host,
            r#"mare.task.spawn(function()
                 R_DISMISSED = { mare.ui.select({ title = "NoDefaultModal", items = { "one", "two" } }) }
               end)"#,
        )
        .await;
        t.until("select open", |s| s.contains("NoDefaultModal")).await;
        t.key(KeyCode::Char('c'), Modifiers::CONTROL);
        t.until("Ctrl+C closes modal even with keymap-default disabled", |s| !s.contains("NoDefaultModal")).await;
        assert_eq!(
            eval::<Option<String>>(&t.vt.host, "return R_DISMISSED and R_DISMISSED[2]").await.as_deref(),
            Some("interrupted")
        );
    })
    .await
}
