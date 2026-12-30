use super::*;

fn plain(src: &str, width: usize) -> String {
    let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rows: Vec<String> = render_markdown(src, width, &Theme::default()).iter().map(Line::plain).collect();
    rows.join("\n")
}

/// Codex `tui/src/markdown_render/math_tests.rs:15` (`unicode_math_inline_snapshot`) with mare's
/// shorter fractions and roots.
#[test]
fn inline_math_is_drawn_as_unicode() {
    for (src, expected) in [
        (r"Inline $\alpha^2 + \beta_{10}$ on $\mathbb{R}^n$.", "Inline α² + β₁₀ on ℝⁿ."),
        (r"Root $\sqrt{x^2+y^2}$ and fraction $a/\frac{b}{c}$.", "Root √(x²+y²) and fraction a/(b/c)."),
        (
            r"Percent: $3.8\%$ and $100000 \times 3.8\% \times \frac{360}{365} \approx 3747.95$.",
            "Percent: 3.8% and 100000 × 3.8% × 360/365 ≈ 3747.95.",
        ),
        (r"Unsupported: $\unknown{x_y}$ and $\frac{a}{b}^2$.", r"Unsupported:  \unknown{x_y}  and  \frac{a}{b}^2 ."),
        (r"Angles: <$x$>, <\(\alpha\)>, and <$\unknown{x}$>.", r"Angles: <x>, <α>, and < \unknown{x} >."),
        (r"Code: `$\alpha$`; money: $5 and $10; shell: $HOME.", r"Code:  $\alpha$ ; money: $5 and $10; shell: $HOME."),
    ] {
        assert_eq!(plain(src, 80), expected);
    }
}

/// Codex `math_tests.rs:29` (`unicode_math_inline_narrow_snapshot`).
#[test]
fn inline_math_wraps_with_the_paragraph() {
    assert_eq!(
        plain(r"Words $\alpha^2 + \beta_1$ more words and $\sqrt{x}$.", 16),
        "Words α² + β₁\nmore words and\n√x."
    );
}

/// Codex `math_tests.rs:91` (`unicode_math_preserves_markdown_contexts`), then mare's own.
#[test]
fn dollars_that_are_not_math_stay_literal() {
    for (src, expected) in [
        (r"**$\alpha_1$** &amp; \$5.00 and $\beta^2$", "α₁ & $5.00 and β²"),
        (r"`$\alpha$` $HOME ${HOME} $(echo x) $5 and $10", r" $\alpha$  $HOME ${HOME} $(echo x) $5 and $10"),
        (r"[x](https://example.com/$HOME) and $\alpha$", "x (https://example.com/$HOME) and α"),
        (r"$\left. x \right|$ $\text{x_y^z}$", "x | x_y^z"),
        (r"\(\alpha^2\)", "α²"),
        (r"Value: <$x$> and <\(\alpha\)>.", "Value: <x> and <α>."),
        (r"$USD$+$\alpha$", "$USD$+α"),
        (r"Costs $5; $\alpha$ and $x^2$.", "Costs $5; α and x²."),
        (r"$HOME then $\alpha$", "$HOME then α"),
        (r"Run echo $$ to print PID. Then $\alpha$", "Run echo $$ to print PID. Then α"),
        ("costs $5$, $PATH$, $x$y", "costs $5$, $PATH$, $x$y"),
        ("HOME=${HOME}/bin:${PATH}", "HOME=${HOME}/bin:${PATH}"),
        ("$HOME:$(pwd) $HOME/${USER} ^${name}$", "$HOME:$(pwd) $HOME/${USER} ^${name}$"),
        (r"$(a+b)^2$", "(a+b)²"),
        ("> from $5 to\n> 9,$10", "▎ from $5 to 9,$10"),
        // the next dollar after a price can open math
        (r"pay $5 for ($x$) or $6 for ($\alpha$)", "pay $5 for (x) or $6 for (α)"),
        // no spaces around math in Chinese and Japanese
        (r"设$x_1$为整数", "设x₁为整数"),
    ] {
        assert_eq!(plain(src, 80), expected);
    }
}

