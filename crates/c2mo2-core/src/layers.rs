//! `add` / `remove`: collection layers on top of an existing instance.
//!
//! `add` installs a collection into an instance that already exists, as a new layer.
//! Everything it installs is owned by `collection:<slug>@<rev>`. A folder name that
//! collides with an earlier layer's mod is shared when both pinned the same archive
//! (same md5) and gets a ` ~<slug>` folder of its own otherwise. The profile is then
//! re-rendered from every layer at once.
//!
//! `remove` is the inverse: folders shared with another layer are kept (the layer is
//! dropped from their owner list), the user's own mods and their place in the load
//! order are never touched, and INI keys the layer set go back to the value they had
//! before it. Archives stay in `downloads/` unless `purge_downloads` is set.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use serde_json::Value;

use crate::auth;
use crate::build::DEFAULT_MO2_VERSION;
use crate::create::{add_layer, migrate_instance, migrate_legacy_instance, render_profile, LayerOptions, Paths, Run, RunReport, StageStatus};
use crate::installer::{rmtree, stamp_owner, InstallFile};
use crate::ledger::{self, Layer, Ledger};
use crate::manifest::load_manifest;
use crate::mo2ini::{self, ExeBlock};
use crate::nexus::{CollectionRef, NexusClient, NOT_SIGNED_IN};
use crate::profile::{build_custom_executables, instance_path, revert_ini_keys};
use crate::reporter::Reporter;
use crate::util::read_json;

/// Options for [`run_add`].
#[derive(Debug, Clone)]
pub struct AddOptions {
    pub layer: LayerOptions,
    pub instance: PathBuf,
    pub game_path: Option<PathBuf>,
}

fn mo2_version(led: &Ledger) -> String {
    led.data
        .mo2
        .version
        .clone()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_MO2_VERSION.into())
}

fn ini_key_count(led: &Ledger, owner: &str) -> usize {
    led.ini_keys_of(owner).values().flat_map(|s| s.values()).map(|k| k.len()).sum()
}

