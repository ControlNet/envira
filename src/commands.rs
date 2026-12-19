//! Headless commands.

use std::collections::BTreeSet;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::app::{self, Session};
use crate::catalog::{self, Catalog, validate};
use crate::cli::{CatalogCmd, FsCmd, Global, RunOpts};
use crate::exec::{self, Control, Event, Outcome};
use crate::fs;
use crate::latest::Fetch;
use crate::plan::Route;
use crate::plan::{Plan, as_script};
use crate::shellenv;
use crate::state::{self, Paths, RunRecord, State};
use crate::status::{ItemStatus, Label, Ownership, Snapshot};

pub fn fmt_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 60 {
        format!("{}:{:02}", s / 60, s % 60)
    } else {
        format!("{:.1}s", d.as_secs_f64())
    }
}

// ------------------------------------------------------------------------------------------------
// status / doctor / log
// ------------------------------------------------------------------------------------------------

pub async fn status(sess: &Session, json: bool, latest: bool, refresh: bool) -> Result<i32> {
    status_with(sess, json, latest, refresh, crate::json::print).await
}

async fn status_with(
    sess: &Session,
    json: bool,
    latest: bool,
    refresh: bool,
    write_json: impl FnOnce(&[ItemStatus]) -> Result<()>,
) -> Result<i32> {
    let state = sess.state()?;
    let mut snap = sess.snapshot(state.as_ref()).await;
    let fetch = match (latest, refresh) {
        (_, true) => Fetch::Force,
        (true, false) => Fetch::IfStale,
        _ => Fetch::CacheOnly,
    };
    sess.apply_latest(&mut snap, fetch).await;
    if json {
        write_json(&snap.items)?;
        return Ok(0);
    }
    println!(
        "envira {} · {} · {}",
        env!("CARGO_PKG_VERSION"),
        sess.facts.hostname,
        sess.facts.summary()
    );
    println!("catalog: {}", sess.loaded.layers.join(" + "));
    match &state {
        None => println!("state: first run on this machine (no bundles selected yet)"),
        Some(s) if s.bundles.is_empty() => println!("bundles: none selected"),
        Some(s) => println!("bundles: {}", s.bundles.join(", ")),
    }
    println!();
    print_items(&snap);
    println!();
    println!("{}", summary_line(&snap));
    Ok(0)
}

fn print_items(snap: &Snapshot) {
    let mut last_cat = "";
    for i in &snap.items {
        if i.category != last_cat {
            println!("{}", i.category);
            last_cat = &i.category;
        }
        let detail = match i.label {
            Label::Installed => i.ownership.map(|o| o.as_str()).unwrap_or("").to_string(),
            Label::Outdated => format!(
                "{} · latest {}",
                i.ownership.map(|o| o.as_str()).unwrap_or(""),
                i.latest.as_deref().unwrap_or("?")
            ),
            Label::NotApplicable => i.reason.clone().unwrap_or_default(),
            Label::Failed => i.last_error.clone().unwrap_or_default(),
            _ => String::new(),
        };
        // Missing items show the route an install would take, behind an arrow.
        let planned = !i.present && i.label != Label::NotApplicable;
        let via = match (&i.via, planned) {
            (Some(v), true) => format!("→ {v}"),
            (Some(v), false) => v.clone(),
            (None, _) => "—".into(),
        };
        let scope = match i.scope {
            Some(s) if i.label != Label::NotApplicable => s.to_string(),
            _ => String::new(),
        };
        let line = format!(
            "  {} {:<24} {:<12} {:<10} {:<17} {:<7}{}",
            i.label.glyph(),
            i.id,
            match (i.kind, i.method_version.as_ref().or(i.version.as_ref())) {
                (crate::plan::Kind::Config, _) => "",
                (_, Some(v)) => v.as_str(),
                (_, None) if i.present => "?",
                _ => "—",
            },
            i.label.text(),
            via,
            scope,
            detail
        );
        println!("{}", line.trim_end());
    }
}

pub fn summary_line(snap: &Snapshot) -> String {
    let present = snap.count(|i| i.present);
    let applicable = snap.count(|i| i.label != Label::NotApplicable || i.present);
    let missing = snap.count(|i| i.label == Label::Missing);
    let new = snap.count(|i| i.label == Label::New);
    let failed = snap.count(|i| matches!(i.label, Label::Failed | Label::Drifted));
    let outdated = snap.count(|i| i.label == Label::Outdated);
    format!(
        "{present}/{applicable} present · {outdated} outdated · {missing} wanted · {new} new · {failed} failed or drifted"
    )
}

/// What `doctor` reports.
#[derive(Serialize)]
struct Doctor<'a> {
    envira: &'static str,
    /// How this envira was installed, and the latest release known.
    install: Option<SelfInstall>,
    facts: &'a crate::facts::Facts,
    disk_free: Vec<DiskFree>,
    state_dir: String,
    config_dir: String,
    catalog_layers: &'a [String],
    catalog_warnings: &'a [String],
    /// PATH used for detection and installs.
    path: Vec<PathDir>,
    shell_integration: Vec<RcFile>,
    /// rc lines that duplicate the managed environment.
    rc_duplicates: Vec<String>,
    /// Fixes applied by `--fix` (absent without `--fix`).
    #[serde(skip_serializing_if = "Option::is_none")]
    fixes: Option<Vec<FixResult>>,
}

#[derive(Serialize)]
struct SelfInstall {
    channel: &'static str,
    exe: String,
    latest: Option<String>,
}

#[derive(Serialize)]
struct DiskFree {
    dir: String,
    free_bytes: u64,
}

#[derive(Serialize)]
struct PathDir {
    dir: String,
    exists: bool,
}

#[derive(Serialize)]
struct RcFile {
    shell: &'static str,
    rc: String,
    /// Has envira's block.
    ok: bool,
}

pub async fn doctor(sess: &Session, json: bool, fix: bool, yes: bool) -> Result<i32> {
    let (d, code) = doctor_run(sess, json, fix, yes, std::io::stdin().is_terminal()).await?;
    if json {
        crate::json::print(&d)?;
    }
    Ok(code)
}

async fn doctor_run<'a>(
    sess: &'a Session,
    json: bool,
    fix: bool,
    yes: bool,
    interactive: bool,
) -> Result<(Doctor<'a>, i32)> {
    let f = &sess.facts;
    let (paths, facts) = (sess.paths.clone(), sess.facts.clone());
    let install = tokio::task::spawn_blocking(move || {
        let (exe, channel) = crate::selfupdate::this_install(&facts).ok()?;
        // Asks the network only where notices would (not in CI, not when opted out, not for a
        // source build); a cached answer is still shown.
        let fetch = if !cfg!(test)
            && crate::selfupdate::check_enabled()
            && channel != crate::selfupdate::Channel::Source
        {
            crate::latest::Fetch::IfStale
        } else {
            crate::latest::Fetch::CacheOnly
        };
        let latest =
            crate::selfupdate::latest(&paths, &facts, fetch, crate::selfupdate::NOTICE_TIMEOUT);
        Some(SelfInstall {
            channel: channel.label(),
            exe: exe.display().to_string(),
            latest,
        })
    })
    .await
    .ok()
    .flatten();
    let disk_free = [f.home.clone(), std::env::temp_dir(), "/usr/local".into()]
        .into_iter()
        .filter_map(|dir| {
            crate::plan::disk_free(&dir).map(|(_, free_bytes)| DiskFree {
                dir: dir.display().to_string(),
                free_bytes,
            })
        })
        .collect();
    let path = crate::status::effective_path(&sess.catalog, f)
        .split(':')
        .map(|d| PathDir {
            dir: d.to_string(),
            exists: std::path::Path::new(d).is_dir(),
        })
        .collect();
    let shell_integration = shellenv::rc_files(f)
        .into_iter()
        .map(|(shell, rc)| {
            let block = shellenv::rc_block(shell, &sess.paths, f);
            let b = fs::Backups::new(sess.paths.state_dir.join("backups"));
            let ok = fs::block(&b, &rc, "envira", "#", Some(&block), true).unwrap_or(false);
            RcFile {
                shell,
                rc: rc.display().to_string(),
                ok,
            }
        })
        .collect();
    let mut d = Doctor {
        envira: env!("CARGO_PKG_VERSION"),
        install,
        facts: f,
        disk_free,
        state_dir: sess.paths.state_dir.display().to_string(),
        config_dir: sess.paths.config_dir.display().to_string(),
        catalog_layers: &sess.loaded.layers,
        catalog_warnings: &sess.loaded.warnings,
        path,
        shell_integration,
        rc_duplicates: vec![],
        fixes: None,
    };
    // The text shows the machine before probing the tools, which can take a while.
    if !json {
        print_doctor(&d);
    }
    // A state that cannot be read fails doctor after the report, as it did before.
    let state = sess.state()?;
    let snap = sess.snapshot(state.as_ref()).await;
    d.rc_duplicates = shellenv::rc_duplicates(&sess.catalog, f, &snap.present());
    if !json && !d.rc_duplicates.is_empty() {
        println!(
            "rc lines that overlap the managed environment (safe to remove if `envira env` covers them):"
        );
        for l in &d.rc_duplicates {
            println!("  {l}");
        }
    }
    if !fix {
        return Ok((d, 0));
    }
    let planned = plan_fixes(sess, &d.shell_integration, &snap);
    if planned.is_empty() {
        d.fixes = Some(vec![]);
        if !json {
            println!();
            println!("Nothing to fix.");
        }
        return Ok((d, 0));
    }
    if !json {
        println!();
        println!("Fixes:");
        for f in &planned {
            println!("  · {}", f.summary);
        }
    }
    if !yes && !confirm_with("Apply them? [y/N]", json, interactive)? {
        return Ok((d, 1));
    }
    let results = apply_fixes(sess, planned).await;
    let ok = results.iter().all(|r| r.ok);
    d.fixes = Some(results);
    if !json {
        print_fix_results(d.fixes.as_deref().unwrap_or(&[]), &sess.facts.home);
    }
    Ok((d, if ok { 0 } else { 1 }))
}

