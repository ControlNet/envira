//! Detection and per-item status.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use futures::StreamExt;
use regex::Regex;
use serde::Serialize;

use crate::catalog::Catalog;
use crate::facts::Facts;
use crate::latest::Latest;
use crate::plan::{
    Kind, Planner, Route, UpdateTarget, bin_dir, config_steps, detect_cmd, path_route,
    resolve_scope, route_for,
};
use crate::runner::Runner;
use crate::state::{LastResult, Scope, State, ToolRecord};
use crate::template::{Ctx, Vars, shell_quote, unmet};

const DETECT_TIMEOUT: Duration = Duration::from_secs(15);
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_VERSION_RE: &str = r"(\d+(?:\.\d+)+[0-9A-Za-z.+~-]*)";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Ownership {
    /// Installed by envira.
    Managed,
    /// Present, not installed by envira, but envira can take it over.
    Adoptable,
    /// Present and owned by someone else (system package without sudo, admin install).
    External,
}

impl Ownership {
    pub fn as_str(self) -> &'static str {
        match self {
            Ownership::Managed => "managed",
            Ownership::Adoptable => "adoptable",
            Ownership::External => "external",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Label {
    Installed,
    /// Installed, updatable by envira, and a newer version exists.
    Outdated,
    Applied,
    Missing,
    New,
    Available,
    Failed,
    Drifted,
    NotApplicable,
}

impl Label {
    pub fn glyph(self) -> &'static str {
        match self {
            Label::Installed | Label::Applied => "✓",
            Label::Outdated => "↑",
            Label::Missing => "◌",
            Label::New => "◆",
            Label::Available => "·",
            Label::Failed | Label::Drifted => "!",
            Label::NotApplicable => "–",
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Label::Installed => "installed",
            Label::Outdated => "outdated",
            Label::Applied => "applied",
            Label::Missing => "wanted",
            Label::New => "new",
            Label::Available => "available",
            Label::Failed => "failed",
            Label::Drifted => "drifted",
            Label::NotApplicable => "n/a",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ItemStatus {
    pub id: String,
    pub kind: Kind,
    pub category: String,
    pub label: Label,
    pub present: bool,
    pub version: Option<String>,
    /// Version reported by the method's `installed` query; compared with the
    /// latest version instead of `version`, which may come from another copy earlier on PATH.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method_version: Option<String>,
    /// `method_version` and `latest` are whole package versions of a package manager
    /// ([`PACKAGE_METHODS`]), compared as such.
    #[serde(skip)]
    pub package_versions: bool,
    pub ownership: Option<Ownership>,
    /// Resolved executable for present tools.
    pub path: Option<String>,
    pub desired: bool,
    pub seen: bool,
    /// Method used (managed), matched (adoptable) or planned (absent).
    pub via: Option<String>,
    pub scope: Option<Scope>,
    /// Install entry and scope an update would use (managed and adoptable tools).
    pub route: Option<Route>,
    /// Newest version from the `latest` query, when checked.
    pub latest: Option<String>,
    pub latest_error: Option<String>,
    /// Why the item cannot be installed here.
    pub reason: Option<String>,
    pub last_error: Option<String>,
}

impl ItemStatus {
    /// Installed version compared against `latest`: method query first, else detection output.
    pub fn installed_version(&self) -> Option<&str> {
        self.method_version.as_deref().or(self.version.as_deref())
    }

    /// Whether the latest version known is newer than the one installed.
    pub fn behind(&self) -> bool {
        let Some(latest) = &self.latest else {
            return false;
        };
        match (&self.method_version, self.package_versions) {
            (Some(v), true) => crate::version::is_newer_package(
                self.route.as_ref().map_or("", |r| r.via.as_str()),
                latest,
                v,
            ),
            (Some(v), false) => crate::version::is_newer(latest, v),
            (None, _) => self
                .version
                .as_ref()
                .is_some_and(|v| crate::version::is_newer(latest, v)),
        }
    }

    /// The state record that makes an adoptable tool managed, without reinstalling it.
    pub fn adoption(&self) -> Option<ToolRecord> {
        let r = self.route.as_ref()?;
        (self.ownership == Some(Ownership::Adoptable)).then(|| ToolRecord {
            method: Some(r.via.clone()),
            entry: Some(r.key.clone()),
            scope: Some(r.scope),
            version: self.method_version.clone().or(self.version.clone()),
            installed_at: Some(crate::state::now_rfc3339()),
            last_result: LastResult::Ok,
            last_error: None,
            last_run: None,
        })
    }

    /// Why a present item is not updated, or the update target for it.
    pub fn update_target(&self, explicit: bool) -> Result<UpdateTarget, String> {
        let i = self;
        if i.kind != Kind::Tool {
            return Err("configs are applied, not updated".into());
        }
        if !i.present {
            return Err("not installed (use `envira install`)".into());
        }
        let Some(route) = i.route.clone() else {
            if i.ownership == Some(Ownership::Managed) {
                return Err(format!(
                    "the installer envira used ({}) is no longer in the catalog or not usable \
                     here; `envira install --force {}` installs it again",
                    i.via.as_deref().unwrap_or("?"),
                    i.id
                ));
            }
            return Err(format!(
                "installed outside envira's reach{}",
                i.path
                    .as_deref()
                    .map(|p| format!(" ({p})"))
                    .unwrap_or_default()
            ));
        };
        let installed = i.installed_version();
        let current = installed.unwrap_or("?");
        let reason = match (&i.latest, installed, i.label) {
            (Some(l), _, Label::Outdated) => format!("{current} → {l}"),
            (Some(l), None, _) if explicit => format!("? → {l} (installed version unknown)"),
            (Some(_), None, _) => return Err("installed version unknown".into()),
            (Some(l), Some(v), _) if explicit => {
                return Err(format!("up to date ({v}, latest {l})"));
            }
            (Some(_), Some(_), _) => return Err("up to date".into()),
            (None, _, _) if explicit => format!("{current} → latest (unknown)"),
            (None, _, _) => return Err("latest version unknown".into()),
        };
        Ok(UpdateTarget {
            id: i.id.clone(),
            route,
            reason,
            expect: i.latest.clone(),
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub items: Vec<ItemStatus>,
    /// No state yet on this machine.
    pub first_run: bool,
}

impl Snapshot {
    pub fn get(&self, id: &str) -> Option<&ItemStatus> {
        self.items.iter().find(|i| i.id == id)
    }

    pub fn present(&self) -> BTreeSet<String> {
        self.items
            .iter()
            .filter(|i| i.present)
            .map(|i| i.id.clone())
            .collect()
    }

    pub fn count(&self, f: impl Fn(&ItemStatus) -> bool) -> usize {
        self.items.iter().filter(|i| f(i)).count()
    }

    /// Update targets for `ids` as if each was named (`envira update <id>`), and why the others
    /// cannot be updated.
    pub fn update_targets(&self, ids: &[String]) -> (Vec<UpdateTarget>, Vec<(String, String)>) {
        let (mut targets, mut skipped) = (Vec::new(), Vec::new());
        for id in ids {
            match self.get(id).map(|i| i.update_target(true)) {
                Some(Ok(t)) => targets.push(t),
                Some(Err(why)) => skipped.push((id.clone(), why)),
                None => skipped.push((id.clone(), "not in the catalog".into())),
            }
        }
        (targets, skipped)
    }

    /// Present tools envira can update with a newer version available.
    pub fn outdated(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|i| i.label == Label::Outdated)
            .map(|i| i.id.clone())
            .collect()
    }

    /// Folds latest-version answers in; managed and adoptable tools behind them become outdated.
    pub fn apply_latest(&mut self, answers: &BTreeMap<String, Latest>) {
        for i in &mut self.items {
            let Some(a) = answers.get(&i.id) else {
                continue;
            };
            match a {
                Latest::Version(v) => {
                    i.latest = Some(v.clone());
                    i.latest_error = None;
                }
                Latest::Error(e) => i.latest_error = Some(e.clone()),
            }
            let behind = i.behind();
            if i.label == Label::Installed && i.route.is_some() && behind {
                i.label = Label::Outdated;
            } else if i.label == Label::Outdated && !behind {
                i.label = Label::Installed;
            }
        }
    }

    /// Desired and not present (what `install` without items installs), excluding items that cannot be installed.
    pub fn to_install(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|i| i.desired && !i.present && i.label != Label::NotApplicable)
            .map(|i| i.id.clone())
            .collect()
    }
}

/// The PATH directories envira manages, first one first: the catalog's `env.path`, its
/// `env.shell_path`, then each applicable tool's `shell.path` (tools by id), each once. Detection
/// searches them in this order, and env.sh puts those it renders in front of PATH in this order
/// too, so a shell runs the copy of a command that status reports.
pub fn managed_dirs<'a>(cat: &'a Catalog, facts: &Facts) -> Vec<&'a str> {
    let mut dirs: Vec<&str> = Vec::new();
    let tools = cat
        .tools
        .values()
        .filter(|t| crate::template::unmet(&t.when, facts).is_none())
        .flat_map(|t| t.shell.iter().flat_map(|s| &s.path));
    for d in cat.env.path.iter().chain(&cat.env.shell_path).chain(tools) {
        if !d.is_empty() && !dirs.contains(&d.as_str()) {
            dirs.push(d);
        }
    }
    dirs
}

/// PATH used for detection and execution: the [`managed_dirs`], the caller's PATH and the
/// standard system dirs, de-duplicated.
pub fn effective_path(cat: &Catalog, facts: &Facts) -> String {
    let mut dirs: Vec<String> = Vec::new();
    let mut push = |d: String| {
        if !d.is_empty() && !dirs.contains(&d) {
            dirs.push(d);
        }
    };
    for d in managed_dirs(cat, facts) {
        push(facts.expand_home(d));
    }
    if let Some(p) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&p) {
            push(d.display().to_string());
        }
    }
    for d in [
        "/usr/local/sbin",
        "/usr/local/bin",
        "/usr/sbin",
        "/usr/bin",
        "/sbin",
        "/bin",
    ] {
        push(d.to_string());
    }
    dirs.join(":")
}

pub fn extract_version(output: &str, re: Option<&str>) -> Option<String> {
    let re = Regex::new(re.unwrap_or(DEFAULT_VERSION_RE)).ok()?;
    re.captures(output)
        .and_then(|c| c.get(1).or_else(|| c.get(0)))
        .map(|m| m.as_str().to_string())
}

#[derive(Debug, Clone, Default)]
struct ToolProbe {
    present: bool,
    version: Option<String>,
    path: Option<String>,
}

pub async fn probe_tool(
    cat: &Catalog,
    facts: &Facts,
    id: &str,
    runner: &dyn Runner,
) -> (bool, Option<String>) {
    let p = probe_tool_full(cat, facts, id, runner).await;
    (p.present, p.version)
}

async fn probe_tool_full(cat: &Catalog, facts: &Facts, id: &str, runner: &dyn Runner) -> ToolProbe {
    let tool = &cat.tools[id];
    let cmd = detect_cmd(cat, facts, id);
    let p = runner.capture(&cmd, DETECT_TIMEOUT).await;
    if !p.ok() {
        return ToolProbe::default();
    }
    let re = tool.detect.as_ref().and_then(|d| d.version.as_deref());
    let version = extract_version(&p.output, re);
    let lookup = tool
        .bins(id)
        .iter()
        .map(|b| format!("command -v {}", shell_quote(b)))
        .collect::<Vec<_>>()
        .join(" || ");
    let w = runner.capture(&lookup, DETECT_TIMEOUT).await;
    let path = w
        .ok()
        .then(|| w.output.lines().next().unwrap_or("").trim().to_string())
        .filter(|s| !s.is_empty());
    ToolProbe {
        present: true,
        version,
        path,
    }
}

/// Runs a config check as the user. When that fails and `root` (a system config, with root at
/// hand without a password prompt) it runs again as root: a private system file that only root
/// can read must not look unapplied.
pub async fn check_passes(runner: &dyn Runner, check: &str, timeout: Duration, root: bool) -> bool {
    runner.capture(check, timeout).await.ok()
        || (root && runner.capture_as(check, timeout, true).await.ok())
}

/// True when every check of a config passes. `prefer_system` resolves `scope = "any"` configs as
/// the planner does; `root`: root is at hand without asking (see [`check_passes`]).
pub async fn probe_config(
    cat: &Catalog,
    facts: &Facts,
    id: &str,
    runner: &dyn Runner,
    prefer_system: bool,
    root: bool,
) -> bool {
    let scope = resolve_scope(cat.configs[id].scope, prefer_system);
    let root = root && scope == Scope::System;
    let Ok(steps) = config_steps(cat, facts, id, scope) else {
        return false;
    };
    let checks: Vec<String> = steps.into_iter().filter_map(|s| s.check).collect();
    if checks.is_empty() {
        return false;
    }
    for c in checks {
        if !check_passes(runner, &c, DETECT_TIMEOUT, root).await {
            return false;
        }
    }
    true
}

/// Detects every item and derives its status; `prefer_system` picks the scope that missing
/// items would install in (see `--scope`).
pub async fn snapshot(
    cat: &Catalog,
    facts: &Facts,
    state: Option<&State>,
    runner: &dyn Runner,
    prefer_system: bool,
) -> Snapshot {
    let ids = cat.item_ids();
    let jobs = crate::runner::process_jobs();
    let probes: BTreeMap<String, ToolProbe> = futures::stream::iter(ids.iter().cloned())
        .map(|id| async move {
            let p = if cat.tools.contains_key(&id) {
                probe_tool_full(cat, facts, &id, runner).await
            } else {
                ToolProbe {
                    // `sudo -n` that would fail is not tried: each attempt lands in the auth log.
                    present: probe_config(
                        cat,
                        facts,
                        &id,
                        runner,
                        prefer_system,
                        facts.root_without_asking(),
                    )
                    .await,
                    ..Default::default()
                }
            };
            (id, p)
        })
        .buffer_unordered(jobs)
        .collect()
        .await;

    let present: BTreeSet<String> = probes
        .iter()
        .filter(|(_, p)| p.present)
        .map(|(id, _)| id.clone())
        .collect();
    let queried = installed_queries(cat, facts, state, &probes, runner).await;
    let empty = State::default();
    let st = state.unwrap_or(&empty);
    let desired = st.desired(cat);
    let mut planner = Planner::new(cat, facts, &present);
    planner.prefer_system = prefer_system;

    let items = ids
        .iter()
        .map(|id| {
            let p = &probes[id];
            let kind = if cat.tools.contains_key(id) {
                Kind::Tool
            } else {
                Kind::Config
            };
            let when = if kind == Kind::Tool {
                &cat.tools[id].when
            } else {
                &cat.configs[id].when
            };
            let choice = planner.choose(id);
            let (mut via, mut scope) = match &choice {
                Ok(c) => (Some(c.via.clone()), Some(c.scope)),
                Err(_) => (None, None),
            };
            let reason = match &choice {
                Err(e) if !p.present => Some(e.clone()),
                _ if !p.present => unmet(when, facts).map(crate::template::describe),
                _ => None,
            };
            let rec = st.tools.get(id);
            let crec = st.configs.get(id);
            let last_error = match kind {
                Kind::Tool => rec
                    .filter(|r| r.last_result == LastResult::Failed)
                    .and_then(|r| r.last_error.clone()),
                Kind::Config => crec
                    .filter(|r| r.last_result == LastResult::Failed)
                    .and_then(|r| r.last_error.clone()),
            };
            let (ownership, route) = if !(p.present && kind == Kind::Tool) {
                (None, None)
            } else if st.is_managed(id) {
                let home = format!("{}/", facts.home.display());
                let r = rec.and_then(|r| {
                    let m = r.method.as_deref()?;
                    let route = route_for(
                        cat,
                        facts,
                        id,
                        m,
                        r.entry.as_deref(),
                        r.scope,
                        planner.prefer_system,
                    )?;
                    match &r.entry {
                        // The raw installer it came from left the catalog (or was rewritten):
                        // another one is that installer only when the binary is where it puts
                        // it, else an update would run an installer that never installed it.
                        Some(k) if *k != route.key && m == "run" => p
                            .path
                            .as_deref()
                            .filter(|path| path.starts_with(&home))
                            .and_then(|path| path_route(cat, facts, id, path))
                            .filter(|pr| pr.via == "run"),
                        _ => Some(route),
                    }
                });
                if let Some(r) = rec {
                    via = r.method.clone().or(via.clone());
                    scope = r.scope.or(scope);
                }
                (Some(Ownership::Managed), r)
            } else {
                let home = format!("{}/", facts.home.display());
                let r = queried
                    .get(id)
                    .and_then(|(m, _)| {
                        route_for(cat, facts, id, m, None, None, planner.prefer_system)
                    })
                    .or_else(|| {
                        p.path
                            .as_deref()
                            .filter(|path| path.starts_with(&home))
                            .and_then(|path| path_route(cat, facts, id, path))
                    })
                    // A system-wide install is only ours to update with sudo, and the entry's
                    // dependencies must be here (node from nvm is not fnm's to update).
                    .filter(|r| r.scope == Scope::User || facts.privilege.can_elevate())
                    .filter(|r| deps_present(cat, facts, id, r, &present));
                match r {
                    Some(r) => {
                        via = Some(r.via.clone());
                        scope = Some(r.scope);
                        (Some(Ownership::Adoptable), Some(r))
                    }
                    // Not ours: where it lives is all we know, not how it got there.
                    None => {
                        via = None;
                        scope = p.path.as_deref().map(|path| {
                            if path.starts_with(&home) {
                                Scope::User
                            } else {
                                Scope::System
                            }
                        });
                        (Some(Ownership::External), None)
                    }
                }
            };
            let drifted = kind == Kind::Config && !p.present && crec.is_some_and(|r| r.applied);
            let seen = state.is_none() || st.seen.contains(id);
            let is_desired = desired.contains(id);
            let label = if p.present {
                if kind == Kind::Tool {
                    Label::Installed
                } else {
                    Label::Applied
                }
            } else if reason.is_some() {
                Label::NotApplicable
            } else if last_error.is_some() {
                Label::Failed
            } else if drifted {
                Label::Drifted
            } else if !seen {
                Label::New
            } else if is_desired {
                Label::Missing
            } else {
                Label::Available
            };
            ItemStatus {
                id: id.clone(),
                kind,
                category: cat.category(id).to_string(),
                label,
                present: p.present,
                version: p.version.clone(),
                method_version: queried.get(id).and_then(|(_, v)| v.clone()),
                package_versions: route.as_ref().is_some_and(|r| package_versions(cat, id, r)),
                ownership,
                path: p.path.clone(),
                desired: is_desired,
                seen,
                via,
                scope,
                route,
                latest: None,
                latest_error: None,
                reason,
                last_error,
            }
        })
        .collect();
    Snapshot {
        items,
        first_run: state.is_none(),
    }
}

/// Methods of package managers: their `installed` and `latest` queries give whole package
/// versions (`epoch:version-revision`), compared the way the package manager does (a new
/// revision of the same version is newer).
pub const PACKAGE_METHODS: [&str; 4] = ["apt", "dnf", "pacman", "zypper"];

/// Whether the latest version of a tool on `route` comes from a package manager's own query
/// (not from the entry's, an upstream release).
pub fn package_versions(cat: &Catalog, id: &str, route: &Route) -> bool {
    let Some(e) = cat.tools.get(id).and_then(|t| t.install.get(route.entry)) else {
        return false;
    };
    e.latest.is_none()
        && e.method
            .as_deref()
            .is_some_and(|m| PACKAGE_METHODS.contains(&m))
}

fn deps_present(
    cat: &Catalog,
    facts: &Facts,
    id: &str,
    r: &Route,
    present: &BTreeSet<String>,
) -> bool {
    let tool = &cat.tools[id];
    let entry = tool.install.get(r.entry).map(|e| &e.depends);
    tool.depends
        .iter()
        .chain(entry.into_iter().flatten())
        .all(|d| present.contains(d) || !crate::plan::applies(cat, facts, d))
}

/// For present tools: the first install method whose `installed` query finds the tool (for
/// managed tools only the recorded method), with the version that query reports. Queries shared by many tools (e.g.
/// `pipx list`) run once.
async fn installed_queries(
    cat: &Catalog,
    facts: &Facts,
    state: Option<&State>,
    probes: &BTreeMap<String, ToolProbe>,
    runner: &dyn Runner,
) -> BTreeMap<String, (String, Option<String>)> {
    let mut wanted: Vec<(String, String, String, String)> = Vec::new(); // id, method, cmd, regex
    for (id, p) in probes {
        if !p.present {
            continue;
        }
        let Some(tool) = cat.tools.get(id) else {
            continue;
        };
        // Managed tools only ask the method they were installed with (for its version).
        let recorded = state
            .filter(|s| s.is_managed(id))
            .map(|s| s.tools[id].method.clone().unwrap_or_default());
        for e in &tool.install {
            let Some(mname) = &e.method else { continue };
            if recorded.as_ref().is_some_and(|r| r != mname) {
                continue;
            }
            let Some(m) = cat.methods.get(mname) else {
                continue;
            };
            if unmet(&m.when, facts).is_some() || unmet(&e.when, facts).is_some() {
                continue;
            }
            let Some(q) = &m.installed else { continue };
            let (Some(cmd), Some(re)) = (&q.cmd, &q.regex) else {
                continue;
            };
            let vars = Vars::new(facts, id, tool.bin(id), bin_dir(cat, Scope::User), false)
                .with_params(&m.defaults)
                .with_params(&e.params);
            if let (Ok(c), Ok(r)) = (vars.expand(cmd, Ctx::Shell), vars.expand(re, Ctx::Regex)) {
                wanted.push((id.clone(), mname.clone(), c, r));
            }
        }
    }
    let cmds: BTreeSet<String> = wanted.iter().map(|w| w.2.clone()).collect();
    let outputs: BTreeMap<String, String> = futures::stream::iter(cmds)
        .map(|c| async move {
            let p = runner.capture(&c, QUERY_TIMEOUT).await;
            (c, if p.ok() { p.output } else { String::new() })
        })
        .buffer_unordered(crate::runner::process_jobs().min(4))
        .collect()
        .await;
    let mut found = BTreeMap::new();
    for (id, method, cmd, re) in wanted {
        if found.contains_key(&id) {
            continue;
        }
        let out = &outputs[&cmd];
        if out.is_empty() {
            continue;
        }
        if let Some(c) = Regex::new(&re).ok().and_then(|r| r.captures(out)) {
            let version = c.get(1).map(|m| m.as_str().to_string());
            found.insert(id, (method, version));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::load::{embedded_layer, load};
    use crate::facts::Privilege;
    use crate::runner::fake::FakeRunner;
    use crate::state::ToolRecord;
    use std::path::Path;

    fn cat() -> Catalog {
        load(&[embedded_layer()]).unwrap().catalog
    }

    #[test]
    fn yazi_versions_in_both_formats() {
        let cat = load(&[embedded_layer()]).unwrap().catalog;
        let re = cat.tools["yazi"]
            .detect
            .as_ref()
            .unwrap()
            .version
            .as_deref();
        let new = "Yazi\n    Version: 26.9.1 (8dd895c 2026-09-01)\n    Debug  : false\n";
        assert_eq!(extract_version(new, re).as_deref(), Some("26.9.1"));
        let old = "Yazi 25.5.31 (VERGEN_IDEMPOTENT_OUTPUT 2025-05-31)";
        assert_eq!(extract_version(old, re).as_deref(), Some("25.5.31"));
    }

    #[test]
    fn version_extraction() {
        assert_eq!(
            extract_version("bat 0.24.0 (fc95468)", Some(r"bat (\S+)")).as_deref(),
            Some("0.24.0")
        );
        assert_eq!(
            extract_version("Docker version 27.3.1, build ce12230", None).as_deref(),
            Some("27.3.1")
        );
        assert_eq!(
            extract_version("v22.11.0\n", Some(r"v(\S+)")).as_deref(),
            Some("22.11.0")
        );
    }

    #[tokio::test]
    async fn labels_and_ownership() {
        let c = cat();
        let f = Facts::sample(Path::new("/home/user"));
        let r = FakeRunner::default();
        r.rule("bat --version", 0, "bat 0.24.0\n")
            .rule("command -v bat", 0, "/usr/bin/batcat\n")
            .rule(
                "dpkg-query -W -f='${Version}\\n' bat",
                0,
                "0.24.0-1build1\n",
            )
            .rule("curl --version", 0, "curl 8.5.0\n")
            .rule("command -v curl", 0, "/usr/bin/curl\n")
            .rule("herdr --version", 0, "herdr 0.3.1\n")
            .rule("command -v herdr", 0, "/home/user/.local/bin/herdr\n")
            .rule("yazi --version", 0, "Yazi 25.5.31\n")
            .rule("command -v yazi", 0, "/opt/yazi/yazi\n")
            .rule("codex --version", 0, "codex-cli 0.46.0\n")
            .rule(
                "command -v codex",
                0,
                "/home/user/.local/share/fnm/aliases/default/bin/codex\n",
            );
        let mut st = State {
            bundles: vec!["terminal".into(), "ai-agents".into()],
            ..Default::default()
        };
        st.mark_all_seen(&c);
        st.seen.remove("texlab");
        st.tools.insert(
            "codex".into(),
            ToolRecord {
                entry: None,
                method: Some("npm".into()),
                scope: Some(Scope::User),
                version: Some("0.46.0".into()),
                installed_at: Some("t".into()),
                last_result: LastResult::Ok,
                last_error: None,
                last_run: None,
            },
        );
        st.tools.insert(
            "fnm".into(),
            ToolRecord {
                entry: None,
                method: None,
                scope: None,
                version: None,
                installed_at: None,
                last_result: LastResult::Failed,
                last_error: Some("exit 1".into()),
                last_run: None,
            },
        );
        st.configs.insert(
            "codex-sandbox-network".into(),
            crate::state::ConfigRecord {
                applied: true,
                changed: None,
                applied_at: None,
                last_result: LastResult::Ok,
                last_error: None,
                last_run: None,
            },
        );
        let snap = snapshot(&c, &f, Some(&st), &r, true).await;
        let get = |id: &str| snap.get(id).unwrap().clone();

        let bat = get("bat");
        assert_eq!(
            (bat.label, bat.ownership, bat.via.as_deref()),
            (Label::Installed, Some(Ownership::Adoptable), Some("apt"))
        );
        assert_eq!(bat.version.as_deref(), Some("0.24.0"));
        // The whole package version, revision included: a new revision is an update.
        assert_eq!(bat.method_version.as_deref(), Some("0.24.0-1build1"));
        assert!(bat.package_versions);
        let mut s = snap.clone();
        s.apply_latest(&BTreeMap::from([(
            "bat".to_string(),
            crate::latest::Latest::Version("0.24.0-1build2".into()),
        )]));
        assert_eq!(s.get("bat").unwrap().label, Label::Outdated);
        s.apply_latest(&BTreeMap::from([(
            "bat".to_string(),
            crate::latest::Latest::Version("0.24.0-1build1".into()),
        )]));
        assert_eq!(s.get("bat").unwrap().label, Label::Installed);
        assert_eq!(get("herdr").ownership, Some(Ownership::Adoptable));
        assert_eq!(get("yazi").ownership, Some(Ownership::External));
        assert_eq!(get("codex").ownership, Some(Ownership::Managed));
        assert_eq!(get("codex").via.as_deref(), Some("npm"));
        assert_eq!(get("texlab").label, Label::New);
        assert_eq!(get("fnm").label, Label::Failed);
        assert_eq!(get("yazi-theme").label, Label::Missing);
        assert_eq!(get("codex-sandbox-network").label, Label::Drifted);
        assert_eq!(get("yay").label, Label::NotApplicable);
        assert_eq!(get("pipx").label, Label::Available);
        assert!(snap.to_install().contains(&"yazi-theme".to_string()));
        assert!(!snap.to_install().contains(&"bat".to_string()));
    }

    #[tokio::test]
    async fn a_managed_tool_keeps_off_raw_installers_that_did_not_install_it() {
        let c = cat();
        let f = Facts::sample(Path::new("/home/user"));
        let mut st = State::default();
        st.tools.insert(
            "fzf".into(),
            ToolRecord {
                // Installed by a `run` entry the catalog no longer has (or has rewritten).
                entry: Some("gone".into()),
                method: Some("run".into()),
                scope: Some(Scope::User),
                version: Some("0.60.0".into()),
                installed_at: Some("t".into()),
                last_result: LastResult::Ok,
                last_error: None,
                last_run: None,
            },
        );
        let at = |path: &str| {
            let r = FakeRunner::default();
            r.rule("fzf --version", 0, "0.60.0\n")
                .rule("command -v fzf", 0, &format!("{path}\n"));
            r
        };
        // Where ~/.fzf/install puts it: that installer, rewritten.
        let r = at("/home/user/.fzf/bin/fzf");
        let snap = snapshot(&c, &f, Some(&st), &r, false).await;
        let fzf = snap.get("fzf").unwrap();
        assert_eq!(fzf.route.as_ref().unwrap().via, "run");
        // Elsewhere: no installer of the catalog is the one that installed it.
        let r = at("/usr/bin/fzf");
        let snap = snapshot(&c, &f, Some(&st), &r, false).await;
        let fzf = snap.get("fzf").unwrap();
        assert_eq!(fzf.ownership, Some(Ownership::Managed));
        assert_eq!(fzf.route, None);
        let why = fzf.update_target(true).unwrap_err();
        assert!(why.contains("install --force fzf"), "{why}");
    }

    #[tokio::test]
    async fn routes_follow_where_tools_live() {
        let c = cat();
        let f = Facts::sample(Path::new("/home/user"));
        let r = FakeRunner::default();
        r.rule("yazi --version", 0, "Yazi 25.5.31\n")
            .rule("command -v yazi", 0, "/home/user/.cargo/bin/yazi\n")
            .rule("curl --version", 0, "curl 8.5.0\n")
            .rule("command -v curl", 0, "/usr/bin/curl\n")
            .rule("herdr --version", 0, "herdr 0.3.1\n")
            .rule("command -v herdr", 0, "/home/user/.local/bin/herdr\n")
            .rule("bat --version", 0, "bat 0.24.0\n")
            .rule("command -v bat", 0, "/home/user/.local/bin/bat\n")
            .rule("codex --version", 0, "codex-cli 0.46.0\n")
            .rule(
                "command -v codex",
                0,
                "/home/user/.local/share/fnm/aliases/default/bin/codex\n",
            )
            .rule(
                "npm ls -g --depth=0",
                0,
                "/x/lib\n├── @openai/codex-sdk@9.9.9\n├── corepack@0.34.2\n└── @openai/codex@0.47.0\n",
            )
            .rule("node --version", 0, "v24.11.1\n")
            .rule(
                "command -v node",
                0,
                "/home/user/.nvm/versions/node/v24.11.1/bin/node\n",
            );
        let mut st = State::default();
        st.tools.insert(
            "codex".into(),
            ToolRecord {
                entry: None,
                method: Some("npm".into()),
                scope: Some(Scope::User),
                version: Some("0.46.0".into()),
                installed_at: Some("t".into()),
                last_result: LastResult::Ok,
                last_error: None,
                last_run: None,
            },
        );
        let mut snap = snapshot(&c, &f, Some(&st), &r, true).await;
        let get = |s: &Snapshot, id: &str| s.get(id).unwrap().clone();
        // Built from source into ~/.cargo/bin: the github-release entry installs elsewhere and the
        // cargo entry's `installed` query did not match, so envira leaves it alone.
        assert_eq!(get(&snap, "yazi").ownership, Some(Ownership::External));
        assert_eq!(get(&snap, "yazi").route, None);
        // External tools show where they live, not the route a new install would take.
        assert_eq!(get(&snap, "yazi").via, None);
        assert_eq!(get(&snap, "yazi").scope, Some(Scope::User));
        assert_eq!(get(&snap, "curl").ownership, Some(Ownership::External));
        assert_eq!(
            (get(&snap, "curl").via, get(&snap, "curl").scope),
            (None, Some(Scope::System))
        );
        // Vendor script: the installer decides the location, so it updates in place.
        let herdr = get(&snap, "herdr").route.unwrap();
        assert_eq!((herdr.via.as_str(), herdr.scope), ("script", Scope::User));
        // A user-dir binary on a sudo machine is updated in user scope, not via apt.
        let bat = get(&snap, "bat").route.unwrap();
        assert_eq!(
            (bat.via.as_str(), bat.scope),
            ("github-release", Scope::User)
        );
        // node from nvm: the fnm-based entry needs fnm, which is absent.
        assert_eq!(get(&snap, "nodejs").ownership, Some(Ownership::External));
        let codex = get(&snap, "codex").route.unwrap();
        assert_eq!((codex.via.as_str(), codex.scope), ("npm", Scope::User));
        // Managed tools still ask their own method for the version it installed.
        assert_eq!(
            get(&snap, "codex").method_version.as_deref(),
            Some("0.47.0")
        );

        let answers = BTreeMap::from([
            ("codex".to_string(), Latest::Version("0.50.0".into())),
            ("yazi".to_string(), Latest::Version("26.1.1".into())),
            ("bat".to_string(), Latest::Version("0.24.0".into())),
            ("herdr".to_string(), Latest::Error("HTTP 500".into())),
        ]);
        snap.apply_latest(&answers);
        assert_eq!(get(&snap, "codex").label, Label::Outdated);
        assert_eq!(
            get(&snap, "yazi").label,
            Label::Installed,
            "external stays installed"
        );
        assert_eq!(get(&snap, "yazi").latest.as_deref(), Some("26.1.1"));
        assert_eq!(get(&snap, "bat").label, Label::Installed);
        assert_eq!(
            get(&snap, "herdr").latest_error.as_deref(),
            Some("HTTP 500")
        );
        assert_eq!(snap.outdated(), vec!["codex"]);
    }

    #[tokio::test]
    async fn a_private_system_config_is_checked_as_root_only_without_a_prompt() {
        let c = cat();
        let r = FakeRunner::default();
        // The line is in place, in a file only root can read.
        r.root_only
            .lock()
            .unwrap()
            .push("fs line --check /etc/sysctl.conf".into());
        r.rule("/proc/sys/fs/inotify", 0, "");
        let mut f = Facts::sample(Path::new("/home/user"));
        f.privilege = Privilege::Sudo {
            passwordless: false,
        };
        assert!(!probe_config(&c, &f, "inotify-watches", &r, true, f.root_without_asking()).await);
        // Not tried: `sudo -n` would fail and land in the auth log.
        assert!(r.root_captures.lock().unwrap().is_empty());
        for p in [Privilege::Root, Privilege::Sudo { passwordless: true }] {
            f.privilege = p;
            assert!(
                probe_config(&c, &f, "inotify-watches", &r, true, f.root_without_asking()).await
            );
        }
        assert_eq!(r.root_captures.lock().unwrap().len(), 2);
        // A user config never asks for root.
        r.root_captures.lock().unwrap().clear();
        r.root_only.lock().unwrap().push("codex".into());
        assert!(!probe_config(&c, &f, "codex-sandbox-network", &r, true, true).await);
        assert!(r.root_captures.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn any_scope_config_is_probed_in_the_planned_scope() {
        let mut c = cat();
        c.configs.insert(
            "any-cfg".into(),
            crate::catalog::Config {
                scope: Some(crate::catalog::ScopeSpec::Any),
                check: Some("test -f {bin_dir}/any-cfg.flag".into()),
                apply: Some("{sudo} touch {bin_dir}/any-cfg.flag".into()),
                ..Default::default()
            },
        );
        let mut f = Facts::sample(Path::new("/home/user"));
        f.privilege = Privilege::Root;

        // Present only in the system dir: system snapshot sees it applied, user snapshot does not.
        let r = FakeRunner::default();
        r.rule("test -f /usr/local/bin/any-cfg.flag", 0, "");
        let sys = snapshot(&c, &f, None, &r, true).await;
        let user = snapshot(&c, &f, None, &r, false).await;
        let sys_item = sys.get("any-cfg").unwrap();
        let user_item = user.get("any-cfg").unwrap();
        assert_eq!(
            (sys_item.present, sys_item.scope),
            (true, Some(Scope::System))
        );
        assert_eq!(sys_item.label, Label::Applied);
        assert_eq!(
            (user_item.present, user_item.scope),
            (false, Some(Scope::User))
        );
        assert_eq!(user_item.label, Label::Available);

        // Private system file: checked as root when resolved to system, never when resolved to user.
        let r = FakeRunner::default();
        r.root_only
            .lock()
            .unwrap()
            .push("test -f /usr/local/bin/any-cfg.flag".into());
        assert!(!probe_config(&c, &f, "any-cfg", &r, false, f.root_without_asking()).await);
        assert!(r.root_captures.lock().unwrap().is_empty());
        assert!(probe_config(&c, &f, "any-cfg", &r, true, f.root_without_asking()).await);
        assert_eq!(r.root_captures.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn first_run_has_nothing_new_or_desired() {
        let c = cat();
        let f = Facts::sample(Path::new("/home/user"));
        let snap = snapshot(&c, &f, None, &FakeRunner::default(), true).await;
        assert!(snap.first_run);
        assert_eq!(snap.get("herdr").unwrap().label, Label::Available);
        assert!(snap.to_install().is_empty());
    }

    #[tokio::test]
    async fn missing_items_show_the_scope_they_would_install_in() {
        let c = cat();
        let f = Facts::sample(Path::new("/home/user"));
        let r = FakeRunner::default();
        let sys = snapshot(&c, &f, None, &r, true).await;
        let user = snapshot(&c, &f, None, &r, false).await;
        let lazygit = |s: &Snapshot| {
            let i = s.get("lazygit").unwrap();
            (i.via.clone(), i.scope)
        };
        assert_eq!(
            lazygit(&sys),
            (Some("github-release".into()), Some(Scope::System))
        );
        assert_eq!(
            lazygit(&user),
            (Some("github-release".into()), Some(Scope::User))
        );
    }

    #[test]
    fn path_has_catalog_dirs_first() {
        let c = cat();
        let f = Facts::sample(Path::new("/home/user"));
        let p = effective_path(&c, &f);
        assert!(
            p.starts_with("/home/user/.local/bin:/home/user/.cargo/bin:"),
            "{p}"
        );
        assert!(p.contains("/home/user/.local/share/fnm/aliases/default/bin"));
        assert_eq!(p.matches("/home/user/.cargo/bin:").count(), 1);
    }

    #[test]
    fn managed_dirs_includes_intel_homebrew_only_on_macos() {
        let c = cat();
        let linux = Facts::sample(Path::new("/home/user"));
        let linux_dirs = managed_dirs(&c, &linux);
        assert!(!linux_dirs.contains(&"/usr/local/bin"), "{linux_dirs:?}");
        assert!(!linux_dirs.contains(&"/usr/local/sbin"), "{linux_dirs:?}");

        let mut mac = Facts::sample(Path::new("/Users/user"));
        mac.os = "macos".into();
        mac.distro_id = "macos".into();
        mac.families = vec!["macos".into()];
        mac.arch = "x86_64".into();
        let mac_dirs = managed_dirs(&c, &mac);
        let opt_bin = mac_dirs.iter().position(|d| *d == "/opt/homebrew/bin");
        let usr_bin = mac_dirs.iter().position(|d| *d == "/usr/local/bin");
        let usr_sbin = mac_dirs.iter().position(|d| *d == "/usr/local/sbin");
        assert!(opt_bin < usr_bin && usr_bin < usr_sbin, "{mac_dirs:?}");
    }

    #[tokio::test]
    async fn unknown_installed_version_is_not_reported_as_up_to_date() {
        let c = cat();
        let f = Facts::sample(Path::new("/home/user")).without_sudo();
        let r = FakeRunner::default();
        // OpenChamber detects via `command -v openchamber` and prints no version.
        r.rule(
            "command -v openchamber",
            0,
            "/home/user/.local/bin/openchamber\n",
        );
        let mut st = State::default();
        st.tools.insert(
            "openchamber".into(),
            ToolRecord {
                entry: None,
                method: Some("run".into()),
                scope: Some(Scope::User),
                version: None,
                installed_at: Some("2026-12-01T12:00:00Z".into()),
                last_result: LastResult::Ok,
                last_error: None,
                last_run: None,
            },
        );
        let mut snap = snapshot(&c, &f, Some(&st), &r, false).await;
        snap.apply_latest(&BTreeMap::from([(
            "openchamber".to_string(),
            Latest::Version("2.0.0".into()),
        )]));
        let oc = snap.get("openchamber").unwrap();
        assert_eq!(oc.version, None);
        assert_eq!(oc.method_version, None);
        assert_eq!(oc.latest.as_deref(), Some("2.0.0"));
        // Automatic update skips it (not known to be outdated).
        assert!(!snap.outdated().contains(&"openchamber".to_string()));
        let auto_err = oc.update_target(false).unwrap_err();
        assert!(
            !auto_err.contains("up to date"),
            "must not claim up to date: {auto_err}"
        );
        // Explicit `update openchamber` runs the update.
        let target = oc
            .update_target(true)
            .expect("explicit update should run when installed version is unknown");
        assert_eq!(target.id, "openchamber");
        assert_eq!(target.expect.as_deref(), Some("2.0.0"));
        assert!(
            !target.reason.contains("up to date"),
            "unexpected reason: {}",
            target.reason
        );
    }
}
