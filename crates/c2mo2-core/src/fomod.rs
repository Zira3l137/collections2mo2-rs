//! Parse and evaluate FOMOD installers (`fomod/ModuleConfig.xml`).
//!
//! * **Choice replay** -- the collection manifest records the answers the curator gave
//!   to the installer wizard (`mod.choices`); we re-run the wizard headlessly and replay
//!   them. The recorded choices win: a plugin the curator picked is installed whatever
//!   its `typeDescriptor` resolves to locally.
//! * **Defaults** -- with no recorded choices, pick Required + Recommended options and
//!   warn about what was chosen.
//!
//! `fileDependency` checks are answered by a caller-supplied resolver
//! (`filename -> Active | Inactive | Missing`); without one every file is `Missing`.
//! `gameDependency`/`fomodDependency` are always satisfied; `installIfUsable` is ignored.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;

use crate::util::{py_repr, py_repr_list};

pub const TYPE_REQUIRED: &str = "Required";
pub const TYPE_RECOMMENDED: &str = "Recommended";
pub const TYPE_OPTIONAL: &str = "Optional";
pub const TYPE_NOT_USABLE: &str = "NotUsable";

pub const STATE_ACTIVE: &str = "Active";
pub const STATE_INACTIVE: &str = "Inactive";
pub const STATE_MISSING: &str = "Missing";

const GROUP_TYPES: [&str; 5] = ["SelectExactlyOne", "SelectAtMostOne", "SelectAtLeastOne", "SelectAny", "SelectAll"];

/// `filename -> "Active" | "Inactive" | "Missing"`.
pub type FileState<'a> = &'a (dyn Fn(&str) -> String + Sync);

static XML_DECL: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)^\s*<\?xml[^>]*\?>").unwrap());
static CONTROL: Lazy<Regex> = Lazy::new(|| Regex::new(r"[\x00-\x08\x0b\x0c\x0e-\x1f]").unwrap());

// --------------------------------------------------------------------------- model

#[derive(Debug, Clone, Default)]
pub struct FileSpec {
    pub is_folder: bool,
    pub source: String,
    pub destination: Option<String>,
    pub priority: i64,
    pub always_install: bool,
    pub install_if_usable: bool,
}

#[derive(Debug, Clone)]
pub struct Dependencies {
    pub operator: String,
    pub flags: Vec<(String, String)>,
    pub files: Vec<(String, String)>,
    pub children: Vec<Dependencies>,
    pub ignored: usize,
}

impl Default for Dependencies {
    fn default() -> Self {
        Self {
            operator: "And".into(),
            flags: vec![],
            files: vec![],
            children: vec![],
            ignored: 0,
        }
    }
}

impl Dependencies {
    fn is_empty(&self) -> bool {
        self.flags.is_empty() && self.files.is_empty() && self.children.is_empty() && self.ignored == 0
    }
}

