//! TUI implementation of `mare.ui.questions`: walks structured questions using
//! `UiCmd::Select` and `UiCmd::Input` modals, supporting single-select, multi-select,
//! custom text input, skip, Esc dismiss, and `cancel` token cancellation.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use mlua::{Lua, Table, Value};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use mare_shared::ui::{SelectItem, UiCmd, UiShared};

use crate::ui::{parse_cancel, render_node_text, wait_input, wait_select};

struct QuestionOpt {
    label: String,
    description: Option<String>,
    recommended: bool,
}

struct QuestionItem {
    id: String,
    header: Option<String>,
    question: String,
    options: Vec<QuestionOpt>,
    multi_select: bool,
    preview: Option<String>,
}

struct QuestionAnswer {
    selected: Vec<String>,
    custom: Option<String>,
    skipped: bool,
}

enum StepOutcome {
    Answered(QuestionAnswer),
    Dismissed,
    Cancelled,
}

pub(crate) async fn run_questions(lua: &Lua, s: &Arc<UiShared>, t: Table) -> mlua::Result<(Value, Option<String>)> {
    if !s.connected() {
        return Ok((Value::Nil, Some("ui.questions: no UI responder".to_string())));
    }
    let cancel = parse_cancel(&t)?;
    if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
        return Ok((Value::Nil, Some("cancelled".to_string())));
    }
    let title: Option<String> = t.get("title")?;
    let questions = parse_questions(s, &t)?;
    let total = questions.len();

    let mut answers: HashMap<String, QuestionAnswer> = HashMap::new();
    let mut dismissed = false;

    for (idx, q) in questions.iter().enumerate() {
        let q_title = match (&title, &q.header) {
            (Some(t), Some(h)) if !t.is_empty() && !h.is_empty() => format!("{t} — {h}"),
            (_, Some(h)) if !h.is_empty() => h.clone(),
            (Some(t), _) if !t.is_empty() => t.clone(),
            _ => format!("Question {}/{}", idx + 1, total),
        };
        let mut body: Vec<String> = q.question.lines().map(str::to_string).collect();
        if let Some(preview) = &q.preview
            && !preview.is_empty()
        {
            body.push(String::new());
            body.extend(preview.lines().map(str::to_string));
        }

        let outcome = if q.options.is_empty() {
            ask_custom_input(s, &q.question, &cancel).await
        } else if q.multi_select {
            ask_multi_select(s, &q_title, &body, q, &cancel).await
        } else {
            ask_single_select(s, &q_title, &body, q, &cancel).await
        };

        match outcome {
            StepOutcome::Answered(ans) => {
                answers.insert(q.id.clone(), ans);
            }
            StepOutcome::Dismissed => {
                dismissed = true;
                break;
            }
            StepOutcome::Cancelled => {
                return Ok((Value::Nil, Some("cancelled".to_string())));
            }
        }
    }

    let res = lua.create_table()?;
    let ans_tbl = lua.create_table()?;
    if !dismissed {
        for (id, ans) in answers {
            let entry = lua.create_table()?;
            let sel = lua.create_table()?;
            for (i, s) in ans.selected.into_iter().enumerate() {
                sel.set(i + 1, s)?;
            }
            entry.set("selected", sel)?;
            if let Some(c) = ans.custom {
                entry.set("custom", c)?;
            }
            if ans.skipped {
                entry.set("skipped", true)?;
            }
            ans_tbl.set(id, entry)?;
        }
    }
    res.set("answers", ans_tbl)?;
    if dismissed {
        res.set("dismissed", true)?;
    }
    Ok((Value::Table(res), None))
}

fn parse_questions(s: &UiShared, t: &Table) -> mlua::Result<Vec<QuestionItem>> {
    let mut questions = vec![];
    if let Some(list) = t.get::<Option<Table>>("questions")? {
        for qv in list.sequence_values::<Value>() {
            let Value::Table(qt) = qv? else { continue };
            let mut options = vec![];
            if let Some(opts) = qt.get::<Option<Table>>("options")? {
                for ov in opts.sequence_values::<Value>() {
                    let Value::Table(ot) = ov? else { continue };
                    options.push(QuestionOpt {
                        label: ot.get::<Option<String>>("label")?.unwrap_or_default(),
                        description: ot.get("description")?,
                        recommended: ot.get::<Option<bool>>("recommended")?.unwrap_or(false),
                    });
                }
            }
            let preview = match qt.get::<Value>("preview")? {
                Value::Nil => None,
                Value::String(st) => Some(st.to_str()?.to_string()),
                pv => Some(render_node_text(s, pv, 80)?),
            };
            questions.push(QuestionItem {
                id: qt.get::<Option<String>>("id")?.unwrap_or_default(),
                header: qt.get("header")?,
                question: qt.get::<Option<String>>("question")?.unwrap_or_default(),
                options,
                multi_select: qt.get::<Option<bool>>("multi_select")?.unwrap_or(false),
                preview,
            });
        }
    }
    Ok(questions)
}

fn option_label(opt: &QuestionOpt) -> String {
    if opt.recommended { format!("{} (recommended)", opt.label) } else { opt.label.clone() }
}