/// Layer another collection on top of an existing instance.
pub fn run_add(opts: &AddOptions, rep: &dyn Reporter) -> RunReport {
    let mut run = Run::new(rep);
    let paths = Paths::for_instance(&opts.instance);
    migrate_legacy_instance(&paths, rep);
    if !paths.out.join(ledger::LEDGER_NAME).exists() {
        rep.warn(&format!(
            "{} is not a c2mo2 instance ({} not found). Use `c2mo2 create` to make one first.",
            paths.out.display(),
            ledger::LEDGER_NAME
        ));
        return RunReport::early(2);
    }
    let Some(auth) = auth::default_api_key() else {
        rep.warn(NOT_SIGNED_IN);
        return RunReport::early(2);
    };
    let client = NexusClient::new(Some(auth));
    let mut led = Ledger::load(&paths.out);
    migrate_instance(&paths, &mut led, rep);
    let Some(base_slug) = led.data.layers.first().map(|l| l.slug.clone()) else {
        rep.warn(&format!("{} has no base collection layer; run `c2mo2 create` first", paths.out.display()));
        return RunReport::early(2);
    };
    let game = led.data.game.clone();
    let game_path = opts
        .game_path
        .clone()
        .unwrap_or_else(|| PathBuf::from(game.source_path.clone().unwrap_or_default()));
    if !game_path.is_dir() {
        rep.warn(&format!(
            "game path {} is not a directory; pass --game-path (the ledger says '{}')",
            game_path.display(),
            game.source_path.as_deref().unwrap_or("None")
        ));
        return RunReport::early(2);
    }
    if let Ok(cref) = CollectionRef::parse(&opts.layer.url) {
        if led.data.layers.iter().any(|l| l.slug == cref.slug) {
            rep.log(&format!("{} is already a layer of this instance; re-running it as a refresh", cref.slug));
        }
    }
    let _ = fs::create_dir_all(paths.stage());
    let before: HashSet<String> = led.data.mods.keys().cloned().collect();

    let ctx = add_layer(&paths, &opts.layer, &mut led, &client, &game_path, &mut run);
    let _ = led.save();
    let Some(ctx) = ctx else { return run.finish(&paths.out, "add", None) };

    let render_game = game
        .stock_game_dir
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| game_path.to_string_lossy().into_owned());
    let mv = mo2_version(&led);
    let report = match render_profile(&paths, &mut led, rep, Some(&render_game), &mv, "keep", "keep", "keep") {
        Ok(r) => r,
        Err(e) => {
            run.record("profile", StageStatus::Failed, format!("{e:#}"));
            return run.finish(&paths.out, "add", None);
        }
    };
    let layer_count = report.get("layers").and_then(Value::as_array).map_or(0, Vec::len);
    run.record("profile", StageStatus::Ok, format!("{layer_count} layer(s)"));

    rep.stage("layer", None);
    let new_folders = led.data.mods.keys().filter(|k| !before.contains(*k)).count();
    let layer_sep: Vec<String> = report
        .get("layers")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().find(|l| l.get("slug").and_then(Value::as_str) == Some(ctx.slug.as_str())))
        .and_then(|l| l.get("separators").and_then(Value::as_array))
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    rep.log(&format!("layer {}: {} ({}@{})", led.data.layers.len(), ctx.name, ctx.slug, ctx.revision));
    rep.log(&format!("  mods:            {} ({new_folders} new folder(s))", ctx.installed));
    rep.log(&format!("  shared with other layers (not reinstalled): {}", ctx.shared.len()));
    for f in ctx.shared.iter().take(10) {
        rep.log(&format!("    {f}  <- {}", led.owners_of(f).join(", ")));
    }
    if ctx.shared.len() > 10 {
        rep.log(&format!("    ... +{} more", ctx.shared.len() - 10));
    }
    rep.log(&format!(
        "  separator(s):    {}",
        if layer_sep.is_empty() { "(none)".into() } else { layer_sep.join(", ") }
    ));
    rep.log(&format!(
        "  user mods kept:  {}",
        report.get("user_mods").and_then(Value::as_array).map_or(0, Vec::len)
    ));
    if !ctx.skipped.is_empty() {
        rep.log(&format!("  NOT installed (skipped): {}", ctx.skipped.len()));
        for s in &ctx.skipped {
            rep.log(&format!("    {}  [{}] {}", s.name, s.stage, s.reason));
        }
    }
    rep.log(&format!("  INI keys set:    {}", ini_key_count(&led, &ctx.owner)));
    rep.done("layer", &format!("{}@{} added to {base_slug} instance", ctx.slug, ctx.revision));
    run.record("layer", StageStatus::Ok, format!("{} mods, {} shared", ctx.installed, ctx.shared.len()));
    run.finish(&paths.out, "add", None)
}

// ---------------------------------------------------------------------- remove

/// The archives this layer's downloads.json recorded.
pub fn layer_archives(out: &Path, layer: &Layer) -> Vec<PathBuf> {
    let Some(path) = layer.files.get("downloads").and_then(|r| instance_path(out, r)).filter(|p| p.exists()) else {
        return vec![];
    };
    let Ok(data) = read_json::<Value>(&path) else { return vec![] };
    data.get("entries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|e| e.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from))
        .collect()
}

/// The custom executables this layer's manifest would have registered.
pub fn layer_executables(out: &Path, mods: &Path, layer: &Layer, game_path: &str) -> Vec<ExeBlock> {
    let Some(manifest_path) = instance_path(out, &layer.manifest).filter(|p| p.exists()) else {
        return vec![];
    };
    let entries = layer
        .files
        .get("install")
        .and_then(|r| instance_path(out, r))
        .filter(|p| p.exists())
        .and_then(|p| read_json::<InstallFile>(&p).ok())
        .map(|f| f.entries)
        .unwrap_or_default();
    let Ok(manifest) = load_manifest(&manifest_path) else { return vec![] };
    let tools: &[Value] = match manifest.extra.get("tools") {
        Some(Value::Array(a)) => a,
        _ => &[],
    };
    build_custom_executables(&entries, tools, game_path, Some(mods))
}

fn exe_key(b: &ExeBlock) -> (String, String) {
    (b.binary.trim().to_lowercase(), b.arguments.trim().to_string())
}

/// Options for [`run_remove`].
#[derive(Debug, Clone)]
pub struct RemoveOptions {
    pub instance: PathBuf,
    pub slug: String,
    pub purge_downloads: bool,
    pub force: bool,
}

/// What [`run_remove`] did.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct RemoveSummary {
    pub deleted: Vec<String>,
    pub kept_shared: Vec<String>,
    pub separators_removed: Vec<String>,
    pub executables_removed: Vec<String>,
    pub ini_notes: Vec<String>,
    pub stage_files: Vec<String>,
    pub purged: usize,
}