/// `$$` is also the shell's process id and an escaped dollar in Makefiles, so only a pair that
/// stands alone on its lines is math. The last three rows are from Codex `math_display_tests.rs:22`
/// (`unicode_math_snapshot`) and `:431` (`unicode_math_pending_source_and_pid_boundaries`).
#[test]
fn double_dollars_in_prose_stay_literal() {
    for (src, expected) in [
        ("Use /tmp/a.$$ and /tmp/b.$$ here", "Use /tmp/a.$$ and /tmp/b.$$ here"),
        ("$${HOME}/bin:$${PATH}", "$${HOME}/bin:$${PATH}"),
        // the second `$$` of a pair in prose opens nothing
        ("Sum: $$\nx\n$$\nand then\n$$\ny\n$$", "Sum: $$ x $$ and then \n  y"),
        ("Shell examples: $HOME and echo $$.", "Shell examples: $HOME and echo $$."),
        ("$$\nx\n$$ trailing\n$$\n\n$$\\beta$$", "$$ x $$ trailing $$\n\n  β"),
        ("echo $$\n\n$$\nx^2\n$$\n\nAfter $\\alpha$.", "echo $$\n\n  x²\n\nAfter α."),
    ] {
        assert_eq!(plain(src, 80), expected, "{src}");
    }
}

/// Delimiters in code and link targets, escaped backslashes, and `\[` with text on its line.
#[test]
fn brackets_that_are_not_math_stay_markdown() {
    for (src, expected) in [
        (r"`\(x\)` and \\(x\\)", r" \(x\)  and \(x\)"),
        (r"[\(x_1\)](https://example.com/\(a\)) \(y", "x₁ (https://example.com/(a)) (y"),
        (r"<https://example.com/$a$/b> $a$", "https://example.com/$a$/b a"),
        ("[t][ref] $a$\n\n[ref]: https://example.com/$b$", "t (https://example.com/$b$) a"),
        (r"See \[1\] and \[x\](y).", "See [1] and [x](y)."),
        ("- \\[ \\] todo\n- costs \\(a\n- and b\\)", "• [ ] todo\n• costs (a\n• and b)"),
    ] {
        assert_eq!(plain(src, 80), expected, "{src}");
    }
    assert!(plain("~~~\n\\[\nx\n\\]\n~~~", 80).contains(" \\[ \n x \n \\] "));
}

/// The rejected inputs of Codex `math_tests.rs:121` (`unicode_math_bounds_and_unsupported_input`).
/// Its 300-character row is left out: a long row wraps here.
#[test]
fn unsupported_math_shows_its_source() {
    let theme = Theme::default();
    let code = theme.style("md.code");
    let render = |src: &str| {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        render_markdown(src, 9000, &theme)
    };
    let mut sources: Vec<String> = [
        r"\unknown{x}",
        r"\frac{a}",
        "^2",
        "x^2^3",
        "x+{a+b}^2",
        "x+{x^2}^3",
        r"\frac{a}{b}^2",
        r"\sqrt[3]{x}",
        r"\sqrt [3]{x}",
        r"\left x",
        r"\left\alpha x\right\rangle",
        r"\text{\alpha}",
        r"\begin{matrix}a&b\end{matrix}",
        "x}",
    ]
    .map(String::from)
    .to_vec();
    sources.push(format!("{}x", r"\sqrt".repeat(100)));
    sources.push(format!("x+{}", "y".repeat(MAX_MATH_BYTES)));
    for src in &sources {
        assert_eq!(render_inline(src), None, "{src}");
        for inline in [format!("${src}$"), format!(r"\({src}\)")] {
            let line = &render(&inline)[0];
            assert_eq!((line.plain(), line.spans[0].style), (format!(" {src} "), code));
        }
        for display in [format!("$$\n{src}\n$$"), format!("\\[\n{src}\n\\]")] {
            let card = render(&display);
            assert!(card.iter().any(|l| l.plain().contains(src.as_str()) && l.fill_bg.is_some()), "{src}");
        }
    }
    // with a brace or a space next to a dollar these would be text
    for src in ["{x".to_string(), r"\left\ ".into(), format!("{}x{}", "{".repeat(40), "}".repeat(40))] {
        assert_eq!(render_inline(&src), None, "{src}");
        assert_eq!(plain(&format!(r"\({src}\)"), 200), format!(" {src} "));
    }
}

