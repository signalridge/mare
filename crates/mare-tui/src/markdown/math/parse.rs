//! The TeX subset as one row of Unicode text.
//!
//! TeX groups by position and by drawn bars, plain text only by brackets. So the parser keeps a
//! flat list of [`Atom`]s with their [`Kind`], and [`layout`] adds the brackets that keep the
//! meaning: `a/\frac{b}{c}` is `a/(b/c)`, `\frac{1}{2}x` is `(1/2)x`. Where a script would land
//! on a compound base (`{a+b}^2`) the expression is unsupported.

use super::symbols;

/// Deepest nesting of groups and command arguments.
const MAX_DEPTH: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// a letter, digit, symbol or `\text` word
    Operand,
    /// a function name such as `sin`, set off by spaces
    Name,
    /// a big operator such as `∑`
    Big,
    /// a relation, `+`, `−`, arrow or punctuation: separates what is around it
    Operator,
    Times,
    /// `/` or `÷`: divides by the one value after it
    Slash,
    Open,
    Close,
    /// `|`, which may open or close
    Bar,
    Root,
    Fraction,
    Space,
}

use Kind::*;

#[derive(Clone, Debug)]
struct Atom {
    text: String,
    kind: Kind,
    /// carries a prime, superscript or subscript
    scripted: bool,
}

impl Atom {
    fn new(text: impl Into<String>, kind: Kind) -> Self {
        Self { text: text.into(), kind, scripted: false }
    }

    /// Whether a script after this atom reads as belonging to all of it.
    fn scriptable(&self) -> bool {
        !self.scripted && !matches!(self.kind, Fraction | Root | Space) && !self.has_space()
    }

    fn has_space(&self) -> bool {
        self.text.contains(char::is_whitespace)
    }
}

/// `src` as one row of text; `None` when it holds anything outside the subset.
pub(super) fn render(src: &str) -> Option<String> {
    let atoms = Parser { rest: src, depth: 0 }.sequence(false)?;
    let text = layout(&atoms).trim().to_string();
    (!text.is_empty()).then_some(text)
}

struct Parser<'a> {
    rest: &'a str,
    depth: usize,
}