fn print_doctor(d: &Doctor) {
    let f = d.facts;
    println!("envira {}", d.envira);
    if let Some(i) = &d.install {
        let newer = i
            .latest
            .as_ref()
            .filter(|v| crate::version::is_newer(v, d.envira))
            .map(|v| format!(" · {v} is out: envira self-update"))
            .unwrap_or_default();
        println!("install    {} · {}{newer}", i.channel, i.exe);
    }
    println!(
        "distro     {} (families: {})",
        f.distro_name,
        f.families.join(", ")
    );
    println!("arch       {}", f.arch);
    println!("privilege  {:?}", f.privilege);
    println!("gpu        {}", if f.gpu { "nvidia" } else { "none" });
    println!("container  {}   wsl {}", f.container, f.wsl);
    println!("shells     {}", f.shells.join(", "));
    println!("user       {} · {}", f.user, f.home.display());
    if let Some(u) = &f.drop_to {
        println!("           running as root for {u}: user-scope steps run as {u}");
    }
    let disks: Vec<String> = d
        .disk_free
        .iter()
        .map(|x| format!("{} {}", x.dir, crate::plan::fmt_bytes(x.free_bytes)))
        .collect();
    println!("free disk  {}", disks.join(" · "));
    println!("state      {}", d.state_dir);
    println!("config     {}", d.config_dir);
    println!("catalog    {}", d.catalog_layers.join(" + "));
    for w in d.catalog_warnings {
        println!("  warning: {w}");
    }
    println!("PATH used for detection and installs:");
    for p in &d.path {
        println!("  {} {}", if p.exists { "✓" } else { "·" }, p.dir);
    }
    println!("shell integration:");
    for r in &d.shell_integration {
        println!("  {} {}", if r.ok { "✓" } else { "✗" }, r.rc);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FixKind {
    ShellEnv,
    Adopt,
}

impl FixKind {
    fn as_str(self) -> &'static str {
        match self {
            FixKind::ShellEnv => "shell_env",
            FixKind::Adopt => "adopt",
        }
    }
}

struct PlannedFix {
    kind: FixKind,
    summary: String,
}

/// Outcome of one fix applied by `doctor --fix`.
#[derive(Debug, Serialize)]
struct FixResult {
    kind: &'static str,
    summary: String,
    ok: bool,
    changed: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn short_path(path: &str, home: &std::path::Path) -> String {
    let prefix = format!("{}/", home.display());
    match path.strip_prefix(&prefix) {
        Some(rest) => format!("~/{rest}"),
        None => path.to_string(),
    }
}

fn plan_fixes(sess: &Session, shell_integration: &[RcFile], snap: &Snapshot) -> Vec<PlannedFix> {
    let mut fixes = Vec::new();
    let missing_rcs: Vec<String> = shell_integration
        .iter()
        .filter(|r| !r.ok)
        .map(|r| short_path(&r.rc, &sess.facts.home))
        .collect();
    let missing_env = shellenv::missing_files(&sess.paths);
    if !missing_rcs.is_empty() || !missing_env.is_empty() {
        let summary = match (missing_rcs.is_empty(), missing_env.is_empty()) {
            (false, true) => format!(
                "write envira's block into {} (envira env)",
                missing_rcs.join(", ")
            ),
            (true, false) => format!(
                "generate managed shell env files in {} (envira env)",
                short_path(
                    &sess.paths.config_dir.display().to_string(),
                    &sess.facts.home
                )
            ),
            (false, false) => format!(
                "write envira's block into {} and generate managed shell env files (envira env)",
                missing_rcs.join(", ")
            ),
            (true, true) => unreachable!(),
        };
        fixes.push(PlannedFix {
            kind: FixKind::ShellEnv,
            summary,
        });
    }
    let adoptable: Vec<&str> = snap
        .items
        .iter()
        .filter(|i| i.ownership == Some(Ownership::Adoptable))
        .map(|i| i.id.as_str())
        .collect();
    if !adoptable.is_empty() {
        let noun = if adoptable.len() == 1 {
            "tool"
        } else {
            "tools"
        };
        fixes.push(PlannedFix {
            kind: FixKind::Adopt,
            summary: format!(
                "record {} {noun} installed outside envira as managed: {} (envira adopt)",
                adoptable.len(),
                adoptable.join(", ")
            ),
        });
    }
    fixes
}

async fn apply_fixes(sess: &Session, planned: Vec<PlannedFix>) -> Vec<FixResult> {
    let mut results = Vec::with_capacity(planned.len());
    for fix in planned {
        let res = match fix.kind {
            FixKind::ShellEnv => {
                let ctx = sess.exec_ctx("doctor".into(), true);
                exec::regenerate_shell_env(&ctx).await
            }
            FixKind::Adopt => adopt_apply(sess, &[], false)
                .await
                .map(|r| r.adopted.into_iter().map(|t| t.id).collect())
                .map_err(|e| format!("{e:#}")),
        };
        let (ok, changed, error) = match res {
            Ok(changed) => (true, changed, None),
            Err(e) => (false, vec![], Some(e)),
        };
        results.push(FixResult {
            kind: fix.kind.as_str(),
            summary: fix.summary,
            ok,
            changed,
            error,
        });
    }
    results
}

fn print_fix_results(results: &[FixResult], home: &std::path::Path) {
    for r in results {
        if !r.ok {
            println!(
                "  ✗ {}: {}",
                r.summary,
                r.error.as_deref().unwrap_or("failed")
            );
            continue;
        }
        match r.kind {
            "shell_env" if r.changed.is_empty() => {
                println!("  ✓ shell integration: already up to date");
            }
            "shell_env" => {
                let files: Vec<String> = r.changed.iter().map(|p| short_path(p, home)).collect();
                let noun = if files.len() == 1 { "file" } else { "files" };
                println!(
                    "  ✓ shell integration updated ({} {noun}): {}",
                    files.len(),
                    files.join(", ")
                );
            }
            "adopt" if r.changed.is_empty() => {
                println!("  ✓ adopt: nothing to adopt");
            }
            "adopt" => {
                let noun = if r.changed.len() == 1 {
                    "tool"
                } else {
                    "tools"
                };
                println!(
                    "  ✓ adopted {} {noun}: {}",
                    r.changed.len(),
                    r.changed.join(", ")
                );
            }
            _ => println!("  ✓ {}", r.summary),
        }
    }
    if results
        .iter()
        .any(|r| r.kind == "shell_env" && r.ok && !r.changed.is_empty())
    {
        println!("Open a new shell (or `exec $SHELL`) to pick up the shell changes.");
    }
}

/// A command `explain` ran, with its exit code and its output (secrets redacted).
#[derive(Serialize)]
struct ProbeOut {
    cmd: String,
    exit: i32,
    output: String,
}

impl ProbeOut {
    fn new(cmd: &str, p: &crate::runner::Probe) -> ProbeOut {
        let secrets = exec::secrets();
        ProbeOut {
            cmd: cmd.to_string(),
            exit: p.code,
            // `split`, not `lines`: a trailing empty line stays, as the text output shows it.
            output: p
                .output
                .split('\n')
                .map(|l| exec::redact(l, secrets))
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    /// The exit code and the first lines of the output, indented.
    fn print(&self) {
        println!("  $ {}", self.cmd);
        println!("    exit {}", self.exit);
        let lines: Vec<&str> = self.output.lines().collect();
        for l in lines.iter().take(6) {
            println!("    │ {l}");
        }
        if lines.len() > 6 {
            println!("    │ … {} more lines", lines.len() - 6);
        }
    }
}

/// One step of a config: its check (none when the step has none), run again as root when it
/// failed on a system file only root can read.
#[derive(Serialize)]
struct ConfigCheck {
    label: String,
    check: Option<ProbeOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    as_root: Option<ProbeOut>,
}

#[derive(Serialize)]
struct LastRun {
    result: state::LastResult,
    run: Option<String>,
    error: Option<String>,
}

/// What `explain` reports.
#[derive(Serialize)]
struct Explain<'a> {
    item: &'a ItemStatus,
    desc: Option<String>,
    /// Tools: the detect command.
    #[serde(skip_serializing_if = "Option::is_none")]
    detect: Option<ProbeOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version_regex: Option<String>,
    /// Configs: the checks of its steps, which must all pass.
    #[serde(skip_serializing_if = "Option::is_none")]
    checks: Option<Vec<ConfigCheck>>,
    /// Configs: why its steps could not be expanded.
    #[serde(skip_serializing_if = "Option::is_none")]
    checks_error: Option<String>,
    last_run: Option<LastRun>,
    /// What installing (or applying) it would run.
    plan: serde_json::Value,
}

pub async fn explain(sess: &Session, id: &str, json: bool) -> Result<i32> {
    let cat = &sess.catalog;
    let f = &sess.facts;
    let state = sess.state()?;
    let snap = sess.snapshot(state.as_ref()).await;
    let Some(item) = snap.get(id) else {
        return Err(crate::json::coded(
            "unknown_item",
            format!("unknown item {id:?} (see `envira status`)"),
        ));
    };
    let desc = cat
        .tools
        .get(id)
        .and_then(|t| t.desc.clone())
        .or_else(|| cat.configs.get(id).and_then(|c| c.desc.clone()));
    let timeout = Duration::from_secs(15);
    let (mut detect, mut version_regex, mut checks, mut checks_error) = (None, None, None, None);
    match item.kind {
        crate::plan::Kind::Tool => {
            let cmd = crate::plan::detect_cmd(cat, f, id);
            detect = Some(ProbeOut::new(
                &cmd,
                &sess.runner.capture(&cmd, timeout).await,
            ));
            version_regex = cat.tools[id]
                .detect
                .as_ref()
                .and_then(|d| d.version.clone());
        }
        crate::plan::Kind::Config => {
            let scope = if cat.configs[id].scope == Some(crate::catalog::ScopeSpec::System) {
                state::Scope::System
            } else {
                state::Scope::User
            };
            match crate::plan::config_steps(cat, f, id, scope) {
                Ok(steps) => {
                    let mut out = Vec::new();
                    for s in steps {
                        let Some(c) = &s.check else {
                            out.push(ConfigCheck {
                                label: s.label,
                                check: None,
                                as_root: None,
                            });
                            continue;
                        };
                        let p = sess.runner.capture(c, timeout).await;
                        // As status does: a system file only root can read.
                        let as_root = if !p.ok()
                            && scope == state::Scope::System
                            && f.root_without_asking()
                        {
                            Some(ProbeOut::new(
                                c,
                                &sess.runner.capture_as(c, timeout, true).await,
                            ))
                        } else {
                            None
                        };
                        out.push(ConfigCheck {
                            label: s.label,
                            check: Some(ProbeOut::new(c, &p)),
                            as_root,
                        });
                    }
                    checks = Some(out);
                }
                Err(e) => checks_error = Some(e.to_string()),
            }
        }
    }
    let last_run = state.as_ref().and_then(|s| {
        s.tools
            .get(id)
            .map(|r| (r.last_result, r.last_error.clone(), r.last_run.clone()))
            .or_else(|| {
                s.configs
                    .get(id)
                    .map(|r| (r.last_result, r.last_error.clone(), r.last_run.clone()))
            })
            .map(|(result, error, run)| LastRun { result, run, error })
    });
    let plan = sess.plan(&snap.present(), &[id.to_string()], true);
    let e = Explain {
        item,
        desc,
        detect,
        version_regex,
        checks,
        checks_error,
        last_run,
        plan: if json {
            crate::json::plan(&plan, f)
        } else {
            serde_json::Value::Null
        },
    };
    if json {
        crate::json::print(&e)?;
        return Ok(0);
    }
    println!(
        "{id} · {} · {} · {}",
        match item.kind {
            crate::plan::Kind::Tool => "tool",
            crate::plan::Kind::Config => "config",
        },
        item.category,
        item.label.text()
    );
    if let Some(d) = &e.desc {
        println!("  {d}");
    }
    if let Some(r) = &item.reason {
        println!("  not applicable here: {r}");
    }
    if let Some(p) = &e.detect {
        println!("detect:");
        p.print();
        if let Some(re) = &e.version_regex {
            println!("  version regex {re}");
        }
        println!(
            "  version {} · path {}",
            item.version.as_deref().unwrap_or("—"),
            item.path.as_deref().unwrap_or("—")
        );
        if let Some(o) = item.ownership {
            let via = item
                .via
                .as_deref()
                .map(|v| format!(" via {v}"))
                .unwrap_or_default();
            let scope = item.scope.map(|s| format!(" ({s})")).unwrap_or_default();
            println!("  {}{via}{scope}", o.as_str());
        }
    }
    if item.kind == crate::plan::Kind::Config {
        println!("checks (all must pass):");
    }
    for c in e.checks.iter().flatten() {
        match &c.check {
            None => println!("  · {} (no check)", c.label),
            Some(p) => p.print(),
        }
        if let Some(p) = &c.as_root {
            println!("    again as root:");
            p.print();
        }
    }
    if let Some(err) = &e.checks_error {
        println!("  cannot expand: {err}");
    }
    if let Some(r) = &e.last_run {
        println!(
            "last run: {:?}{}{}",
            r.result,
            r.run
                .as_ref()
                .map(|r| format!(" in {r}"))
                .unwrap_or_default(),
            r.error
                .as_ref()
                .map(|e| format!(" · {e}"))
                .unwrap_or_default()
        );
        if r.result == state::LastResult::Failed {
            println!("  `envira log {id}` shows its log");
        }
    }
    let verb = match (item.kind, item.present) {
        (crate::plan::Kind::Config, true) => "re-applying",
        (crate::plan::Kind::Config, false) => "applying",
        (_, true) => "reinstalling",
        (_, false) => "installing",
    };
    println!("{verb} would run:");
    print_plan(&plan, sess);
    Ok(0)
}

/// One line per kept run, newest first.
pub fn log_list(sess: &Session, json: bool) -> Result<i32> {
    let runs = state::list_runs(&sess.paths);
    let active = state::active_run(&sess.paths);
    let active = active.as_deref();
    if json {
        let list: Vec<serde_json::Value> = runs
            .iter()
            .map(|id| match RunRecord::load(&sess.paths, id) {
                Ok(rec) => run_json(&rec, active == Some(id.as_str())),
                Err(e) => {
                    serde_json::json!({"id": id, "status": "unreadable", "error": format!("{e:#}")})
                }
            })
            .collect();
        crate::json::print(&list)?;
        return Ok(0);
    }
    if runs.is_empty() {
        println!("No runs yet.");
        return Ok(0);
    }
    for id in &runs {
        let Ok(rec) = RunRecord::load(&sess.paths, id) else {
            println!("{id}  (no readable run.toml)");
            continue;
        };
        let how = match &rec.finished {
            Some(_) => "finished",
            None if active == Some(id.as_str()) => "running",
            None => "interrupted",
        };
        let ok = rec.units.iter().filter(|u| u.outcome == "ok").count();
        let left = rec.unfinished().len();
        println!(
            "{id:<18}  {:<14} {:<11} {ok:>3} ok  {left:>3} unfinished  of {}",
            rec.command,
            how,
            rec.units.len()
        );
    }
    println!("`envira log --run <id>` shows one run; `envira log <item>` the last log of an item.");
    Ok(0)
}

/// A run record as JSON, with `status`: `finished`, `running` (`running`: its run holds the
/// lock) or `interrupted`.
fn run_json(rec: &RunRecord, running: bool) -> serde_json::Value {
    let mut v = serde_json::to_value(rec).unwrap_or_default();
    v["status"] = match (&rec.finished, running) {
        (Some(_), _) => "finished",
        (None, true) => "running",
        (None, false) => "interrupted",
    }
    .into();
    v
}

pub fn log(sess: &Session, item: Option<&str>, run: Option<&str>, json: bool) -> Result<i32> {
    let run_id = match run {
        Some(r) => r.to_string(),
        None => sess
            .state()?
            .and_then(|s| s.last_run)
            .ok_or_else(|| crate::json::coded("no_runs", "no runs yet"))?,
    };
    let dir = sess.paths.run_dir(&run_id);
    if let Some(item) = item {
        let f = dir.join(format!("{item}.log"));
        let mut file =
            std::fs::File::open(&f).with_context(|| format!("reading {}", f.display()))?;
        // Streamed: a build log can be large.
        match std::io::copy(&mut file, &mut std::io::stdout().lock()) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
            Err(e) => return Err(e).with_context(|| format!("reading {}", f.display())),
        }
        return Ok(0);
    }
    let rec = RunRecord::load(&sess.paths, &run_id)?;
    let running = rec.finished.is_none()
        && state::active_run(&sess.paths).as_deref() == Some(run_id.as_str());
    if json {
        let mut v = run_json(&rec, running);
        v["logs"] = dir.display().to_string().into();
        crate::json::print(&v)?;
        return Ok(0);
    }
    println!(
        "run {} · {} · started {}{}",
        rec.id,
        rec.command,
        rec.started,
        match &rec.finished {
            Some(f) => format!(" · finished {f}"),
            None if running => " · still running".into(),
            None => " · did not finish (envira was stopped or killed)".into(),
        }
    );
    if !rec.machine.is_empty() {
        println!("envira {} · {}", rec.envira, rec.machine);
    }
    for u in &rec.units {
        println!(
            "  {:<9} {:<24} {:<8} {:<15} {:>6.1}s {}",
            u.outcome,
            u.id,
            u.action,
            u.via,
            u.seconds,
            u.detail.as_deref().unwrap_or("")
        );
        if let Some(h) = &u.hint {
            println!("            hint {h}");
        }
    }
    println!("logs: {}", dir.display());
    Ok(0)
}

// ------------------------------------------------------------------------------------------------
// catalog
// ------------------------------------------------------------------------------------------------

pub fn catalog_cmd(global: &Global, cmd: &CatalogCmd) -> Result<i32> {
    if let CatalogCmd::Schema = cmd {
        println!("{}", schema_json());
        return Ok(0);
    }
    let facts = crate::facts::Facts::probe();
    let paths = Paths::new(&facts);
    let loaded = catalog::load_catalog(&app::catalog_options(global, &paths, &facts))?;
    match cmd {
        CatalogCmd::Check { json } => {
            let r = validate::validate(&loaded);
            let c = &loaded.catalog;
            if *json {
                crate::json::print(&serde_json::json!({
                    "layers": loaded.layers,
                    "counts": {
                        "tools": c.tools.len(),
                        "configs": c.configs.len(),
                        "bundles": c.bundles.len(),
                        "methods": c.methods.len(),
                        "actions": c.actions.len(),
                    },
                    "errors": r.errors,
                    "warnings": r.warnings,
                }))?;
                return Ok(if r.is_ok() { 0 } else { 1 });
            }
            for e in &r.errors {
                println!("error: {e}");
            }
            for w in &r.warnings {
                println!("warning: {w}");
            }
            println!(
                "{} · {} tools, {} configs, {} bundles, {} methods, {} actions · {} errors, {} warnings",
                loaded.layers.join(" + "),
                c.tools.len(),
                c.configs.len(),
                c.bundles.len(),
                c.methods.len(),
                c.actions.len(),
                r.errors.len(),
                r.warnings.len()
            );
            Ok(if r.is_ok() { 0 } else { 1 })
        }
        CatalogCmd::Show { json: true } => {
            crate::json::print(&loaded.catalog)?;
            Ok(0)
        }
        CatalogCmd::Show { json: false } => {
            print!("{}", toml::to_string_pretty(&loaded.catalog)?);
            Ok(0)
        }
        CatalogCmd::Schema => unreachable!(),
    }
}

pub fn schema_json() -> String {
    serde_json::to_string_pretty(&schemars::schema_for!(Catalog)).expect("schema serializes")
}

// ------------------------------------------------------------------------------------------------
// fs / fetch-release (called from templates)
// ------------------------------------------------------------------------------------------------

pub fn fs_cmd(cmd: &FsCmd) -> Result<i32> {
    let b = fs::Backups::from_env();
    let code = |ok: bool| if ok { 0 } else { 1 };
    Ok(match cmd {
        FsCmd::Write {
            path,
            content,
            mode,
            check,
        } => {
            let mode = mode
                .as_deref()
                .map(|m| u32::from_str_radix(m, 8))
                .transpose()
                .context("--mode must be octal")?;
            code(fs::write(&b, &fs::expand(path), content, mode, *check)?)
        }
        FsCmd::Block {
            path,
            id,
            comment,
            content,
            remove,
            check,
        } => {
            let content = if *remove { None } else { content.as_deref() };
            code(fs::block(
                &b,
                &fs::expand(path),
                id,
                comment,
                content,
                *check,
            )?)
        }
        FsCmd::TomlSet {
            file,
            key,
            value,
            check,
        } => code(fs::toml_set(&b, &fs::expand(file), key, value, *check)?),
        FsCmd::IniSet {
            file,
            section,
            key,
            value,
            check,
        } => code(fs::ini_set(
            &b,
            &fs::expand(file),
            section,
            key,
            value,
            *check,
        )?),
        FsCmd::Line {
            file,
            pattern,
            line,
            after,
            check,
        } => code(fs::line(
            &b,
            &fs::expand(file),
            pattern,
            line,
            after.as_deref(),
            *check,
        )?),
        FsCmd::Link {
            target,
            link,
            check,
        } => code(fs::link(&b, target, &fs::expand(link), *check)?),
        FsCmd::Keep { path } => {
            fs::keep(&b, &fs::expand(path))?;
            0
        }
        FsCmd::Restore { path, key } => {
            fs::restore(&b, &fs::expand(path), key.as_deref())?;
            0
        }
    })
}

// ------------------------------------------------------------------------------------------------
// install / retry / config / plan / env
// ------------------------------------------------------------------------------------------------

/// Without items: whatever the bundles this machine keeps miss. With items: those tools, configs
/// and bundles with their dependencies; bundles named here join the kept ones.
pub async fn install(sess: &Session, items: &[String], force: bool, opts: &RunOpts) -> Result<i32> {
    let disk = sess.state()?;
    let mut state = disk.clone().unwrap_or_default();
    if items.is_empty() {
        if force {
            bail!("--force reinstalls the items it is given; name them");
        }
        if state.bundles.is_empty() && state.include.is_empty() {
            bail!(
                "no bundles followed on this machine yet; use `envira install <bundle>` (available: {}) or pick bundles in the TUI",
                sess.catalog
                    .bundles
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let snap = sess.snapshot(Some(&state)).await;
        let (present, missing) = (snap.present(), snap.to_install());
        let build = || sess.plan(&present, &missing, false);
        return run_plan(sess, &build, state, "install", opts).await;
    }
    let targets = sess.expand_targets(items)?;
    let mut added = false;
    for b in items
        .iter()
        .filter(|n| sess.catalog.bundles.contains_key(*n))
    {
        if !state.bundles.contains(b) {
            state.bundles.push(b.clone());
            added = true;
        }
    }
    if added && !opts.dry_run {
        let kept = state.bundles.clone();
        state = State::update(&sess.paths, &sess.facts, |st| {
            for b in kept {
                if !st.bundles.contains(&b) {
                    st.bundles.push(b);
                }
            }
        })?;
    }
    let known = disk.is_some() || added;
    let snap = sess.snapshot(known.then_some(&state)).await;
    let present = snap.present();
    let build = || sess.plan(&present, &targets, force);
    run_plan(sess, &build, state, "install", opts).await
}

async fn update_prepare(
    sess: &Session,
    items: &[String],
    refresh: bool,
    offline: bool,
) -> Result<(Option<State>, Snapshot, Option<Vec<String>>)> {
    let selected = (!items.is_empty())
        .then(|| sess.expand_targets(items))
        .transpose()?;
    let state = sess.state()?;
    let mut snap = sess.snapshot(state.as_ref()).await;
    let fetch = if offline {
        Fetch::CacheOnly
    } else if refresh {
        Fetch::Force
    } else {
        Fetch::IfStale
    };
    let only: Option<BTreeSet<String>> = selected.as_ref().map(|v| v.iter().cloned().collect());
    sess.apply_latest_for(&mut snap, only.as_ref(), fetch).await;
    Ok((state, snap, selected))
}

pub async fn update(
    sess: &Session,
    items: &[String],
    check: bool,
    refresh: bool,
    offline: bool,
    opts: &RunOpts,
) -> Result<i32> {
    let (state, snap, selected) = update_prepare(sess, items, refresh, offline).await?;
    if check {
        let only: Option<BTreeSet<String>> = selected.map(|v| v.into_iter().collect());
        let o = outdated(&snap, only.as_ref());
        if opts.json {
            crate::json::print(&o)?;
        } else {
            print_outdated(&o);
        }
        return Ok(0);
    }
    let explicit = selected.is_some();
    let ids = selected.unwrap_or_else(|| snap.outdated());
    let mut targets = Vec::new();
    let mut skipped = Vec::new();
    for id in &ids {
        let Some(i) = snap.get(id) else { continue };
        match i.update_target(explicit) {
            Ok(t) => targets.push(t),
            Err(why) if explicit => skipped.push((id.clone(), why)),
            Err(_) => {}
        }
    }
    if opts.json && targets.is_empty() {
        // Nothing to run: the plan says what was left out and why.
        let plan = Plan {
            units: vec![],
            skipped: skipped.clone(),
        };
        crate::json::emit(&crate::json::plan_event(&plan, &sess.facts));
        let all_current = skipped.iter().all(|(_, w)| w.starts_with("up to date"));
        return Ok(if all_current { 0 } else { 1 });
    }
    if targets.is_empty() && skipped.is_empty() {
        let unknown = snap.count(|i| {
            i.present
                && i.route.is_some()
                && (i.latest.is_none() || i.installed_version().is_none())
        });
        if unknown > 0 {
            println!("Nothing known to be outdated.");
            println!(
                "({unknown} with an unknown installed or latest version; `envira update <id>` runs their updater.)"
            );
        } else {
            println!("Everything envira can update is up to date.");
        }
        return Ok(0);
    }
    if targets.is_empty() {
        // Only explicit items left out: up to date is success, anything else is an error.
        for (id, why) in &skipped {
            println!("  skip {id}: {why}");
        }
        let all_current = skipped.iter().all(|(_, w)| w.starts_with("up to date"));
        if all_current {
            println!("Up to date.");
        }
        return Ok(if all_current { 0 } else { 1 });
    }
    let present = snap.present();
    let build = || {
        let mut plan = sess.update_plan(&present, &targets);
        plan.skipped.extend(skipped.clone());
        plan
    };
    run_plan(sess, &build, state.unwrap_or_default(), "update", opts).await
}

/// What `update --check` reports.
#[derive(Serialize)]
struct Outdated<'a> {
    outdated: Vec<OutdatedTool<'a>>,
    /// Tools envira can update whose installed or latest version is unknown, with why.
    unknown: Vec<UnknownLatest<'a>>,
    /// Tools envira does not update (installed some other way).
    external: Vec<&'a str>,
}

#[derive(Serialize)]
struct OutdatedTool<'a> {
    id: &'a str,
    version: Option<&'a str>,
    latest: Option<&'a str>,
    via: Option<&'a str>,
    ownership: Option<Ownership>,
}

#[derive(Serialize)]
struct UnknownLatest<'a> {
    id: &'a str,
    error: Option<&'a str>,
}

fn outdated<'a>(snap: &'a Snapshot, only: Option<&BTreeSet<String>>) -> Outdated<'a> {
    let tools = || {
        snap.items.iter().filter(|i| {
            i.present
                && i.kind == crate::plan::Kind::Tool
                && only.is_none_or(|set| set.contains(&i.id))
        })
    };
    Outdated {
        outdated: tools()
            .filter(|i| i.label == Label::Outdated)
            .map(|i| OutdatedTool {
                id: &i.id,
                version: i.method_version.as_deref().or(i.version.as_deref()),
                latest: i.latest.as_deref(),
                via: i.via.as_deref(),
                ownership: i.ownership,
            })
            .collect(),
        unknown: tools()
            .filter(|i| {
                i.route.is_some() && (i.latest.is_none() || i.installed_version().is_none())
            })
            .map(|i| UnknownLatest {
                id: &i.id,
                error: i.latest_error.as_deref().or_else(|| {
                    (i.latest.is_some() && i.installed_version().is_none())
                        .then_some("installed version unknown")
                }),
            })
            .collect(),
        external: tools()
            .filter(|i| i.ownership == Some(Ownership::External))
            .map(|i| i.id.as_str())
            .collect(),
    }
}