#[derive(Debug, Clone, Default)]
pub struct Plugin {
    pub name: String,
    pub files: Vec<FileSpec>,
    pub flags: Vec<(String, String)>,
    pub default_type: String,
    pub type_patterns: Vec<(Dependencies, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct Group {
    pub name: String,
    pub kind: String,
    pub plugins: Vec<Plugin>,
}

#[derive(Debug, Clone, Default)]
pub struct Step {
    pub name: String,
    pub visible: Option<Dependencies>,
    pub groups: Vec<Group>,
}

#[derive(Debug, Clone, Default)]
pub struct Config {
    pub module_name: String,
    pub required_files: Vec<FileSpec>,
    pub steps: Vec<Step>,
    pub conditional: Vec<(Dependencies, Vec<FileSpec>)>,
}

/// Result of evaluating a FOMOD. `files` are `(source, destination)` pairs relative to
/// the FOMOD root and the mod folder; a source may be a folder the caller expands.
#[derive(Debug, Clone, Default)]
pub struct InstallPlan {
    pub files: Vec<(String, String)>,
    pub flags: HashMap<String, String>,
    pub selections: Vec<(String, String, Vec<String>)>,
    pub warnings: Vec<String>,
    pub resolved_deps: usize,
    pub unknown_deps: usize,
}

// --------------------------------------------------------------------------- parsing

fn decode(raw: &[u8]) -> String {
    let text = if raw.starts_with(&[0xff, 0xfe]) || raw.starts_with(&[0xfe, 0xff]) {
        let le = raw[0] == 0xff;
        let units: Vec<u16> = raw[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| {
                if le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        String::from_utf16_lossy(&units)
    } else if let Some(rest) = raw.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        String::from_utf8_lossy(rest).into_owned()
    } else {
        match std::str::from_utf8(raw) {
            Ok(s) => s.to_string(),
            // cp1252 fallback: map bytes as Latin-1, close enough for XML markup.
            Err(_) => raw.iter().map(|&b| b as char).collect(),
        }
    };
    let text = text.trim_start_matches('\u{feff}');
    let text = XML_DECL.replace(text, "");
    CONTROL.replace_all(&text, "").into_owned()
}

type Node<'a, 'i> = roxmltree::Node<'a, 'i>;

fn tag(n: Node) -> String {
    if n.is_element() {
        n.tag_name().name().to_ascii_lowercase()
    } else {
        String::new()
    }
}

fn attr(n: Option<Node>, name: &str, default: &str) -> String {
    let Some(n) = n else { return default.to_string() };
    n.attributes()
        .find(|a| a.name().eq_ignore_ascii_case(name))
        .map(|a| a.value().to_string())
        .unwrap_or_else(|| default.to_string())
}

fn kids<'a, 'i>(n: Option<Node<'a, 'i>>, name: &str) -> Vec<Node<'a, 'i>> {
    match n {
        Some(n) => n.children().filter(|c| tag(*c) == name).collect(),
        None => vec![],
    }
}

fn kid<'a, 'i>(n: Option<Node<'a, 'i>>, name: &str) -> Option<Node<'a, 'i>> {
    n.and_then(|n| n.children().find(|c| tag(*c) == name))
}

fn element_count(n: Node) -> usize {
    n.children().filter(|c| c.is_element()).count()
}

pub(crate) fn norm(path: &str) -> String {
    path.replace('\\', "/").trim().trim_matches('/').to_string()
}

fn ordered<'a, 'i>(container: Option<Node<'a, 'i>>, name: &str) -> Vec<Node<'a, 'i>> {
    let Some(c) = container else { return vec![] };
    let mut items: Vec<Node> = c.children().filter(|n| tag(*n) == name).collect();
    let order = attr(Some(c), "order", "Ascending").to_ascii_lowercase();
    if order == "explicit" {
        return items;
    }
    items.sort_by_cached_key(|e| attr(Some(*e), "name", "").to_lowercase());
    if order == "descending" {
        items.reverse();
    }
    items
}

fn parse_files(el: Option<Node>) -> Vec<FileSpec> {
    let Some(el) = el else { return vec![] };
    let mut specs = Vec::new();
    for child in el.children() {
        let t = tag(child);
        if t != "file" && t != "folder" {
            continue;
        }
        let source = norm(&attr(Some(child), "source", ""));
        if source.is_empty() {
            continue;
        }
        let destination = child
            .attributes()
            .find(|a| a.name().eq_ignore_ascii_case("destination"))
            .map(|a| norm(a.value()));
        specs.push(FileSpec {
            is_folder: t == "folder",
            source,
            destination,
            priority: attr(Some(child), "priority", "0").trim().parse().unwrap_or(0),
            always_install: attr(Some(child), "alwaysInstall", "false").eq_ignore_ascii_case("true"),
            install_if_usable: attr(Some(child), "installIfUsable", "false").eq_ignore_ascii_case("true"),
        });
    }
    specs
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + &c.as_str().to_lowercase(),
        None => String::new(),
    }
}

fn parse_deps(el: Option<Node>) -> Dependencies {
    let Some(el) = el else { return Dependencies::default() };
    let op = attr(Some(el), "operator", "And");
    let mut deps = Dependencies {
        operator: capitalize(if op.is_empty() { "And" } else { &op }),
        ..Default::default()
    };
    for child in el.children() {
        match tag(child).as_str() {
            "flagdependency" => deps.flags.push((attr(Some(child), "flag", ""), attr(Some(child), "value", ""))),
            "filedependency" => deps.files.push((norm(&attr(Some(child), "file", "")), attr(Some(child), "state", "Active"))),
            "dependencies" => deps.children.push(parse_deps(Some(child))),
            "gamedependency" | "fommdependency" | "fomoddependency" => deps.ignored += 1,
            _ => {}
        }
    }
    deps
}

/// `<pattern>`'s `<dependencies>` child when it has content, else the pattern itself
/// (mirrors ElementTree's `kid or pattern` truthiness).
fn pattern_deps<'a, 'i>(pattern: Node<'a, 'i>) -> Node<'a, 'i> {
    match kid(Some(pattern), "dependencies") {
        Some(d) if element_count(d) > 0 => d,
        _ => pattern,
    }
}

fn non_empty_or(s: String, default: &str) -> String {
    if s.is_empty() {
        default.to_string()
    } else {
        s
    }
}

fn parse_type_descriptor(el: Option<Node>) -> (String, Vec<(Dependencies, String)>) {
    if let Some(simple) = kid(el, "type") {
        return (non_empty_or(attr(Some(simple), "name", TYPE_OPTIONAL), TYPE_OPTIONAL), vec![]);
    }
    let Some(dep_type) = kid(el, "dependencytype") else {
        return (TYPE_OPTIONAL.into(), vec![]);
    };
    let default = non_empty_or(attr(kid(Some(dep_type), "defaulttype"), "name", TYPE_OPTIONAL), TYPE_OPTIONAL);
    let mut patterns = Vec::new();
    for pattern in kids(kid(Some(dep_type), "patterns"), "pattern") {
        let name = non_empty_or(attr(kid(Some(pattern), "type"), "name", TYPE_OPTIONAL), TYPE_OPTIONAL);
        patterns.push((parse_deps(Some(pattern_deps(pattern))), name));
    }
    (default, patterns)
}

/// Parse ModuleConfig.xml text into a [`Config`] (tolerates BOMs and namespaces).
pub fn parse_config_bytes(raw: &[u8]) -> Result<Config> {
    let text = decode(raw);
    let opts = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let doc = roxmltree::Document::parse_with_options(&text, opts).context("parsing ModuleConfig.xml")?;
    let root = Some(doc.root_element());
    let mut config = Config {
        module_name: kid(root, "modulename").and_then(|n| n.text()).unwrap_or("").trim().to_string(),
        required_files: parse_files(kid(root, "requiredinstallfiles")),
        ..Default::default()
    };
    for step_el in ordered(kid(root, "installsteps"), "installstep") {
        let mut step = Step {
            name: attr(Some(step_el), "name", ""),
            ..Default::default()
        };
        if let Some(visible) = kid(Some(step_el), "visible") {
            let inner = kid(Some(visible), "dependencies");
            step.visible = Some(match inner {
                Some(i) if element_count(visible) == 1 => parse_deps(Some(i)),
                _ => parse_deps(Some(visible)),
            });
        }
        for group_el in ordered(kid(Some(step_el), "optionalfilegroups"), "group") {
            let mut group = Group {
                name: attr(Some(group_el), "name", ""),
                kind: non_empty_or(attr(Some(group_el), "type", "SelectAny"), "SelectAny"),
                plugins: vec![],
            };
            for plugin_el in ordered(kid(Some(group_el), "plugins"), "plugin") {
                let (default_type, type_patterns) = parse_type_descriptor(kid(Some(plugin_el), "typedescriptor"));
                let flags = kids(kid(Some(plugin_el), "conditionflags"), "flag")
                    .into_iter()
                    .map(|f| (attr(Some(f), "name", ""), f.text().unwrap_or("").trim().to_string()))
                    .collect();
                group.plugins.push(Plugin {
                    name: attr(Some(plugin_el), "name", ""),
                    files: parse_files(kid(Some(plugin_el), "files")),
                    flags,
                    default_type,
                    type_patterns,
                });
            }
            step.groups.push(group);
        }
        config.steps.push(step);
    }
    for pattern in kids(kid(kid(root, "conditionalfileinstalls"), "patterns"), "pattern") {
        config
            .conditional
            .push((parse_deps(Some(pattern_deps(pattern))), parse_files(kid(Some(pattern), "files"))));
    }
    Ok(config)
}

pub fn parse_config(path: &Path) -> Result<Config> {
    let raw = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    parse_config_bytes(&raw)
}

// ----------------------------------------------------------------------- evaluation

struct DepContext<'a> {
    file_state: Option<FileState<'a>>,
    resolved: usize,
    unknown: usize,
}

impl DepContext<'_> {
    fn state(&mut self, filename: &str) -> &'static str {
        let value = self.file_state.map(|f| capitalize(f(filename).trim())).unwrap_or_default();
        match value.as_str() {
            "Active" => {
                self.resolved += 1;
                STATE_ACTIVE
            }
            "Inactive" => {
                self.resolved += 1;
                STATE_INACTIVE
            }
            _ => {
                self.unknown += 1;
                STATE_MISSING
            }
        }
    }
}