async fn send_select(
    s: &Arc<UiShared>,
    title: String,
    body: Vec<String>,
    items: Vec<SelectItem>,
    selected: usize,
    cancel: &Option<CancellationToken>,
) -> Result<Option<usize>, ()> {
    if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
        return Err(());
    }
    let modal_id = s.next_id.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = oneshot::channel();
    let ok = s.send(UiCmd::Select {
        title,
        title_right: vec![],
        split: Default::default(),
        items,
        selected,
        filter: String::new(),
        tabs: vec![],
        tab: 0,
        kind: "list".into(),
        keys: vec![],
        body,
        vim: false,
        highlight: None,
        reply: tx,
        token: 0,
        modal_id,
    });
    if !ok {
        return Ok(None);
    }
    wait_select(s, modal_id, rx, None, None, cancel.as_ref()).await.map(|opt| opt.map(|r| r.index))
}

async fn ask_custom_input(s: &Arc<UiShared>, title: &str, cancel: &Option<CancellationToken>) -> StepOutcome {
    if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
        return StepOutcome::Cancelled;
    }
    let modal_id = s.next_id.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = oneshot::channel();
    let ok = s.send(UiCmd::Input {
        title: title.to_string(),
        placeholder: "Enter custom answer...".to_string(),
        default: String::new(),
        secret: false,
        reply: tx,
        modal_id,
    });
    if !ok {
        return StepOutcome::Dismissed;
    }
    match wait_input(s, modal_id, rx, cancel.as_ref()).await {
        Ok(Some(text)) => {
            StepOutcome::Answered(QuestionAnswer { selected: vec![], custom: Some(text), skipped: false })
        }
        Ok(None) => StepOutcome::Dismissed,
        Err(()) => StepOutcome::Cancelled,
    }
}

async fn ask_single_select(
    s: &Arc<UiShared>,
    title: &str,
    body: &[String],
    q: &QuestionItem,
    cancel: &Option<CancellationToken>,
) -> StepOutcome {
    let mut items: Vec<SelectItem> = q
        .options
        .iter()
        .map(|o| SelectItem { label: option_label(o), detail: o.description.clone(), ..Default::default() })
        .collect();
    items.push(SelectItem { label: "Other (custom answer)...".to_string(), ..Default::default() });
    items.push(SelectItem { label: "Skip".to_string(), ..Default::default() });

    match send_select(s, title.to_string(), body.to_vec(), items, 0, cancel).await {
        Err(()) => StepOutcome::Cancelled,
        Ok(None) => StepOutcome::Dismissed,
        Ok(Some(i)) if i < q.options.len() => StepOutcome::Answered(QuestionAnswer {
            selected: vec![q.options[i].label.clone()],
            custom: None,
            skipped: false,
        }),
        Ok(Some(i)) if i == q.options.len() => ask_custom_input(s, &q.question, cancel).await,
        Ok(Some(_)) => StepOutcome::Answered(QuestionAnswer { selected: vec![], custom: None, skipped: true }),
    }
}

async fn ask_multi_select(
    s: &Arc<UiShared>,
    title: &str,
    body: &[String],
    q: &QuestionItem,
    cancel: &Option<CancellationToken>,
) -> StepOutcome {
    let mut checked = vec![false; q.options.len()];
    let mut cursor = 0usize;
    loop {
        let mut items: Vec<SelectItem> = q
            .options
            .iter()
            .enumerate()
            .map(|(i, o)| {
                let mark = if checked[i] { "[x]" } else { "[ ]" };
                SelectItem {
                    label: format!("{mark} {}", option_label(o)),
                    detail: o.description.clone(),
                    ..Default::default()
                }
            })
            .collect();
        items.push(SelectItem { label: "Done (confirm selection)".to_string(), ..Default::default() });
        items.push(SelectItem { label: "Other (custom answer)...".to_string(), ..Default::default() });
        items.push(SelectItem { label: "Skip".to_string(), ..Default::default() });

        match send_select(s, title.to_string(), body.to_vec(), items, cursor, cancel).await {
            Err(()) => return StepOutcome::Cancelled,
            Ok(None) => return StepOutcome::Dismissed,
            Ok(Some(i)) if i < q.options.len() => {
                checked[i] = !checked[i];
                cursor = i;
            }
            Ok(Some(i)) if i == q.options.len() => {
                let selected = q
                    .options
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| checked[*idx])
                    .map(|(_, o)| o.label.clone())
                    .collect();
                return StepOutcome::Answered(QuestionAnswer { selected, custom: None, skipped: false });
            }
            Ok(Some(i)) if i == q.options.len() + 1 => {
                return match ask_custom_input(s, &q.question, cancel).await {
                    StepOutcome::Answered(mut ans) => {
                        ans.selected = q
                            .options
                            .iter()
                            .enumerate()
                            .filter(|(idx, _)| checked[*idx])
                            .map(|(_, o)| o.label.clone())
                            .collect();
                        StepOutcome::Answered(ans)
                    }
                    other => other,
                };
            }
            Ok(Some(_)) => {
                return StepOutcome::Answered(QuestionAnswer { selected: vec![], custom: None, skipped: true });
            }
        }
    }
}
