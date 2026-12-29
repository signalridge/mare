//! Unicode forms of TeX symbol commands, alphabets and script characters.
//!
//! The symbol, delimiter and script tables extend those of OpenAI Codex
//! (`codex-rs/tui/src/markdown_render/math/render.rs`, Apache-2.0, Copyright 2025 OpenAI).

use super::parse::Kind::{self, *};

/// The character of a symbol command and how it behaves in a row.
pub(super) fn symbol(name: &str) -> Option<(&'static str, Kind)> {
    let found = |kind| move |text| (text, kind);
    operand(name)
        .map(found(Operand))
        .or_else(|| operator(name).map(found(Operator)))
        .or_else(|| times(name).map(found(Times)))
        .or_else(|| (name == "div").then_some(("÷", Slash)))
        .or_else(|| big(name).map(found(Big)))
        .or_else(|| function(name).map(found(Name)))
        .or_else(|| delimiter(name))
}

fn operand(name: &str) -> Option<&'static str> {
    Some(match name {
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ϵ",
        "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "vartheta" => "ϑ",
        "iota" => "ι",
        "kappa" => "κ",
        "varkappa" => "ϰ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" => "π",
        "varpi" => "ϖ",
        "rho" => "ρ",
        "varrho" => "ϱ",
        "sigma" => "σ",
        "varsigma" => "ς",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "ϕ",
        "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        "infty" => "∞",
        "partial" => "∂",
        "nabla" => "∇",
        "hbar" => "ℏ",
        "ell" => "ℓ",
        "Re" => "ℜ",
        "Im" => "ℑ",
        "aleph" => "ℵ",
        "prime" => "′",
        "dagger" => "†",
        "ddagger" => "‡",
        "angle" => "∠",
        "emptyset" | "varnothing" => "∅",
        "neg" | "lnot" => "¬",
        "forall" => "∀",
        "exists" => "∃",
        "nexists" => "∄",
        "top" => "⊤",
        "bot" => "⊥",
        "ldots" | "dots" => "…",
        "cdots" => "⋯",
        "vdots" => "⋮",
        "ddots" => "⋱",
        _ => return None,
    })
}

fn operator(name: &str) -> Option<&'static str> {
    Some(match name {
        "pm" => "±",
        "mp" => "∓",
        "oplus" => "⊕",
        "ominus" => "⊖",
        "le" | "leq" => "≤",
        "ge" | "geq" => "≥",
        "ne" | "neq" => "≠",
        "ll" => "≪",
        "gg" => "≫",
        "lesssim" => "≲",
        "gtrsim" => "≳",
        "approx" => "≈",
        "equiv" => "≡",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "propto" => "∝",
        "prec" => "≺",
        "succ" => "≻",
        "preceq" => "⪯",
        "succeq" => "⪰",
        "perp" => "⊥",
        "parallel" => "∥",
        "mid" => "∣",
        "in" => "∈",
        "notin" => "∉",
        "ni" => "∋",
        "subset" => "⊂",
        "subseteq" => "⊆",
        "supset" => "⊃",
        "supseteq" => "⊇",
        "cup" => "∪",
        "cap" => "∩",
        "setminus" => "∖",
        "land" | "wedge" => "∧",
        "lor" | "vee" => "∨",
        "vdash" => "⊢",
        "models" => "⊨",
        "therefore" => "∴",
        "because" => "∵",
        "to" | "rightarrow" => "→",
        "gets" | "leftarrow" => "←",
        "leftrightarrow" => "↔",
        "longrightarrow" => "⟶",
        "longleftarrow" => "⟵",
        "mapsto" => "↦",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "updownarrow" => "↕",
        "Rightarrow" | "implies" => "⇒",
        "Leftarrow" | "impliedby" => "⇐",
        "Leftrightarrow" | "iff" => "⇔",
        _ => return None,
    })
}

fn times(name: &str) -> Option<&'static str> {
    Some(match name {
        "times" => "×",
        "cdot" => "·",
        "ast" => "∗",
        "star" => "⋆",
        "circ" => "∘",
        "bullet" => "∙",
        "otimes" => "⊗",
        "odot" => "⊙",
        _ => return None,
    })
}

fn big(name: &str) -> Option<&'static str> {
    Some(match name {
        "sum" => "∑",
        "prod" => "∏",
        "coprod" => "∐",
        "int" => "∫",
        "iint" => "∬",
        "iiint" => "∭",
        "oint" => "∮",
        "bigcup" => "⋃",
        "bigcap" => "⋂",
        "bigwedge" => "⋀",
        "bigvee" => "⋁",
        "bigoplus" => "⨁",
        "bigotimes" => "⨂",
        _ => return None,
    })
}