fn eval_deps(deps: Option<&Dependencies>, flags: &HashMap<String, String>, ctx: &mut DepContext) -> (bool, Vec<String>) {
    let Some(deps) = deps.filter(|d| !d.is_empty()) else { return (true, vec![]) };
    let mut results: Vec<(bool, Vec<String>)> = Vec::new();
    for (name, value) in &deps.flags {
        results.push((flags.get(name) == Some(value), vec![]));
    }
    for (name, wanted) in &deps.files {
        let actual = ctx.state(name);
        let wanted_n = if wanted.trim().is_empty() {
            STATE_ACTIVE.to_string()
        } else {
            wanted.trim().to_string()
        };
        let ok = actual.eq_ignore_ascii_case(&wanted_n);
        let blind = if actual == STATE_MISSING {
            vec![format!("{name} (wanted {wanted}, unknown so assumed Missing)")]
        } else {
            vec![]
        };
        results.push((ok, blind));
    }
    for child in &deps.children {
        results.push(eval_deps(Some(child), flags, ctx));
    }
    for _ in 0..deps.ignored {
        results.push((true, vec![]));
    }
    if deps.operator.eq_ignore_ascii_case("or") {
        let value = results.iter().any(|(r, _)| *r);
        let influential = results.into_iter().filter(|(r, _)| !value || *r).flat_map(|(_, f)| f).collect();
        (value, influential)
    } else {
        let value = results.iter().all(|(r, _)| *r);
        let influential = results.into_iter().filter(|(r, _)| value || !*r).flat_map(|(_, f)| f).collect();
        (value, influential)
    }
}