fn print_outdated(o: &Outdated) {
    if o.outdated.is_empty() {
        println!("Nothing is outdated.");
    } else {
        println!("Outdated ({}):", o.outdated.len());
        for i in &o.outdated {
            println!(
                "  ↑ {:<24} {:<12} → {:<12} via {:<15} {}",
                i.id,
                i.version.unwrap_or("?"),
                i.latest.unwrap_or("?"),
                i.via.unwrap_or("—"),
                i.ownership.map(|o| o.as_str()).unwrap_or("")
            );
        }
    }
    let unknown: Vec<String> = o
        .unknown
        .iter()
        .map(|u| match u.error {
            Some(e) => format!("{} ({e})", u.id),
            None => u.id.to_string(),
        })
        .collect();
    if !unknown.is_empty() {
        println!("Version unknown: {}", unknown.join(", "));
    }
    if !o.external.is_empty() {
        println!(
            "Not updated by envira (external): {}",
            o.external.join(", ")
        );
    }
}

#[derive(Serialize)]
struct AdoptedTool {
    id: String,
    version: Option<String>,
    via: String,
    scope: state::Scope,
}

#[derive(Serialize)]
struct SkippedAdopt {
    id: String,
    reason: &'static str,
}

#[derive(Serialize)]
struct AdoptReport {
    dry_run: bool,
    adopted: Vec<AdoptedTool>,
    skipped: Vec<SkippedAdopt>,
}