/// Remove a collection layer, keeping shared and user mods. Returns the exit code
/// (0 done, 2 refused) and a summary.
pub fn run_remove(opts: &RemoveOptions, rep: &dyn Reporter) -> (i32, RemoveSummary) {
    let started = std::time::Instant::now();
    let mut summary = RemoveSummary::default();
    let paths = Paths::for_instance(&opts.instance);
    migrate_legacy_instance(&paths, rep);
    if !paths.out.join(ledger::LEDGER_NAME).exists() {
        rep.warn(&format!("{} is not a c2mo2 instance ({} not found)", paths.out.display(), ledger::LEDGER_NAME));
        return (2, summary);
    }
    let mut led = Ledger::load(&paths.out);
    migrate_instance(&paths, &mut led, rep);
    let layers = led.data.layers.clone();
    let Some(pos) = layers.iter().position(|l| l.slug == opts.slug) else {
        let known: Vec<String> = layers.iter().map(|l| format!("{}@{}", l.slug, l.revision)).collect();
        rep.warn(&format!(
            "{} is not a layer of this instance (layers: {})",
            opts.slug,
            if known.is_empty() { "none".into() } else { known.join(", ") }
        ));
        return (2, summary);
    };
    let layer = layers[pos].clone();
    if pos == 0 && !opts.force {
        rep.warn(&format!(
            "{} is the base layer this instance was created from: every other layer was installed on the assumption that it is present, the profile name and the game/Stock Game setup come from it, and removing it would leave an MO2 instance with no load order to speak of. Delete the whole instance folder instead, or pass --force if you really mean to strip it and keep the shell.",
            opts.slug
        ));
        return (2, summary);
    }
    let owner = layer.owner();
    rep.stage("remove", None);
    rep.log(&format!(
        "removing layer {} ({owner})",
        if layer.name.is_empty() { &opts.slug } else { &layer.name }
    ));

    // -- mod folders: only the ones nobody else owns, deleted in parallel
    let solely: HashSet<String> = led.mods_owned_only_by(&owner).into_iter().collect();
    let mut owned = led.mods_owned_by(&owner, false);
    owned.sort();
    let to_delete: Vec<&String> = owned.iter().filter(|f| solely.contains(*f)).collect();
    to_delete.par_iter().for_each(|f| rmtree(&paths.mods().join(f)));
    for folder in &owned {
        if solely.contains(folder) {
            led.remove_mod_owner(folder, &owner);
            summary.deleted.push(folder.clone());
        } else {
            let remaining = led.remove_mod_owner(folder, &owner);
            let target = paths.mods().join(folder);
            if target.is_dir() && !remaining.is_empty() {
                stamp_owner(&target, &remaining.join(", "));
            }
            summary.kept_shared.push(folder.clone());
        }
    }

    // -- separators the layer created
    let others: HashSet<&String> = layers.iter().enumerate().filter(|(i, _)| *i != pos).flat_map(|(_, l)| &l.separators).collect();
    for name in &layer.separators {
        if !others.contains(name) {
            rmtree(&paths.mods().join(name));
            summary.separators_removed.push(name.clone());
        }
    }

    // -- INI keys: back to what they were before this layer
    let profile_name = if layer.profile.is_empty() {
        layers[0].profile.clone()
    } else {
        layer.profile.clone()
    };
    let profile_dir = paths.out.join("profiles").join(&profile_name);
    match revert_ini_keys(&profile_dir, &led.ini_keys_of(&owner)) {
        Ok(notes) => summary.ini_notes = notes,
        Err(e) => rep.warn(&format!("INI keys could not be reverted: {e:#}")),
    }
    for n in &summary.ini_notes {
        rep.log(n);
    }
    led.drop_ini_keys(&owner);

    // -- custom executables this layer registered (and no other layer does)
    let game = led.data.game.clone();
    let exe_game = game
        .stock_game_dir
        .clone()
        .filter(|s| !s.is_empty())
        .or(game.source_path.clone())
        .unwrap_or_default();
    let mut mine: HashSet<(String, String)> = layer_executables(&paths.out, &paths.mods(), &layer, &exe_game).iter().map(exe_key).collect();
    for (i, other) in layers.iter().enumerate() {
        if i != pos {
            for b in layer_executables(&paths.out, &paths.mods(), other, &exe_game) {
                mine.remove(&exe_key(&b));
            }
        }
    }
    match mo2ini::drop_executables(&paths.out.join("ModOrganizer.ini"), &mine) {
        Ok(t) => summary.executables_removed = t,
        Err(e) => rep.warn(&format!("ModOrganizer.ini: {e:#}")),
    }
    for t in &summary.executables_removed {
        rep.log(&format!("executable removed from ModOrganizer.ini: {t}"));
    }

    // -- stage JSON and (optionally) archives
    let archives = if opts.purge_downloads { layer_archives(&paths.out, &layer) } else { vec![] };
    for rel in layer.files.values() {
        if let Some(p) = instance_path(&paths.out, rel).filter(|p| p.exists()) {
            if fs::remove_file(&p).is_ok() {
                summary.stage_files.push(p.file_name().unwrap_or_default().to_string_lossy().into_owned());
            }
        }
    }
    if opts.purge_downloads {
        let keep: HashSet<String> = layers
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != pos)
            .flat_map(|(_, l)| layer_archives(&paths.out, l))
            .map(|p| p.file_name().unwrap_or_default().to_string_lossy().to_lowercase())
            .collect();
        for a in archives {
            let name = a.file_name().unwrap_or_default().to_string_lossy().into_owned();
            if keep.contains(&name.to_lowercase()) || !a.exists() {
                continue;
            }
            if fs::remove_file(&a).is_ok() {
                let _ = fs::remove_file(a.with_file_name(format!("{name}.meta")));
                summary.purged += 1;
            }
        }
    }
    led.drop_layer(&layer.slug, layer.revision);
    if let Err(e) = led.save() {
        rep.warn(&format!("ledger could not be saved: {e:#}"));
    }

    // -- re-render the profile from what is left
    let mut rendered = None;
    if led.data.layers.is_empty() {
        rep.warn("no layers left: the profile was not re-rendered (modlist.txt left as it was)");
    } else {
        let gp = game
            .stock_game_dir
            .clone()
            .filter(|s| !s.is_empty())
            .or(game.source_path.clone())
            .unwrap_or_default();
        let mv = mo2_version(&led);
        match render_profile(&paths, &mut led, rep, Some(&gp), &mv, "keep", "keep", "keep") {
            Ok(r) => rendered = Some(r),
            Err(e) => rep.warn(&format!("profile could not be re-rendered: {e:#}")),
        }
    }

    rep.stage("summary", None);
    rep.log(&format!("  layer removed:      {}@{}", opts.slug, layer.revision));
    rep.log(&format!("  mod folders deleted:{:>4}", summary.deleted.len()));
    rep.log(&format!("  shared, kept:       {:>4} (owner dropped from each)", summary.kept_shared.len()));
    for f in summary.kept_shared.iter().take(10) {
        rep.log(&format!("    {f}  -> {}", led.owners_of(f).join(", ")));
    }
    if summary.kept_shared.len() > 10 {
        rep.log(&format!("    ... +{} more", summary.kept_shared.len() - 10));
    }
    rep.log(&format!("  separators removed: {:>4}", summary.separators_removed.len()));
    rep.log(&format!("  executables removed:{:>4}", summary.executables_removed.len()));
    rep.log(&format!("  INI files reverted: {:>4}", summary.ini_notes.len()));
    rep.log(&format!(
        "  stage files removed:{:>4} ({})",
        summary.stage_files.len(),
        if summary.stage_files.is_empty() {
            "none".into()
        } else {
            summary.stage_files.join(", ")
        }
    ));
    if opts.purge_downloads {
        rep.log(&format!("  archives purged:    {:>4}", summary.purged));
    } else {
        rep.log("  archives kept in downloads/ (pass --purge-downloads to delete them)");
    }
    if let Some(r) = &rendered {
        let n = |k: &str| r.get(k).and_then(Value::as_array).map_or(0, Vec::len);
        rep.log(&format!("  layers left:        {}", n("layers")));
        rep.log(&format!("  modlist entries:    {}", n("mod_order")));
        rep.log(&format!("  user mods kept:     {}", n("user_mods")));
    }
    rep.log(&format!("  elapsed: {:.1}s", started.elapsed().as_secs_f64()));
    rep.done("remove", &format!("{} removed; {} folder(s) deleted", opts.slug, summary.deleted.len()));
    (0, summary)
}
