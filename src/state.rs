//! Per-user machine state (`~/.local/state/envira/state.toml`) and run records.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::catalog::Catalog;
use crate::facts::Facts;

#[derive(Debug, Clone)]
pub struct Paths {
    pub state_dir: PathBuf,
    pub config_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl Paths {
    pub fn new(facts: &Facts) -> Paths {
        let cwd = std::env::current_dir().ok();
        Self::from_env(facts, cwd.as_deref(), |var| std::env::var_os(var))
    }

    fn from_env(
        facts: &Facts,
        cwd: Option<&Path>,
        get: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Paths {
        let dir = |var: &str| get(var).filter(|v| !v.is_empty()).map(PathBuf::from);
        // XDG variables belong to the caller; when acting for SUDO_USER use that user's defaults.
        let xdg = |var: &str| {
            if facts.drop_to.is_none() {
                dir(var)
            } else {
                None
            }
        };
        let abs = |p: PathBuf| absolutize(p, cwd);
        let state_dir = abs(dir("ENVIRA_STATE_DIR")
            .or_else(|| xdg("XDG_STATE_HOME").map(|p| p.join("envira")))
            .unwrap_or_else(|| facts.home.join(".local/state/envira")));
        let config_dir = abs(dir("ENVIRA_CONFIG_DIR")
            .or_else(|| xdg("XDG_CONFIG_HOME").map(|p| p.join("envira")))
            .unwrap_or_else(|| facts.home.join(".config/envira")));
        let cache_dir = abs(dir("ENVIRA_CACHE_DIR")
            .or_else(|| xdg("XDG_CACHE_HOME").map(|p| p.join("envira")))
            .unwrap_or_else(|| facts.home.join(".cache/envira")));
        Paths {
            state_dir,
            config_dir,
            cache_dir,
        }
    }

    pub fn state_file(&self) -> PathBuf {
        self.state_dir.join("state.toml")
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.state_dir.join("logs")
    }
    pub fn run_dir(&self, run_id: &str) -> PathBuf {
        self.logs_dir().join(run_id)
    }
    pub fn overlay_dir(&self) -> PathBuf {
        self.config_dir.join("catalog.d")
    }
}

/// Resolves a relative path against the starting working directory once, without requiring it to
/// exist or following symlinks, so child steps running in a temp dir and templates see the same
/// directory.
fn absolutize(path: PathBuf, cwd: Option<&Path>) -> PathBuf {
    if path.is_absolute() {
        return path;
    }
    let Some(base) = cwd else {
        return path;
    };
    let joined = base.join(&path);
    std::path::absolute(&joined).unwrap_or(joined)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    User,
    System,
}

impl std::fmt::Display for Scope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Scope::User => "user",
            Scope::System => "system",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LastResult {
    Ok,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolRecord {
    pub method: Option<String>,
    /// Which install entry of that method (`plan::entry_key`): updates take the same one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    pub scope: Option<Scope>,
    pub version: Option<String>,
    /// Set once envira installed the tool successfully: it is then `managed`.
    pub installed_at: Option<String>,
    pub last_result: LastResult,
    pub last_error: Option<String>,
    pub last_run: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigRecord {
    pub applied: bool,
    /// Keys of the steps envira changed and has not undone (`plan::step_key`): a revert
    /// undoes only those. None in a record of an envira that did not keep them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<Vec<String>>,
    pub applied_at: Option<String>,
    pub last_result: LastResult,
    pub last_error: Option<String>,
    pub last_run: Option<String>,
}

impl State {
    /// What envira changed per config (see `Planner::changes`): the keys (none when it found
    /// everything in place), or None for an applied config whose record does not list them.
    pub fn config_changes(&self) -> BTreeMap<String, Option<Vec<String>>> {
        self.configs
            .iter()
            .filter_map(|(id, r)| match &r.changed {
                Some(keys) => Some((id.clone(), Some(keys.clone()))),
                None if r.applied => Some((id.clone(), None)),
                None => None,
            })
            .collect()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    /// Bundles this machine keeps in sync.
    #[serde(default)]
    pub bundles: Vec<String>,
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Catalog ids already shown to the user; others are `new`.
    #[serde(default)]
    pub seen: BTreeSet<String>,
    pub last_run: Option<String>,
    #[serde(default)]
    pub tools: BTreeMap<String, ToolRecord>,
    #[serde(default)]
    pub configs: BTreeMap<String, ConfigRecord>,
}

impl State {
    /// Loads state; `Ok(None)` when this machine has never run envira.
    /// Changes of an apply that envira did not live to record (see [`unfinished_applies`]) are
    /// added, so they are envira's to undo.
    pub fn load(paths: &Paths) -> Result<Option<State>> {
        let st = Self::load_file(paths)?;
        let applies = unfinished_applies(paths);
        if applies.is_empty() {
            return Ok(st);
        }
        let mut st = st.unwrap_or_default();
        for (run, id, keys) in applies {
            st.add_interrupted(&run, &id, keys);
        }
        Ok(Some(st))
    }

    /// Adds the keys of steps an apply was running when envira died to what it changed.
    fn add_interrupted(&mut self, run: &str, id: &str, keys: Vec<String>) {
        let rec = self
            .configs
            .entry(id.to_string())
            .or_insert_with(|| ConfigRecord {
                applied: false,
                changed: Some(vec![]),
                applied_at: None,
                last_result: LastResult::Failed,
                last_error: Some("the run was interrupted".into()),
                last_run: Some(run.to_string()),
            });
        // A record without the list already undoes all of the config.
        if let Some(changed) = &mut rec.changed {
            for k in keys {
                if !changed.contains(&k) {
                    changed.push(k);
                }
            }
        }
    }

    fn load_file(paths: &Paths) -> Result<Option<State>> {
        let f = paths.state_file();
        if !f.exists() {
            return Ok(None);
        }
        let text =
            std::fs::read_to_string(&f).with_context(|| format!("reading {}", f.display()))?;
        match toml::from_str(&text) {
            Ok(st) => Ok(Some(st)),
            Err(e) => {
                // Keep the broken file for inspection and let the next start begin fresh
                // instead of failing every command until someone edits it by hand.
                let aside = f.with_file_name(format!(
                    "state.toml.broken-{}",
                    chrono::Local::now().format("%Y%m%d-%H%M%S")
                ));
                std::fs::rename(&f, &aside)
                    .with_context(|| format!("{} is corrupt: {e}", f.display()))?;
                bail!(
                    "{} is corrupt and envira moved it to {}; run envira again to start with \
                     a fresh state (bundles need to be selected again): {e}",
                    f.display(),
                    aside.display()
                )
            }
        }
    }

    pub fn save(&self, paths: &Paths, facts: &Facts) -> Result<()> {
        let text = toml::to_string_pretty(self)?;
        write_atomic(&paths.state_file(), text.as_bytes(), facts)
    }

    /// Saves the results of a run. The selection (bundles, include, exclude) is taken from disk
    /// first: a run never changes it, while the TUI or `install <bundle>` may have meanwhile.
    pub fn save_run(&mut self, paths: &Paths, facts: &Facts) -> Result<()> {
        let _lock = StateFileLock::take(paths, facts)?;
        if let Ok(Some(disk)) = State::load_file(paths) {
            self.bundles = disk.bundles;
            self.include = disk.include;
            self.exclude = disk.exclude;
        }
        self.save(paths, facts)
    }

    /// Changes the state on disk: reads it again, applies `change` and saves, holding the state
    /// file lock. For every writer that is not a run (bundle selection, adoption): saving a
    /// whole state read earlier would drop the records of a run that finished meanwhile.
    pub fn update(paths: &Paths, facts: &Facts, change: impl FnOnce(&mut State)) -> Result<State> {
        let _lock = StateFileLock::take(paths, facts)?;
        let mut st = State::load(paths)?.unwrap_or_default();
        change(&mut st);
        st.save(paths, facts)?;
        Ok(st)
    }

    /// Drops the records of `ids` and retires their `<run>/<id>.applying` journals so a later
    /// `State::load` does not bring them back.
    pub fn forget_configs(paths: &Paths, facts: &Facts, ids: &[String]) -> Result<State> {
        let _lock = StateFileLock::take(paths, facts)?;
        let mut st = State::load(paths)?.unwrap_or_default();
        for id in ids {
            st.configs.remove(id);
        }
        st.save(paths, facts)?;
        clear_unfinished_applies_for(paths, ids)?;
        Ok(st)
    }

    /// Desired ids: bundle members plus `include`, minus `exclude`.
    pub fn desired(&self, cat: &Catalog) -> BTreeSet<String> {
        let mut d: BTreeSet<String> = self
            .bundles
            .iter()
            .flat_map(|b| cat.bundle_items(b))
            .chain(self.include.iter().cloned())
            .collect();
        for x in &self.exclude {
            d.remove(x);
        }
        d
    }

    pub fn is_managed(&self, id: &str) -> bool {
        self.tools.get(id).is_some_and(|r| r.installed_at.is_some())
    }

    pub fn mark_all_seen(&mut self, cat: &Catalog) {
        self.seen.extend(cat.item_ids());
    }
}

/// Writes a file atomically, creating parents; hands files to the target user when running as
/// root on their behalf.
pub fn write_atomic(path: &Path, data: &[u8], facts: &Facts) -> Result<()> {
    let dir = path.parent().context("path without parent")?;
    create_dir_all_owned(dir, facts)?;
    crate::files::replace(path, data, None)
        .with_context(|| format!("writing {}", path.display()))?;
    chown_to_target(path, facts);
    Ok(())
}

/// `write_atomic` for a cache: not flushed to disk (`files::replace_cache`).
pub fn write_cache(path: &Path, data: &[u8], facts: &Facts) -> Result<()> {
    let dir = path.parent().context("path without parent")?;
    create_dir_all_owned(dir, facts)?;
    crate::files::replace_cache(path, data)
        .with_context(|| format!("writing {}", path.display()))?;
    chown_to_target(path, facts);
    Ok(())
}

/// Held while state.toml is read, changed and saved (milliseconds), so two envira processes do
/// not interleave and lose one's change.
struct StateFileLock(#[allow(dead_code)] std::fs::File);

impl StateFileLock {
    fn take(paths: &Paths, facts: &Facts) -> Result<StateFileLock> {
        use std::os::fd::AsRawFd;
        create_dir_all_owned(&paths.state_dir, facts)?;
        let path = paths.state_dir.join("state.lock");
        let file = open_run_file(&path, true, facts)
            .with_context(|| format!("opening {}", path.display()))?;
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        // SAFETY: plain syscall on a file descriptor owned by `file`.
        while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            if std::time::Instant::now() > until {
                bail!("{} stays locked by another envira", path.display());
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Ok(StateFileLock(file))
    }
}

/// The run going on now: the id [`RunLock::mark_run`] wrote, while another process holds the
/// lock. Reads nothing else (not state, which recovers a broken file by moving it aside), and
/// opens the lock file as taking it does: not through a link, never waiting on a FIFO.
pub fn active_run(paths: &Paths) -> Option<String> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(paths.state_dir.join("lock"))
        .ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    // SAFETY: plain syscall on a file descriptor owned by `f`.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0 {
        // Nobody holds it: whatever id is left in it is from a run that ended.
        return None;
    }
    if std::io::Error::last_os_error().raw_os_error() != Some(libc::EWOULDBLOCK) {
        return None;
    }
    let mut id = String::new();
    f.take(256).read_to_string(&mut id).ok()?;
    let id = id.trim();
    (!id.is_empty()).then(|| id.to_string())
}

/// Exclusive lock on the state directory for the length of a run, so two envira processes (a
/// TUI and a CLI `install`, say) never install at once or overwrite each other's state. Released
/// when dropped or when the process dies. `envira fs` and `fetch-release`, which steps call,
/// never take it.
#[derive(Debug)]
pub struct RunLock {
    file: std::fs::File,
    _exe: Option<std::fs::File>,
}

impl RunLock {
    /// For a run: also holds the envira binary shared, so `self-update` (exclusive) cannot swap
    /// it while any run uses it, whatever user or state dir that run has.
    pub fn acquire(paths: &Paths, facts: &Facts) -> Result<RunLock> {
        Self::take(paths, facts, false)
    }

    /// Writes the id of the run that holds the lock into the lock file, for [`active_run`]:
    /// through the file taken, not its path. Best effort.
    pub fn mark_run(&self, run_id: &str) {
        use std::io::Write;
        // Opened to append: after emptying it, the id is all it holds.
        let _ = self.file.set_len(0);
        let _ = (&self.file).write_all(run_id.as_bytes());
    }

    /// For `self-update`: the binary exclusively.
    pub fn acquire_exclusive(paths: &Paths, facts: &Facts) -> Result<RunLock> {
        Self::take(paths, facts, true)
    }

    fn take(paths: &Paths, facts: &Facts, exclusive: bool) -> Result<RunLock> {
        use std::os::fd::AsRawFd;
        create_dir_all_owned(&paths.state_dir, facts)?;
        let path = paths.state_dir.join("lock");
        // Like run files: a FIFO there must not block (the TUI takes it on its UI thread).
        let file = open_run_file(&path, true, facts)
            .with_context(|| format!("opening {}", path.display()))?;
        // SAFETY: plain syscall on a file descriptor owned by `file`.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(crate::json::coded(
                "run_locked",
                format!(
                    "another envira run is in progress (lock {}); wait for it to finish",
                    path.display()
                ),
            ));
        }
        // The lock now belongs to this holder: no run id in it until a run writes its own
        // (`mark_run`), so `adopt` holding it does not make the last run look active.
        let _ = file.set_len(0);
        // The running binary itself (/proc/self/exe also opens it after it was replaced).
        // Best effort: a binary that cannot be opened is not locked.
        let exe = std::fs::File::open("/proc/self/exe")
            .or_else(|_| std::env::current_exe().and_then(std::fs::File::open))
            .ok();
        if let Some(f) = &exe {
            let op = if exclusive {
                libc::LOCK_EX
            } else {
                libc::LOCK_SH
            };
            // SAFETY: plain syscall on a file descriptor owned by `f`.
            if unsafe { libc::flock(f.as_raw_fd(), op | libc::LOCK_NB) } != 0 {
                if exclusive {
                    bail!("an envira run is using this binary; update it when that run is done");
                }
                bail!("envira is being updated; run it again in a moment");
            }
        }
        Ok(RunLock { file, _exe: exe })
    }
}

pub fn create_dir_all_owned(dir: &Path, facts: &Facts) -> Result<()> {
    let mut missing = Vec::new();
    let mut cur = Some(dir);
    while let Some(d) = cur {
        if d.exists() {
            break;
        }
        missing.push(d.to_path_buf());
        cur = d.parent();
    }
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    for d in missing {
        chown_to_target(&d, facts);
    }
    Ok(())
}

/// Opens a file of a run dir to read: a link, FIFO or anything but a regular file is an error,
/// not followed or waited on.
fn open_to_read(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::other(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    Ok(f)
}

/// Opens a file of a run dir (a unit's log, a progress file) to write: an existing regular file
/// is appended to or emptied, while a link, FIFO or anything else already at that name is an
/// error, not followed or waited on. Under `sudo envira` the file belongs to the user.
pub fn open_run_file(path: &Path, append: bool, facts: &Facts) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut o = std::fs::OpenOptions::new();
    o.write(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    if append {
        o.append(true);
    }
    // Not O_TRUNC: the file is checked first, and only then emptied.
    let f = o.open(path)?;
    let m = f.metadata()?;
    if !m.is_file() {
        return Err(std::io::Error::other(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    // A hard link to another file: writing it (or emptying it) would change that file.
    if m.nlink() != 1 {
        return Err(std::io::Error::other(format!(
            "{} has other hard links",
            path.display()
        )));
    }
    if !append {
        f.set_len(0)?;
    }
    if facts.drop_to.is_some() {
        std::os::unix::fs::fchown(&f, Some(facts.uid), Some(facts.gid))?;
    }
    Ok(f)
}

pub fn chown_to_target(path: &Path, facts: &Facts) {
    if facts.drop_to.is_none() {
        return;
    }
    use std::os::unix::ffi::OsStrExt;
    if let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) {
        // SAFETY: plain syscall on a valid C string.
        unsafe {
            libc::lchown(c.as_ptr(), facts.uid, facts.gid);
        }
    }
}

/// Outcome of one unit in a run record.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UnitRecord {
    pub id: String,
    pub action: String,
    pub via: String,
    pub outcome: String,
    pub detail: Option<String>,
    /// What the failure output suggests, e.g. `(network): ...`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    pub seconds: f64,
    /// Labels of the steps a unit that did not succeed got through, in order: a retried revert
    /// does not run them again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub done_steps: Vec<String>,
    /// The install's route as planned (see `plan::route_id`): a retry finishes it only along
    /// the very same route.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub route: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunRecord {
    pub id: String,
    pub command: String,
    /// envira version and machine summary, for reading old logs.
    #[serde(default)]
    pub envira: String,
    #[serde(default)]
    pub machine: String,
    pub started: String,
    pub finished: Option<String>,
    #[serde(default)]
    pub units: Vec<UnitRecord>,
    /// Why the shell environment was not brought up to date after the units: `retry` does it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_env_error: Option<String>,
    /// Set when saving the run failed: why the record on disk (and the state) is behind this
    /// one, so `retry` may not know what the run did.
    #[serde(skip)]
    pub unrecorded: Option<String>,
}

impl RunRecord {
    pub fn load(paths: &Paths, run_id: &str) -> Result<RunRecord> {
        let f = paths.run_dir(run_id).join("run.toml");
        let text =
            std::fs::read_to_string(&f).with_context(|| format!("reading {}", f.display()))?;
        Ok(toml::from_str(&text)?)
    }

    pub fn save(&self, paths: &Paths, facts: &Facts) -> Result<()> {
        write_atomic(
            &paths.run_dir(&self.id).join("run.toml"),
            toml::to_string_pretty(self)?.as_bytes(),
            facts,
        )
    }

    /// A record that lists every unit of `plan` as `pending`. Outcomes replace the entries as
    /// units finish, so a run that dies midway still shows (and retries) what it never reached.
    pub fn planned(plan: &crate::plan::Plan, id: &str, command: &str) -> RunRecord {
        RunRecord {
            id: id.into(),
            command: command.into(),
            envira: env!("CARGO_PKG_VERSION").into(),
            machine: String::new(),
            started: now_rfc3339(),
            finished: None,
            units: plan
                .units
                .iter()
                .map(|u| UnitRecord {
                    id: u.id.clone(),
                    action: u.action.as_str().into(),
                    via: u.via.clone(),
                    route: u.route.clone(),
                    outcome: "pending".into(),
                    // What an earlier run got through: still known if this one dies first.
                    done_steps: u.resumed.clone(),
                    ..Default::default()
                })
                .collect(),
            shell_env_error: None,
            unrecorded: None,
        }
    }

    /// Ids that did not succeed: failed, blocked, cancelled, skipped after a stop, or never
    /// reached because envira was killed.
    pub fn unfinished(&self) -> Vec<String> {
        self.unfinished_units().map(|u| u.id.clone()).collect()
    }

    pub fn unfinished_units(&self) -> impl Iterator<Item = &UnitRecord> {
        self.units.iter().filter(|u| {
            matches!(
                u.outcome.as_str(),
                "failed" | "blocked" | "cancelled" | "skipped" | "pending"
            )
        })
    }
}

/// Where a revert notes each step it gets through (see `exec::Progress`).
pub fn progress_file(run_dir: &Path, id: &str) -> PathBuf {
    run_dir.join(format!("{id}.steps"))
}

/// Where an apply notes the key of each config step before its command runs (see
/// `exec::Progress`). A run removes these files once its state is saved; one that is left
/// belongs to an apply envira did not live to record.
pub fn applying_file(run_dir: &Path, id: &str) -> PathBuf {
    run_dir.join(format!("{id}.applying"))
}

/// The applies that died midway: (run id, config id, keys of the steps they started).
pub fn unfinished_applies(paths: &Paths) -> Vec<(String, String, Vec<String>)> {
    let mut out = Vec::new();
    for run in list_runs(paths) {
        let dir = paths.run_dir(&run);
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let Some(id) = name.strip_suffix(".applying") else {
                continue;
            };
            let keys = read_journal(&e.path());
            if !keys.is_empty() {
                out.push((run.clone(), id.to_string(), keys));
            }
        }
    }
    out
}

/// Removes the files of [`unfinished_applies`], once a state that has their keys is saved.
pub fn clear_unfinished_applies(paths: &Paths) {
    for run in list_runs(paths) {
        let Ok(rd) = std::fs::read_dir(paths.run_dir(&run)) else {
            continue;
        };
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().ends_with(".applying") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// Removes `<run>/<id>.applying` journals for `ids` across all runs.
pub fn clear_unfinished_applies_for(paths: &Paths, ids: &[String]) -> Result<()> {
    for run in list_runs(paths) {
        let dir = paths.run_dir(&run);
        if !dir.is_dir() {
            continue;
        }
        for id in ids {
            let path = applying_file(&dir, id);
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
            }
        }
    }
    Ok(())
}

/// The steps noted in a progress file, in order.
pub fn read_progress(run_dir: &Path, id: &str) -> Vec<String> {
    read_journal(&progress_file(run_dir, id))
}

/// A journal of JSON strings, one per line.
fn read_journal(path: &Path) -> Vec<String> {
    use std::io::Read;
    let mut text = String::new();
    if let Ok(f) = open_to_read(path) {
        // Step labels: far below this.
        let _ = f.take(1 << 20).read_to_string(&mut text);
    }
    text.lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// The last `n` lines of a log, reading at most the last `max` bytes of it: a long build log
/// is never loaded whole to show its end.
pub fn tail_lines(path: &Path, n: usize, max: u64) -> std::io::Result<Vec<String>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = open_to_read(path)?;
    let len = f.metadata()?.len();
    let start = len.saturating_sub(max);
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    f.take(max).read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().collect();
    if start > 0 && !lines.is_empty() {
        // Starts mid-line.
        lines.remove(0);
    }
    Ok(lines[lines.len().saturating_sub(n)..]
        .iter()
        .map(|l| l.to_string())
        .collect())
}

/// Run ids sorted newest first.
pub fn list_runs(paths: &Paths) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(paths.logs_dir())
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v.reverse();
    v
}

/// Removes all but the newest `keep` run directories.
pub fn prune_runs(paths: &Paths, keep: usize) {
    for old in list_runs(paths).into_iter().skip(keep) {
        let _ = std::fs::remove_dir_all(paths.run_dir(&old));
    }
}

pub fn now_rfc3339() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

/// A timestamp id; runs started within the same second get `-02`, `-03`, ... so the ids
/// stay unique and still sort by start time.
pub fn new_run_id(paths: &Paths) -> String {
    let base = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    std::iter::once(base.clone())
        .chain((2..).map(|n| format!("{base}-{n:02}")))
        .find(|id| !paths.run_dir(id).exists())
        .expect("unbounded candidates")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_env_paths_are_resolved_against_starting_dir() {
        let facts = Facts::sample(Path::new("/home/user"));
        let cwd = Path::new("/work/project");
        let get = |pairs: &[(&str, &str)]| {
            let map: BTreeMap<String, std::ffi::OsString> = pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), std::ffi::OsString::from(v)))
                .collect();
            move |var: &str| map.get(var).cloned()
        };

        let p = Paths::from_env(
            &facts,
            Some(cwd),
            get(&[
                ("ENVIRA_STATE_DIR", "./state"),
                ("ENVIRA_CONFIG_DIR", "cfg"),
                ("ENVIRA_CACHE_DIR", "../cache"),
            ]),
        );
        assert_eq!(p.state_dir, Path::new("/work/project/state"));
        assert_eq!(p.config_dir, Path::new("/work/project/cfg"));
        assert_eq!(p.cache_dir, Path::new("/work/project/../cache"));
        assert!(p.state_dir.is_absolute());
        assert!(p.config_dir.is_absolute());
        assert!(p.cache_dir.is_absolute());

        // Relative XDG_* variables are resolved too; empty ENVIRA_STATE_DIR falls through.
        let p = Paths::from_env(
            &facts,
            Some(cwd),
            get(&[("ENVIRA_STATE_DIR", ""), ("XDG_STATE_HOME", "./xdg")]),
        );
        assert_eq!(p.state_dir, Path::new("/work/project/xdg/envira"));

        // Absolute paths stay as given.
        let p = Paths::from_env(
            &facts,
            Some(cwd),
            get(&[("ENVIRA_STATE_DIR", "/var/state")]),
        );
        assert_eq!(p.state_dir, Path::new("/var/state"));
    }