/// Fraction bars, radical bars and braces group in TeX without a bracket; a row of text needs one.
#[test]
fn one_row_keeps_the_grouping() {
    for (src, expected) in [
        (r"\frac{n(n-1)}{2}", "n(n−1)/2"),
        (r"\frac{-b \pm \sqrt{b^2-4ac}}{2a}", "(−b ± √(b²−4ac))/(2a)"),
        (r"2\frac{1}{2}", "2(1/2)"),
        (r"a\div \frac{b}{c}", "a÷(b/c)"),
        (r"\frac{1}{2}x + \frac{a}{b}", "(1/2)x + a/b"),
        (r"\frac{\sin x}{x}", "(sin x)/x"),
        (r"\left(\frac{a}{b}\right)^2", "(a/b)²"),
        (r"\sqrt{2}x + \sqrt{x_1}", "√(2)x + √(x₁)"),
        (r"e^{i\pi} + x_{i,j} + x^{n - 1}", "e^(iπ) + x_(i,j) + xⁿ⁻¹"),
        (r"x\log_2 n\leq\sum_{i=1}^{n} f'(x_i)\,dx", "x log₂ n≤∑ᵢ₌₁ⁿ f′(xᵢ) dx"),
        (r"\operatorname{Var}(X) = \mathbf{x}\cdot\mathcal{L}_{\text{max}}", "Var(X) = 𝐱·ℒₘₐₓ"),
        (r"\left\{ x \in A \mid x > 0 \right\}", "{ x ∈ A ∣ x > 0 }"),
    ] {
        assert_eq!(render_inline(src).as_deref(), Some(expected), "{src}");
    }
}

#[test]
fn display_math_is_an_indented_row() {
    assert_eq!(
        plain("Sum:\n\n$$\n\\sum_i x_i\n$$\n\n- item\n\n  $$a \\to b \\to c$$\n", 9),
        "Sum:\n\n  ∑ᵢ xᵢ\n\n• item\n\n    a → b\n    → c"
    );
    // a table cell holds one line
    assert!(plain("| a | b |\n|--|--|\n| $$x^2$$ | \\[y_1\\] |\n", 40).contains("x²  y₁"));
    // text around it in the same paragraph
    assert_eq!(plain("The sum\n$$x^2$$\nholds.", 40), "The sum \n  x²\nholds.");
    // Markdown alone would read these lines as a list and a heading
    assert_eq!(plain("\\[\nx\n- y\n= z\n\\]", 40), "  x − y = z");
    // the bars of a quote are not part of the TeX
    assert_eq!(plain("> \\[\n> x\n> + y\n> \\]", 40), "▎   x + y");
}

/// Streaming one character at a time ends in the rows of the finished answer. The third
/// expression holds a blank line, where streaming cuts the source, so it is not math either way.
#[test]
fn streamed_math_matches_the_finished_answer() {
    let theme = Theme::default();
    let src = "Costs $5, then $\\alpha^2$ and $x$y.\n\n$$\n\\frac{a}{b}\n$$\n\n\\[\nx\n- y\n\\]\n\n\
               \\[\nx\n\ny\n\\]\n\nEnd \\(\\beta\\).\n";
    let mut md = StreamingMarkdown::new();
    let mut rows = Vec::new();
    for c in src.chars() {
        let _g = crate::image::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        md.push(&c.to_string());
        rows = md.render(40, &theme);
    }
    let rows: Vec<String> = rows.iter().map(Line::plain).collect();
    assert_eq!(rows, ["Costs $5, then α² and $x$y.", "", "  a/b", "", "  x − y", "", "[ x", "", "y ]", "", "End β."]);
    assert_eq!(rows.join("\n"), plain(src, 40));
}