fn function(name: &str) -> Option<&'static str> {
    const NAMES: &[&str] = &[
        "arccos", "arcsin", "arctan", "arg", "cos", "cosh", "cot", "coth", "csc", "deg", "det", "dim", "exp", "gcd",
        "hom", "inf", "ker", "lg", "lim", "ln", "log", "max", "min", "sec", "sin", "sinh", "sup", "tan", "tanh",
    ];
    match name {
        "liminf" => Some("lim inf"),
        "limsup" => Some("lim sup"),
        "Pr" => Some("Pr"),
        "bmod" => Some("mod"),
        _ => NAMES.iter().find(|n| **n == name).copied(),
    }
}

/// Delimiter commands, also the ones that may follow `\left` and `\right`.
pub(super) fn delimiter(name: &str) -> Option<(&'static str, Kind)> {
    Some(match name {
        "{" | "lbrace" => ("{", Open),
        "}" | "rbrace" => ("}", Close),
        "lbrack" => ("[", Open),
        "rbrack" => ("]", Close),
        "langle" => ("⟨", Open),
        "rangle" => ("⟩", Close),
        "lfloor" => ("⌊", Open),
        "rfloor" => ("⌋", Close),
        "lceil" => ("⌈", Open),
        "rceil" => ("⌉", Close),
        "lvert" => ("|", Open),
        "rvert" => ("|", Close),
        "lVert" => ("‖", Open),
        "rVert" => ("‖", Close),
        "vert" => ("|", Bar),
        "|" | "Vert" => ("‖", Bar),
        _ => return None,
    })
}

/// `c` in the alphabet of `\mathbb`, `\mathcal` or `\mathbf`; other characters stay as they are.
pub(super) fn letter(alphabet: &str, c: char) -> char {
    // letters Unicode had before it added the rest of each alphabet
    let early = match (alphabet, c) {
        ("mathbb", 'C') => 'ℂ',
        ("mathbb", 'H') => 'ℍ',
        ("mathbb", 'N') => 'ℕ',
        ("mathbb", 'P') => 'ℙ',
        ("mathbb", 'Q') => 'ℚ',
        ("mathbb", 'R') => 'ℝ',
        ("mathbb", 'Z') => 'ℤ',
        ("mathcal", 'B') => 'ℬ',
        ("mathcal", 'E') => 'ℰ',
        ("mathcal", 'F') => 'ℱ',
        ("mathcal", 'H') => 'ℋ',
        ("mathcal", 'I') => 'ℐ',
        ("mathcal", 'L') => 'ℒ',
        ("mathcal", 'M') => 'ℳ',
        ("mathcal", 'R') => 'ℛ',
        ("mathcal", 'e') => 'ℯ',
        ("mathcal", 'g') => 'ℊ',
        ("mathcal", 'o') => 'ℴ',
        _ => c,
    };
    if early != c {
        return early;
    }
    let (upper, lower, digit) = match alphabet {
        "mathbb" => ('𝔸', '𝕒', Some('𝟘')),
        "mathcal" => ('𝒜', '𝒶', None),
        _ => ('𝐀', '𝐚', Some('𝟎')),
    };
    let (start, first) = match c {
        'A'..='Z' => (upper, 'A'),
        'a'..='z' => (lower, 'a'),
        '0'..='9' if digit.is_some() => (digit.unwrap_or(c), '0'),
        _ => return c,
    };
    char::from_u32(start as u32 + c as u32 - first as u32).unwrap_or(c)
}

/// `c` as a superscript (`mark` is `^`) or a subscript, if Unicode has it.
pub(super) fn script(mark: char, c: char) -> Option<char> {
    let (plain, small) = if mark == '^' {
        (
            "0123456789+−=()abcdefghijklmnoprstuvwxyzABDEGHIJKLMNOPRTUVWβγδθφϕχ∘′†‡⊤",
            "⁰¹²³⁴⁵⁶⁷⁸⁹⁺⁻⁼⁽⁾ᵃᵇᶜᵈᵉᶠᵍʰⁱʲᵏˡᵐⁿᵒᵖʳˢᵗᵘᵛʷˣʸᶻᴬᴮᴰᴱᴳᴴᴵᴶᴷᴸᴹᴺᴼᴾᴿᵀᵁⱽᵂᵝᵞᵟᶿᵠᵠᵡ°′†‡ᵀ",
        )
    } else {
        ("0123456789+−=()aehijklmnoprstuvxβγρφϕχ", "₀₁₂₃₄₅₆₇₈₉₊₋₌₍₎ₐₑₕᵢⱼₖₗₘₙₒₚᵣₛₜᵤᵥₓᵦᵧᵨᵩᵩᵪ")
    };
    plain.chars().zip(small.chars()).find_map(|(p, s)| (p == c).then_some(s))
}
