//! `fomod::evaluate` against fixture installers: choice replay and defaults-mode selection.
//!
//! Fixtures live under `tests/fixtures/fomod/<name>/ModuleConfig.xml`, each paired with a
//! recorded-choices JSON in Vortex's format (`mod["choices"]`).

use std::collections::HashMap;
use std::path::PathBuf;

use c2mo2_core::fomod::{evaluate, parse_config, Config, InstallPlan};
use serde_json::Value;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fomod").join(name)
}

fn config(name: &str) -> Config {
    parse_config(&fixture(name).join("ModuleConfig.xml")).expect("fixture parses")
}

fn choices(name: &str, file: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(fixture(name).join(file)).unwrap()).unwrap()
}

fn sel(step: &str, group: &str, picks: &[&str]) -> (String, String, Vec<String>) {
    (step.into(), group.into(), picks.iter().map(|s| s.to_string()).collect())
}

fn files(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

fn flags(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

fn active(_: &str) -> String {
    "Active".into()
}

fn has(plan: &InstallPlan, line: &str) -> bool {
    plan.warnings.iter().any(|w| w == line)
}

// ------------------------------------------------------------------------- jbo-like

#[test]
fn jbo_replay_positional_and_visibility() {
    let plan = evaluate(&config("jbo"), None, Some(&choices("jbo", "choices.json")), None);
    assert_eq!(
        plan.selections,
        vec![
            sel("Stage", "Type", &["TypeA"]),
            sel("Stage", "Extras", &["Extra1", "Extra2"]),
            sel("Stage", "AOptions", &["Opt1", "Opt2"])
        ]
    );
    // The two invisible "Stage" steps contributed no selections and no flags -- in
    // particular SecretFlag, which would only be set if the hidden group's plugin were chosen.
    assert_eq!(plan.flags, flags(&[("Type", "A"), ("Chosen", "Yes")]));
    assert_eq!(
        plan.files,
        files(&[
            ("Base", ""),
            ("TypeA/a.esp", "a.esp"),
            ("Extra1/e1.esp", "e1.esp"),
            ("Extra2/e2.esp", "e2.esp"),
            ("Opt1/o1.esp", "o1.esp"),
            ("Opt2/o2.esp", "o2.esp"),
            // priority=10 folder sorts after every priority=0 file despite being declared first.
            ("Override", ""),
        ])
    );
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
    assert_eq!((plan.resolved_deps, plan.unknown_deps), (0, 0));
}

#[test]
fn jbo_defaults_select_exactly_one_picks_first_select_all_picks_all() {
    let plan = evaluate(&config("jbo"), None, None, None);
    assert_eq!(
        plan.selections,
        vec![
            sel("Stage", "Type", &["TypeA"]),
            sel("Stage", "Extras", &["Extra1", "Extra2"]),
            sel("Stage", "AOptions", &[])
        ]
    );
    assert_eq!(plan.flags, flags(&[("Type", "A"), ("Chosen", "Yes")]));
    assert_eq!(
        plan.files,
        files(&[
            ("Base", ""),
            ("TypeA/a.esp", "a.esp"),
            ("Extra1/e1.esp", "e1.esp"),
            ("Extra2/e2.esp", "e2.esp"),
            ("Override", "")
        ])
    );
    assert!(
        has(&plan, "step 'Stage' group 'Type': SelectExactlyOne with nothing recommended; picked 'TypeA'"),
        "{:?}",
        plan.warnings
    );
    assert!(has(&plan, "default choice -- step 'Stage' group 'Type' [SelectExactlyOne]: TypeA"));
    assert!(has(&plan, "default choice -- step 'Stage' group 'Extras' [SelectAll]: Extra1, Extra2"));
    assert!(has(&plan, "default choice -- step 'Stage' group 'AOptions' [SelectAny]: (nothing)"));
    assert!(!plan.warnings.iter().any(|w| w.contains("BOptions") || w.contains("HiddenGroup")));
}

// ------------------------------------------------------------------------- mcm-like

#[test]
fn mcm_defaults_flag_dependency_marks_recommended() {
    let plan = evaluate(&config("mcm"), None, None, None);
    assert_eq!(
        plan.selections,
        vec![sel("Init", "InitFlags", &["SetHasSKSE"]), sel("Settings", "Preset", &["PresetA"])]
    );
    assert_eq!(plan.flags, flags(&[("HasSKSE", "Installed")]));
    assert_eq!(
        plan.files,
        files(&[("MCM/mcm_core.dll", "SKSE/Plugins/mcm_core.dll"), ("PresetA/a.esp", "Data/PresetA.esp")])
    );
    assert_eq!((plan.resolved_deps, plan.unknown_deps), (0, 0));
}

#[test]
fn mcm_replay_recorded_pick_overrides_recommended_type() {
    let plan = evaluate(&config("mcm"), None, Some(&choices("mcm", "choices_presetB.json")), None);
    // The curator picked PresetB even though PresetA resolves to Recommended; the recorded pick wins.
    assert_eq!(
        plan.selections,
        vec![sel("Init", "InitFlags", &["SetHasSKSE"]), sel("Settings", "Preset", &["PresetB"])]
    );
    assert_eq!(
        plan.files,
        files(&[("MCM/mcm_core.dll", "SKSE/Plugins/mcm_core.dll"), ("PresetB/b.esp", "b.esp")])
    );
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
}

// -------------------------------------------------------------------- cc-patch-like

#[test]
fn cc_patch_recorded_pick_installed_despite_missing_resolver() {
    let plan = evaluate(&config("cc_patch"), None, Some(&choices("cc_patch", "choices.json")), None);
    assert_eq!(plan.selections, vec![sel("Patches", "Patches", &["PatchA"])]);
    assert_eq!(plan.files, files(&[("PatchA/pa.esp", "pa.esp")]));
    // Both fileDependency patterns were evaluated (and unresolved), but the curator's
    // pick and the computed pick agree, so there is nothing to warn about.
    assert_eq!((plan.resolved_deps, plan.unknown_deps), (0, 2));
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
}

#[test]
fn cc_patch_recorded_pick_resolves_cleanly_with_active_resolver() {
    let plan = evaluate(&config("cc_patch"), None, Some(&choices("cc_patch", "choices.json")), Some(&active));
    assert_eq!(plan.selections, vec![sel("Patches", "Patches", &["PatchA"])]);
    assert_eq!(plan.files, files(&[("PatchA/pa.esp", "pa.esp")]));
    assert_eq!((plan.resolved_deps, plan.unknown_deps), (2, 0));
    assert!(plan.warnings.is_empty(), "{:?}", plan.warnings);
}

#[test]
fn cc_patch_defaults_no_resolver_installs_nothing() {
    let plan = evaluate(&config("cc_patch"), None, None, None);
    assert_eq!(plan.selections, vec![sel("Patches", "Patches", &[])]);
    assert!(plan.files.is_empty());
    assert_eq!(plan.unknown_deps, 2);
    assert!(
        has(&plan, "default choice -- step 'Patches' group 'Patches' [SelectAny]: (nothing)"),
        "{:?}",
        plan.warnings
    );
    // Defaults mode folds unresolved fileDependency checks into the trailing summary line.
    assert!(
        has(&plan, "0 fileDependency checks resolved via manifest/game/installed; 2 still unknown"),
        "{:?}",
        plan.warnings
    );
}

#[test]
fn cc_patch_defaults_active_resolver_installs_recommended() {
    let plan = evaluate(&config("cc_patch"), None, None, Some(&active));
    assert_eq!(plan.selections, vec![sel("Patches", "Patches", &["PatchA", "PatchB"])]);
    assert_eq!(plan.files, files(&[("PatchA/pa.esp", "pa.esp"), ("PatchB/pb.esp", "pb.esp")]));
    assert_eq!((plan.resolved_deps, plan.unknown_deps), (2, 0));
    assert_eq!(
        plan.warnings,
        vec!["default choice -- step 'Patches' group 'Patches' [SelectAny]: PatchA, PatchB".to_string()]
    );
}
