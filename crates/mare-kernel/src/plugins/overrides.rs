//! The rule for a plugin definition that shares its name with an earlier (lower-precedence)
//! one (SPEC §3.5.1, user decision C9): replacing it needs an explicit `override = true` in the
//! definition. Without it the definition is refused and the earlier one stays — the same shape
//! as Kimi Code's `override: true` for built-in agents and dsh's id-targeted patches.

use crate::{Origin, PluginDef, PluginSource};

/// A definition that was not loaded because it would silently replace another one.
#[derive(Clone, Debug)]
pub struct OverrideRefusal {
    /// the shared plugin name
    pub name: String,
    /// where the refused definition came from
    pub source: PluginSource,
    /// where the definition that stays came from
    pub kept: Origin,
}

impl OverrideRefusal {
    /// The error shown like any other plugin failure: what collided and the two fixes.
    pub fn message(&self) -> String {
        let n = &self.name;
        let place = self.source.path.as_ref().map(|p| format!(" ({})", p.display())).unwrap_or_default();
        let (kept, fix2) = match self.kept {
            Origin::Builtin => (
                format!("the built-in `{n}`"),
                format!("disable the built-in with `mare.builtins.disable {{ \"{n}\" }}`"),
            ),
            o => (
                format!("the {} plugin `{n}`", o.as_str()),
                format!("remove or rename the {} plugin `{n}`", o.as_str()),
            ),
        };
        format!(
            "plugin `{n}` ({}){place} was not loaded: its name collides with {kept}; add `override = true` to its \
             definition to replace it, or {fix2}",
            self.source.origin.as_str()
        )
    }
}

/// Add `incoming` (in precedence order) to `out`. A same-name definition from a higher origin
/// replaces the earlier one only when it declares `override = true`; otherwise it is refused.
/// Same-origin duplicates (two package directories, say) keep the old "last one wins". Returns
/// the names that replaced a definition and the refusals.
pub(crate) fn merge(out: &mut Vec<PluginDef>, incoming: Vec<PluginDef>) -> (Vec<String>, Vec<OverrideRefusal>) {
    let mut replaced = vec![];
    let mut refused = vec![];
    for mut d in incoming {
        match out.iter().position(|x| x.name == d.name) {
            Some(pos) => {
                let kept = out[pos].source.origin;
                if d.source.origin > kept {
                    if !d.overrides {
                        refused.push(OverrideRefusal { name: d.name.clone(), source: d.source.clone(), kept });
                        continue;
                    }
                    d.replaced = Some(kept);
                } else {
                    d.replaced = out[pos].replaced;
                }
                // the replacement takes over the services the replaced definition was
                // responsible for (SPEC §3.3: an essential service's replacement blocks when it fails)
                d.replaced_provide = out[pos].services();
                replaced.push(d.name.clone());
                out[pos] = d;
            }
            None => out.push(d),
        }
    }
    (replaced, refused)
}