/// Core of `envira adopt`: acquires the run lock (unless `dry_run`), probes adoptable tools and
/// records them as managed in state.toml. Reused by `doctor --fix`.
async fn adopt_apply(sess: &Session, items: &[String], dry_run: bool) -> Result<AdoptReport> {
    let _lock = (!dry_run)
        .then(|| state::RunLock::acquire(&sess.paths, &sess.facts))
        .transpose()?;
    let state = sess.state()?.unwrap_or_default();
    let snap = sess.snapshot(Some(&state)).await;
    let explicit = !items.is_empty();
    let ids = if explicit {
        sess.expand_targets(items)?
    } else {
        snap.items
            .iter()
            .filter(|i| i.ownership == Some(Ownership::Adoptable))
            .map(|i| i.id.clone())
            .collect()
    };
    let mut adopted = Vec::new();
    let mut skipped = Vec::new();
    let mut records = Vec::new();
    for id in &ids {
        let Some(i) = snap.get(id) else { continue };
        let route: Option<&Route> = i.route.as_ref();
        let skip = match (i.ownership, route) {
            (Some(Ownership::Adoptable), Some(r)) => {
                let version = i.method_version.clone().or_else(|| i.version.clone());
                if !dry_run && let Some(rec) = i.adoption() {
                    records.push((id.clone(), rec));
                }
                adopted.push(AdoptedTool {
                    id: id.clone(),
                    version,
                    via: r.via.clone(),
                    scope: r.scope,
                });
                continue;
            }
            (Some(Ownership::Managed), _) if explicit => "already managed",
            (Some(Ownership::External), _) if explicit => {
                "external (not installed where envira would install it)"
            }
            _ if explicit => "not installed",
            _ => continue,
        };
        skipped.push(SkippedAdopt {
            id: id.clone(),
            reason: skip,
        });
    }
    if !dry_run && !adopted.is_empty() {
        // A change to the state on disk: the TUI may have changed the selection meanwhile.
        State::update(&sess.paths, &sess.facts, |st| {
            st.tools.extend(records);
            st.mark_all_seen(&sess.catalog);
        })?;
    }
    Ok(AdoptReport {
        dry_run,
        adopted,
        skipped,
    })
}

/// Records adoptable tools as managed so later updates and `status` treat them as envira's.
pub async fn adopt(sess: &Session, items: &[String], dry_run: bool, json: bool) -> Result<i32> {
    let report = adopt_apply(sess, items, dry_run).await?;
    if json {
        crate::json::print(&report)?;
        return Ok(0);
    }
    for a in &report.adopted {
        println!(
            "  adopt {:<24} {:<12} via {} ({})",
            a.id,
            a.version.as_deref().unwrap_or("?"),
            a.via,
            a.scope
        );
    }
    for s in &report.skipped {
        println!("  skip {}: {}", s.id, s.reason);
    }
    let adopted = report.adopted.len();
    if adopted == 0 {
        println!("Nothing to adopt.");
    } else if dry_run {
        println!("{adopted} would be adopted (dry run).");
    } else {
        println!("{adopted} adopted; `envira update` can now update them in place.");
    }
    Ok(0)
}

pub async fn retry(sess: &Session, opts: &RunOpts) -> Result<i32> {
    let state = sess.state()?.unwrap_or_default();
    let run_id = state
        .last_run
        .clone()
        .ok_or_else(|| crate::json::coded("no_runs", "no previous run to retry"))?;
    let rec = RunRecord::load(&sess.paths, &run_id)?;
    let mut t = crate::plan::RetryTargets::new(
        rec.unfinished_units()
            .map(|u| (u.id.as_str(), u.action.as_str())),
    )
    .progress(&rec.units, Some(&sess.paths.run_dir(&run_id)))
    .retain_reverts(&state.config_changes());
    if t.is_empty() {
        // Only the shell environment was left behind: bring it up to date.
        if let Some(e) = &rec.shell_env_error {
            if opts.dry_run {
                let m = format!(
                    "run {run_id} left the shell environment behind ({e}); retry would write it"
                );
                if opts.json {
                    crate::json::emit(&crate::json::notice(m));
                } else {
                    println!("{m}.");
                }
                return Ok(0);
            }
            if opts.json {
                crate::json::emit(&crate::json::notice(format!(
                    "run {run_id} left the shell environment behind ({e})"
                )));
            } else {
                println!("Run {run_id} left the shell environment behind ({e}).");
            }
            let code = env_cmd(sess, opts.json).await?;
            let mut rec = rec;
            rec.shell_env_error = None;
            rec.save(&sess.paths, &sess.facts)?;
            return Ok(code);
        }
        if opts.json {
            crate::json::emit(&crate::json::plan_event(&Plan::default(), &sess.facts));
        } else if rec.unfinished().is_empty() {
            println!("Nothing failed in run {run_id}.");
        } else {
            println!("Nothing left to retry in run {run_id}.");
        }
        return Ok(0);
    }
    let mut snap = sess.snapshot(Some(&state)).await;
    let present = snap.present();
    let mut installs = t.install.clone();
    installs.extend(t.take_gone(&present));
    let (updates, update_skipped) = if t.update.is_empty() {
        Default::default()
    } else {
        sess.apply_latest(&mut snap, Fetch::CacheOnly).await;
        snap.update_targets(&t.update)
    };
    let build = || {
        // Updates first: an install may depend on a tool being updated.
        let mut plan = Plan::default();
        if !t.update.is_empty() {
            let mut p = sess.update_plan(&present, &updates);
            p.skipped.extend(update_skipped.clone());
            plan.extend(p);
        }
        if !installs.is_empty() {
            let p = sess.retry_install_plan(&present, &installs, &t.install_done);
            plan.extend_after(p, &sess.catalog);
        }
        if !t.revert.is_empty() {
            plan.extend(sess.revert_plan(&present, &t.revert, Some(&t.revert_done)));
        }
        plan
    };
    run_plan(sess, &build, state, "retry", opts).await
}

/// `config revert --forget`: drops the records of what envira changed, so it no longer offers to
/// undo it. For changes it cannot undo (their step left the catalog), once undone by hand.
pub fn forget_configs(sess: &Session, items: &[String], opts: &RunOpts) -> Result<i32> {
    for i in items {
        if !sess.catalog.configs.contains_key(i) {
            return Err(not_a_config(i));
        }
    }
    if opts.dry_run {
        if opts.json {
            crate::json::emit(
                &serde_json::json!({"event": "forgotten", "ids": items, "dry_run": true}),
            );
        } else {
            for i in items {
                println!("{i}: envira would no longer record changes to undo (dry run)");
            }
        }
        return Ok(0);
    }
    let json = opts.json;
    State::forget_configs(&sess.paths, &sess.facts, items)?;
    if json {
        crate::json::emit(&serde_json::json!({"event": "forgotten", "ids": items}));
        return Ok(0);
    }
    for i in items {
        println!("{i}: envira no longer records changes to undo");
    }
    Ok(0)
}

fn not_a_config(id: &str) -> anyhow::Error {
    crate::json::coded("not_a_config", format!("{id:?} is not a config"))
}

pub async fn config(sess: &Session, items: &[String], revert: bool, opts: &RunOpts) -> Result<i32> {
    let state = sess.state()?;
    let snap = sess.snapshot(state.as_ref()).await;
    if !revert {
        for i in items {
            if !sess.catalog.configs.contains_key(i) {
                return Err(not_a_config(i));
            }
        }
    }
    let present = snap.present();
    let build = || {
        if revert {
            sess.revert_plan(&present, items, None)
        } else {
            sess.plan(&present, items, false)
        }
    };
    run_plan(
        sess,
        &build,
        state.unwrap_or_default(),
        if revert {
            "config revert"
        } else {
            "config apply"
        },
        opts,
    )
    .await
}

pub async fn plan_cmd(sess: &Session, items: &[String], script: bool, json: bool) -> Result<i32> {
    let state = sess.state()?;
    let snap = sess.snapshot(state.as_ref()).await;
    let targets = if items.is_empty() {
        snap.to_install()
    } else {
        sess.expand_targets(items)?
    };
    let plan = sess.plan(&snap.present(), &targets, false);
    if script {
        print!("{}", as_script(&plan));
    } else if json {
        crate::json::print(&crate::json::plan(&plan, &sess.facts))?;
    } else {
        print_plan(&plan, sess);
    }
    Ok(0)
}

/// `envira env`; `json`: a `shell_env` event instead of text.
pub async fn env_cmd(sess: &Session, json: bool) -> Result<i32> {
    let ctx = sess.exec_ctx("env".into(), true);
    let r = exec::regenerate_shell_env(&ctx).await;
    if json {
        crate::json::emit(&crate::json::shell_env(&r));
        return r.map(|_| 0).map_err(anyhow::Error::msg);
    }
    match r {
        Ok(files) if files.is_empty() => println!(
            "Shell environment is up to date ({}).",
            sess.paths.config_dir.display()
        ),
        Ok(files) => {
            for f in files {
                println!("updated {f}");
            }
            println!("Open a new shell (or `exec $SHELL`) to pick up the changes.");
        }
        Err(e) => bail!(e),
    }
    Ok(0)
}

pub fn print_plan(plan: &Plan, sess: &Session) {
    print!("{}", format_plan(plan, &sess.facts));
}

fn format_plan(plan: &Plan, facts: &crate::facts::Facts) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    if plan.units.is_empty() {
        let _ = writeln!(out, "Nothing to do.");
    } else {
        let _ = writeln!(
            out,
            "Plan ({} steps{}):",
            plan.units.len(),
            if plan.needs_sudo(facts) {
                ", needs sudo"
            } else {
                ""
            }
        );
        for (n, u) in plan.units.iter().enumerate() {
            let _ = writeln!(
                out,
                "  {:>2}. {:<8} {:<24} via {:<15} {:<7} {}",
                n + 1,
                u.action.as_str(),
                u.id,
                u.via,
                u.scope.to_string(),
                u.reason
            );
            if let Some(n) = &u.notes {
                let _ = writeln!(out, "        notes {n}");
            }
            for s in &u.steps {
                match &s.cmd {
                    Some(c) => {
                        let mut lines = c.lines();
                        let _ = writeln!(out, "        $ {}", lines.next().unwrap_or(""));
                        for line in lines {
                            if line.is_empty() {
                                let _ = writeln!(out);
                            } else {
                                let _ = writeln!(out, "          {line}");
                            }
                        }
                    }
                    None => {
                        let _ = writeln!(out, "        · {} (manual)", s.label);
                    }
                }
            }
        }
    }
    for (id, why) in &plan.skipped {
        let _ = writeln!(out, "  skip {id}: {why}");
    }
    for (dir, free) in plan.low_space(facts) {
        let _ = writeln!(
            out,
            "warning: only {} free on {}; installs may fail with \"No space left on device\"",
            crate::plan::fmt_bytes(free),
            dir.display()
        );
    }
    out
}

/// The last `n` lines of a unit log, without its `#` header and trailer.
fn log_tail(path: &std::path::Path, n: usize) -> Vec<String> {
    // A few more for the header and trailer lines left out.
    let lines = crate::state::tail_lines(path, n + 8, 1 << 20).unwrap_or_default();
    let lines: Vec<String> = lines.into_iter().filter(|l| !l.starts_with("# ")).collect();
    lines[lines.len().saturating_sub(n)..].to_vec()
}

