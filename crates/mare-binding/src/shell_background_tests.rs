use super::has_background_operator;
use crate::shellparse::Budget;

fn background(src: &str) -> bool {
    has_background_operator(src, &Budget::default())
}

/// Ported from dim `crates/dim-agent-capabilities/src/workspace_tools/exec.rs:3070-3115`
/// (`INERT`, bash reading): no `&` here starts a background job.
const INERT: &[&str] = &[
    "# a & b",
    "echo hi # a & b",
    "echo hi; # a & b",
    "python3 - <<'PY'\nmask = a & b\nprint(mask)\nPY",
    "cat <<EOF\na & b\nEOF",
    "cat <<-EOF\n\ta & b\n\tEOF",
    "cat <<\\EOF\na & b\nEOF",
    "cat <<EOF\nabc\\\nEOF\n'\nEOF",
    "cat <<'true'\ntr\\\nue\n(sleep 5 &)\ntrue",
    "cat <<\"EOF\"\na & b\nEOF",
    "cat <<A <<B\nx & y\nA\na & b\nB",
    "v=$(cat <<'EOF'\na & b\nEOF\n)",
    "cat <<'EOF' | wc -l\na & b\nEOF",
    "cat <<EOF\n# a & b\nEOF",
    "cat <<'EOF'\n$(sleep 5 &)\nEOF",
    "cat <<\"EOF\"\n$(sleep 5 &)\nEOF",
    "cat <<\\EOF\n$(sleep 5 &)\nEOF",
    "cat <<EOF\n$(echo 'a & b')\nEOF",
    "while read -r l; do echo \"$l\"; done <<'EOF'\na & b\nEOF",
    "cat <<'EOF' > out.txt\na & b\nEOF",
    "x=`cat <<'EOF'\na & b\nEOF\n`",
    "echo $(( 6 & 3 ))",
    "v=$(( (n & 1) + 2 ))",
    "echo $(( (1 & 2) ))",
    "${v/&/-}",
    "echo a \\& b",
    "# don't do this & that\nls",
    "echo \"a & b\"",
    "echo 'a & b'",
    "python3 -c \"print('a & b')\"",
    "python3 -c \"print(\\\"a & b\\\")\"",
    "x=$(grep 'a & b' file.txt)",
    "x=`grep \"a & b\" file.txt`",
    "echo \"$(python3 - <<'PY'\nprint(1 & 2)\nPY\n)\"",
    "echo $(echo \"a & b\")",
    "echo \"$((true) )\" \"a & b\"",
    "echo ${v:-$(echo 'a & b')}",
    "case x in a) echo 1 ;& b) echo 2 ;; esac",
    "case x in a) echo 1 ;;& b) echo 2 ;; esac",
    "exec 3<&0",
    "cat <&3",
    "cmd 2>&1",
    "cmd1 && cmd2",
    "cmd1 || cmd2",
    "cat <<-EOF\n\t$(echo 'a & b')\n\tEOF",
    // bash-only verdicts from dim `BY_EDITION` (exec.rs:3018-3066, first column)
    "(( a & b ))",
    "(( (1 & 2) ))",
    "echo $'it\\'s & fine'",
    "sleep 5 |& cat",
    "sleep 5 &> /dev/null",
    "sleep 5 &>> /dev/null",
    // mare: other `&`-shaped tokens
    "a &>/dev/null",
    "a |& b",
    "echo '&'",
    "[[ -n a && -n b ]]",
    "exec 3>&-",
    "cat <<EOF\n`echo 'a & b'`\nEOF",
    "cat <<'EOF'\n`sleep 5 &`\nEOF",
];

/// Ported from dim exec.rs:2972-3015 (`ALWAYS_REFUSED`) and the bash column of `BY_EDITION`.
/// Left out: inputs tree-sitter-bash cannot read (heredoc redirect then `&`, `((…) )` subshell
/// ambiguity, bash 5.3 `${ …; }`, zsh `&!` / `&|`, a line continuation inside `"$\⏎("` or a
/// heredoc delimiter): an unreadable command answers `false`, today's routing.
const BACKGROUND: &[&str] = &[
    "sleep 5 &",
    "sleep 5 & echo done",
    "sleep 5 & sleep 6; wait",
    "for i in 1 2; do sleep 1 & done; wait",
    "nohup python3 app.py &",
    "( sleep 5 & )",
    "{ sleep 5 & }",
    "cat <<'EOF'\nx\nEOF\nsleep 5 &",
    "# a & b\nsleep 5 &",
    "cmd1 && cmd2 &",
    "cmd 2>&1 &",
    "cat <<'EOF' | wc -l\na & b\nEOF\nsleep 5 &",
    "echo $((1&1)) &",
    "x=$(echo a & echo b)",
    "x=`echo a & echo b`",
    "sleep 5 & # start it\nwait",
    "echo \"$(sleep 5 &)\"",
    "echo \"`sleep 5 &`\"",
    "x=\"${v:-$(sleep 5 &)}\"",
    "cat <<EOF\n$(sleep 5 &)\nEOF",
    "echo \"$(sleep 5 > /dev/null &)\"",
    "python3 -c \"print(\"x\")\" ; sleep 5 &",
    "cat <<EOF\nabc\\\\\nEOF\nsleep 5 &\nEOF",
    "cat <<'EOF'\nabc\\\nEOF\nsleep 5 &\nEOF",
    "# note \\\nsleep 5 &",
    "/bin/sle\\\nep 5 &",
    "cat <<EOF \\\\\nEOF\nsleep 5 &\nx=1\nEOF",
    "echo \"a\\\\\n\" ; sleep 5 & echo \"b\" \"\"",
    "echo ${v:-a\\\\\n} ; sleep 5 & echo }",
    "echo $'a\\' ' & sleep 5 &",
    "echo ${v:-$'a\\'b'} & sleep 5 &",
    // mare: shapes from the persistent-shell leak
    "srv &",
    "x $(y) &",
    "{ a & }",
    "python -m http.server 8000 &",
    "nohup srv > log 2>&1 &",
    "f() { sleep 5 & }",
    "if true; then sleep 5 & fi",
    "case x in a) sleep 5 & ;; esac",
    "for ((i=0; i<3; i++)); do sleep 1 & done",
    "cat <<EOF\n`sleep 5 &`\nEOF",
    "cat <<EOF\n$(echo hi) `sleep 5 &`\nEOF",
];

#[test]
fn only_an_ampersand_terminator_starts_a_background_job() {
    for src in INERT {
        assert!(!background(src), "inert: {src:?}");
    }
    for src in BACKGROUND {
        assert!(background(src), "background: {src:?}");
    }
}

/// dim exec.rs `every_inert_script_leaves_the_scan_at_the_top_level`: a marker after an inert
/// script still counts. Skips the three inert rows tree-sitter-bash reads as a parse error.
#[test]
fn a_marker_after_an_inert_script_still_counts() {
    let unreadable =
        ["cat <<EOF\nabc\\\nEOF\n'\nEOF", "cat <<A <<B\nx & y\nA\na & b\nB", "echo \"$((true) )\" \"a & b\""];
    for src in INERT.iter().filter(|s| !unreadable.contains(s)) {
        let joined = format!("{src}\nsleep 5 &");
        assert!(background(&joined), "{joined:?}");
    }
}

#[test]
fn an_exhausted_budget_answers_false() {
    let long = format!("{}sleep 5 &", "echo a; ".repeat(200));
    assert!(background(&long));
    assert!(!has_background_operator(&long, &Budget { max_nodes: 20, ..Budget::default() }));
}
