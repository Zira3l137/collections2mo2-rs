//! Per-revision opt-ins for mods the curator marked optional.

use std::collections::BTreeSet;

use anyhow::{bail, Result};

use crate::manifest::{Manifest, Mod};
use crate::reporter::Reporter;

/// Manifest positions are unambiguous even when two entries share a display name.
pub type Selection = BTreeSet<usize>;

#[derive(Debug, Default, Clone, Copy)]
pub enum OptionalPolicy {
    #[default]
    Ask,
    All,
    None,
}

#[derive(Debug, Clone)]
pub struct OptionalMod {
    pub label: String,
    pub selected: bool,
}

pub fn all(mods: &[Mod]) -> Selection {
    mods.iter().enumerate().filter(|(_, m)| m.optional).map(|(i, _)| i).collect()
}

pub fn includes(index: usize, item: &Mod, selected: &Selection) -> bool {
    !item.optional || selected.contains(&index)
}

pub fn select(mods: &[Mod], defaults: &Selection, policy: OptionalPolicy, rep: &dyn Reporter) -> Result<Selection> {
    let indices = all(mods);
    if indices.is_empty() {
        return Ok(indices);
    }
    match policy {
        OptionalPolicy::All => Ok(indices),
        OptionalPolicy::None => Ok(Selection::new()),
        OptionalPolicy::Ask => {
            let choices: Vec<_> = indices
                .iter()
                .map(|i| {
                    let m = &mods[*i];
                    let name = if m.name.is_empty() { m.tag_or_name() } else { &m.name };
                    let label = if m.version.is_empty() {
                        name.to_string()
                    } else {
                        format!("{name} ({})", m.version)
                    };
                    OptionalMod {
                        label,
                        selected: defaults.contains(i),
                    }
                })
                .collect();
            let Some(selected) = rep.choose_optional_mods(&choices) else {
                bail!("optional mod selection cancelled");
            };
            if selected.len() != choices.len() {
                bail!("invalid optional mod selection");
            }
            Ok(indices.into_iter().zip(selected).filter_map(|(i, keep)| keep.then_some(i)).collect())
        }
    }
}

/// Filter a working copy of the manifest while keeping the curator's archived file intact.
pub fn retain_selected(manifest: &mut Manifest, selected: &Selection) {
    let mut index = 0;
    manifest.mods.retain(|item| {
        let keep = includes(index, item, selected);
        index += 1;
        keep
    });
}
