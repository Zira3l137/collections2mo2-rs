//! `layout::plan_layout`: the fourteen layout-normalisation cases (see the `layout`
//! module docs and docs/architecture.md's "Non-obvious facts").

use std::collections::BTreeSet;

use c2mo2_core::layout::{plan_layout, LayoutPlan};

fn plan(files: &[&str], mod_type: &str) -> LayoutPlan {
    plan_layout(files, mod_type, None)
}

fn pairs(p: &[(&str, &str)]) -> Vec<(String, String)> {
    p.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

#[test]
fn root_data_stays_in_place() {
    let p = plan(&["meshes/armor.nif", "textures/armor.dds"], "");
    assert_eq!(p.strategy, "data");
    assert_eq!(
        p.files,
        pairs(&[("meshes/armor.nif", "meshes/armor.nif"), ("textures/armor.dds", "textures/armor.dds")])
    );
}

#[test]
fn data_wrapper_is_unwrapped() {
    let p = plan(&["Data/meshes/armor.nif", "Data/textures/armor.dds"], "");
    assert_eq!(p.strategy, "data_wrapped");
    assert_eq!(
        p.files,
        pairs(&[("Data/meshes/armor.nif", "meshes/armor.nif"), ("Data/textures/armor.dds", "textures/armor.dds")])
    );
}

#[test]
fn single_wrapper_unwraps_to_skse_plugins() {
    let p = plan(&["MyMod/SKSE/Plugins/mymod.dll"], "");
    assert_eq!(p.strategy, "single_folder");
    assert_eq!(p.files, pairs(&[("MyMod/SKSE/Plugins/mymod.dll", "SKSE/Plugins/mymod.dll")]));
}

#[test]
fn nemesis_mapmarkers_shaders_are_root_data_not_wrappers() {
    for f in ["Nemesis_Engine/mod/mymod/mymod.txt", "MapMarkers/markers.json", "Shaders/community.ini"] {
        let p = plan(&[f], "");
        assert_eq!(p.strategy, "data", "{f}");
        assert_eq!(p.files, pairs(&[(f, f)]));
    }
}

#[test]
fn junk_macosx_dropped_loose_ini_makes_it_data() {
    let p = plan(&["__MACOSX/._config.ini", "config.ini"], "");
    assert_eq!(p.strategy, "data");
    assert_eq!(p.files, pairs(&[("config.ini", "config.ini")]));
    assert!(!p.warnings.iter().any(|w| w.contains("MACOSX")));
}

#[test]
fn loose_ini_beside_data_folder_both_kept() {
    let p = plan(&["Settings.ini", "Textures/foo.dds"], "");
    assert_eq!(p.strategy, "data");
    assert_eq!(p.files, pairs(&[("Settings.ini", "Settings.ini"), ("Textures/foo.dds", "Textures/foo.dds")]));
}

#[test]
fn unknown_single_folder_dead_end_is_as_is() {
    let p = plan(&["MyStuff/readme.txt", "MyStuff/random.xyz"], "");
    assert_eq!(p.strategy, "as_is");
    assert_eq!(
        p.files,
        pairs(&[("MyStuff/readme.txt", "MyStuff/readme.txt"), ("MyStuff/random.xyz", "MyStuff/random.xyz")])
    );
    assert!(p.warnings.iter().any(|w| w.contains("could not identify a Data folder")), "{:?}", p.warnings);
    assert!(p.warnings.iter().any(|w| w.contains("MyStuff")));
}

#[test]
fn dinput_skse_wrapper_splits_root_and_data_drops_src() {
    let p = plan(
        &[
            "skse64_2_02_06/skse64_loader.exe",
            "skse64_2_02_06/skse64_steam_loader.dll",
            "skse64_2_02_06/Data/Scripts/Source/foo.psc",
            "skse64_2_02_06/src/whatever.cpp",
        ],
        "dinput",
    );
    assert_eq!(p.strategy, "data_wrapped");
    let got: BTreeSet<_> = p.files.iter().cloned().collect();
    let want: BTreeSet<_> = pairs(&[
        ("skse64_2_02_06/Data/Scripts/Source/foo.psc", "Scripts/Source/foo.psc"),
        ("skse64_2_02_06/skse64_loader.exe", "Root/skse64_loader.exe"),
        ("skse64_2_02_06/skse64_steam_loader.dll", "Root/skse64_steam_loader.dll"),
    ])
    .into_iter()
    .collect();
    assert_eq!(got, want);
    assert_eq!(p.files.len(), 3);
    assert!(!p.warnings.iter().any(|w| w.contains("src")));
}

#[test]
fn dinput_bare_dll_goes_to_root() {
    let p = plan(&["d3dcompiler_47.dll"], "dinput");
    assert_eq!(p.strategy, "root");
    assert_eq!(p.files, pairs(&[("d3dcompiler_47.dll", "Root/d3dcompiler_47.dll")]));
}

#[test]
fn dinput_runtime_swapper_like_all_under_root_preserving_structure() {
    let p = plan(
        &[
            "version.dll",
            "SomeGame.exe",
            "RuntimeSwap/manifest.json",
            "RuntimeSwap/patches/forward/a.hdiff",
        ],
        "dinput",
    );
    assert_eq!(p.strategy, "root");
    assert_eq!(
        p.files,
        pairs(&[
            ("version.dll", "Root/version.dll"),
            ("SomeGame.exe", "Root/SomeGame.exe"),
            ("RuntimeSwap/manifest.json", "Root/RuntimeSwap/manifest.json"),
            ("RuntimeSwap/patches/forward/a.hdiff", "Root/RuntimeSwap/patches/forward/a.hdiff"),
        ])
    );
}

#[test]
fn fomod_dir_beside_content_is_excluded() {
    let p = plan(&["fomod/ModuleConfig.xml", "Data/meshes/armor.nif"], "");
    assert_eq!(p.strategy, "data_wrapped");
    assert_eq!(p.files, pairs(&[("Data/meshes/armor.nif", "meshes/armor.nif")]));
}

#[test]
fn override_json_copy_list_data_prefix_vs_root() {
    let files = ["vortex_override_instructions.json", "content/foo.esp", "content/bar.dll"];
    let text = serde_json::json!([
        {"type": "copy", "source": "content/foo.esp", "destination": "Data\\foo.esp"},
        {"type": "copy", "source": "content/bar.dll", "destination": "bar.dll"},
    ])
    .to_string();
    let read = |path: &str| {
        assert_eq!(path, "vortex_override_instructions.json");
        Some(text.clone())
    };
    let p = plan_layout(&files, "", Some(&read));
    assert_eq!(p.strategy, "override_json");
    assert_eq!(p.files, pairs(&[("content/foo.esp", "foo.esp"), ("content/bar.dll", "Root/bar.dll")]));
    assert!(p.warnings.is_empty(), "{:?}", p.warnings);
}