fn resolve_type(p: &Plugin, flags: &HashMap<String, String>, ctx: &mut DepContext, blind: &mut Vec<String>) -> String {
    for (deps, name) in &p.type_patterns {
        let (ok, used) = eval_deps(Some(deps), flags, ctx);
        blind.extend(used);
        if ok {
            return name.clone();
        }
    }
    p.default_type.clone()
}

fn selectable(t: &str) -> bool {
    t != TYPE_NOT_USABLE
}

fn recorded_steps(choices: Option<&Value>) -> Vec<&Value> {
    choices
        .and_then(|c| c.get("options"))
        .and_then(|o| o.as_array())
        .map(|a| a.iter().filter(|v| v.is_object()).collect())
        .unwrap_or_default()
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(|s| s.as_str()).unwrap_or("")
}

fn recorded_answered(step: Option<&Value>) -> bool {
    step.and_then(|s| s.get("groups"))
        .and_then(|g| g.as_array())
        .map(|groups| {
            groups
                .iter()
                .any(|g| g.get("choices").and_then(|c| c.as_array()).is_some_and(|c| !c.is_empty()))
        })
        .unwrap_or(false)
}

fn match_recorded<'v>(steps: &[Step], recorded: &[&'v Value], warnings: &mut Vec<String>) -> Vec<Option<&'v Value>> {
    if recorded.len() == steps.len() {
        for (step, rec) in steps.iter().zip(recorded) {
            let rname = str_field(rec, "name");
            if rname != step.name {
                let rname_repr = match rec.get("name") {
                    Some(Value::String(n)) => py_repr(n),
                    Some(Value::Null) | None => "None".into(),
                    Some(v) => v.to_string(),
                };
                warnings.push(format!(
                    "recorded step name {rname_repr} != XML step {} (kept positional mapping)",
                    py_repr(&step.name)
                ));
            }
        }
        return recorded.iter().map(|r| Some(*r)).collect();
    }
    warnings.push(format!(
        "recorded {} wizard steps but the FOMOD has {}; matching by name",
        recorded.len(),
        steps.len()
    ));
    let mut pool: Vec<&Value> = recorded.to_vec();
    steps
        .iter()
        .map(|step| {
            let pos = pool.iter().position(|r| str_field(r, "name") == step.name);
            pos.map(|i| pool.remove(i))
        })
        .collect()
}

