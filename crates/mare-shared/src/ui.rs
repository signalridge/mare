//! UI protocol shared by the binding layer (`mare.ui`) and the frontends: renderable nodes,
//! UI commands and the shared UI state.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64};
use std::sync::{Arc, RwLock};

use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

use crate::style::{Line, Span, Theme};

/// How mare is running; plugins adapt (e.g. no UI in print mode).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Tui,
    Print,
    Json,
    Rpc,
    Acp,
    Child,
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Tui => "tui",
            Self::Print => "print",
            Self::Json => "json",
            Self::Rpc => "rpc",
            Self::Acp => "acp",
            Self::Child => "child",
        }
    }
}

/// Renderable node, already converted from Lua.
#[derive(Clone, Debug)]
pub enum Node {
    Empty,
    Line(Line),
    /// A line that is word-wrapped; continuation lines are prefixed with `indent`.
    Paragraph {
        line: Line,
        indent: Vec<Span>,
    },
    Lines(Vec<Self>),
    Markdown(String),
    Code {
        code: String,
        lang: String,
    },
    Diff {
        old: String,
        new: String,
        path: Option<String>,
    },
    Unified(String),
    /// Prefix the first rendered line with `first`, the rest with `rest`.
    Indent {
        first: Vec<Span>,
        rest: Vec<Span>,
        child: Box<Self>,
    },
    Gap(usize),
    /// Animated spinner glyph followed by a label (animated by the core).
    Spinner(Line),
    /// Truncate to at most `max` lines with a "… N more lines" hint.
    Clip {
        max: usize,
        tail: bool,
        child: Box<Self>,
    },
}

#[derive(Clone, Debug, Default)]
pub struct BlockPatch {
    pub node: Option<Node>,
    pub markdown: Option<String>,
    pub append: Option<String>,
    pub expanded: Option<Node>,
    pub kind: Option<String>,
}

pub struct SelectItem {
    pub label: String,
    pub detail: Option<String>,
}

pub enum UiCmd {
    BlockPush {
        id: u64,
        kind: String,
        patch: BlockPatch,
    },
    BlockUpdate {
        id: u64,
        patch: BlockPatch,
    },
    BlockFinish {
        id: u64,
    },
    BlockRemove {
        id: u64,
    },
    Widget {
        id: String,
        slot: String,
        order: i64,
        node: Option<Node>,
    },
    Status {
        id: String,
        align: String,
        order: i64,
        node: Option<Node>,
    },
    Working {
        label: Option<String>,
        detail: Option<String>,
    },
    Notify {
        text: String,
        level: String,
    },
    Select {
        title: String,
        items: Vec<SelectItem>,
        selected: usize,
        reply: oneshot::Sender<Option<usize>>,
    },
    Input {
        title: String,
        placeholder: String,
        secret: bool,
        reply: oneshot::Sender<Option<String>>,
    },
    Overlay {
        title: String,
        node: Node,
    },
    SetEditor {
        text: String,
    },
    EditorConfig {
        prompt: Option<String>,
        placeholder: Option<String>,
        busy_placeholder: Option<String>,
        border: Option<String>,
    },
    EditorHint {
        text: String,
    },
    Bind {
        key: String,
        action: String,
    },
    Unbind {
        key: String,
    },
    ThemeChanged,
    Print {
        node: Node,
    },
    /// desktop notification via OSC 9 (falls back to BEL)
    NotifyOs {
        text: String,
    },
    Clear,
    Exit,
}

pub struct UiShared {
    pub theme: RwLock<Theme>,
    pub width: AtomicU16,
    pub height: AtomicU16,
    pub tx: RwLock<Option<UnboundedSender<UiCmd>>>,
    pub next_id: AtomicU64,
    pub keymap: RwLock<HashMap<String, String>>,
    /// terminal focus (tracked via focus-change reporting)
    pub focused: AtomicBool,
    /// injected by the layer that owns the renderer (mare-host → mare-tui), so lower crates
    /// can render nodes / normalize keys without depending on the TUI
    pub hooks: std::sync::OnceLock<UiHooks>,
}

/// Functions provided by the TUI layer.
#[derive(Clone, Copy)]
pub struct UiHooks {
    pub render: fn(&Node, usize, &Theme) -> Vec<Line>,
    pub normalize_key: fn(&str) -> String,
}

impl UiShared {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            theme: RwLock::new(Theme::default()),
            width: AtomicU16::new(100),
            height: AtomicU16::new(40),
            tx: RwLock::new(None),
            next_id: AtomicU64::new(1),
            keymap: RwLock::new(HashMap::new()),
            focused: AtomicBool::new(true),
            hooks: std::sync::OnceLock::new(),
        })
    }
    pub fn send(&self, cmd: UiCmd) -> bool {
        match self.tx.read().unwrap().as_ref() {
            Some(tx) => tx.send(cmd).is_ok(),
            None => false,
        }
    }
    pub fn connected(&self) -> bool {
        self.tx.read().unwrap().is_some()
    }
    /// Render a node with the injected renderer (plain fallback without a TUI layer).
    pub fn render(&self, node: &Node, width: usize) -> Vec<Line> {
        let theme = self.theme.read().unwrap().clone();
        match self.hooks.get() {
            Some(h) => (h.render)(node, width, &theme),
            None => vec![],
        }
    }
    /// Canonical key name ("<C-t>" → "ctrl+t") via the injected normalizer.
    pub fn normalize_key(&self, k: &str) -> String {
        match self.hooks.get() {
            Some(h) => (h.normalize_key)(k),
            None => k.trim().trim_start_matches('<').trim_end_matches('>').to_lowercase(),
        }
    }
}
