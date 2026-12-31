use super::*;
use mare_shared::ui::UiCmd;

/// Classification of every core `UiCmd` for RPC / external frontend boundaries.
/// Exhaustive match intentionally has no wildcard so adding a `UiCmd` forces an explicit decision.
#[derive(Debug, PartialEq, Eq)]
enum RpcUiBoundary {
    SessionProjection(&'static str),
    RpcRequest(&'static str),
    RpcNotification(&'static str),
    LocalTuiOnly,
}

fn classify_ui_cmd(cmd: &UiCmd) -> RpcUiBoundary {
    match cmd {
        UiCmd::BlockPush { .. } | UiCmd::BlockUpdate { .. } | UiCmd::BlockFinish { .. } | UiCmd::BlockRemove { .. } => {
            RpcUiBoundary::SessionProjection("item/*")
        }
        UiCmd::BlockDisclosure { .. } | UiCmd::SetFullscreen { .. } => RpcUiBoundary::LocalTuiOnly,
        UiCmd::Widget { .. } => RpcUiBoundary::RpcNotification(methods::UI_WIDGET),
        UiCmd::Status { .. } => RpcUiBoundary::RpcNotification(methods::UI_STATUS),
        UiCmd::Working { .. } => RpcUiBoundary::SessionProjection("status/changed"),
        UiCmd::Notify { .. } => RpcUiBoundary::RpcNotification(methods::UI_NOTIFY),
        UiCmd::Select { .. } => RpcUiBoundary::RpcRequest(methods::UI_SELECT),
        UiCmd::SelectUpdate { .. } => RpcUiBoundary::RpcNotification(methods::UI_SELECT_UPDATE),
        UiCmd::SelectPreview { .. } => RpcUiBoundary::RpcRequest("ui.get_select_preview"),
        UiCmd::Input { .. } => RpcUiBoundary::RpcRequest(methods::UI_INPUT),
        UiCmd::CancelModal { .. } => RpcUiBoundary::RpcNotification(methods::UI_SELECT_CLOSE),
        UiCmd::SetEditor { .. } => RpcUiBoundary::RpcNotification(methods::UI_SET_EDITOR),
        UiCmd::EditorConfig { .. } => RpcUiBoundary::RpcNotification(methods::UI_EDITOR_CONFIG),
        UiCmd::EditorHint { .. } => RpcUiBoundary::RpcNotification(methods::UI_EDITOR_HINT),
        UiCmd::Print { .. } => RpcUiBoundary::SessionProjection("ui/print"),
        UiCmd::Overlay { .. } => RpcUiBoundary::RpcNotification(methods::UI_OVERLAY),
        UiCmd::TranscriptView { .. }
        | UiCmd::TranscriptClose { .. }
        | UiCmd::TranscriptClearDraft { .. }
        | UiCmd::Flag { .. }
        | UiCmd::SetBindings { .. }
        | UiCmd::SetBindingsBatch { .. }
        | UiCmd::SetContext { .. }
        | UiCmd::SetContextActive { .. }
        | UiCmd::EditorOp(_)
        | UiCmd::SyncEditorChanged
        | UiCmd::CompletionSourceRemoved { .. }
        | UiCmd::ThemeChanged
        | UiCmd::Redraw
        | UiCmd::ColorMode(_)
        | UiCmd::NotifyOs { .. }
        | UiCmd::Title { .. }
        | UiCmd::Clear
        | UiCmd::Exit
        | UiCmd::ExitForce
        | UiCmd::ExitGuard { .. }
        | UiCmd::DetachTerminal
        | UiCmd::WebControl { .. }
        | UiCmd::Layout(_) => RpcUiBoundary::LocalTuiOnly,
    }
}

#[test]
fn rpc_ui_cmd_exhaustive_guard_and_forwarded_keys() {
    let (tx, _rx) = tokio::sync::oneshot::channel();
    assert_eq!(
        classify_ui_cmd(&UiCmd::Input {
            title: "t".into(),
            placeholder: String::new(),
            default: String::new(),
            secret: false,
            reply: tx,
            modal_id: 1,
            approval_subagent_id: None,
            background: false,
        }),
        RpcUiBoundary::RpcRequest(methods::UI_INPUT)
    );
    assert_eq!(
        classify_ui_cmd(&UiCmd::Print { node: mare_shared::ui::Node::Empty }),
        RpcUiBoundary::SessionProjection("ui/print")
    );
    assert_eq!(classify_ui_cmd(&UiCmd::ThemeChanged), RpcUiBoundary::LocalTuiOnly);
    assert_eq!(classify_ui_cmd(&UiCmd::DetachTerminal), RpcUiBoundary::LocalTuiOnly);
    for key in ["confirm", "questions", "select", "input", "editor"] {
        assert!(FORWARDED_UI_KEYS.contains(&key), "{key}");
    }
    assert_eq!(dismiss_reason(Some("interrupted")), "interrupted");
    assert_eq!(dismiss_reason(Some("cancelled")), "cancelled");
    assert_eq!(dismiss_reason(None), "cancelled");
}