fn recorded_group<'v>(group: &Group, index: usize, step: Option<&'v Value>) -> Option<&'v Value> {
    let groups: Vec<&Value> = step?.get("groups")?.as_array()?.iter().filter(|g| g.is_object()).collect();
    groups
        .iter()
        .find(|g| str_field(g, "name") == group.name)
        .copied()
        .or_else(|| groups.get(index).copied())
}

fn enforce_group_rules(group: &Group, selected: &[usize], types: &[String], warnings: &mut Vec<String>, place: &str, recorded: Option<&[usize]>) -> Vec<usize> {
    let replay = recorded.is_some();
    let pinned: HashSet<usize> = recorded.unwrap_or(&[]).iter().copied().collect();
    let keep = |i: usize| selectable(&types[i]) || pinned.contains(&i);
    let mut chosen: Vec<usize> = selected.iter().copied().filter(|i| keep(*i)).collect();
    if chosen.len() != selected.len() {
        warnings.push(format!("{place}: dropped NotUsable option(s)"));
    }
    for (i, _) in group.plugins.iter().enumerate() {
        if types[i] == TYPE_REQUIRED && !chosen.contains(&i) {
            chosen.push(i);
        }
    }
    let kind = group.kind.as_str();
    if kind == "SelectAll" {
        chosen = (0..group.plugins.len()).filter(|i| keep(*i)).collect();
    } else if matches!(kind, "SelectExactlyOne" | "SelectAtLeastOne") && chosen.is_empty() {
        let fallback = (0..group.plugins.len())
            .find(|i| types[*i] == TYPE_RECOMMENDED)
            .or_else(|| (0..group.plugins.len()).find(|i| selectable(&types[*i])));
        if let Some(f) = fallback {
            chosen = vec![f];
            warnings.push(format!(
                "{place}: {kind} with nothing {}; picked {}",
                if replay { "recorded" } else { "recommended" },
                py_repr(&group.plugins[f].name)
            ));
        }
    } else if matches!(kind, "SelectExactlyOne" | "SelectAtMostOne") && chosen.len() > 1 {
        warnings.push(format!(
            "{place}: {kind} with {} selections; kept {}",
            chosen.len(),
            py_repr(&group.plugins[chosen[0]].name)
        ));
        chosen.truncate(1);
    }
    chosen.sort_unstable();
    chosen
}

fn select_replay(group: &Group, rec: Option<&Value>, types: &[String], warnings: &mut Vec<String>, place: &str) -> (Vec<usize>, Vec<usize>) {
    let mut selected: Vec<usize> = Vec::new();
    let entries = rec.and_then(|r| r.get("choices")).and_then(|c| c.as_array()).cloned().unwrap_or_default();
    for entry in entries.iter().filter(|e| e.is_object()) {
        let name = entry.get("name");
        let name_s = name.and_then(|n| n.as_str());
        let hit = match group.plugins.iter().position(|p| Some(p.name.as_str()) == name_s) {
            Some(i) => i,
            None => {
                let shown = match name {
                    Some(Value::String(n)) => py_repr(n),
                    Some(n) => n.to_string(),
                    None => "None".into(),
                };
                match entry.get("idx").and_then(|v| v.as_i64()) {
                    Some(idx) if idx >= 0 && (idx as usize) < group.plugins.len() => {
                        warnings.push(format!("{place}: recorded option {shown} not found, used index {idx}"));
                        idx as usize
                    }
                    _ => {
                        warnings.push(format!("{place}: recorded option {shown} not found, ignored"));
                        continue;
                    }
                }
            }
        };
        if !selected.contains(&hit) {
            selected.push(hit);
        }
    }
    let chosen = enforce_group_rules(group, &selected, types, warnings, place, Some(&selected));
    (selected, chosen)
}