/// Plans with `build`, shows the plan and runs it once confirmed. When the plan needs sudo and
/// sudo wants a password, it is asked on the terminal (also with `-y`, and with stdin or stdout
/// piped), and typing it is the confirmation; user mode is offered instead: `build` again
/// without sudo. Where there is no terminal to ask on, the plan is made in user mode.
/// `--scope system` asks without offering user mode, and fails where it cannot ask.
async fn run_plan(
    sess: &Session,
    build: &dyn Fn() -> Plan,
    state: State,
    command: &str,
    opts: &RunOpts,
) -> Result<i32> {
    let json = opts.json;
    // The plan as text, or as a `plan` event.
    let show_plan = |plan: &Plan| {
        if json {
            crate::json::emit(&crate::json::plan_event(plan, &sess.facts));
        } else {
            print_plan(plan, sess);
        }
    };
    let tell = |m: &str| {
        if json {
            crate::json::emit(&crate::json::notice(m));
        } else {
            println!("{m}");
        }
    };
    let mut plan = build();
    // With --json nothing asks, not even for sudo's password: without -y it stops here.
    if json && !opts.yes && !opts.dry_run && !plan.is_empty() {
        show_plan(&plan);
        return Err(crate::json::coded(
            "confirmation_required",
            "refusing to run without confirmation; pass -y",
        ));
    }
    let mut confirmed = false;
    let mut password = None;
    if !opts.dry_run && plan.needs_sudo(&sess.facts) && !app::sudo_without_password() {
        let offer = sess.global.scope.is_none();
        if crate::sudo_prompt::can_ask() {
            show_plan(&plan);
            if !json {
                println!();
            }
            let n = plan.sudo_units(&sess.facts);
            let answer =
                tokio::task::spawn_blocking(move || crate::sudo_prompt::ask_on_terminal(n, offer))
                    .await??;
            match answer {
                Some(crate::sudo_prompt::Answer::Sudo(pw)) => {
                    password = Some(pw);
                    confirmed = true;
                }
                Some(crate::sudo_prompt::Answer::UserMode) => {
                    sess.use_user_mode();
                    plan = build();
                    tell("In user mode:");
                }
                None => {
                    aborted(json);
                    return Ok(1);
                }
            }
        } else if offer {
            tell(
                "sudo needs a password, which this run cannot ask for: planning in user mode (--scope system uses sudo).",
            );
            sess.use_user_mode();
            plan = build();
        } else {
            show_plan(&plan);
            return Err(crate::json::coded(
                "sudo_required",
                "sudo needs a password, which this run cannot ask for: run it on a terminal",
            ));
        }
    }
    if !confirmed {
        show_plan(&plan);
    }
    if plan.is_empty() || opts.dry_run {
        return Ok(
            if plan.skipped.iter().any(|(_, w)| w != "already present") && plan.is_empty() {
                1
            } else {
                0
            },
        );
    }
    if !opts.yes && !confirmed && !confirm("Proceed? [y/N]", json)? {
        return Ok(1);
    }
    let lock = state::RunLock::acquire(&sess.paths, &sess.facts)?;
    // The state on disk, read under the run lock: `state` was read before it, and a run that
    // finished meanwhile (another terminal, the TUI) would lose its records when this one saves.
    // The bundles this command added are kept.
    let state = match sess.state()? {
        Some(mut disk) => {
            for b in state.bundles {
                if !disk.bundles.contains(&b) {
                    disk.bundles.push(b);
                }
            }
            disk
        }
        None => state,
    };
    // The password goes to the steps' sudo through `askpass`; envira's own sudo (stopping
    // root processes on cancel) uses the ticket it left, kept fresh.
    let askpass = password
        .map(crate::askpass::Askpass::start)
        .transpose()
        .context("cannot hand sudo's password to the steps")?;
    let keepalive = plan.needs_sudo(&sess.facts).then(app::sudo_keepalive);

    let ids: Vec<String> = plan.units.iter().map(|u| u.id.clone()).collect();
    let actions: Vec<String> = plan
        .units
        .iter()
        .map(|u| format!("{} {} via {}", u.action.as_str(), u.id, u.via))
        .collect();
    let (tx, rx) = exec::events();
    let (ctl_tx, ctl_rx) = watch::channel(Control::default());
    let ctx = sess.exec_ctx(command.into(), true);
    let printer = Printer {
        // Output of units running side by side is told apart by the unit's id.
        tagged: ctx.jobs > 1,
        quiet: opts.quiet,
        units: if json { plan.units.clone() } else { vec![] },
        ids,
        actions,
        run_dir: sess.paths.run_dir(&ctx.run_id),
    };
    let paths = sess.paths.clone();
    // SIGTERM/SIGHUP: cancel the running step and stop, so the run record is completed and no
    // installer keeps running on its own (steps run in their own sessions). Taken before the
    // executor starts, so no signal falls between its first step and these handlers.
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    let mut hup = signal(SignalKind::hangup())?;
    let mut int = signal(SignalKind::interrupt())?;
    lock.mark_run(&ctx.run_id);
    let mut handle = tokio::spawn(exec::execute(plan, ctx, state, tx.clone(), ctl_rx));
    // Output is written by its own thread: a reader that stalls (`| less` left alone) holds up
    // only that thread, never the run or Ctrl-C, and lines wait for it in a bounded queue.
    let printer = std::thread::spawn(move || printer.print(rx));

    let mut interrupts = 0;
    // SIGTERM, SIGHUP or a second Ctrl-C arrived: envira is to end, also when stdout is not read.
    let mut terminated = false;
    let record = loop {
        tokio::select! {
            r = &mut handle => break r?.0,
            _ = async { tokio::select! { _ = term.recv() => {}, _ = hup.recv() => {} } } => {
                terminated = true;
                ctl_tx.send_modify(|c| {
                    c.stop = true;
                    c.cancel_seq += 1;
                });
                tx.send(Event::Notice("terminated: cancelling the running steps and stopping".into()));
            }
            _ = int.recv() => {
                interrupts += 1;
                let mut c = *ctl_tx.borrow();
                if interrupts == 1 {
                    c.stop = true;
                } else {
                    c.cancel_seq += 1;
                    terminated = true;
                }
                let _ = ctl_tx.send(c);
                if interrupts == 1 {
                    tx.send(Event::Notice("stopping after the running steps (Ctrl-C again cancels them)".into()));
                }
            }
        }
    };
    drop(tx);
    // The run is over and recorded: another may start while its end is still being shown.
    drop(lock);
    if let Some(k) = keepalive {
        k.abort();
    }
    drop(askpass);
    let ok = record.units.iter().filter(|u| u.outcome == "ok").count();
    let failed = record.units.len() - ok;
    let unrecorded = record.unrecorded.clone();
    let shell_env_failed = record.shell_env_error.is_some();
    // The run is recorded; what is left is showing the end of it. A reader that stalls must not
    // keep envira from ending on a signal now: nothing is left to cancel or record.
    let show = tokio::task::spawn_blocking(move || {
        let _ = printer.join();
        // The `finished` event said it all.
        if json {
            return;
        }
        say(format_args!(
            "{ok}/{} succeeded · run {} · {}",
            record.units.len(),
            record.id,
            paths.run_dir(&record.id).display()
        ));
        if let Some(e) = &record.unrecorded {
            say(format_args!(
                "The run could not be recorded ({e}): `envira retry` may not know what it did."
            ));
        } else if failed > 0 || record.shell_env_error.is_some() {
            say(format_args!(
                "Retry what did not finish with `envira retry`."
            ));
        }
    });
    tokio::select! {
        _ = show => {}
        // Told to end, and the output is stuck behind a reader that does not read: the run is
        // recorded, so stop waiting for it.
        _ = tokio::time::sleep(Duration::from_secs(5)), if terminated => {}
        _ = hup.recv() => std::process::exit(128 + libc::SIGHUP),
        _ = int.recv() => std::process::exit(128 + libc::SIGINT),
        _ = term.recv() => std::process::exit(128 + libc::SIGTERM),
    }
    Ok(if failed > 0 || unrecorded.is_some() || shell_env_failed {
        1
    } else {
        0
    })
}

/// Asks for y/N confirmation on stdin. Without a terminal or in JSON mode, fails with
/// `confirmation_required` so nothing changes silently.
fn confirm(prompt: &str, json: bool) -> Result<bool> {
    confirm_with(prompt, json, std::io::stdin().is_terminal())
}

fn confirm_with(prompt: &str, json: bool, interactive: bool) -> Result<bool> {
    if json || !interactive {
        return Err(crate::json::coded(
            "confirmation_required",
            "refusing to run without confirmation; pass -y",
        ));
    }
    print!("{prompt} ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if !matches!(answer.trim(), "y" | "Y" | "yes") {
        aborted(json);
        return Ok(false);
    }
    Ok(true)
}

/// The person said no to the run.
fn aborted(json: bool) {
    if json {
        crate::json::emit(&crate::json::error(&crate::json::coded(
            "aborted", "Aborted.",
        )));
    } else {
        println!("Aborted.");
    }
}

/// Writes a line to stdout. Once a run started, a closed stdout (`envira install … | head`) must
/// not end it halfway: write errors are ignored, and the run finishes and records its outcome.
fn say(line: std::fmt::Arguments) {
    let _ = writeln!(std::io::stdout(), "{line}");
}

/// Prints a run's events on the command line.
struct Printer {
    tagged: bool,
    quiet: bool,
    /// The plan's units, for NDJSON events instead of text (empty: text).
    units: Vec<crate::plan::Unit>,
    ids: Vec<String>,
    actions: Vec<String>,
    run_dir: std::path::PathBuf,
}

impl Printer {
    fn print(self, mut rx: exec::EventRx) {
        let n = self.ids.len();
        while let Some(ev) = rx.blocking_recv() {
            if !self.units.is_empty() {
                if let Some(v) = crate::json::event(&ev, &self.units, self.quiet) {
                    crate::json::emit(&v);
                }
                continue;
            }
            match ev {
                Event::UnitStarted(i) => {
                    say(format_args!("==> [{}/{n}] {}", i + 1, self.actions[i]))
                }
                Event::Line(i, l) if !self.quiet || l.starts_with("[envira]") => {
                    if self.tagged {
                        say(format_args!("    │ {} │ {l}", self.ids[i]));
                    } else {
                        say(format_args!("    │ {l}"));
                    }
                }
                Event::Line(..) => {}
                Event::UnitFinished(i, o, d) => {
                    let id = &self.ids[i];
                    match &o {
                        Outcome::Ok { version } => say(format_args!(
                            "  ✓ {id} {} ({})",
                            version.as_deref().unwrap_or(""),
                            fmt_duration(d)
                        )),
                        Outcome::Blocked(dep) => say(format_args!("  ⊘ {id} blocked: needs {dep}")),
                        Outcome::Skipped => say(format_args!("  · {id} skipped (run stopped)")),
                        Outcome::Cancelled => say(format_args!("  ✗ {id} cancelled")),
                        Outcome::Failed(e) => {
                            let log = self.run_dir.join(format!("{id}.log"));
                            say(format_args!("  ✗ {id} failed: {e} · log {}", log.display()));
                            if self.quiet {
                                // Step output was hidden: show the end of the log.
                                for l in log_tail(&log, 15) {
                                    say(format_args!("    │ {l}"));
                                }
                            }
                        }
                    }
                }
                Event::ShellEnv(Ok(files)) if !files.is_empty() => say(format_args!(
                    "==> shell environment updated ({} files); open a new shell to use it",
                    files.len()
                )),
                Event::ShellEnv(Ok(_)) => {}
                Event::ShellEnv(Err(e)) => {
                    say(format_args!("==> shell environment not updated: {e}"))
                }
                Event::Notice(m) => say(format_args!("\n==> {m}")),
                Event::Finished(_) => {}
            }
        }
    }
}

// ------------------------------------------------------------------------------------------------
// export / install --from
// ------------------------------------------------------------------------------------------------

const EXPORT_HEADER: &str = "# envira selection, written by `envira export`. Install it with `envira install --from <file>`.\n";

/// A portable selection of bundles and standalone items (`envira export`, `envira install --from`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    #[serde(default)]
    pub bundles: Vec<String>,
    #[serde(default)]
    pub items: Vec<String>,
}

impl Selection {
    pub fn from_state(state: &State, catalog: &Catalog) -> Selection {
        let mut bundles = Vec::new();
        for b in &state.bundles {
            if catalog.bundles.contains_key(b) && !bundles.contains(b) {
                bundles.push(b.clone());
            }
        }
        let in_bundles: BTreeSet<String> = bundles
            .iter()
            .flat_map(|b| catalog.bundle_items(b))
            .collect();
        let mut items = BTreeSet::new();
        for (id, rec) in &state.tools {
            if rec.installed_at.is_some()
                && catalog.tools.contains_key(id)
                && !in_bundles.contains(id)
            {
                items.insert(id.clone());
            }
        }
        for (id, rec) in &state.configs {
            if rec.applied && catalog.configs.contains_key(id) && !in_bundles.contains(id) {
                items.insert(id.clone());
            }
        }
        Selection {
            bundles,
            items: items.into_iter().collect(),
        }
    }

    pub fn to_toml(&self) -> Result<String> {
        Ok(format!("{EXPORT_HEADER}{}", toml::to_string(self)?))
    }

    pub fn parse(text: &str) -> Result<Selection> {
        Ok(toml::from_str(text)?)
    }

    pub fn load(path: &Path) -> Result<Selection> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("parsing {}", path.display()))
    }

    /// Splits the selection into ids known to `catalog` (bundles first, then items) and warning
    /// messages for ids the catalog does not have.
    pub fn resolve(&self, catalog: &Catalog) -> (Vec<String>, Vec<String>) {
        let mut known = Vec::new();
        let mut unknown = Vec::new();
        for b in &self.bundles {
            if catalog.bundles.contains_key(b) {
                known.push(b.clone());
            } else {
                unknown.push(format!(
                    "unknown bundle {b:?} (not in this catalog, skipped)"
                ));
            }
        }
        for id in &self.items {
            if catalog.tools.contains_key(id) || catalog.configs.contains_key(id) {
                known.push(id.clone());
            } else {
                unknown.push(format!(
                    "unknown item {id:?} (not in this catalog, skipped)"
                ));
            }
        }
        (known, unknown)
    }
}

