//! Whether a bash command line puts something in the background with `&`
//! (`mare.text.shell_parse(...).background`).
//!
//! Scans the whole tree-sitter-bash tree, including the parts `shellparse` refuses to analyze
//! (`$(…)`, subshells, `{ }`, control flow, unquoted heredoc bodies). In this grammar a bare `&`
//! token is either a command terminator, which starts a background job, or the bitwise-and
//! operator of an arithmetic / test expression; `&&`, `|&`, `;&`, `;;&`, `&>`, `<&`, `>&` are
//! tokens of their own, and quoted text, comments and quoted heredoc bodies hold no tokens.
//! The grammar leaves backquotes in an unquoted heredoc body as text, so those are scanned on
//! their own. A parse error or an exhausted budget answers `false`.

use tree_sitter::Node;

use crate::shellparse::{Budget, parse_bash_tree};

/// `true` when `src` (bash) starts a background job with an `&` terminator anywhere in it.
pub fn has_background_operator(src: &str, budget: &Budget) -> bool {
    let mut left = budget.max_nodes;
    scan(src, budget, &mut left)
}

fn scan(src: &str, budget: &Budget, left: &mut usize) -> bool {
    let Ok(tree) = parse_bash_tree(src, *budget) else { return false };
    let root = tree.root_node();
    if root.has_error() {
        return false;
    }
    let mut cursor = root.walk();
    loop {
        if *left == 0 {
            return false;
        }
        *left -= 1;
        let node = cursor.node();
        if !node.is_named()
            && node.kind() == "&"
            && !node.parent().is_some_and(|p| matches!(p.kind(), "binary_expression" | "c_style_for_statement"))
        {
            return true;
        }
        if node.kind() == "heredoc_body"
            && unquoted_heredoc(node, src)
            && backquoted(node, src).iter().any(|inner| scan(inner, budget, left))
        {
            return true;
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return false;
            }
        }
    }
}

/// `<<EOF` expands its body; `<<'EOF'`, `<<"EOF"` and `<<\EOF` keep it literal.
fn unquoted_heredoc(body: Node, src: &str) -> bool {
    let Some(redirect) = body.parent() else { return false };
    let mut cursor = redirect.walk();
    redirect
        .children(&mut cursor)
        .find(|c| c.kind() == "heredoc_start")
        .and_then(|start| start.utf8_text(src.as_bytes()).ok())
        .is_some_and(|delim| !delim.contains(['\'', '"', '\\']))
}

/// The commands inside `` `…` `` in the body's own text (child nodes such as `$(…)` are walked
/// as part of the tree).
fn backquoted<'a>(body: Node, src: &'a str) -> Vec<&'a str> {
    let mut text_ranges = Vec::new();
    let mut at = body.start_byte();
    let mut cursor = body.walk();
    for child in body.children(&mut cursor) {
        if child.kind() != "heredoc_content" {
            text_ranges.push(at..child.start_byte());
            at = child.end_byte();
        }
    }
    text_ranges.push(at..body.end_byte());
    let mut out = Vec::new();
    for range in text_ranges {
        let Some(text) = src.get(range) else { continue };
        let bytes = text.as_bytes();
        let (mut i, mut open) = (0, None);
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => i += 1,
                b'`' => match open.take() {
                    Some(start) => out.push(&text[start..i]),
                    None => open = Some(i + 1),
                },
                _ => {}
            }
            i += 1;
        }
    }
    out
}

#[cfg(test)]
#[path = "shell_background_tests.rs"]
mod tests;