fn listing_index<'a>(listing: impl IntoIterator<Item = &'a str>) -> HashMap<String, String> {
    let mut index = HashMap::new();
    for raw in listing {
        let path = norm(raw);
        if path.is_empty() {
            continue;
        }
        index.entry(path.to_lowercase()).or_insert_with(|| path.clone());
        let mut pos = 0;
        while let Some(off) = path[pos..].find('/') {
            let parent = &path[..pos + off];
            index.entry(parent.to_lowercase()).or_insert_with(|| parent.to_string());
            pos += off + 1;
        }
    }
    index
}

/// Run a FOMOD headlessly. `listing` (paths relative to the FOMOD root) resolves sources
/// case-insensitively and flags sources the archive does not contain. `choices` is the
/// manifest's `mod.choices`; without it defaults are used.
pub fn evaluate(config: &Config, listing: Option<&[String]>, choices: Option<&Value>, file_state: Option<FileState>) -> InstallPlan {
    let mut plan = InstallPlan::default();
    let mut flags: HashMap<String, String> = HashMap::new();
    let mut ctx = DepContext {
        file_state,
        resolved: 0,
        unknown: 0,
    };
    let mut blind: Vec<String> = Vec::new();
    let mut diverged: Vec<String> = Vec::new();
    let mut collected: Vec<(i64, usize, &FileSpec)> = Vec::new();
    let mut seq = 0usize;

    for spec in &config.required_files {
        collected.push((spec.priority, seq, spec));
        seq += 1;
    }

    let recorded = recorded_steps(choices);
    let replay = !recorded.is_empty();
    let matched = if replay {
        match_recorded(&config.steps, &recorded, &mut plan.warnings)
    } else {
        vec![]
    };

    for (index, step) in config.steps.iter().enumerate() {
        let recorded_step = if replay { matched.get(index).copied().flatten() } else { None };
        let (mut visible, used) = eval_deps(step.visible.as_ref(), &flags, &mut ctx);
        blind.extend(used);
        if !visible && recorded_answered(recorded_step) {
            visible = true;
            diverged.push(format!(
                "step {}: evaluated as hidden but the curator recorded choices in it; treated as visible",
                py_repr(&step.name)
            ));
        }
        if !visible {
            continue;
        }
        for (gi, group) in step.groups.iter().enumerate() {
            let place = format!("step {} group {}", py_repr(&step.name), py_repr(&group.name));
            if !GROUP_TYPES.contains(&group.kind.as_str()) {
                plan.warnings
                    .push(format!("{place}: unknown group type {}, treated as SelectAny", py_repr(&group.kind)));
            }
            let mut group_blind = Vec::new();
            let types: Vec<String> = group.plugins.iter().map(|p| resolve_type(p, &flags, &mut ctx, &mut group_blind)).collect();
            let chosen = if replay {
                let (picked, chosen) = select_replay(group, recorded_group(group, gi, recorded_step), &types, &mut plan.warnings, &place);
                let names = |v: &[usize]| v.iter().map(|i| group.plugins[*i].name.clone()).collect::<BTreeSet<_>>();
                let (cn, pn) = (names(&chosen), names(&picked));
                if !group_blind.is_empty() && cn != pn {
                    let added: Vec<_> = cn.difference(&pn).cloned().collect();
                    let dropped: Vec<_> = pn.difference(&cn).cloned().collect();
                    let fmt = |v: &[String]| if v.is_empty() { "nothing".to_string() } else { py_repr_list(v) };
                    diverged.push(format!(
                        "{place}: unresolved fileDependency changed the selection (added {}, dropped {})",
                        fmt(&added),
                        fmt(&dropped)
                    ));
                    blind.extend(group_blind);
                }
                chosen
            } else {
                let selected: Vec<usize> = (0..group.plugins.len())
                    .filter(|i| types[*i] == TYPE_REQUIRED || types[*i] == TYPE_RECOMMENDED)
                    .collect();
                let chosen = enforce_group_rules(group, &selected, &types, &mut plan.warnings, &place, None);
                blind.extend(group_blind);
                let names: Vec<&str> = chosen.iter().map(|i| group.plugins[*i].name.as_str()).collect();
                plan.warnings.push(format!(
                    "default choice -- {place} [{}]: {}",
                    group.kind,
                    if names.is_empty() { "(nothing)".to_string() } else { names.join(", ") }
                ));
                chosen
            };
            plan.selections.push((
                step.name.clone(),
                group.name.clone(),
                chosen.iter().map(|i| group.plugins[*i].name.clone()).collect(),
            ));
            for (pi, plugin) in group.plugins.iter().enumerate() {
                let picked = chosen.contains(&pi);
                if picked {
                    for (name, value) in &plugin.flags {
                        flags.insert(name.clone(), value.clone());
                    }
                }
                for spec in &plugin.files {
                    if picked || spec.always_install {
                        collected.push((spec.priority, seq, spec));
                        seq += 1;
                    }
                }
            }
        }
    }

    for (deps, specs) in &config.conditional {
        let (ok, used) = eval_deps(Some(deps), &flags, &mut ctx);
        blind.extend(used);
        if ok {
            for spec in specs {
                collected.push((spec.priority, seq, spec));
                seq += 1;
            }
        }
    }

    plan.flags = flags;
    let index = listing.map(|l| listing_index(l.iter().map(|s| s.as_str())));
    collected.sort_by_key(|(p, s, _)| (*p, *s));
    for (_, _, spec) in collected {
        let mut source = spec.source.clone();
        if let Some(index) = &index {
            match index.get(&source.to_lowercase()) {
                Some(actual) => source = actual.clone(),
                None => {
                    plan.warnings.push(format!("FOMOD source not in archive: {source}"));
                    continue;
                }
            }
        }
        let destination = match &spec.destination {
            Some(d) => d.clone(),
            None if spec.is_folder => String::new(),
            None => crate::util::basename(&source).to_string(),
        };
        plan.files.push((source, destination));
    }

    plan.resolved_deps = ctx.resolved;
    plan.unknown_deps = ctx.unknown;
    let any_blind = !diverged.is_empty() || !blind.is_empty();
    plan.warnings.extend(diverged);
    if any_blind {
        plan.warnings.push(format!(
            "{} fileDependency checks resolved via manifest/game/installed; {} still unknown",
            ctx.resolved, ctx.unknown
        ));
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = r#"<?xml version="1.0" encoding="utf-16"?>
<config xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
  <moduleName>Test</moduleName>
  <requiredInstallFiles><file source="core.esp"/></requiredInstallFiles>
  <installSteps order="Explicit">
    <installStep name="Main">
      <optionalFileGroups order="Explicit">
        <group name="Pick" type="SelectExactlyOne">
          <plugins order="Explicit">
            <plugin name="A">
              <files><folder source="a" destination=""/></files>
              <conditionFlags><flag name="f">on</flag></conditionFlags>
              <typeDescriptor><type name="Recommended"/></typeDescriptor>
            </plugin>
            <plugin name="B">
              <files><file source="b\b.esp"/></files>
              <typeDescriptor><type name="Optional"/></typeDescriptor>
            </plugin>
          </plugins>
        </group>
      </optionalFileGroups>
    </installStep>
  </installSteps>
  <conditionalFileInstalls><patterns><pattern>
    <dependencies><flagDependency flag="f" value="on"/></dependencies>
    <files><file source="cond.esp"/></files>
  </pattern></patterns></conditionalFileInstalls>
</config>"#;

    #[test]
    fn defaults_pick_recommended() {
        let cfg = parse_config_bytes(XML.as_bytes()).unwrap();
        let plan = evaluate(&cfg, None, None, None);
        let dests: Vec<_> = plan.files.iter().map(|(s, d)| format!("{s}->{d}")).collect();
        assert_eq!(dests, vec!["core.esp->core.esp", "a->", "cond.esp->cond.esp"]);
    }

    #[test]
    fn replay_picks_recorded() {
        let cfg = parse_config_bytes(XML.as_bytes()).unwrap();
        let choices = serde_json::json!({"options": [{"name": "Main", "groups": [{"name": "Pick", "choices": [{"name": "B", "idx": 1}]}]}]});
        let plan = evaluate(&cfg, None, Some(&choices), None);
        let srcs: Vec<_> = plan.files.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(srcs, vec!["core.esp", "b/b.esp"]);
        assert!(plan.flags.is_empty());
    }
}