impl Parser<'_> {
    fn take(&mut self) -> Option<char> {
        let c = self.rest.chars().next()?;
        self.rest = &self.rest[c.len_utf8()..];
        Some(c)
    }

    /// Atoms up to the end of the input, or in a `group` up to its closing brace.
    fn sequence(&mut self, group: bool) -> Option<Vec<Atom>> {
        let mut atoms: Vec<Atom> = Vec::new();
        // whether the last element can carry a script, and which of `^` and `_` it has
        let (mut base, mut scripts) = (false, String::new());
        while let Some(c) = self.rest.chars().next() {
            match c {
                '}' => {
                    self.take();
                    return group.then_some(atoms);
                }
                '^' | '_' | '\'' => {
                    self.take();
                    if !base || scripts.contains(c) {
                        return None;
                    }
                    let script = if c == '\'' { "′".to_string() } else { script(c, &self.argument()?) };
                    if c != '\'' {
                        scripts.push(c);
                    }
                    atoms.pop_if(|a| a.kind == Space);
                    let atom = atoms.last_mut()?;
                    atom.text.push_str(&script);
                    atom.scripted = true;
                }
                _ => {
                    let element = if c == '{' { self.group()? } else { self.atom()? };
                    if let [Atom { kind: Space, .. }] = element[..] {
                        atoms.pop_if(|a| a.kind == Space);
                    } else {
                        base = matches!(&element[..], [atom] if atom.scriptable());
                        scripts.clear();
                        // the space that only ends a command (`a\leq b`) is not drawn on one side
                        if c == '\\'
                            && matches!(element[..], [Atom { kind: Operator | Times | Slash, .. }])
                            && atoms.last().is_none_or(|a| a.kind != Space)
                        {
                            self.rest = self.rest.trim_start();
                        }
                    }
                    atoms.extend(element);
                }
            }
        }
        (!group).then_some(atoms)
    }

    fn group(&mut self) -> Option<Vec<Atom>> {
        self.take();
        self.nested(|p| p.sequence(true))
    }

    /// The argument of a command or script: a group, a command or a single character.
    fn argument(&mut self) -> Option<Vec<Atom>> {
        self.rest = self.rest.trim_start();
        let mut atoms = match self.rest.chars().next()? {
            '}' | '^' | '_' | '\'' => return None,
            '{' => self.group()?,
            _ => self.nested(Self::atom)?,
        };
        atoms.pop_if(|a| a.kind == Space);
        if atoms.first()?.kind == Space {
            atoms.remove(0);
        }
        (!atoms.is_empty()).then_some(atoms)
    }

    fn nested<T>(&mut self, parse: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return None;
        }
        let parsed = parse(self);
        self.depth -= 1;
        parsed
    }

    fn atom(&mut self) -> Option<Vec<Atom>> {
        let c = self.take()?;
        let kind = match c {
            '\\' => return self.command(),
            '-' => return Some(vec![Atom::new("−", Operator)]),
            '~' => return Some(vec![Atom::new(" ", Space)]),
            c if c.is_whitespace() => {
                self.rest = self.rest.trim_start();
                return Some(vec![Atom::new(" ", Space)]);
            }
            '$' | '%' | '#' | '&' | '`' => return None,
            c if c.is_control() => return None,
            '+' | '=' | '<' | '>' | ',' | ';' | ':' => Operator,
            '*' => Times,
            '/' => Slash,
            '(' | '[' => Open,
            ')' | ']' => Close,
            '|' => Bar,
            _ => Operand,
        };
        Some(vec![Atom::new(c, kind)])
    }

    /// The name after a backslash: letters, or one other character.
    fn command_name(&mut self) -> Option<&str> {
        let letters = self.rest.bytes().take_while(u8::is_ascii_alphabetic).count();
        let len = if letters == 0 { self.rest.chars().next()?.len_utf8() } else { letters };
        let (name, rest) = self.rest.split_at(len);
        self.rest = rest;
        Some(name)
    }

    fn command(&mut self) -> Option<Vec<Atom>> {
        let name = self.command_name()?.to_string();
        let atom = match name.as_str() {
            "," | ";" | ":" | " " | "quad" | "qquad" => Atom::new(" ", Space),
            "!" => return Some(Vec::new()),
            "%" => Atom::new("%", Operand),
            "frac" | "dfrac" | "tfrac" => {
                let (over, under) = (self.argument()?, self.argument()?);
                let over = if splits_over_slash(&over) { bracketed(&over) } else { layout(&over) };
                let under = if is_unit(&under) { layout(&under) } else { bracketed(&under) };
                Atom::new(format!("{over}/{under}"), Fraction)
            }
            "sqrt" => {
                if self.rest.trim_start().starts_with('[') {
                    return None;
                }
                let arg = self.argument()?;
                let short = is_number(&arg)
                    || matches!(&arg[..], [a] if a.kind == Operand && !a.scripted && a.text.chars().count() == 1);
                Atom::new(format!("√{}", if short { layout(&arg) } else { bracketed(&arg) }), Root)
            }
            "mathbb" | "mathcal" | "mathbf" => {
                let mut atoms = self.argument()?;
                for atom in atoms.iter_mut().filter(|a| a.kind == Operand) {
                    atom.text = atom.text.chars().map(|c| symbols::letter(&name, c)).collect();
                }
                return Some(atoms);
            }
            "mathrm" => {
                let atoms = self.argument()?;
                if !atoms.iter().all(|a| a.kind == Operand && !a.scripted) {
                    return Some(atoms);
                }
                Atom::new(layout(&atoms), Operand)
            }
            "text" => {
                let text = self.plain_text()?;
                return Some(if text.is_empty() { Vec::new() } else { vec![Atom::new(text, Operand)] });
            }
            "operatorname" => Atom::new(self.plain_text()?, Name),
            "left" => Atom::new(self.delimiter()?, Open),
            "right" => Atom::new(self.delimiter()?, Close),
            _ => {
                let (text, kind) = symbols::symbol(&name)?;
                Atom::new(text, kind)
            }
        };
        Some(vec![atom])
    }

    /// `{…}` taken as it is written.
    fn plain_text(&mut self) -> Option<String> {
        let (text, rest) = self.rest.trim_start().strip_prefix('{')?.split_once('}')?;
        if text.contains(['{', '\\', '$', '%', '#', '&']) || text.chars().any(|c| c.is_control() && c != '\n') {
            return None;
        }
        self.rest = rest;
        Some(text.replace('\n', " "))
    }

    /// The delimiter after `\left` or `\right`; `.` is an invisible one.
    fn delimiter(&mut self) -> Option<String> {
        self.rest = self.rest.trim_start();
        Some(match self.take()? {
            '.' => String::new(),
            '<' => "⟨".into(),
            '>' => "⟩".into(),
            c @ ('(' | ')' | '[' | ']' | '|' | '/') => c.into(),
            '\\' => symbols::delimiter(self.command_name()?)?.0.into(),
            _ => return None,
        })
    }
}