    #[test]
    fn run_files_are_not_opened_through_what_is_already_there() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let facts = Facts::sample(dir.path());
        let other = dir.path().join("other");
        std::fs::write(&other, "keep").unwrap();
        let link = dir.path().join("u.log");
        std::os::unix::fs::symlink(&other, &link).unwrap();
        assert!(open_run_file(&link, false, &facts).is_err());
        assert!(open_run_file(&link, true, &facts).is_err());
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "keep");
        // A FIFO nobody reads: an error at once, not a wait.
        let fifo = dir.path().join("f.steps");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: plain syscall on a valid C string.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(open_run_file(&fifo, true, &facts).is_err());
        // A regular file: emptied for a log, appended to for progress.
        let f = dir.path().join("x.log");
        std::fs::write(&f, "old\n").unwrap();
        open_run_file(&f, true, &facts)
            .unwrap()
            .write_all(b"more\n")
            .unwrap();
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "old\nmore\n");
        drop(open_run_file(&f, false, &facts).unwrap());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "");
        // A hard link to another file: refused before anything is emptied or written.
        let hard = dir.path().join("h.log");
        std::fs::hard_link(&other, &hard).unwrap();
        assert!(open_run_file(&hard, false, &facts).is_err());
        assert!(open_run_file(&hard, true, &facts).is_err());
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "keep");
        // Readers of the run dir do not wait on a FIFO either.
        let steps = dir.path().join("u.steps");
        let c = std::ffi::CString::new(steps.to_str().unwrap()).unwrap();
        // SAFETY: plain syscall on a valid C string.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(read_progress(dir.path(), "u").is_empty());
        assert!(tail_lines(&steps, 5, 1 << 20).is_err());
    }

    #[test]
    fn a_fifo_at_the_locks_is_an_error_not_a_wait() {
        let dir = tempfile::tempdir().unwrap();
        let facts = Facts::sample(dir.path());
        let paths = Paths {
            state_dir: dir.path().join("s"),
            config_dir: dir.path().join("c"),
            cache_dir: dir.path().join("k"),
        };
        std::fs::create_dir_all(&paths.state_dir).unwrap();
        for name in ["lock", "state.lock"] {
            let c = std::ffi::CString::new(paths.state_dir.join(name).to_str().unwrap()).unwrap();
            // SAFETY: plain syscall on a valid C string.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        }
        assert!(RunLock::acquire(&paths, &facts).is_err());
        assert!(State::update(&paths, &facts, |_| {}).is_err());
        // `log` asking which run is going on does not wait on it either.
        assert_eq!(active_run(&paths), None);
    }

    #[test]
    fn the_active_run_is_the_one_marked_while_the_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let facts = Facts::sample(dir.path());
        let paths = Paths {
            state_dir: dir.path().join("s"),
            config_dir: dir.path().join("c"),
            cache_dir: dir.path().join("k"),
        };
        assert_eq!(active_run(&paths), None);
        let lock = RunLock::acquire(&paths, &facts).unwrap();
        // Held, but by something that is not a run (adopt): no run is going on.
        assert_eq!(active_run(&paths), None);
        lock.mark_run("20261128-120000");
        assert_eq!(active_run(&paths).as_deref(), Some("20261128-120000"));
        drop(lock);
        // The id stays in the file, but nobody holds the lock: that run is over. (A child that
        // another test forks at this moment holds a copy of the lock until it execs.)
        let over = (0..400).any(|_| {
            let none = active_run(&paths).is_none();
            if !none {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            none
        });
        assert!(over);
        // The next holder empties it.
        let lock = RunLock::acquire(&paths, &facts).unwrap();
        assert_eq!(active_run(&paths), None);
        lock.mark_run("20261128-130000");
        assert_eq!(active_run(&paths).as_deref(), Some("20261128-130000"));
    }

    #[test]
    fn updates_keep_what_a_run_saved_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let facts = Facts::sample(dir.path());
        let paths = Paths {
            state_dir: dir.path().join("s"),
            config_dir: dir.path().join("c"),
            cache_dir: dir.path().join("k"),
        };
        // A dashboard read the state, then a run finished and saved its records.
        let stale = State::default();
        let mut run = State::default();
        run.tools.insert(
            "bat".into(),
            ToolRecord {
                entry: None,
                method: Some("apt".into()),
                scope: None,
                version: None,
                installed_at: Some("t".into()),
                last_result: LastResult::Ok,
                last_error: None,
                last_run: Some("r1".into()),
            },
        );
        run.last_run = Some("r1".into());
        run.save_run(&paths, &facts).unwrap();
        // The dashboard keeps a bundle: a change to what is on disk now.
        let kept = vec!["base".to_string()];
        let st = State::update(&paths, &facts, |st| st.bundles = kept).unwrap();
        assert!(stale.tools.is_empty());
        let disk = State::load(&paths).unwrap().unwrap();
        assert_eq!(disk.bundles, ["base"]);
        assert!(disk.tools.contains_key("bat"));
        assert_eq!(disk.last_run.as_deref(), Some("r1"));
        assert_eq!(st.tools.len(), 1);
    }

    #[test]
    fn tails_read_only_the_end() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("x.log");
        let text: String = (0..10_000).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&f, &text).unwrap();
        assert_eq!(
            tail_lines(&f, 2, 1 << 20).unwrap(),
            ["line 9998", "line 9999"]
        );
        // 100 bytes from the end: the cut first line is dropped.
        let t = tail_lines(&f, 1000, 100).unwrap();
        assert_eq!(t.last().unwrap(), "line 9999");
        assert!(t.iter().all(|l| l.starts_with("line ")) && t.len() < 12);
        assert_eq!(tail_lines(&f, 3, 1 << 20).unwrap().len(), 3);
        assert!(tail_lines(&d.path().join("none"), 3, 100).is_err());
    }

    #[test]
    fn round_trip_and_desired() {
        let dir = tempfile::tempdir().unwrap();
        let facts = Facts::sample(dir.path());
        let paths = Paths {
            state_dir: dir.path().join("s"),
            config_dir: dir.path().join("c"),
            cache_dir: dir.path().join("k"),
        };
        assert!(State::load(&paths).unwrap().is_none());

        let mut st = State {
            bundles: vec!["terminal".into()],
            exclude: vec!["herdr".into()],
            ..Default::default()
        };
        st.include.push("codex".into());
        st.tools.insert(
            "bat".into(),
            ToolRecord {
                entry: None,
                method: Some("apt".into()),
                scope: Some(Scope::System),
                version: Some("0.24.0".into()),
                installed_at: Some(now_rfc3339()),
                last_result: LastResult::Ok,
                last_error: None,
                last_run: None,
            },
        );
        st.save(&paths, &facts).unwrap();
        let back = State::load(&paths).unwrap().unwrap();
        assert!(back.is_managed("bat"));
        assert!(!back.is_managed("yazi"));

        let cat: Catalog =
            toml::from_str("[bundles.terminal]\nitems=[\"bat\",\"herdr\"]\n").unwrap();
        let d = back.desired(&cat);
        assert_eq!(d.into_iter().collect::<Vec<_>>(), vec!["bat", "codex"]);
    }

    #[test]
    fn run_saves_keep_selection_changes_made_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let facts = Facts::sample(dir.path());
        let paths = Paths {
            state_dir: dir.path().join("s"),
            config_dir: dir.path().join("c"),
            cache_dir: dir.path().join("k"),
        };
        let mut run = State {
            bundles: vec!["base".into()],
            ..Default::default()
        };
        run.save(&paths, &facts).unwrap();
        // Another envira subscribes a bundle while the run is going.
        let mut other = State::load(&paths).unwrap().unwrap();
        other.bundles.push("terminal".into());
        other.save(&paths, &facts).unwrap();
        run.last_run = Some("r1".into());
        run.save_run(&paths, &facts).unwrap();
        let disk = State::load(&paths).unwrap().unwrap();
        assert_eq!(disk.bundles, vec!["base", "terminal"]);
        assert_eq!(disk.last_run.as_deref(), Some("r1"));
    }

    #[test]
    fn an_apply_that_died_midway_leaves_its_changes_to_envira() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            state_dir: dir.path().join("s"),
            config_dir: dir.path().join("c"),
            cache_dir: dir.path().join("k"),
        };
        assert!(State::load(&paths).unwrap().is_none());
        let run = paths.run_dir("20260101-000000");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(applying_file(&run, "cfg"), "\"a\"\n\"b\"\n").unwrap();
        // Even before any state was saved: the config's changes are envira's to undo.
        let st = State::load(&paths).unwrap().unwrap();
        let rec = &st.configs["cfg"];
        assert_eq!(rec.changed, Some(vec!["a".to_string(), "b".to_string()]));
        assert_eq!(rec.last_result, LastResult::Failed);
        assert_eq!(st.config_changes()["cfg"].as_ref().unwrap().len(), 2);
        // Added to a record that has some already, once each.
        let facts = Facts::sample(dir.path());
        let mut st = State::default();
        st.configs.insert(
            "cfg".into(),
            ConfigRecord {
                changed: Some(vec!["b".into(), "c".into()]),
                ..rec.clone()
            },
        );
        st.save(&paths, &facts).unwrap();
        let back = State::load(&paths).unwrap().unwrap();
        assert_eq!(
            back.configs["cfg"].changed.as_ref().unwrap(),
            &["b", "c", "a"]
        );
        clear_unfinished_applies(&paths);
        assert!(unfinished_applies(&paths).is_empty());
        assert_eq!(
            State::load(&paths).unwrap().unwrap().configs["cfg"]
                .changed
                .as_ref()
                .unwrap(),
            &["b", "c"]
        );
    }

    #[test]
    fn forgetting_a_config_retires_its_applying_journals_across_runs() {
        let dir = tempfile::tempdir().unwrap();
        let facts = Facts::sample(dir.path());
        let paths = Paths {
            state_dir: dir.path().join("s"),
            config_dir: dir.path().join("c"),
            cache_dir: dir.path().join("k"),
        };
        let r1 = paths.run_dir("20260101-000000");
        let r2 = paths.run_dir("20260102-000000");
        std::fs::create_dir_all(&r1).unwrap();
        std::fs::create_dir_all(&r2).unwrap();
        // A stray non-directory entry in logs/ must not break journal cleanup.
        std::fs::write(paths.logs_dir().join("notes.txt"), "hi").unwrap();
        std::fs::write(applying_file(&r1, "ienv"), "\"k1\"\n").unwrap();
        std::fs::write(applying_file(&r2, "ienv"), "\"k2\"\n").unwrap();
        std::fs::write(applying_file(&r2, "other"), "\"k3\"\n").unwrap();

        let st = State::forget_configs(&paths, &facts, &["ienv".into()]).unwrap();
        assert!(!st.configs.contains_key("ienv"));
        assert!(st.configs.contains_key("other"));

        let reloaded = State::load(&paths).unwrap().unwrap();
        assert!(!reloaded.configs.contains_key("ienv"));
        assert_eq!(
            reloaded.configs["other"].changed,
            Some(vec!["k3".to_string()])
        );
        assert!(!applying_file(&r1, "ienv").exists());
        assert!(!applying_file(&r2, "ienv").exists());
        assert!(applying_file(&r2, "other").exists());
    }

    #[test]
    fn corrupt_state_is_moved_aside() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            state_dir: dir.path().join("s"),
            config_dir: dir.path().join("c"),
            cache_dir: dir.path().join("k"),
        };
        std::fs::create_dir_all(&paths.state_dir).unwrap();
        std::fs::write(paths.state_file(), "bundles = [\"base\"\ntools = {").unwrap();
        let err = format!("{:#}", State::load(&paths).unwrap_err());
        assert!(err.contains("moved it to"), "{err}");
        assert!(!paths.state_file().exists());
        let kept: Vec<_> = std::fs::read_dir(&paths.state_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().into_string().unwrap())
            .filter(|n| n.starts_with("state.toml.broken-"))
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        // The next start begins fresh.
        assert!(State::load(&paths).unwrap().is_none());
    }

    #[test]
    fn only_one_run_holds_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let facts = Facts::sample(dir.path());
        let paths = Paths {
            state_dir: dir.path().join("s"),
            config_dir: dir.path().join("c"),
            cache_dir: dir.path().join("k"),
        };
        let held = RunLock::acquire(&paths, &facts).unwrap();
        let err = format!("{:#}", RunLock::acquire(&paths, &facts).unwrap_err());
        assert!(err.contains("another envira run"), "{err}");
        // self-update with another state dir: the binary is still in use.
        let other = Paths {
            state_dir: dir.path().join("s2"),
            ..paths.clone()
        };
        let err = format!(
            "{:#}",
            RunLock::acquire_exclusive(&other, &facts).unwrap_err()
        );
        assert!(err.contains("using this binary"), "{err}");
        drop(held);
        // Tests running in parallel fork children; between fork and exec a child briefly holds
        // a copy of the descriptor (O_CLOEXEC closes it only at exec), so allow a short wait.
        let free = (0..50).any(|_| {
            RunLock::acquire(&paths, &facts).is_ok()
                || (
                    std::thread::sleep(std::time::Duration::from_millis(10)),
                    false,
                )
                    .1
        });
        assert!(free, "lock still held after drop");
    }

    #[test]
    fn run_ids_within_one_second_are_unique_and_ordered() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            state_dir: dir.path().join("s"),
            config_dir: dir.path().join("c"),
            cache_dir: dir.path().join("k"),
        };
        let mut ids = Vec::new();
        for _ in 0..3 {
            let id = new_run_id(&paths);
            std::fs::create_dir_all(paths.run_dir(&id)).unwrap();
            ids.push(id);
        }
        // Possible second boundary between calls; uniqueness and order hold either way.
        let mut sorted = ids.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted, ids);
    }

    #[test]
    fn run_records_and_pruning() {
        let dir = tempfile::tempdir().unwrap();
        let facts = Facts::sample(dir.path());
        let paths = Paths {
            state_dir: dir.path().into(),
            config_dir: dir.path().into(),
            cache_dir: dir.path().into(),
        };
        for id in ["20260101-000000", "20260102-000000", "20260103-000000"] {
            let mut r = RunRecord {
                id: id.into(),
                ..Default::default()
            };
            r.units.push(UnitRecord {
                id: "gh".into(),
                action: "install".into(),
                via: "github-release".into(),
                outcome: "failed".into(),
                seconds: 1.0,
                ..Default::default()
            });
            r.save(&paths, &facts).unwrap();
        }
        assert_eq!(list_runs(&paths)[0], "20260103-000000");
        prune_runs(&paths, 2);
        assert_eq!(list_runs(&paths).len(), 2);
        assert_eq!(
            RunRecord::load(&paths, "20260103-000000")
                .unwrap()
                .unfinished(),
            vec!["gh"]
        );
    }
}