pub fn export(sess: &Session, file: Option<&Path>, json: bool) -> Result<i32> {
    let state = sess.state()?.unwrap_or_default();
    let sel = Selection::from_state(&state, &sess.catalog);
    match file {
        Some(path) => {
            let text = if json {
                format!("{}\n", serde_json::to_string_pretty(&sel)?)
            } else {
                sel.to_toml()?
            };
            crate::files::replace(path, text.as_bytes(), None)
                .with_context(|| format!("writing {}", path.display()))?;
        }
        None if json => crate::json::print(&sel)?,
        None => {
            let text = sel.to_toml()?;
            let mut out = std::io::stdout().lock();
            out.write_all(text.as_bytes())
                .and_then(|_| out.flush())
                .map_err(|e| anyhow::anyhow!("writing the output: {e}"))?;
        }
    }
    Ok(0)
}

pub async fn install_from(sess: &Session, path: &Path, force: bool, opts: &RunOpts) -> Result<i32> {
    let sel = Selection::load(path)?;
    let (known, unknown) = sel.resolve(&sess.catalog);
    for w in &unknown {
        if opts.json {
            crate::json::emit(&crate::json::notice(w));
        } else {
            println!("warning: {w}");
        }
    }
    if known.is_empty() {
        if !unknown.is_empty() {
            return Err(crate::json::coded(
                "unknown_item",
                format!("no known bundles or items in {}", path.display()),
            ));
        }
        if opts.json {
            crate::json::emit(&crate::json::plan_event(&Plan::default(), &sess.facts));
        } else {
            println!("Nothing to do.");
        }
        return Ok(0);
    }
    install(sess, &known, force, opts).await
}

#[cfg(test)]
mod tests {
    #[test]
    fn probe_output_keeps_a_trailing_empty_line() {
        let raw = "tool 1.2.3\n\n";
        let p = crate::runner::Probe {
            code: 0,
            output: raw.into(),
        };
        let out = super::ProbeOut::new("tool --version", &p);
        // The text output prints `lines()`: the same lines as before the output was stored.
        assert_eq!(
            out.output.lines().collect::<Vec<_>>(),
            raw.lines().collect::<Vec<_>>()
        );
        assert_eq!(out.output, raw);
    }

    #[test]
    fn committed_schema_is_current() {
        let committed = include_str!("../catalog/schema.json");
        assert_eq!(
            committed.trim_end(),
            super::schema_json(),
            "run `cargo run -- catalog schema > catalog/schema.json`"
        );
    }

    fn tool_rec(installed: bool) -> crate::state::ToolRecord {
        crate::state::ToolRecord {
            method: Some("run".into()),
            entry: None,
            scope: Some(crate::state::Scope::User),
            version: installed.then(|| "1.0.0".into()),
            installed_at: installed.then(|| "2026-12-11T00:00:00Z".into()),
            last_result: if installed {
                crate::state::LastResult::Ok
            } else {
                crate::state::LastResult::Failed
            },
            last_error: (!installed).then(|| "failed".into()),
            last_run: Some("20261211-000000".into()),
        }
    }

    fn config_rec(applied: bool) -> crate::state::ConfigRecord {
        crate::state::ConfigRecord {
            applied,
            changed: Some(vec![]),
            applied_at: applied.then(|| "2026-12-11T00:00:00Z".into()),
            last_result: crate::state::LastResult::Ok,
            last_error: None,
            last_run: Some("20261211-000000".into()),
        }
    }

    fn scratch_paths(root: &std::path::Path) -> crate::state::Paths {
        crate::state::Paths {
            state_dir: root.join("state"),
            config_dir: root.join("config"),
            cache_dir: root.join("cache"),
        }
    }

    fn test_catalog() -> crate::catalog::Catalog {
        let src = crate::catalog::load::Source {
            name: "test.toml".into(),
            text: r#"
schema = 1

[tools.alpha]
detect = { cmd = "test -f alpha" }
install = [{ run = "install-alpha" }]

[tools.beta]
detect = { cmd = "test -f beta" }
install = [{ run = "install-beta" }]

[configs.cfg]
check = "test -f cfg"
apply = "apply-cfg"
revert = "revert-cfg"

[bundles.core]
name = "Core"
items = ["alpha"]
"#
            .into(),
        };
        let layer = crate::catalog::load::Layer {
            label: "test".into(),
            sources: vec![src],
        };
        crate::catalog::load::load(&[layer]).unwrap().catalog
    }

    #[test]
    fn export_from_state_selects_bundles_and_standalone_items() {
        let cat = crate::catalog::load::load(&[crate::catalog::load::embedded_layer()])
            .unwrap()
            .catalog;
        let mut st = crate::state::State {
            bundles: vec!["extras".into(), "secrets".into(), "retired-bundle".into()],
            include: vec!["fd".into()],
            exclude: vec!["bat".into()],
            ..Default::default()
        };
        // Managed outside followed bundles: listed.
        st.tools.insert("yazi".into(), tool_rec(true));
        st.tools.insert("bat".into(), tool_rec(true));
        // Managed inside a followed bundle (`secrets`): omitted.
        st.tools.insert("infisical".into(), tool_rec(true));
        // Failed install (`installed_at: None`): omitted.
        st.tools.insert("ripgrep".into(), tool_rec(false));
        // Removed from catalog: omitted.
        st.tools.insert("lunarvim".into(), tool_rec(true));
        // Applied config outside followed bundles: listed.
        st.configs.insert("zellij-config".into(), config_rec(true));
        // Applied config inside a followed bundle (`secrets`): omitted.
        st.configs.insert("ienv".into(), config_rec(true));
        // Reverted / not applied config: omitted.
        st.configs.insert("tmux-colors".into(), config_rec(false));
        // Removed config: omitted.
        st.configs.insert("gone-config".into(), config_rec(true));

        let sel = super::Selection::from_state(&st, &cat);
        assert_eq!(sel.bundles, vec!["extras", "secrets"]);
        assert_eq!(sel.items, vec!["bat", "yazi", "zellij-config"]);

        // Nested bundles (`full` includes `terminal`, which includes `bat`): omitted from `items`.
        let mut nested = crate::state::State {
            bundles: vec!["full".into()],
            ..Default::default()
        };
        nested.tools.insert("bat".into(), tool_rec(true));
        nested.tools.insert("neofetch".into(), tool_rec(true));
        let sel = super::Selection::from_state(&nested, &cat);
        assert_eq!(sel.bundles, vec!["full"]);
        assert_eq!(sel.items, vec!["neofetch"]);
    }