/// A script in Unicode when all of it has such forms, else in brackets: `x²`, `e^(iπ)`.
fn script(mark: char, arg: &[Atom]) -> String {
    // letters of a function name would run into what follows it
    let words = arg.len() > 1 && arg.iter().any(|a| a.kind == Name);
    let chars = arg.iter().filter(|a| a.kind != Space).flat_map(|a| a.text.chars());
    match chars.map(|c| symbols::script(mark, c)).collect::<Option<String>>() {
        Some(text) if !words => text,
        _ => format!("{mark}{}", bracketed(arg)),
    }
}

fn bracketed(atoms: &[Atom]) -> String {
    let text = layout(atoms);
    if is_bracketed(atoms) { text } else { format!("({text})") }
}

/// Each atom with the bracket depth it is at (0 outside of all brackets).
fn depths(atoms: &[Atom]) -> impl Iterator<Item = (&Atom, usize)> {
    atoms.iter().scan(0usize, |depth, atom| {
        match atom.kind {
            Open => *depth += 1,
            Close => *depth = depth.saturating_sub(1),
            _ => {}
        }
        Some((atom, *depth))
    })
}

/// Whether one pair of round brackets already encloses all of `atoms`.
fn is_bracketed(atoms: &[Atom]) -> bool {
    let (Some(first), Some(last)) = (atoms.first(), atoms.last()) else { return false };
    first.text == "(" && last.text == ")" && depths(atoms).position(|(_, depth)| depth == 0) == Some(atoms.len() - 1)
}

fn is_number(atoms: &[Atom]) -> bool {
    atoms.iter().all(|a| !a.scripted && a.text.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

/// Whether `atoms` read as one value after a slash.
fn is_unit(atoms: &[Atom]) -> bool {
    is_number(atoms)
        || is_bracketed(atoms)
        || matches!(atoms, [a] if matches!(a.kind, Operand | Name | Big | Root) && !a.has_space())
}

/// Whether a slash after `atoms` would seem to divide only the end of them.
fn splits_over_slash(atoms: &[Atom]) -> bool {
    !is_unit(atoms)
        && depths(atoms).any(|(a, depth)| {
            depth == 0
                && (a.has_space() && a.kind != Space || matches!(a.kind, Operator | Slash | Fraction | Name | Big))
        })
}

/// Whether a neighbor of this kind would seem to take part of a fraction next to it.
fn binds(kind: Kind) -> bool {
    matches!(kind, Operand | Name | Big | Slash | Bar | Root | Fraction)
}

/// The atoms as text, with the brackets and spaces their neighbors make necessary.
fn layout(atoms: &[Atom]) -> String {
    let mut out = String::new();
    for (i, atom) in atoms.iter().enumerate() {
        let before = atoms[..i].iter().rev().map(|a| a.kind).find(|k| *k != Space);
        let after = atoms[i + 1..].iter().map(|a| a.kind).find(|k| *k != Space);
        let adjacent = atoms.get(i + 1).map(|a| a.kind);
        let text = &atom.text;
        match atom.kind {
            Space if out.ends_with(' ') => {}
            Fraction
                if before.is_some_and(|k| binds(k) || k == Close) || after.is_some_and(|k| binds(k) || k == Open) =>
            {
                out.extend(["(", text, ")"]);
            }
            Root if matches!(adjacent, Some(Operand | Open)) && !text.starts_with("√(") => {
                out.extend(["√(", text.trim_start_matches('√'), ")"]);
            }
            Name => {
                if before.is_some_and(|k| binds(k) && k != Slash && k != Bar || k == Close) && !out.ends_with(' ') {
                    out.push(' ');
                }
                out.push_str(text);
                if matches!(adjacent, Some(Operand | Big | Root)) {
                    out.push(' ');
                }
            }
            _ => out.push_str(text),
        }
    }
    out
}