    #[test]
    fn export_toml_and_json_round_trip() {
        let sel = super::Selection {
            bundles: vec!["full".into(), "extras".into()],
            items: vec!["bat".into(), "zellij-config".into()],
        };
        let toml = sel.to_toml().unwrap();
        assert_eq!(
            toml,
            concat!(
                "# envira selection, written by `envira export`. Install it with `envira install --from <file>`.\n",
                "bundles = [\"full\", \"extras\"]\n",
                "items = [\"bat\", \"zellij-config\"]\n",
            )
        );
        assert_eq!(super::Selection::parse(&toml).unwrap(), sel);
        assert_eq!(
            serde_json::to_value(&sel).unwrap(),
            serde_json::json!({
                "bundles": ["full", "extras"],
                "items": ["bat", "zellij-config"],
            })
        );

        // Partial files (only bundles or only items, or empty) are accepted.
        assert_eq!(
            super::Selection::parse("bundles = [\"shell\"]\n").unwrap(),
            super::Selection {
                bundles: vec!["shell".into()],
                items: vec![],
            }
        );
        assert_eq!(
            super::Selection::parse("").unwrap(),
            super::Selection::default()
        );

        // Invalid TOML and unknown keys error naming the file.
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.toml");
        std::fs::write(&bad, "bundles = [\n").unwrap();
        let err = super::Selection::load(&bad).unwrap_err();
        assert!(format!("{err:#}").contains("bad.toml"), "{err:#}");

        let extra = dir.path().join("extra.toml");
        std::fs::write(&extra, "bundles = []\nhostname = \"workstation\"\n").unwrap();
        let err = super::Selection::load(&extra).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("extra.toml"), "{msg}");
        assert!(msg.contains("unknown field"), "{msg}");
    }

    #[test]
    fn export_writes_toml_and_json_files_from_scratch_state() {
        let dir = tempfile::tempdir().unwrap();
        let facts = crate::facts::Facts::sample(dir.path()).without_sudo();
        let paths = scratch_paths(dir.path());
        let cat = test_catalog();
        let mut st = crate::state::State {
            bundles: vec!["core".into()],
            ..Default::default()
        };
        st.tools.insert("alpha".into(), tool_rec(true));
        st.tools.insert("beta".into(), tool_rec(true));
        st.configs.insert("cfg".into(), config_rec(true));
        st.save(&paths, &facts).unwrap();

        let runner = std::sync::Arc::new(crate::runner::fake::FakeRunner::default());
        let sess = crate::app::Session::fake(cat, facts, paths, runner);

        let out_toml = dir.path().join("machine.toml");
        assert_eq!(super::export(&sess, Some(&out_toml), false).unwrap(), 0);
        assert_eq!(
            super::Selection::load(&out_toml).unwrap(),
            super::Selection {
                bundles: vec!["core".into()],
                items: vec!["beta".into(), "cfg".into()],
            }
        );

        let out_json = dir.path().join("machine.json");
        assert_eq!(super::export(&sess, Some(&out_json), true).unwrap(), 0);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&out_json).unwrap()).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"bundles": ["core"], "items": ["beta", "cfg"]})
        );
    }

    #[tokio::test]
    async fn install_from_warns_on_unknown_and_installs_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let facts = crate::facts::Facts::sample(dir.path()).without_sudo();
        let paths = scratch_paths(dir.path());
        let cat = test_catalog();
        let runner = std::sync::Arc::new(crate::runner::fake::FakeRunner::default());
        runner
            .rule("install-alpha", 0, "")
            .on_install("install-alpha", "test -f alpha", "")
            .rule("install-beta", 0, "")
            .on_install("install-beta", "test -f beta", "")
            .rule("apply-cfg", 0, "")
            .on_install("apply-cfg", "test -f cfg", "");
        let sess = crate::app::Session::fake(cat.clone(), facts, paths.clone(), runner.clone());

        let sel_file = dir.path().join("selection.toml");
        std::fs::write(
            &sel_file,
            concat!(
                "bundles = [\"core\", \"retired-bundle\"]\n",
                "items = [\"beta\", \"cfg\", \"lunarvim\"]\n",
            ),
        )
        .unwrap();

        let parsed = super::Selection::load(&sel_file).unwrap();
        let (known, unknown) = parsed.resolve(&cat);
        assert_eq!(known, vec!["core", "beta", "cfg"]);
        assert_eq!(unknown.len(), 2);
        assert!(unknown[0].contains("retired-bundle"));
        assert!(unknown[1].contains("lunarvim"));

        // Dry run touches neither state nor tools.
        let dry = crate::cli::RunOpts {
            yes: false,
            dry_run: true,
            quiet: true,
            json: false,
        };
        assert_eq!(
            super::install_from(&sess, &sel_file, false, &dry)
                .await
                .unwrap(),
            0
        );
        assert!(sess.state().unwrap().is_none());
        assert!(runner.ran().is_empty());

        // Real run follows `core`, installs `alpha`, `beta` and applies `cfg`.
        let opts = crate::cli::RunOpts {
            yes: true,
            dry_run: false,
            quiet: true,
            json: false,
        };
        assert_eq!(
            super::install_from(&sess, &sel_file, false, &opts)
                .await
                .unwrap(),
            0
        );
        let st = sess.state().unwrap().unwrap();
        assert_eq!(st.bundles, vec!["core"]);
        assert!(st.is_managed("alpha"));
        assert!(st.is_managed("beta"));
        assert!(st.configs["cfg"].applied);

        // Exporting from the installed machine reproduces the known selection.
        let reexported = dir.path().join("reexported.toml");
        assert_eq!(super::export(&sess, Some(&reexported), false).unwrap(), 0);
        assert_eq!(
            super::Selection::load(&reexported).unwrap(),
            super::Selection {
                bundles: vec!["core".into()],
                items: vec!["beta".into(), "cfg".into()],
            }
        );
    }

    #[tokio::test]
    async fn install_from_all_unknown_fails_with_unknown_item() {
        let dir = tempfile::tempdir().unwrap();
        let facts = crate::facts::Facts::sample(dir.path()).without_sudo();
        let paths = scratch_paths(dir.path());
        let runner = std::sync::Arc::new(crate::runner::fake::FakeRunner::default());
        let sess = crate::app::Session::fake(test_catalog(), facts, paths, runner);

        let sel_file = dir.path().join("unknown.toml");
        std::fs::write(&sel_file, "bundles = [\"gone\"]\nitems = [\"lunarvim\"]\n").unwrap();
        let opts = crate::cli::RunOpts {
            yes: true,
            dry_run: false,
            quiet: true,
            json: false,
        };
        let err = super::install_from(&sess, &sel_file, false, &opts)
            .await
            .unwrap_err();
        assert_eq!(crate::json::code_of(&err), "unknown_item");
        assert!(sess.state().unwrap().is_none());
    }

    #[tokio::test]
    async fn install_from_empty_file_does_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let facts = crate::facts::Facts::sample(dir.path()).without_sudo();
        let paths = scratch_paths(dir.path());
        // Even when the machine already follows a bundle, an empty selection file installs nothing.
        let st = crate::state::State {
            bundles: vec!["core".into()],
            ..Default::default()
        };
        st.save(&paths, &facts).unwrap();
        let runner = std::sync::Arc::new(crate::runner::fake::FakeRunner::default());
        let sess = crate::app::Session::fake(test_catalog(), facts, paths, runner.clone());

        let sel_file = dir.path().join("empty.toml");
        std::fs::write(&sel_file, "bundles = []\nitems = []\n").unwrap();
        let opts = crate::cli::RunOpts {
            yes: true,
            dry_run: false,
            quiet: true,
            json: false,
        };
        assert_eq!(
            super::install_from(&sess, &sel_file, false, &opts)
                .await
                .unwrap(),
            0
        );
        assert!(runner.ran().is_empty());
    }

    #[tokio::test]
    async fn install_from_json_requires_confirmation_without_yes() {
        let dir = tempfile::tempdir().unwrap();
        let facts = crate::facts::Facts::sample(dir.path()).without_sudo();
        let paths = scratch_paths(dir.path());
        let runner = std::sync::Arc::new(crate::runner::fake::FakeRunner::default());
        let sess = crate::app::Session::fake(test_catalog(), facts, paths, runner.clone());

        let sel_file = dir.path().join("sel.toml");
        std::fs::write(&sel_file, "items = [\"beta\", \"lunarvim\"]\n").unwrap();
        let opts = crate::cli::RunOpts {
            yes: false,
            dry_run: false,
            quiet: true,
            json: true,
        };
        let err = super::install_from(&sess, &sel_file, false, &opts)
            .await
            .unwrap_err();
        assert_eq!(crate::json::code_of(&err), "confirmation_required");
        assert!(runner.ran().is_empty());
    }

    #[test]
    fn cli_parses_export_and_install_from() {
        use clap::Parser;
        let c = crate::cli::Cli::try_parse_from(["envira", "export"]).unwrap();
        assert!(!c.command.as_ref().unwrap().json());
        let c = crate::cli::Cli::try_parse_from(["envira", "export", "--json"]).unwrap();
        assert!(c.command.as_ref().unwrap().json());
        let c = crate::cli::Cli::try_parse_from(["envira", "export", "out.toml"]).unwrap();
        assert!(matches!(
            c.command,
            Some(crate::cli::Command::Export {
                file: Some(_),
                json: false
            })
        ));
        let c = crate::cli::Cli::try_parse_from([
            "envira",
            "install",
            "--from",
            "sel.toml",
            "-y",
            "--dry-run",
            "--json",
            "--scope",
            "user",
        ])
        .unwrap();
        assert!(c.command.as_ref().unwrap().json());
        assert!(
            crate::cli::Cli::try_parse_from(["envira", "install", "--from", "sel.toml", "bat"])
                .is_err()
        );
        assert!(
            crate::cli::Cli::try_parse_from(["envira", "install", "bat", "--from", "sel.toml"])
                .is_err()
        );
    }

    fn doctor_fixture() -> (
        tempfile::TempDir,
        crate::app::Session,
        std::sync::Arc<crate::runner::fake::FakeRunner>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut facts = crate::facts::Facts::sample(dir.path());
        let paths = crate::state::Paths {
            state_dir: dir.path().join(".local/state/envira"),
            config_dir: dir.path().join(".config/envira"),
            cache_dir: dir.path().join(".cache/envira"),
        };
        facts.state_dir = Some(paths.state_dir.clone());
        let runner = std::sync::Arc::new(crate::runner::fake::FakeRunner::default());
        let sess = crate::app::Session::fake(
            crate::catalog::load::load(&[crate::catalog::load::embedded_layer()])
                .unwrap()
                .catalog,
            facts,
            paths,
            runner.clone(),
        );
        (dir, sess, runner)
    }

    fn seed_adoptable_bat(runner: &crate::runner::fake::FakeRunner) {
        runner
            .rule("bat --version", 0, "bat 0.24.0\n")
            .rule("command -v bat", 0, "/usr/bin/batcat\n")
            .rule(
                "dpkg-query -W -f='${Version}\\n' bat",
                0,
                "0.24.0-1build1\n",
            );
    }

    #[tokio::test]
    async fn doctor_fix_writes_rc_blocks_and_adopts_tools() {
        let (dir, sess, runner) = doctor_fixture();
        seed_adoptable_bat(&runner);
        // External tool (not adoptable) + duplicate rc line that must stay untouched.
        runner
            .rule("lsd --version", 0, "lsd 1.1.5\n")
            .rule("command -v lsd", 0, "/opt/lsd/lsd\n");
        let bashrc = dir.path().join(".bashrc");
        std::fs::write(&bashrc, "alias ls=lsd\n").unwrap();

        // Without --fix: report only, no `fixes` key in JSON, nothing modified.
        let (doc, code) = super::doctor_run(&sess, true, false, false, false)
            .await
            .unwrap();
        assert_eq!(code, 0);
        let v = serde_json::to_value(&doc).unwrap();
        assert!(v.get("fixes").is_none(), "{v}");
        assert!(
            v["shell_integration"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["ok"] == false)
        );
        assert_eq!(
            v["rc_duplicates"],
            serde_json::json!(["~/.bashrc:1: alias ls"])
        );
        assert!(!sess.paths.state_file().exists());

        // With --fix -y --json: writes envira's block + env files and records bat as managed.
        let (doc, code) = super::doctor_run(&sess, true, true, true, false)
            .await
            .unwrap();
        assert_eq!(code, 0);
        let v = serde_json::to_value(&doc).unwrap();
        let fixes = v["fixes"].as_array().expect("fixes array");
        assert_eq!(fixes.len(), 2, "{fixes:?}");
        assert_eq!(fixes[0]["kind"], "shell_env");
        assert_eq!(fixes[0]["ok"], true);
        assert!(!fixes[0]["changed"].as_array().unwrap().is_empty());
        assert_eq!(fixes[1]["kind"], "adopt");
        assert_eq!(fixes[1]["ok"], true);
        assert_eq!(fixes[1]["changed"], serde_json::json!(["bat"]));

        // Shell integration is in place and the user's duplicate line was preserved.
        let bashrc_text = std::fs::read_to_string(&bashrc).unwrap();
        assert!(bashrc_text.contains("# >>> envira >>>"), "{bashrc_text}");
        assert!(bashrc_text.contains("alias ls=lsd"), "{bashrc_text}");
        let zshrc_text = std::fs::read_to_string(dir.path().join(".zshrc")).unwrap();
        assert!(zshrc_text.contains("# >>> envira >>>"), "{zshrc_text}");
        for name in ["env.sh", "init.zsh", "init.bash"] {
            assert!(sess.paths.config_dir.join(name).is_file(), "missing {name}");
        }

        // State records bat as managed and leaves external lsd alone.
        let st = crate::state::State::load(&sess.paths).unwrap().unwrap();
        assert!(st.is_managed("bat"));
        assert!(!st.is_managed("lsd"));
    }

    #[tokio::test]
    async fn doctor_fix_with_nothing_to_fix_exits_zero_without_yes() {
        let (_dir, sess, _runner) = doctor_fixture();
        crate::shellenv::install(
            &sess.catalog,
            &sess.facts,
            &sess.paths,
            &std::collections::BTreeSet::new(),
        )
        .unwrap();

        // Text mode, no -y, no terminal: nothing to fix -> exit 0.
        let (_doc, code) = super::doctor_run(&sess, false, true, false, false)
            .await
            .unwrap();
        assert_eq!(code, 0);

        // JSON mode, no -y: nothing to fix -> exit 0 with empty fixes list.
        let (doc, code) = super::doctor_run(&sess, true, true, false, false)
            .await
            .unwrap();
        assert_eq!(code, 0);
        let v = serde_json::to_value(&doc).unwrap();
        assert_eq!(v["fixes"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn doctor_fix_json_without_yes_fails_with_confirmation_required() {
        let (dir, sess, runner) = doctor_fixture();
        seed_adoptable_bat(&runner);
        let bashrc = dir.path().join(".bashrc");
        std::fs::write(&bashrc, "# existing\n").unwrap();

        let err = match super::doctor_run(&sess, true, true, false, true).await {
            Ok(_) => panic!("expected confirmation_required error"),
            Err(e) => e,
        };
        assert_eq!(crate::json::code_of(&err), "confirmation_required");
        // Nothing changed on disk.
        assert_eq!(std::fs::read_to_string(&bashrc).unwrap(), "# existing\n");
        assert!(!sess.paths.config_dir.join("env.sh").exists());
        assert!(!sess.paths.state_file().exists());
    }

    #[tokio::test]
    async fn doctor_fix_without_terminal_and_without_yes_fails_and_changes_nothing() {
        let (dir, sess, runner) = doctor_fixture();
        seed_adoptable_bat(&runner);
        let bashrc = dir.path().join(".bashrc");
        std::fs::write(&bashrc, "# existing\n").unwrap();

        let err = match super::doctor_run(&sess, false, true, false, false).await {
            Ok(_) => panic!("expected confirmation_required error"),
            Err(e) => e,
        };
        assert_eq!(crate::json::code_of(&err), "confirmation_required");
        assert!(format!("{err:#}").contains("-y"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&bashrc).unwrap(), "# existing\n");
        assert!(!sess.paths.config_dir.join("env.sh").exists());
        assert!(!sess.paths.state_file().exists());
    }

    #[tokio::test]
    async fn doctor_fix_repairs_missing_managed_env_files() {
        let (_dir, sess, _runner) = doctor_fixture();
        crate::shellenv::install(
            &sess.catalog,
            &sess.facts,
            &sess.paths,
            &std::collections::BTreeSet::new(),
        )
        .unwrap();
        let env_sh = sess.paths.config_dir.join("env.sh");
        std::fs::remove_file(&env_sh).unwrap();
        assert!(!env_sh.exists());

        let (doc, code) = super::doctor_run(&sess, true, true, true, false)
            .await
            .unwrap();
        assert_eq!(code, 0);
        let v = serde_json::to_value(&doc).unwrap();
        let fixes = v["fixes"].as_array().unwrap();
        assert_eq!(fixes.len(), 1, "{fixes:?}");
        assert_eq!(fixes[0]["kind"], "shell_env");
        assert_eq!(fixes[0]["ok"], true);
        assert!(env_sh.is_file());
    }

    #[tokio::test]
    async fn doctor_fix_returns_exit_one_when_a_fix_fails() {
        let (dir, sess, runner) = doctor_fixture();
        seed_adoptable_bat(&runner);
        let bashrc = dir.path().join(".bashrc");
        std::fs::write(&bashrc, "# existing\n").unwrap();

        // Hold the run lock so adopt fails while shell_env still succeeds.
        let _lock = crate::state::RunLock::acquire(&sess.paths, &sess.facts).unwrap();
        let (doc, code) = super::doctor_run(&sess, true, true, true, false)
            .await
            .unwrap();
        assert_eq!(code, 1);
        let v = serde_json::to_value(&doc).unwrap();
        let fixes = v["fixes"].as_array().unwrap();
        assert_eq!(fixes.len(), 2, "{fixes:?}");
        assert_eq!(fixes[0]["kind"], "shell_env");
        assert_eq!(fixes[0]["ok"], true);
        assert_eq!(fixes[1]["kind"], "adopt");
        assert_eq!(fixes[1]["ok"], false);
        assert!(
            fixes[1]["error"]
                .as_str()
                .unwrap()
                .contains("another envira run"),
            "{fixes:?}"
        );
        assert!(
            std::fs::read_to_string(&bashrc)
                .unwrap()
                .contains("# >>> envira >>>")
        );
        assert!(crate::state::State::load(&sess.paths).unwrap().is_none());
    }

    #[tokio::test]
    async fn doctor_fix_returns_exit_one_when_shell_env_fails() {
        let (_dir, sess, _runner) = doctor_fixture();
        // A directory where env.sh belongs makes `shellenv::install` fail (even as root).
        std::fs::create_dir_all(sess.paths.config_dir.join("env.sh")).unwrap();

        let (doc, code) = super::doctor_run(&sess, true, true, true, false)
            .await
            .unwrap();
        assert_eq!(code, 1);
        let v = serde_json::to_value(&doc).unwrap();
        let fixes = v["fixes"].as_array().unwrap();
        assert_eq!(fixes.len(), 1, "{fixes:?}");
        assert_eq!(fixes[0]["kind"], "shell_env");
        assert_eq!(fixes[0]["ok"], false);
        assert!(fixes[0]["error"].is_string(), "{fixes:?}");
    }

    #[tokio::test]
    async fn doctor_fix_text_mode_with_yes_and_summary_wording() {
        let (dir, sess, runner) = doctor_fixture();
        seed_adoptable_bat(&runner);
        runner
            .rule("ncdu --version", 0, "ncdu 1.19\n")
            .rule("command -v ncdu", 0, "/usr/bin/ncdu\n")
            .rule("dpkg-query -W -f='${Version}\\n' ncdu", 0, "1.19-0.1\n");
        // Pre-install shell files, then strip envira's block from ~/.zshrc only.
        crate::shellenv::install(
            &sess.catalog,
            &sess.facts,
            &sess.paths,
            &std::collections::BTreeSet::new(),
        )
        .unwrap();
        let zshrc = dir.path().join(".zshrc");
        std::fs::write(&zshrc, "# plain\n").unwrap();

        let state = sess.state().unwrap();
        let snap = sess.snapshot(state.as_ref()).await;
        let shell_integration = vec![
            super::RcFile {
                shell: "zsh",
                rc: zshrc.display().to_string(),
                ok: false,
            },
            super::RcFile {
                shell: "bash",
                rc: dir.path().join(".bashrc").display().to_string(),
                ok: true,
            },
        ];
        let planned = super::plan_fixes(&sess, &shell_integration, &snap);
        assert_eq!(planned.len(), 2);
        assert_eq!(
            planned[0].summary,
            "write envira's block into ~/.zshrc (envira env)"
        );
        assert!(
            planned[1]
                .summary
                .starts_with("record 2 tools installed outside envira as managed: ")
                && planned[1].summary.contains("bat")
                && planned[1].summary.contains("ncdu")
                && planned[1].summary.ends_with(" (envira adopt)"),
            "{}",
            planned[1].summary
        );

        // Text mode with -y repairs both and returns 0.
        let (_doc, code) = super::doctor_run(&sess, false, true, true, false)
            .await
            .unwrap();
        assert_eq!(code, 0);
        assert!(
            std::fs::read_to_string(&zshrc)
                .unwrap()
                .contains("# >>> envira >>>")
        );
        let st = crate::state::State::load(&sess.paths).unwrap().unwrap();
        assert!(st.is_managed("bat") && st.is_managed("ncdu"));
    }

    #[tokio::test]
    async fn forget_retires_applying_journal_and_retry_skips_forgotten_revert() {
        let (_dir, sess, runner) = doctor_fixture();
        // An interrupted apply left journals for both ienv and git-settings.
        let run_id = "20261201-120000";
        let run_dir = sess.paths.run_dir(run_id);
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            crate::state::applying_file(&run_dir, "ienv"),
            "\"921573df31e1bb10\"\n",
        )
        .unwrap();
        std::fs::write(
            crate::state::applying_file(&run_dir, "git-settings"),
            "\"deadbeef00000001\"\n",
        )
        .unwrap();
        // A failed revert of ienv is the last run.
        let rec = crate::state::RunRecord {
            id: run_id.into(),
            command: "config revert".into(),
            started: "2026-12-01T12:00:00Z".into(),
            finished: Some("2026-12-01T12:00:01Z".into()),
            units: vec![crate::state::UnitRecord {
                id: "ienv".into(),
                action: "revert".into(),
                via: "config".into(),
                outcome: "failed".into(),
                seconds: 1.0,
                ..Default::default()
            }],
            ..Default::default()
        };
        rec.save(&sess.paths, &sess.facts).unwrap();
        let st = crate::state::State {
            last_run: Some(run_id.into()),
            ..Default::default()
        };
        st.save(&sess.paths, &sess.facts).unwrap();

        let opts = crate::cli::RunOpts {
            yes: true,
            dry_run: false,
            quiet: true,
            json: false,
        };
        assert_eq!(
            super::forget_configs(&sess, &["ienv".into()], &opts).unwrap(),
            0
        );

        // Reloading state must not resurrect ienv from its .applying journal, while other
        // configs' journals remain intact.
        let reloaded = crate::state::State::load(&sess.paths).unwrap().unwrap();
        assert!(
            !reloaded.configs.contains_key("ienv"),
            "{:?}",
            reloaded.configs
        );
        assert!(reloaded.configs.contains_key("git-settings"));
        assert!(!crate::state::applying_file(&run_dir, "ienv").exists());
        assert!(crate::state::applying_file(&run_dir, "git-settings").exists());

        // Even with a replacement ienv file present, retry must not run any revert step.
        runner.rule("ienv.sh", 0, "");
        let code = super::retry(&sess, &opts).await.unwrap();
        assert_eq!(code, 0);
        assert!(
            !runner.ran().iter().any(|c| c.contains("rm -f")),
            "retry ran revert command for forgotten config: {:?}",
            runner.ran()
        );
    }

    #[test]
    fn text_plan_prints_all_lines_of_multiline_commands() {
        let facts = crate::facts::Facts::sample(std::path::Path::new("/home/user")).without_sudo();
        let plan = crate::plan::Plan {
            units: vec![crate::plan::Unit {
                id: "review-preview".into(),
                kind: crate::plan::Kind::Tool,
                action: crate::plan::Action::Install,
                via: "run".into(),
                scope: crate::state::Scope::User,
                steps: vec![crate::plan::UnitStep {
                    label: "install".into(),
                    cmd: Some(
                        "mkdir -p ~/.local/bin\ninstall -m 755 ~/build/review-preview ~/.local/bin/\n\necho done"
                            .into(),
                    ),
                    ..Default::default()
                }],
                verify: vec![],
                deps: vec![],
                reason: "requested".into(),
                expect: None,
                notes: None,
                resumed: vec![],
                route: String::new(),
                entry: String::new(),
            }],
            skipped: vec![],
        };
        let text = super::format_plan(&plan, &facts);
        assert!(
            text.contains(
                "        $ mkdir -p ~/.local/bin\n          install -m 755 ~/build/review-preview ~/.local/bin/\n\n          echo done\n"
            ),
            "{text}"
        );
    }

    #[tokio::test]
    async fn status_json_returns_error_when_write_fails() {
        struct Full;
        impl std::io::Write for Full {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from_raw_os_error(libc::ENOSPC))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let facts = crate::facts::Facts::sample(dir.path()).without_sudo();
        let paths = scratch_paths(dir.path());
        let runner = std::sync::Arc::new(crate::runner::fake::FakeRunner::default());
        let sess = crate::app::Session::fake(test_catalog(), facts, paths, runner);
        let err = super::status_with(&sess, true, false, false, |items| {
            crate::json::write_pretty(&mut Full, items)
        })
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("writing the output"), "{err:#}");
    }

    #[tokio::test]
    async fn targeted_update_check_scopes_lists_and_queries() {
        let dir = tempfile::tempdir().unwrap();
        let facts = crate::facts::Facts::sample(dir.path()).without_sudo();
        let paths = scratch_paths(dir.path());
        let src = crate::catalog::load::Source {
            name: "test.toml".into(),
            text: r#"
schema = 1

[tools.outdated_a]
detect = { cmd = "outdated_a --version" }
install = [{ run = "install-a", latest = { http = "https://example.invalid/a", json = "v" } }]

[tools.outdated_b]
detect = { cmd = "outdated_b --version" }
install = [{ run = "install-b", latest = { http = "https://example.invalid/b", json = "v" } }]

[tools.unknown_c]
detect = { cmd = "unknown_c --version" }
install = [{ run = "install-c" }]

[tools.external_d]
detect = { cmd = "external_d --version" }
install = [{ run = "install-d" }]

[bundles.pair]
items = ["outdated_a", "external_d"]
"#
            .into(),
        };
        let cat = crate::catalog::load::load(&[crate::catalog::load::Layer {
            label: "test".into(),
            sources: vec![src],
        }])
        .unwrap()
        .catalog;
        let mut st = crate::state::State::default();
        for id in ["outdated_a", "outdated_b", "unknown_c"] {
            st.tools.insert(id.into(), tool_rec(true));
        }
        st.save(&paths, &facts).unwrap();

        let runner = std::sync::Arc::new(crate::runner::fake::FakeRunner::default());
        runner
            .rule("outdated_a --version", 0, "1.0.0\n")
            .rule(
                "command -v outdated_a",
                0,
                "/home/user/.local/bin/outdated_a\n",
            )
            .rule("outdated_b --version", 0, "1.0.0\n")
            .rule(
                "command -v outdated_b",
                0,
                "/home/user/.local/bin/outdated_b\n",
            )
            .rule("unknown_c --version", 0, "1.0.0\n")
            .rule(
                "command -v unknown_c",
                0,
                "/home/user/.local/bin/unknown_c\n",
            )
            .rule("external_d --version", 0, "1.0.0\n")
            .rule("command -v external_d", 0, "/usr/bin/external_d\n")
            .rule("https://example.invalid/a", 0, r#"{"v":"2.0.0"}"#)
            .rule("https://example.invalid/b", 0, r#"{"v":"2.0.0"}"#);
        let sess = crate::app::Session::fake(cat, facts, paths, runner.clone());

        // Targeted to one external tool: only `external_d` reported, no HTTP queries run.
        let (_st, snap, selected) =
            super::update_prepare(&sess, &["external_d".into()], false, false)
                .await
                .unwrap();
        let only: std::collections::BTreeSet<String> = selected.unwrap().into_iter().collect();
        let o = super::outdated(&snap, Some(&only));
        assert!(o.outdated.is_empty(), "unrelated outdated leaked");
        assert!(o.unknown.is_empty(), "unrelated unknown leaked");
        assert_eq!(o.external, vec!["external_d"]);
        assert!(
            !runner.ran().iter().any(|c| c.starts_with("GET ")),
            "should not query unrelated tools: {:?}",
            runner.ran()
        );

        // Targeted to a bundle: only expanded bundle members are queried and reported.
        let (_st, snap, selected) = super::update_prepare(&sess, &["pair".into()], true, false)
            .await
            .unwrap();
        let only: std::collections::BTreeSet<String> = selected.unwrap().into_iter().collect();
        let o = super::outdated(&snap, Some(&only));
        let outdated_ids: Vec<&str> = o.outdated.iter().map(|t| t.id).collect();
        assert_eq!(outdated_ids, vec!["outdated_a"]);
        assert!(o.unknown.is_empty());
        assert_eq!(o.external, vec!["external_d"]);
        let gets: Vec<String> = runner
            .ran()
            .into_iter()
            .filter(|c| c.starts_with("GET "))
            .collect();
        assert_eq!(gets, vec!["GET https://example.invalid/a"]);

        // Untargeted (no names): all three lists cover every present tool.
        let (_st, snap, selected) = super::update_prepare(&sess, &[], false, false)
            .await
            .unwrap();
        assert!(selected.is_none());
        let o = super::outdated(&snap, None);
        let outdated_ids: Vec<&str> = o.outdated.iter().map(|t| t.id).collect();
        assert_eq!(outdated_ids, vec!["outdated_a", "outdated_b"]);
        let unknown_ids: Vec<&str> = o.unknown.iter().map(|t| t.id).collect();
        assert_eq!(unknown_ids, vec!["unknown_c"]);
        assert_eq!(o.external, vec!["external_d"]);
    }

    #[tokio::test]
    async fn update_check_reports_unknown_installed_version_under_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let facts = crate::facts::Facts::sample(dir.path()).without_sudo();
        let paths = scratch_paths(dir.path());
        let src = crate::catalog::load::Source {
            name: "test.toml".into(),
            text: r#"
schema = 1

[tools.noversion]
detect = { cmd = "command -v noversion" }
install = [{ run = "install-noversion", latest = { http = "https://example.invalid/nv", json = "v" } }]
"#
            .into(),
        };
        let cat = crate::catalog::load::load(&[crate::catalog::load::Layer {
            label: "test".into(),
            sources: vec![src],
        }])
        .unwrap()
        .catalog;
        let mut st = crate::state::State::default();
        st.tools.insert(
            "noversion".into(),
            crate::state::ToolRecord {
                version: None,
                ..tool_rec(true)
            },
        );
        st.save(&paths, &facts).unwrap();
        let runner = std::sync::Arc::new(crate::runner::fake::FakeRunner::default());
        runner
            .rule(
                "command -v noversion",
                0,
                "/home/user/.local/bin/noversion\n",
            )
            .rule("https://example.invalid/nv", 0, r#"{"v":"2.0.0"}"#);
        let sess = crate::app::Session::fake(cat, facts, paths, runner);

        let (_st, snap, selected) =
            super::update_prepare(&sess, &["noversion".into()], true, false)
                .await
                .unwrap();
        let only: std::collections::BTreeSet<String> = selected.unwrap().into_iter().collect();
        let o = super::outdated(&snap, Some(&only));
        assert!(o.outdated.is_empty());
        assert_eq!(o.unknown.len(), 1);
        assert_eq!(o.unknown[0].id, "noversion");
        assert_eq!(o.unknown[0].error, Some("installed version unknown"));
        assert!(o.external.is_empty());
    }
}
