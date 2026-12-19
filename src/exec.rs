//! Executes a plan, several units at a time. A unit starts once its dependencies succeeded and
//! the shared resources it uses (see [`lanes`]) are free; a failure blocks only the units that
//! depend on it. State and the run record are written after every unit.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::stream::{FuturesUnordered, StreamExt};
use tokio::sync::{mpsc, watch};

use crate::catalog::Catalog;
use crate::diagnose::diagnose;
use crate::facts::Facts;
use crate::plan::{Action, Kind, Plan, Unit, UnitStep};
use crate::runner::{Runner, StreamEnd};
use crate::shellenv;
use crate::state::{
    self, ConfigRecord, LastResult, Paths, RunRecord, Scope, State, ToolRecord, UnitRecord,
};
use crate::status::{check_passes, probe_config, probe_tool};

const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
/// Default wall-clock limit of one step (source builds such as ripgrep or yazi take minutes).
pub const STEP_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub const RETRIES: u32 = 2;
pub const RETRY_DELAY: Duration = Duration::from_secs(5);
/// Default number of units that run at the same time.
pub const JOBS: usize = 4;
const KEEP_RUNS: usize = 20;
/// Output lines of a step that may wait to be logged; beyond that the step waits on its pipe.
const LINE_BUFFER: usize = 1024;
/// Bytes of log lines that may wait for a slow reader of the events (a stalled pipe or
/// terminal); past that they are only in the log files.
const QUEUED_BYTES: usize = 4 << 20;
/// What a queued line costs besides its text: the event and the string's header.
const LINE_COST: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Ok {
        version: Option<String>,
    },
    Failed(String),
    Blocked(String),
    Cancelled,
    /// Not started because the run was stopped.
    Skipped,
}

impl Outcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Ok { .. } => "ok",
            Outcome::Failed(_) => "failed",
            Outcome::Blocked(_) => "blocked",
            Outcome::Cancelled => "cancelled",
            Outcome::Skipped => "skipped",
        }
    }

    pub fn detail(&self) -> Option<String> {
        match self {
            Outcome::Ok { version } => version.clone(),
            Outcome::Failed(e) => Some(e.clone()),
            Outcome::Blocked(d) => Some(format!("needs {d}")),
            Outcome::Cancelled | Outcome::Skipped => None,
        }
    }

    fn succeeded(&self) -> bool {
        matches!(self, Outcome::Ok { .. })
    }
}

#[derive(Debug, Clone)]
pub enum Event {
    UnitStarted(usize),
    /// A log line of a unit (`[envira] ...` lines come from envira itself).
    Line(usize, String),
    UnitFinished(usize, Outcome, Duration),
    /// Shell environment regenerated: the files written, or an error.
    ShellEnv(Result<Vec<String>, String>),
    Finished(RunRecord),
    /// A message for whoever watches the run, from the front end itself (a signal arrived).
    Notice(String),
}

/// The sending side of a run's events. Log lines waiting for a slow reader are capped at
/// `QUEUED_BYTES`: past that a line is left out (it is in the unit's log file) and the reader is
/// told how many it missed, before the unit's next line or its end. The executor never waits
/// for the reader. Other events are always delivered: there are a few per unit.
#[derive(Clone)]
pub struct EventTx {
    tx: mpsc::UnboundedSender<Event>,
    queued: Arc<AtomicUsize>,
    /// Lines left out per unit, not reported yet.
    missed: Arc<std::sync::Mutex<BTreeMap<usize, usize>>>,
    cap: usize,
}

/// The receiving side of [`EventTx`].
pub struct EventRx {
    rx: mpsc::UnboundedReceiver<Event>,
    queued: Arc<AtomicUsize>,
}

/// A channel for a run's events.
pub fn events() -> (EventTx, EventRx) {
    events_with_cap(QUEUED_BYTES)
}

fn events_with_cap(cap: usize) -> (EventTx, EventRx) {
    let (tx, rx) = mpsc::unbounded_channel();
    let queued = Arc::new(AtomicUsize::new(0));
    (
        EventTx {
            tx,
            queued: queued.clone(),
            missed: Default::default(),
            cap,
        },
        EventRx { rx, queued },
    )
}

fn line_cost(l: &str) -> usize {
    l.len() + LINE_COST
}

impl EventTx {
    pub fn send(&self, ev: Event) {
        match ev {
            Event::Line(i, l) => {
                let cost = line_cost(&l);
                if self.queued.load(Ordering::Acquire) + cost > self.cap {
                    *self.missed.lock().unwrap().entry(i).or_default() += 1;
                    return;
                }
                self.report_missed(i);
                self.queue_line(i, l);
            }
            Event::UnitFinished(i, ..) => {
                self.report_missed(i);
                let _ = self.tx.send(ev);
            }
            ev => {
                let _ = self.tx.send(ev);
            }
        }
    }

    fn queue_line(&self, i: usize, l: String) {
        let cost = line_cost(&l);
        self.queued.fetch_add(cost, Ordering::AcqRel);
        if self.tx.send(Event::Line(i, l)).is_err() {
            self.queued.fetch_sub(cost, Ordering::AcqRel);
        }
    }

    /// A line saying how many lines of unit `i` were left out since its last delivered one.
    fn report_missed(&self, i: usize) {
        let n = self.missed.lock().unwrap().remove(&i).unwrap_or(0);
        if n > 0 {
            self.queue_line(
                i,
                format!(
                    "[envira] {n} lines not shown here (the display fell behind); the log has them"
                ),
            );
        }
    }
}

impl EventRx {
    pub async fn recv(&mut self) -> Option<Event> {
        let ev = self.rx.recv().await;
        self.took(ev.as_ref());
        ev
    }

    pub fn try_recv(&mut self) -> Result<Event, mpsc::error::TryRecvError> {
        let ev = self.rx.try_recv();
        self.took(ev.as_ref().ok());
        ev
    }

    pub fn blocking_recv(&mut self) -> Option<Event> {
        let ev = self.rx.blocking_recv();
        self.took(ev.as_ref());
        ev
    }

    fn took(&self, ev: Option<&Event>) {
        if let Some(Event::Line(_, l)) = ev {
            let cost = line_cost(l);
            let _ = self
                .queued
                .try_update(Ordering::AcqRel, Ordering::Acquire, |q| {
                    Some(q.saturating_sub(cost))
                });
        }
    }
}

/// Control messages from the UI.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Control {
    /// Incremented to cancel the units that are running now.
    pub cancel_seq: u32,
    /// Do not start further units.
    pub stop: bool,
}

pub struct ExecCtx {
    pub catalog: Arc<Catalog>,
    pub facts: Arc<Facts>,
    pub paths: Paths,
    pub runner: Arc<dyn Runner>,
    pub run_id: String,
    pub command: String,
    /// Regenerate the managed shell environment at the end.
    pub shell_env: bool,
    /// A step still running after this long is stopped and fails.
    pub step_timeout: Duration,
    /// Extra attempts for a step that failed for a transient reason (network, busy apt).
    pub retries: u32,
    /// Wait before the first retry; later ones wait longer.
    pub retry_delay: Duration,
    /// Units that may run at the same time; 1 runs them one by one in plan order.
    pub jobs: usize,
}

/// Lanes a catalog entry may declare.
pub const LANES: &[&str] = &["packages", "pipx", "npm", "build", "config"];

/// Shared resources a unit uses that do not tolerate two users at once; units with a lane in
/// common run one after the other. They come from the words of its commands and from the `lanes`
/// its catalog entry declares (installers that call npm or apt themselves).
/// - `packages`: the system package manager's lock (apt, dnf, pacman, zypper), also taken by
///   system-scope scripts such as get.docker.com that call it themselves.
/// - `pipx`: concurrent pipx installs race to create its shared venv; pip shares the lane.
/// - `npm`: `npm install -g` does not lock the global prefix.
/// - `build`: cargo, go and make builds would fight over the CPUs.
/// - `config`: config actions edit shared files (rc files, settings).
pub fn lanes(cat: &Catalog, unit: &Unit) -> BTreeSet<&'static str> {
    let mut lanes = BTreeSet::new();
    let declared = cat
        .tools
        .get(&unit.id)
        .into_iter()
        .flat_map(|t| &t.install)
        .filter(|e| e.method.as_deref().unwrap_or("run") == unit.via)
        .flat_map(|e| &e.lanes);
    for l in declared {
        lanes.extend(LANES.iter().find(|k| **k == l.as_str()));
    }
    if unit.kind == Kind::Config {
        lanes.insert("config");
    }
    if unit.scope == Scope::System && matches!(unit.via.as_str(), "script" | "run") {
        lanes.insert("packages");
    }
    let words = unit
        .steps
        .iter()
        .filter_map(|s| s.cmd.as_deref())
        .flat_map(|c| c.split(|c: char| c.is_whitespace() || "();&|".contains(c)));
    for w in words {
        let lane = match w.rsplit('/').next().unwrap_or(w) {
            "apt" | "apt-get" | "dpkg" | "add-apt-repository" | "dnf" | "yum" | "rpm"
            | "pacman" | "makepkg" | "zypper" | "snap" | "brew" => "packages",
            "pipx" | "pip" | "pip3" => "pipx",
            "npm" => "npm",
            "cargo" | "go" | "make" => "build",
            _ => continue,
        };
        lanes.insert(lane);
    }
    lanes
}

pub async fn execute(
    plan: Plan,
    ctx: ExecCtx,
    mut state: State,
    tx: EventTx,
    ctl: watch::Receiver<Control>,
) -> (RunRecord, State) {
    let run_dir = ctx.paths.run_dir(&ctx.run_id);
    let start_seq = ctl.borrow().cancel_seq;
    let mut record = RunRecord::planned(&plan, &ctx.run_id, &ctx.command);
    record.machine = ctx.facts.summary();
    // Nothing changes the machine before the run is on disk, with state pointing at it: a run
    // that dies midway must be one `retry` can resume.
    let recorded = state::create_dir_all_owned(&run_dir, &ctx.facts)
        .and_then(|_| record.save(&ctx.paths, &ctx.facts))
        .and_then(|_| {
            let mut next = state.clone();
            next.last_run = Some(ctx.run_id.clone());
            next.save_run(&ctx.paths, &ctx.facts)?;
            state = next;
            Ok(())
        });
    if let Err(e) = recorded {
        let why = format!("not started: the run cannot be recorded ({e:#})");
        tx.send(Event::Notice(why.clone()));
        for u in &mut record.units {
            u.outcome = "failed".into();
            u.detail = Some(why.clone());
        }
        record.finished = Some(state::now_rfc3339());
        record.unrecorded = Some(format!("{e:#}"));
        tx.send(Event::Finished(record.clone()));
        return (record, state);
    }
    // Logs can hold whatever installers print; keep them private to the user.
    let _ = std::fs::set_permissions(
        ctx.paths.logs_dir(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    );
    let mut ok: BTreeSet<String> = BTreeSet::new();
    let mut bad: BTreeSet<String> = BTreeSet::new();
    let unit_lanes: Vec<_> = plan.units.iter().map(|u| lanes(&ctx.catalog, u)).collect();
    let mut busy: BTreeSet<&str> = BTreeSet::new();
    let mut waiting: Vec<usize> = (0..plan.units.len()).collect();
    let mut running = FuturesUnordered::new();
    let (ctx_ref, tx_ref, run_dir_ref) = (&ctx, &tx, &run_dir);

    loop {
        // Settle what can no longer run, then start, in plan order, what may run now.
        let mut i = 0;
        while i < waiting.len() {
            let idx = waiting[i];
            let unit = &plan.units[idx];
            let settled = if let Some(e) = &record.unrecorded {
                // Without a record, `retry` would not know what further units did.
                Some(Outcome::Failed(format!(
                    "not started: the run cannot be recorded ({e})"
                )))
            } else if ctl.borrow().stop {
                Some(Outcome::Skipped)
            } else {
                unit.deps
                    .iter()
                    .find(|d| bad.contains(*d))
                    .map(|d| Outcome::Blocked(d.clone()))
            };
            if let Some(outcome) = settled {
                waiting.remove(i);
                bad.insert(unit.id.clone());
                finish_unit(
                    &ctx,
                    &tx,
                    &mut state,
                    &mut record,
                    idx,
                    unit,
                    outcome,
                    Trail::default(),
                    Duration::ZERO,
                );
                continue;
            }
            let ready = running.len() < ctx.jobs.max(1)
                && unit.deps.iter().all(|d| ok.contains(d))
                && unit_lanes[idx].is_disjoint(&busy);
            if !ready {
                i += 1;
                continue;
            }
            waiting.remove(i);
            busy.extend(unit_lanes[idx].iter().copied());
            // A cancel from here on is for this unit: whoever watches saw it start, also when
            // the cancel arrives before the unit has opened its log.
            let base_seq = ctl.borrow().cancel_seq;
            tx.send(Event::UnitStarted(idx));
            let mut uctl = ctl.clone();
            running.push(async move {
                let started = Instant::now();
                let (outcome, trail) =
                    run_unit(idx, unit, ctx_ref, tx_ref, &mut uctl, base_seq, run_dir_ref).await;
                (idx, outcome, trail, started.elapsed())
            });
        }
        let Some((idx, outcome, trail, elapsed)) = running.next().await else {
            // Nothing runs, so nothing waiting can become ready: a dependency outside the plan.
            for idx in waiting.drain(..) {
                let unit = &plan.units[idx];
                let dep = unit.deps.iter().find(|d| !ok.contains(*d)).cloned();
                let outcome = Outcome::Blocked(dep.unwrap_or_default());
                finish_unit(
                    &ctx,
                    &tx,
                    &mut state,
                    &mut record,
                    idx,
                    unit,
                    outcome,
                    Trail::default(),
                    Duration::ZERO,
                );
            }
            break;
        };
        for l in &unit_lanes[idx] {
            busy.remove(l);
        }
        let unit = &plan.units[idx];
        if outcome.succeeded() {
            ok.insert(unit.id.clone());
        } else {
            bad.insert(unit.id.clone());
        }
        finish_unit(
            &ctx,
            &tx,
            &mut state,
            &mut record,
            idx,
            unit,
            outcome,
            trail,
            elapsed,
        );
    }
    drop(running);

    if ctx.shell_env {
        // Not after the run was cancelled, nor on until a cancel during it (its detection
        // probes run first; the files are written at once at the end).
        let mut ctl = ctl.clone();
        let base = ctl.borrow().cancel_seq;
        let r = if ctl.borrow().stop && base != start_seq {
            None
        } else {
            unless_cancelled(regenerate_shell_env(&ctx), &mut ctl, base).await
        };
        let r = r.unwrap_or_else(|| {
            Err("not updated: the run was cancelled; `envira env` updates it".into())
        });
        record.shell_env_error = r.as_ref().err().cloned();
        tx.send(Event::ShellEnv(r));
    }
    state.mark_all_seen(&ctx.catalog);
    state.last_run = Some(ctx.run_id.clone());
    record.finished = Some(state::now_rfc3339());
    if let Err(e) = state
        .save_run(&ctx.paths, &ctx.facts)
        .and_then(|_| record.save(&ctx.paths, &ctx.facts))
        && record.unrecorded.is_none()
    {
        tx.send(Event::Notice(format!("the run cannot be recorded: {e:#}")));
        record.unrecorded = Some(format!("{e:#}"));
    } else if record.unrecorded.is_none() {
        // The state just saved has the keys of every apply that ran, this run's and those of
        // runs that died (added when it was loaded).
        state::clear_unfinished_applies(&ctx.paths);
    }
    state::prune_runs(&ctx.paths, KEEP_RUNS);
    tx.send(Event::Finished(record.clone()));
    (record, state)
}

/// The steps a unit got through ([`step_id`]), starting with those an earlier run got through
/// (`resumed`). A revert also appends each to `<run dir>/<id>.steps` (a JSON string per line)
/// as it ends: if envira dies midway, `retry` still knows where it stopped. An apply notes the
/// key of each step in `<run dir>/<id>.applying` before its command runs: if envira dies
/// midway, the next load of the state still has the change as envira's.
struct Progress {
    done: Vec<String>,
    /// Keys of the config steps whose command ran (a failed one may have changed part).
    ran: Vec<String>,
    file: Option<std::fs::File>,
    applying: Option<std::fs::File>,
}

/// How progress names a step: a config step by its key, as labels repeat; an install step by
/// its label, matched against the route it resumes on.
fn step_id(step: &UnitStep) -> &str {
    if step.key.is_empty() {
        &step.label
    } else {
        &step.key
    }
}

impl Progress {
    /// A revert that cannot keep its progress file does not start: if envira died midway,
    /// `retry` would undo again what it already undid.
    fn new(unit: &Unit, run_dir: &std::path::Path, facts: &Facts) -> Result<Progress> {
        let mut file = None;
        if unit.action == Action::Revert {
            let path = state::progress_file(run_dir, &unit.id);
            let mut f = state::open_run_file(&path, false, facts)
                .with_context(|| format!("cannot record progress in {}", path.display()))?;
            // What it inherited, in one write: a crash halfway must not leave a shorter
            // progress than the record already has.
            let text: String = unit.resumed.iter().map(|l| journal_line(l)).collect();
            if !text.is_empty() {
                f.write_all(text.as_bytes())
                    .and_then(|_| f.sync_data())
                    .with_context(|| format!("cannot record progress in {}", path.display()))?;
            }
            file = Some(f);
        }
        let mut applying = None;
        if unit.kind == Kind::Config && unit.action != Action::Revert {
            let path = state::applying_file(run_dir, &unit.id);
            applying = Some(
                state::open_run_file(&path, true, facts)
                    .with_context(|| format!("cannot record progress in {}", path.display()))?,
            );
        }
        Ok(Progress {
            done: unit.resumed.clone(),
            ran: vec![],
            file,
            applying,
        })
    }

    /// Adds a step it got through; an error when the progress file cannot take it.
    fn step(&mut self, step: &UnitStep) -> std::io::Result<()> {
        let id = step_id(step);
        self.done.push(id.to_string());
        if let Some(f) = &mut self.file {
            f.write_all(journal_line(id).as_bytes())?;
            f.sync_data()?;
        }
        Ok(())
    }

    /// Notes that the command of a config step is about to run; an error when an apply cannot
    /// note it on disk (the step then does not run).
    fn running(&mut self, step: &UnitStep) -> std::io::Result<()> {
        if step.key.is_empty() {
            return Ok(());
        }
        self.ran.push(step.key.clone());
        if let Some(f) = &mut self.applying {
            f.write_all(journal_line(&step.key).as_bytes())?;
            f.sync_data()?;
        }
        Ok(())
    }
}

fn journal_line(label: &str) -> String {
    serde_json::to_string(label).unwrap_or_default() + "\n"
}

/// A revert whose progress cannot be recorded stops after the step it just got through.
fn progress_lost<F: Fn(String)>(emit: &F, label: &str, e: std::io::Error) -> Outcome {
    let m = format!("cannot record progress after {label} ({e}); stopped");
    emit(format!("[envira] {m}"));
    Outcome::Failed(m)
}

/// What a unit leaves for its run record besides its outcome.
#[derive(Default)]
struct Trail {
    /// The last diagnosis hint.
    hint: Option<String>,
    /// The steps it got through ([`step_id`]).
    done_steps: Vec<String>,
    /// Keys of the config steps whose command ran: an apply records them as envira's changes.
    ran: Vec<String>,
}

/// Records how a unit ended in the state and the run record, saves both, and reports it.
#[allow(clippy::too_many_arguments)]
fn finish_unit(
    ctx: &ExecCtx,
    tx: &EventTx,
    state: &mut State,
    record: &mut RunRecord,
    idx: usize,
    unit: &Unit,
    outcome: Outcome,
    trail: Trail,
    elapsed: Duration,
) {
    update_state(state, unit, &outcome, &trail, &ctx.run_id);
    let failed = !outcome.succeeded();
    record.units[idx] = UnitRecord {
        id: unit.id.clone(),
        action: unit.action.as_str().into(),
        via: unit.via.clone(),
        route: unit.route.clone(),
        outcome: outcome.as_str().into(),
        detail: outcome.detail(),
        hint: trail.hint.filter(|_| failed),
        seconds: (elapsed.as_secs_f64() * 10.0).round() / 10.0,
        // A unit that did not start keeps what an earlier run got through.
        done_steps: match failed {
            true if trail.done_steps.is_empty() => unit.resumed.clone(),
            true => trail.done_steps,
            false => vec![],
        },
    };
    if let Err(e) = state
        .save_run(&ctx.paths, &ctx.facts)
        .and_then(|_| record.save(&ctx.paths, &ctx.facts))
        && record.unrecorded.is_none()
    {
        tx.send(Event::Notice(format!(
            "the run cannot be recorded ({e:#}): no further units start"
        )));
        record.unrecorded = Some(format!("{e:#}"));
    }
    tx.send(Event::UnitFinished(idx, outcome, elapsed));
}

async fn run_unit(
    idx: usize,
    unit: &Unit,
    ctx: &ExecCtx,
    tx: &EventTx,
    ctl: &mut watch::Receiver<Control>,
    base_seq: u32,
    run_dir: &std::path::Path,
) -> (Outcome, Trail) {
    let log_path = run_dir.join(format!("{}.log", unit.id));
    let log = state::open_run_file(&log_path, false, &ctx.facts).ok();
    let log = Arc::new(std::sync::Mutex::new(log));
    // The last diagnosis hint, kept for the run record.
    let hint: Arc<std::sync::Mutex<Option<String>>> = Default::default();
    let emit = {
        let log = log.clone();
        let hint = hint.clone();
        let tx = tx.clone();
        move |line: String| {
            let line = redact(&line, secrets());
            if let Some(h) = line.strip_prefix("[envira] hint ") {
                *hint.lock().unwrap() = Some(h.to_string());
            }
            if let Some(f) = log.lock().unwrap().as_mut() {
                // One write per line: `writeln!` on the unbuffered file made several.
                let stamped = format!("{} {line}\n", chrono::Local::now().format("%H:%M:%S"));
                let _ = f.write_all(stamped.as_bytes());
            }
            tx.send(Event::Line(idx, line));
        }
    };
    if let Some(f) = log.lock().unwrap().as_mut() {
        let _ = writeln!(
            f,
            "# envira {} · run {} ({}) · {}\n# started {}",
            env!("CARGO_PKG_VERSION"),
            ctx.run_id,
            ctx.command,
            ctx.facts.summary(),
            state::now_rfc3339()
        );
    }
    let started = Instant::now();
    let (outcome, done, ran) = match Progress::new(unit, run_dir, &ctx.facts) {
        Ok(mut p) => (
            run_steps(unit, ctx, &emit, ctl, base_seq, &mut p).await,
            p.done,
            p.ran,
        ),
        Err(e) => {
            emit(format!("[envira] not started: {e:#}"));
            (
                Outcome::Failed(format!("not started: {e:#}")),
                vec![],
                vec![],
            )
        }
    };
    if let Some(f) = log.lock().unwrap().as_mut() {
        let _ = writeln!(
            f,
            "# finished {}{} in {}",
            outcome.as_str(),
            outcome
                .detail()
                .map(|d| format!(": {}", redact(&d, secrets())))
                .unwrap_or_default(),
            crate::commands::fmt_duration(started.elapsed())
        );
    }
    let hint = hint.lock().unwrap().clone();
    (
        outcome,
        Trail {
            hint,
            done_steps: done,
            ran,
        },
    )
}

/// Runs the steps of a unit; `done` gets each step it gets through.
async fn run_steps<F>(
    unit: &Unit,
    ctx: &ExecCtx,
    emit: &F,
    ctl: &mut watch::Receiver<Control>,
    base_seq: u32,
    done: &mut Progress,
) -> Outcome
where
    F: Fn(String) + Clone + Send + 'static,
{
    emit(format!(
        "[envira] {} {} via {} · scope {} · {}",
        unit.action.as_str(),
        unit.id,
        unit.via,
        unit.scope,
        unit.reason
    ));
    let tmp = match tempfile::Builder::new()
        .prefix(&format!("envira-{}-", unit.id))
        .tempdir()
    {
        Ok(t) => t,
        Err(e) => return Outcome::Failed(format!("cannot create temp dir: {e}")),
    };
    state::chown_to_target(tmp.path(), &ctx.facts);
    // A system unit's checks that fail as the user are tried as root: the run has root
    // (`sudo envira`, or sudo authorized up front for the unit's own steps).
    let root = unit.scope == Scope::System && ctx.facts.privilege.can_elevate();

    for (n, step) in unit.steps.iter().enumerate() {
        let label = format!("step {}/{}", n + 1, unit.steps.len());
        // Cancelled during a check or between steps: no further step starts.
        let check = async |c: &str, ctl: &mut watch::Receiver<Control>| {
            let probe = check_passes(ctx.runner.as_ref(), c, CHECK_TIMEOUT, root);
            unless_cancelled(probe, ctl, base_seq).await
        };
        let only_if = match &step.only_if {
            Some(c) => check(c, ctl).await,
            None => Some(true),
        };
        let in_place = match (&step.check, only_if) {
            (Some(c), Some(true)) => check(c, ctl).await,
            (_, o) => o.map(|_| false),
        };
        if in_place.is_none() || ctl.borrow().cancel_seq != base_seq {
            emit("[envira] cancelled".into());
            return Outcome::Cancelled;
        }
        if only_if == Some(false) {
            emit(format!(
                "[envira] {label} · {} · nothing to undo",
                step.label
            ));
            if let Err(e) = done.step(step) {
                return progress_lost(emit, &step.label, e);
            }
            continue;
        }
        if in_place == Some(true) {
            emit(format!(
                "[envira] {label} · {} · already in place",
                step.label
            ));
            if let Err(e) = done.step(step) {
                return progress_lost(emit, &step.label, e);
            }
            continue;
        }
        // Nothing in the catalog undoes this change: it is still there, and the config stays
        // applied until it is undone by hand (then this step finds nothing to undo).
        let Some(cmd) = &step.cmd else {
            let m = format!("{}: no revert in the catalog; undo it by hand", step.label);
            emit(format!("[envira] {label} · {m}"));
            return Outcome::Failed(m);
        };
        if let Err(e) = done.running(step) {
            let m = format!(
                "cannot record progress before {} ({e}); stopped",
                step.label
            );
            emit(format!("[envira] {m}"));
            return Outcome::Failed(m);
        }
        emit(format!("$ {cmd}"));
        // Under `sudo envira`, system-scope steps keep root (their `{sudo}` is empty); the rest
        // run as the user.
        let as_root = unit.scope == Scope::System || step.as_root;
        let mut attempt = 1;
        loop {
            let (end, timed_out, lines) =
                attempt_step(cmd, tmp.path(), as_root, ctx, emit, ctl, base_seq).await;
            match end {
                StreamEnd::Exit(0) => break,
                StreamEnd::Exit(code) => {
                    emit(format!("[envira] {label} exited with code {code}"));
                    let diag = diagnose(&lines);
                    if let Some(d) = &diag {
                        emit(format!("[envira] hint ({}): {}", d.kind, d.hint));
                    }
                    let kind = diag.as_ref().map(|d| format!(" ({})", d.kind));
                    if let Some(d) = diag.filter(|d| d.transient)
                        && attempt <= ctx.retries
                        && !ctl.borrow().stop
                    {
                        let wait = retry_wait(ctx.retry_delay, attempt, d.kind);
                        emit(format!(
                            "[envira] {label} failed ({}); retrying in {} (attempt {}/{})",
                            d.kind,
                            crate::commands::fmt_duration(wait),
                            attempt + 1,
                            ctx.retries + 1
                        ));
                        if !pause(wait, ctl, base_seq).await {
                            emit("[envira] cancelled".into());
                            return Outcome::Cancelled;
                        }
                        attempt += 1;
                        continue;
                    }
                    return Outcome::Failed(format!(
                        "{} exited with code {code}{}",
                        step.label,
                        kind.unwrap_or_default()
                    ));
                }
                StreamEnd::Cancelled if timed_out => {
                    let limit = crate::commands::fmt_duration(ctx.step_timeout);
                    emit(format!(
                        "[envira] {label} timed out after {limit}; stopped it"
                    ));
                    return Outcome::Failed(format!("{} timed out after {limit}", step.label));
                }
                StreamEnd::Cancelled => {
                    emit("[envira] cancelled".into());
                    return Outcome::Cancelled;
                }
                StreamEnd::SpawnError(e) => {
                    return Outcome::Failed(format!("could not start: {e}"));
                }
            }
        }
        if let Err(e) = done.step(step) {
            return progress_lost(emit, &step.label, e);
        }
    }

    // Post-condition: the item must now be detected.
    match (unit.kind, unit.action) {
        (_, Action::Revert) => Outcome::Ok { version: None },
        (Kind::Tool, _) => {
            let probe = probe_tool(&ctx.catalog, &ctx.facts, &unit.id, ctx.runner.as_ref());
            let Some((present, version)) = unless_cancelled(probe, ctl, base_seq).await else {
                emit("[envira] cancelled".into());
                return Outcome::Cancelled;
            };
            if present {
                emit(format!(
                    "[envira] verified {}{}",
                    unit.id,
                    version
                        .as_deref()
                        .map(|v| format!(" {v}"))
                        .unwrap_or_default()
                ));
                if let (Some(want), Some(got)) = (&unit.expect, &version)
                    && crate::version::is_newer(want, got)
                {
                    emit(format!(
                        "[envira] note: {} is still {got}; the latest is {want} (the source may lag behind)",
                        unit.id
                    ));
                }
                Outcome::Ok { version }
            } else {
                let cmd = unit.verify.first().cloned().unwrap_or_default();
                emit(format!("[envira] installed, but `{cmd}` still fails"));
                Outcome::Failed(format!("not detected after install (`{cmd}`)"))
            }
        }
        (Kind::Config, _) => {
            let probe = probe_config(
                &ctx.catalog,
                &ctx.facts,
                &unit.id,
                ctx.runner.as_ref(),
                unit.scope == Scope::System,
                ctx.facts.privilege.can_elevate(),
            );
            let Some(applied) = unless_cancelled(probe, ctl, base_seq).await else {
                emit("[envira] cancelled".into());
                return Outcome::Cancelled;
            };
            if applied {
                emit(format!("[envira] verified {}", unit.id));
                Outcome::Ok { version: None }
            } else {
                Outcome::Failed("applied, but its check still fails".into())
            }
        }
    }
}

/// Runs one attempt of a step: streams its output through `emit`, enforces the step timeout and
/// cancels it on a new cancel request. Returns how it ended, whether it timed out, and its last
/// output lines (for diagnosis).
async fn attempt_step<F>(
    cmd: &str,
    dir: &std::path::Path,
    as_root: bool,
    ctx: &ExecCtx,
    emit: &F,
    ctl: &mut watch::Receiver<Control>,
    base_seq: u32,
) -> (StreamEnd, bool, Vec<String>)
where
    F: Fn(String) + Clone + Send + 'static,
{
    let (ltx, mut lrx) = mpsc::channel::<String>(LINE_BUFFER);
    let (ctx_cancel, crx) = watch::channel(false);
    let forward = {
        let emit = emit.clone();
        tokio::spawn(async move {
            let mut tail: std::collections::VecDeque<String> = Default::default();
            while let Some(l) = lrx.recv().await {
                if tail.len() == 200 {
                    tail.pop_front();
                }
                tail.push_back(l.clone());
                emit(l);
            }
            Vec::from(tail)
        })
    };
    let fut = ctx.runner.stream(cmd, dir, as_root, ltx, crx);
    tokio::pin!(fut);
    let deadline = tokio::time::sleep(ctx.step_timeout);
    tokio::pin!(deadline);
    let mut watching = true;
    let mut timed_out = false;
    let end = loop {
        tokio::select! {
            end = &mut fut => break end,
            _ = &mut deadline, if !timed_out => {
                timed_out = true;
                let _ = ctx_cancel.send(true);
            }
            changed = ctl.changed(), if watching => {
                if changed.is_err() {
                    watching = false;
                } else if ctl.borrow().cancel_seq != base_seq {
                    let _ = ctx_cancel.send(true);
                }
            }
        }
    };
    let lines = forward.await.unwrap_or_default();
    (end, timed_out, lines)
}

/// Wait before retry `attempt + 1`: `base`, then 3x longer each time; a busy package manager
/// (unattended-upgrades) gets six times as long.
fn retry_wait(base: Duration, attempt: u32, kind: &str) -> Duration {
    let w = base * 3u32.pow(attempt - 1);
    if kind == "package manager busy" {
        w * 6
    } else {
        w
    }
}

/// Sleeps unless the step is cancelled or the run stopped meanwhile; false when interrupted.
/// The result of `fut`, or `None` when the unit is cancelled first (`fut` is dropped: a probe
/// dropped unfinished kills what it started).
async fn unless_cancelled<T>(
    fut: impl std::future::Future<Output = T>,
    ctl: &mut watch::Receiver<Control>,
    base_seq: u32,
) -> Option<T> {
    tokio::pin!(fut);
    loop {
        if ctl.borrow().cancel_seq != base_seq {
            return None;
        }
        tokio::select! {
            v = &mut fut => return Some(v),
            changed = ctl.changed() => {
                if changed.is_err() {
                    return Some(fut.await);
                }
            }
        }
    }
}

async fn pause(d: Duration, ctl: &mut watch::Receiver<Control>, base_seq: u32) -> bool {
    let sleep = tokio::time::sleep(d);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = &mut sleep => return true,
            changed = ctl.changed() => {
                if changed.is_err() {
                    (&mut sleep).await;
                    return true;
                }
                let c = *ctl.borrow();
                if c.stop || c.cancel_seq != base_seq {
                    return false;
                }
            }
        }
    }
}

/// Values of secret-looking environment variables (`*TOKEN*`, `*SECRET*`, `*PASSWORD*`,
/// `*API_KEY*`, ...), longest first; installers that echo their environment must not put them
/// into logs.
pub fn secrets() -> &'static [String] {
    static SECRETS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    // `vars_os`: `vars` panics on a variable that is not UTF-8 (a TMPDIR with a Latin-1 name).
    SECRETS.get_or_init(|| {
        secret_values(std::env::vars_os().map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        }))
    })
}

fn secret_values(vars: impl Iterator<Item = (String, String)>) -> Vec<String> {
    const MARKERS: [&str; 6] = [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "API_KEY",
        "PRIVATE_KEY",
    ];
    let mut v: Vec<String> = vars
        .filter(|(k, val)| {
            let k = k.to_ascii_uppercase();
            val.len() >= 8 && MARKERS.iter().any(|m| k.contains(m))
        })
        .map(|(_, val)| val)
        .collect();
    v.sort_by_key(|s| std::cmp::Reverse(s.len()));
    v.dedup();
    v
}

pub fn redact(line: &str, secrets: &[String]) -> String {
    let mut out = line.to_string();
    for s in secrets {
        if out.contains(s.as_str()) {
            out = out.replace(s.as_str(), "***");
        }
    }
    out
}

fn update_state(state: &mut State, unit: &Unit, outcome: &Outcome, trail: &Trail, run_id: &str) {
    if matches!(outcome, Outcome::Skipped | Outcome::Blocked(_)) {
        return;
    }
    let ok = outcome.succeeded();
    let result = if ok {
        LastResult::Ok
    } else {
        LastResult::Failed
    };
    let error = outcome.detail().filter(|_| !ok);
    match unit.kind {
        Kind::Tool => {
            let prev = state.tools.get(&unit.id).cloned();
            let rec = if ok {
                ToolRecord {
                    method: Some(unit.via.clone()),
                    entry: (!unit.entry.is_empty())
                        .then(|| unit.entry.clone())
                        .or_else(|| prev.as_ref().and_then(|p| p.entry.clone())),
                    scope: Some(unit.scope),
                    version: match outcome {
                        Outcome::Ok { version } => version.clone(),
                        _ => prev.as_ref().and_then(|p| p.version.clone()),
                    },
                    installed_at: Some(state::now_rfc3339()),
                    last_result: result,
                    last_error: error,
                    last_run: Some(run_id.into()),
                }
            } else {
                // Keep the last successful installation's route and version; only record the
                // failed attempt's result, error and run.
                let prev = prev.filter(|p| p.installed_at.is_some());
                ToolRecord {
                    method: prev.as_ref().and_then(|p| p.method.clone()),
                    entry: prev.as_ref().and_then(|p| p.entry.clone()),
                    scope: prev.as_ref().and_then(|p| p.scope),
                    version: prev.as_ref().and_then(|p| p.version.clone()),
                    installed_at: prev.and_then(|p| p.installed_at),
                    last_result: result,
                    last_error: error,
                    last_run: Some(run_id.into()),
                }
            };
            state.tools.insert(unit.id.clone(), rec);
        }
        Kind::Config => {
            let prev = state.configs.get(&unit.id).cloned();
            let applied = match (unit.action, ok) {
                (Action::Revert, true) => false,
                (_, true) => true,
                _ => prev.as_ref().is_some_and(|p| p.applied),
            };
            // What envira changed and has not undone. A record without the list (an older
            // envira's) stays without it while the config is applied: its revert undoes all.
            let kept = match &prev {
                Some(p) if p.changed.is_none() && p.applied => None,
                Some(p) => Some(p.changed.clone().unwrap_or_default()),
                None => Some(vec![]),
            };
            let changed = match unit.action {
                Action::Revert if ok => Some(vec![]),
                Action::Revert => kept.map(|mut k| {
                    k.retain(|key| !trail.done_steps.contains(key));
                    k
                }),
                _ => kept.map(|mut k| {
                    for key in &trail.ran {
                        if !k.contains(key) {
                            k.push(key.clone());
                        }
                    }
                    k
                }),
            };
            state.configs.insert(
                unit.id.clone(),
                ConfigRecord {
                    applied,
                    changed,
                    applied_at: if applied && ok {
                        Some(state::now_rfc3339())
                    } else {
                        prev.and_then(|p| p.applied_at)
                    },
                    last_result: result,
                    last_error: error,
                    last_run: Some(run_id.into()),
                },
            );
        }
    }
}

/// Renders shell files for the tools present now and ensures the rc blocks exist.
pub async fn regenerate_shell_env(ctx: &ExecCtx) -> Result<Vec<String>, String> {
    let mut present = BTreeSet::new();
    for (id, t) in &ctx.catalog.tools {
        if t.shell.is_some()
            && probe_tool(&ctx.catalog, &ctx.facts, id, ctx.runner.as_ref())
                .await
                .0
        {
            present.insert(id.clone());
        }
    }
    shellenv::install(&ctx.catalog, &ctx.facts, &ctx.paths, &present)
        .map(|files| {
            files
                .into_iter()
                .map(|p: PathBuf| p.display().to_string())
                .collect()
        })
        .map_err(|e| format!("{e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::load::{embedded_layer, load};
    use crate::plan::{Planner, UnitStep};
    use crate::runner::fake::FakeRunner;
    use std::collections::BTreeSet;

    struct Setup {
        _dir: tempfile::TempDir,
        ctx: ExecCtx,
        runner: Arc<FakeRunner>,
    }

    fn setup() -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let facts = Facts::sample(dir.path());
        let paths = Paths {
            state_dir: dir.path().join("state"),
            config_dir: dir.path().join("config"),
            cache_dir: dir.path().join("cache"),
        };
        let runner = Arc::new(FakeRunner::default());
        let ctx = ExecCtx {
            catalog: Arc::new(load(&[embedded_layer()]).unwrap().catalog),
            facts: Arc::new(facts),
            paths,
            runner: runner.clone(),
            run_id: "20261029-140500".into(),
            command: "test".into(),
            shell_env: false,
            step_timeout: STEP_TIMEOUT,
            retries: RETRIES,
            retry_delay: Duration::from_millis(5),
            jobs: 1,
        };
        Setup {
            _dir: dir,
            ctx,
            runner,
        }
    }

    fn plan(ctx: &ExecCtx, targets: &[&str]) -> Plan {
        let present: BTreeSet<String> = ["curl", "unzip", "libatomic"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let t: Vec<String> = targets.iter().map(|s| s.to_string()).collect();
        Planner::new(&ctx.catalog, &ctx.facts, &present).plan(&t, false)
    }

    fn ctx_of(s: &Setup) -> ExecCtx {
        ExecCtx {
            catalog: s.ctx.catalog.clone(),
            facts: s.ctx.facts.clone(),
            paths: s.ctx.paths.clone(),
            runner: s.runner.clone(),
            run_id: s.ctx.run_id.clone(),
            command: "test".into(),
            shell_env: false,
            step_timeout: s.ctx.step_timeout,
            retries: s.ctx.retries,
            retry_delay: s.ctx.retry_delay,
            jobs: s.ctx.jobs,
        }
    }

    async fn run(s: &Setup, p: Plan) -> (RunRecord, State, Vec<Event>) {
        let (tx, mut rx) = events();
        let (_ctl_tx, ctl_rx) = watch::channel(Control::default());
        let (rec, st) = execute(p, ctx_of(s), State::default(), tx, ctl_rx).await;
        let mut events = Vec::new();
        while let Ok(e) = rx.try_recv() {
            events.push(e);
        }
        (rec, st, events)
    }

    fn outcomes(r: &RunRecord) -> Vec<(&str, &str)> {
        r.units
            .iter()
            .map(|u| (u.id.as_str(), u.outcome.as_str()))
            .collect()
    }

    #[tokio::test]
    async fn nothing_runs_without_a_run_record() {
        let s = setup();
        s.runner.rule("herdr.dev", 0, "installed");
        // The logs dir cannot be made: a run there could not be retried.
        let logs = s.ctx.paths.logs_dir();
        std::fs::create_dir_all(logs.parent().unwrap()).unwrap();
        std::fs::write(&logs, "not a directory").unwrap();
        let p = plan(&s.ctx, &["herdr"]);
        let (rec, st, events) = run(&s, p).await;
        assert!(s.runner.ran().is_empty(), "{:?}", s.runner.ran());
        assert_eq!(outcomes(&rec), vec![("herdr", "failed")]);
        assert_eq!(st.last_run, None);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Notice(n) if n.contains("the run cannot be recorded")))
        );
    }

    #[tokio::test]
    async fn failure_blocks_only_dependents() {
        let s = setup();
        s.runner
            .rule(
                "fnm.vercel.app",
                1,
                "curl: (22) The requested URL returned error: 403",
            )
            .rule("herdr.dev", 0, "installed")
            .on_install("herdr.dev", "herdr --version", "herdr 0.3.1");
        let p = plan(&s.ctx, &["codex", "herdr"]);
        assert_eq!(
            p.units.iter().map(|u| u.id.as_str()).collect::<Vec<_>>(),
            vec!["fnm", "nodejs", "npm-prefix", "codex", "herdr"]
        );
        let (rec, st, events) = run(&s, p).await;
        assert_eq!(
            outcomes(&rec),
            vec![
                ("fnm", "failed"),
                ("nodejs", "blocked"),
                ("npm-prefix", "blocked"),
                ("codex", "blocked"),
                ("herdr", "ok")
            ]
        );
        assert_eq!(
            rec.unfinished(),
            vec!["fnm", "nodejs", "npm-prefix", "codex"]
        );
        assert_eq!(st.tools["herdr"].version.as_deref(), Some("0.3.1"));
        assert!(st.is_managed("herdr"));
        assert_eq!(st.tools["fnm"].last_result, LastResult::Failed);
        assert!(
            !st.tools.contains_key("nodejs"),
            "blocked units leave no record"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Line(0, l) if l.contains("403")))
        );
        // State and the run record are on disk.
        let disk = State::load(&s.ctx.paths).unwrap().unwrap();
        assert!(disk.is_managed("herdr"));
        assert_eq!(disk.last_run.as_deref(), Some("20261029-140500"));
        let log = std::fs::read_to_string(s.ctx.paths.run_dir("20261029-140500").join("fnm.log"))
            .unwrap();
        assert!(log.contains("403"), "{log}");
        assert!(RunRecord::load(&s.ctx.paths, "20261029-140500").is_ok());
    }

    #[tokio::test]
    async fn stopped_runs_leave_skipped_units_for_retry() {
        let s = setup();
        let p = plan(&s.ctx, &["herdr", "bun"]);
        let (tx, _rx) = events();
        let (_ctl_tx, ctl_rx) = watch::channel(Control {
            stop: true,
            ..Default::default()
        });
        let (rec, _) = execute(p, ctx_of(&s), State::default(), tx, ctl_rx).await;
        assert_eq!(
            outcomes(&rec),
            vec![("herdr", "skipped"), ("bun", "skipped")]
        );
        assert_eq!(rec.unfinished(), vec!["herdr", "bun"]);
    }

    #[test]
    fn secret_values_are_redacted() {
        let vars = [
            ("GITHUB_TOKEN", "ghp_abcdefghijklmnop"),
            ("INFISICAL_CLIENT_SECRET", "s3cr3t-value"),
            ("db_password", "hunter2hunter2"),
            ("SHORT_TOKEN", "abc"),
            ("PATH", "/usr/bin:/bin"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()));
        let s = secret_values(vars.into_iter());
        assert_eq!(s.len(), 3, "{s:?}");
        assert_eq!(
            redact("Authorization: Bearer ghp_abcdefghijklmnop at /usr/bin", &s),
            "Authorization: Bearer *** at /usr/bin"
        );
    }

    #[tokio::test]
    async fn unit_logs_have_a_header_timestamps_and_a_trailer() {
        let s = setup();
        s.runner
            .rule("herdr.dev", 0, "fetching\ninstalled")
            .on_install("herdr.dev", "herdr --version", "herdr 0.3.1");
        run(&s, plan(&s.ctx, &["herdr"])).await;
        let log =
            std::fs::read_to_string(s.ctx.paths.run_dir(&s.ctx.run_id).join("herdr.log")).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert!(lines[0].starts_with("# envira "), "{log}");
        assert!(lines[0].contains("Ubuntu 24.04"), "{log}");
        assert!(lines[1].starts_with("# started "), "{log}");
        let ts = regex::Regex::new(r"^\d\d:\d\d:\d\d ").unwrap();
        assert!(
            lines[2..lines.len() - 1].iter().all(|l| ts.is_match(l)),
            "{log}"
        );
        assert!(log.contains(" installed\n"), "{log}");
        assert!(
            lines
                .last()
                .unwrap()
                .starts_with("# finished ok: 0.3.1 in "),
            "{log}"
        );
    }

    #[tokio::test]
    async fn transient_failures_are_retried() {
        let s = setup();
        s.runner
            .fail_then("herdr.dev", 1, "curl: (56) Connection reset by peer")
            .rule("herdr.dev", 0, "installed")
            .on_install("herdr.dev", "herdr --version", "herdr 0.3.1");
        let (rec, _, events) = run(&s, plan(&s.ctx, &["herdr"])).await;
        assert_eq!(outcomes(&rec), vec![("herdr", "ok")]);
        let ran = s.runner.ran();
        assert_eq!(ran.iter().filter(|c| c.contains("herdr.dev")).count(), 2);
        let lines: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                Event::Line(_, l) => Some(l.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("[envira] hint (network)")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("retrying in") && l.contains("attempt 2/3")),
            "{lines:?}"
        );
    }

    #[tokio::test]
    async fn retries_are_bounded_and_only_for_transient_causes() {
        let s = setup();
        s.runner
            .fail_then(
                "herdr.dev",
                9,
                "curl: (7) Failed to connect: Connection refused",
            )
            .fail_then(
                "bun.sh",
                9,
                "curl: (22) The requested URL returned error: 404",
            );
        let (rec, _, _) = run(&s, plan(&s.ctx, &["herdr", "bun"])).await;
        assert_eq!(outcomes(&rec), vec![("herdr", "failed"), ("bun", "failed")]);
        let ran = s.runner.ran();
        assert_eq!(ran.iter().filter(|c| c.contains("herdr.dev")).count(), 3);
        assert_eq!(ran.iter().filter(|c| c.contains("bun.sh")).count(), 1);
        assert!(
            rec.units[0]
                .detail
                .as_deref()
                .unwrap()
                .ends_with("(network)")
        );
        assert!(
            rec.units[1]
                .detail
                .as_deref()
                .unwrap()
                .ends_with("(not found)")
        );
        assert!(
            rec.units[1]
                .hint
                .as_deref()
                .unwrap()
                .starts_with("(not found): ")
        );
        assert!(
            rec.units[0]
                .hint
                .as_deref()
                .unwrap()
                .starts_with("(network): ")
        );
    }

    #[tokio::test]
    async fn retry_waits_end_on_stop() {
        let (tx, mut rx) = watch::channel(Control::default());
        let h = tokio::spawn(async move { pause(Duration::from_secs(30), &mut rx, 0).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        tx.send_modify(|c| c.stop = true);
        assert!(!h.await.unwrap());
        assert_eq!(
            retry_wait(Duration::from_secs(5), 2, "network"),
            Duration::from_secs(15)
        );
        assert_eq!(
            retry_wait(Duration::from_secs(5), 1, "package manager busy"),
            Duration::from_secs(30)
        );
    }

    #[tokio::test]
    async fn hung_steps_time_out_and_fail() {
        let mut s = setup();
        s.ctx.step_timeout = Duration::from_millis(100);
        s.runner.hang("herdr.dev").rule("bun.sh", 0, "").on_install(
            "bun.sh",
            "bun --version",
            "1.3.0",
        );
        let (rec, _, _) = run(&s, plan(&s.ctx, &["herdr", "bun"])).await;
        assert_eq!(outcomes(&rec), vec![("herdr", "failed"), ("bun", "ok")]);
        let detail = rec.units[0].detail.as_deref().unwrap();
        assert!(detail.contains("timed out after"), "{detail}");
    }

    #[test]
    fn interrupted_runs_keep_pending_units() {
        // A record saved before a crash lists every planned unit; the ones never reached
        // are `pending` and retried.
        let s = setup();
        let p = plan(&s.ctx, &["herdr", "bun"]);
        let rec = RunRecord::planned(&p, "20261029-140500", "sync");
        assert_eq!(
            outcomes(&rec),
            vec![("herdr", "pending"), ("bun", "pending")]
        );
        assert_eq!(rec.unfinished(), vec!["herdr", "bun"]);
    }

    #[tokio::test]
    async fn install_that_is_not_detected_fails() {
        let s = setup();
        s.runner.rule("herdr.dev", 0, "");
        let (rec, _, _) = run(&s, plan(&s.ctx, &["herdr"])).await;
        assert_eq!(outcomes(&rec), vec![("herdr", "failed")]);
        assert!(
            rec.units[0]
                .detail
                .as_deref()
                .unwrap()
                .contains("not detected")
        );
    }

    #[tokio::test]
    async fn config_steps_skip_when_check_passes() {
        let s = setup();
        // First step's check passes, second step applies and its check then passes.
        s.runner
            .rule("test -d", 0, "")
            .rule("fs toml-set /", 0, "")
            .on_install("fs toml-set /", "fs toml-set --check", "");
        let present: BTreeSet<String> = ["yazi".to_string(), "git".to_string()].into();
        let p = Planner::new(&s.ctx.catalog, &s.ctx.facts, &present)
            .plan(&["yazi-theme".into()], false);
        let (rec, st, _) = run(&s, p).await;
        assert_eq!(outcomes(&rec), vec![("yazi-theme", "ok")]);
        assert!(st.configs["yazi-theme"].applied);
        let ran = s.runner.ran();
        assert_eq!(ran.len(), 1, "{ran:?}");
        assert!(ran[0].contains("toml-set"));
    }

    #[tokio::test]
    async fn update_adopts_and_records_the_new_version() {
        let s = setup();
        s.runner
            .rule("codex --version", 0, "codex-cli 0.46.0")
            .rule(
                "npm install -g @openai/codex@latest",
                0,
                "changed 1 package",
            )
            .on_install(
                "@openai/codex@latest",
                "codex --version",
                "codex-cli 0.48.0",
            );
        let present: BTreeSet<String> = ["codex".to_string()].into();
        let p = Planner::new(&s.ctx.catalog, &s.ctx.facts, &present).update(&[
            crate::plan::UpdateTarget {
                id: "codex".into(),
                route: crate::plan::Route {
                    key: String::new(),
                    entry: 0,
                    via: "npm".into(),
                    scope: crate::state::Scope::User,
                },
                reason: "0.46.0 → 0.50.0".into(),
                expect: Some("0.50.0".into()),
            },
        ]);
        let (rec, st, events) = run(&s, p).await;
        assert_eq!(outcomes(&rec), vec![("codex", "ok")]);
        assert_eq!(rec.units[0].action, "update");
        // Not in state before: the update makes it managed, with the method it lives in.
        assert!(st.is_managed("codex"));
        assert_eq!(st.tools["codex"].method.as_deref(), Some("npm"));
        assert_eq!(st.tools["codex"].version.as_deref(), Some("0.48.0"));
        assert!(events.iter().any(
            |e| matches!(e, Event::Line(0, l) if l.contains("still 0.48.0; the latest is 0.50.0"))
        ));
    }

    /// A unit outside the catalog; reverts skip the detection afterwards.
    fn unit(id: &str, cmd: &str, deps: &[&str]) -> Unit {
        Unit {
            entry: String::new(),
            id: id.into(),
            kind: Kind::Tool,
            action: Action::Revert,
            via: "run".into(),
            scope: Scope::User,
            steps: vec![UnitStep {
                label: "run".into(),
                cmd: Some(cmd.into()),
                ..Default::default()
            }],
            verify: vec![],
            deps: deps.iter().map(|d| d.to_string()).collect(),
            reason: "requested".into(),
            expect: None,
            notes: None,
            resumed: vec![],
            route: String::new(),
        }
    }

    fn started(events: &[Event]) -> Vec<usize> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::UnitStarted(i) => Some(*i),
                _ => None,
            })
            .collect()
    }

    /// Runs `units` with `jobs`, waits until `n` of them started, then cancels and stops.
    async fn run_until_started(
        s: &Setup,
        units: Vec<Unit>,
        jobs: usize,
        n: usize,
    ) -> (RunRecord, Vec<Event>) {
        let mut ctx = ctx_of(s);
        ctx.jobs = jobs;
        let plan = Plan {
            units,
            skipped: vec![],
        };
        let (tx, mut rx) = events();
        let (ctl_tx, ctl_rx) = watch::channel(Control::default());
        let handle = tokio::spawn(execute(plan, ctx, State::default(), tx, ctl_rx));
        let mut events = Vec::new();
        while started(&events).len() < n {
            events.push(rx.recv().await.unwrap());
        }
        // Give anything else that could start the chance to.
        tokio::time::sleep(Duration::from_millis(50)).await;
        ctl_tx.send_modify(|c| {
            c.stop = true;
            c.cancel_seq += 1;
        });
        let (rec, _) = handle.await.unwrap();
        while let Ok(e) = rx.try_recv() {
            events.push(e);
        }
        (rec, events)
    }

    #[test]
    fn a_slow_reader_gets_a_bounded_queue() {
        let (tx, mut rx) = events_with_cap(10 * line_cost("line 00"));
        for n in 0..100 {
            tx.send(Event::Line(0, format!("line {n:02}")));
        }
        tx.send(Event::Line(1, "other".into()));
        // Nobody read: only what fits is queued, the rest is counted.
        assert!(rx.queued.load(Ordering::Acquire) <= 10 * line_cost("line 00"));
        let mut got = Vec::new();
        while let Ok(e) = rx.try_recv() {
            got.push(e);
        }
        assert_eq!(got.len(), 10);
        assert_eq!(rx.queued.load(Ordering::Acquire), 0);
        // Once there is room, the next line of the unit comes after a note of what was left out;
        // a unit that ends reports its count before it ends.
        tx.send(Event::Line(0, "line 99".into()));
        tx.send(Event::UnitFinished(1, Outcome::Cancelled, Duration::ZERO));
        tx.send(Event::Finished(RunRecord::default()));
        let mut lines = Vec::new();
        while let Ok(e) = rx.try_recv() {
            lines.push(match e {
                Event::Line(i, l) => format!("{i}: {l}"),
                Event::UnitFinished(i, ..) => format!("{i} finished"),
                Event::Finished(_) => "finished".into(),
                e => format!("{e:?}"),
            });
        }
        let note = |n: usize| {
            format!("[envira] {n} lines not shown here (the display fell behind); the log has them")
        };
        assert_eq!(
            lines,
            vec![
                format!("0: {}", note(90)),
                "0: line 99".into(),
                format!("1: {}", note(1)),
                "1 finished".into(),
                "finished".into(),
            ]
        );
        assert_eq!(rx.queued.load(Ordering::Acquire), 0);
    }

    #[test]
    fn lanes_follow_the_shared_resources() {
        let s = setup();
        let l = |u: &Unit| lanes(&s.ctx.catalog, u).into_iter().collect::<Vec<_>>();
        assert_eq!(
            l(&unit("a", "sudo -A apt-get install -y bat", &[])),
            ["packages"]
        );
        assert_eq!(
            l(&unit("a", "/usr/bin/zypper install x", &[])),
            ["packages"]
        );
        // Homebrew takes one global lock, like a distro package manager.
        assert_eq!(l(&unit("a", "brew install bat", &[])), ["packages"]);
        assert_eq!(l(&unit("a", "pipx install --force tldr", &[])), ["pipx"]);
        assert_eq!(
            l(&unit("a", "python3 -m pip install --user pipx", &[])),
            ["pipx"]
        );
        assert_eq!(l(&unit("a", "npm install -g pm2", &[])), ["npm"]);
        assert_eq!(
            l(&unit(
                "a",
                "cargo install --locked x && install -m 755 x /usr/local/bin",
                &[]
            )),
            ["build"]
        );
        assert!(
            l(&unit(
                "a",
                "envira fetch-release --repo a/b --to /usr/local/bin",
                &[]
            ))
            .is_empty()
        );
        assert!(l(&unit("a", "curl -fsSL https://bun.sh/install | bash", &[])).is_empty());
        let mut docker = unit("docker", "curl -fsSL https://get.docker.com | sh", &[]);
        docker.via = "script".into();
        docker.scope = Scope::System;
        assert_eq!(l(&docker), ["packages"]);
        let mut cfg = unit("c", "envira fs block ~/.zshrc", &[]);
        cfg.kind = Kind::Config;
        assert_eq!(l(&cfg), ["config"]);
        let mut yay = unit(
            "yay",
            "git clone https://aur.archlinux.org/yay.git && cd yay && makepkg -si",
            &[],
        );
        yay.via = "run".into();
        assert_eq!(l(&yay), ["packages"]);
        // Declared in the catalog: an installer that runs `npm install -g` itself.
        let mut cat = (*s.ctx.catalog).clone();
        let run = cat.tools.get_mut("neofetch").unwrap().install.iter_mut();
        run.filter(|e| e.method.is_none())
            .for_each(|e| e.lanes = vec!["npm".into()]);
        let mut declared = unit(
            "neofetch",
            "bash <(curl -s https://example.org/install.sh)",
            &[],
        );
        declared.via = "run".into();
        assert_eq!(
            lanes(&cat, &declared).into_iter().collect::<Vec<_>>(),
            ["npm"]
        );
    }

    #[tokio::test]
    async fn independent_units_run_side_by_side() {
        let s = setup();
        s.runner.hang("hang");
        let units = vec![
            unit("a", "hang a", &[]),
            unit("b", "hang b", &[]),
            unit("c", "hang c", &[]),
        ];
        let (rec, events) = run_until_started(&s, units, 2, 2).await;
        // Two at a time: c waits for a slot and is skipped when the run stops.
        assert_eq!(started(&events), vec![0, 1]);
        assert_eq!(
            outcomes(&rec),
            vec![("a", "cancelled"), ("b", "cancelled"), ("c", "skipped")]
        );
    }

    #[tokio::test]
    async fn units_sharing_a_lane_take_turns() {
        let s = setup();
        s.runner.hang("hang");
        let units = vec![
            unit("a", "pipx install hang-a", &[]),
            unit("b", "pipx install hang-b", &[]),
            unit("c", "hang c", &[]),
        ];
        let (rec, events) = run_until_started(&s, units, 4, 2).await;
        assert_eq!(started(&events), vec![0, 2]);
        assert_eq!(
            outcomes(&rec),
            vec![("a", "cancelled"), ("b", "skipped"), ("c", "cancelled")]
        );
    }

    #[tokio::test]
    async fn system_scope_steps_ask_for_root() {
        let s = setup();
        s.runner.rule("ok", 0, "");
        let mut sys = unit("sys", "ok apt-get install -y sys", &[]);
        sys.scope = Scope::System;
        let plan = Plan {
            units: vec![sys, unit("usr", "ok pipx install usr", &[])],
            skipped: vec![],
        };
        let (tx, _rx) = events();
        let (_ctl_tx, ctl_rx) = watch::channel(Control::default());
        let (rec, _) = execute(plan, ctx_of(&s), State::default(), tx, ctl_rx).await;
        assert_eq!(outcomes(&rec), vec![("sys", "ok"), ("usr", "ok")]);
        assert_eq!(
            *s.runner.as_root.lock().unwrap(),
            ["ok apt-get install -y sys"]
        );
    }

    #[tokio::test]
    async fn system_config_checks_fall_back_to_root() {
        let s = setup();
        // In place, in a file only root can read: as the user its check fails.
        s.runner
            .root_only
            .lock()
            .unwrap()
            .push("fs line --check /etc/sysctl.conf".into());
        s.runner.rule("/proc/sys/fs/inotify", 0, "");
        let p = plan(&s.ctx, &["inotify-watches"]);
        assert_eq!(p.units.len(), 1);
        let (rec, _, _) = run(&s, p).await;
        assert_eq!(outcomes(&rec), vec![("inotify-watches", "ok")]);
        // Both the step's check and the verification asked root; nothing was rewritten.
        assert_eq!(s.runner.root_captures.lock().unwrap().len(), 2);
        assert!(s.runner.ran().is_empty(), "{:?}", s.runner.ran());
    }

    #[tokio::test]
    async fn a_revert_that_cannot_record_its_progress_does_not_start() {
        let s = setup();
        s.runner.rule("undo-", 0, "");
        let dir = s.ctx.paths.run_dir(&s.ctx.run_id);
        std::fs::create_dir_all(state::progress_file(&dir, "cfg")).unwrap();
        let p = Plan {
            units: vec![unit("cfg", "undo-a", &[])],
            skipped: vec![],
        };
        let (rec, _, _) = run(&s, p).await;
        assert_eq!(outcomes(&rec), vec![("cfg", "failed")]);
        let detail = rec.units[0].detail.as_deref().unwrap();
        assert!(
            detail.contains("not started: cannot record progress"),
            "{detail}"
        );
        assert!(s.runner.ran().is_empty(), "{:?}", s.runner.ran());
    }

    #[tokio::test]
    async fn a_run_that_cannot_be_recorded_starts_nothing_more() {
        let s = setup();
        s.runner.hang("undo-a").rule("undo-", 0, "");
        let units = vec![unit("a", "undo-a", &[]), unit("b", "undo-b", &[])];
        let mut ctx = ctx_of(&s);
        ctx.jobs = 1;
        let (tx, mut rx) = events();
        let (ctl_tx, ctl_rx) = watch::channel(Control::default());
        let plan = Plan {
            units,
            skipped: vec![],
        };
        let handle = tokio::spawn(execute(plan, ctx, State::default(), tx, ctl_rx));
        while !matches!(rx.recv().await.unwrap(), Event::UnitStarted(0)) {}
        // The record can no longer be replaced while a runs.
        let file = s.ctx.paths.run_dir(&s.ctx.run_id).join("run.toml");
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir_all(file.join("x")).unwrap();
        ctl_tx.send_modify(|c| c.cancel_seq += 1);
        let (rec, _) = handle.await.unwrap();
        assert_eq!(outcomes(&rec), vec![("a", "cancelled"), ("b", "failed")]);
        assert!(rec.unrecorded.is_some());
        let detail = rec.units[1].detail.as_deref().unwrap();
        assert!(
            detail.contains("not started: the run cannot be recorded"),
            "{detail}"
        );
        assert_eq!(s.runner.ran(), ["undo-a"]);
    }

    #[tokio::test]
    async fn an_install_cancelled_in_its_detection_is_recorded_by_the_retry() {
        let s = setup();
        s.runner.rule("herdr --version", 0, "herdr 0.3.1");
        // Every step got through; the detection afterwards was cancelled.
        let full = plan(&s.ctx, &["herdr"]);
        let u = &full.units[0];
        let labels: Vec<String> = u.steps.iter().map(|s| s.label.clone()).collect();
        let present: BTreeSet<String> = ["curl", "unzip", "libatomic", "herdr"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mut p = Planner::new(&s.ctx.catalog, &s.ctx.facts, &present);
        p.finishing = BTreeMap::from([("herdr".to_string(), (u.route.clone(), labels))]);
        let retry = p.plan(&["herdr".into()], false);
        assert!(retry.units[0].steps.is_empty());
        let (rec, st, _) = run(&s, retry).await;
        assert_eq!(outcomes(&rec), vec![("herdr", "ok")]);
        assert!(s.runner.ran().is_empty(), "{:?}", s.runner.ran());
        assert!(st.is_managed("herdr"));
    }

    #[tokio::test]
    async fn cancelling_reaches_the_check_after_the_steps() {
        let s = setup();
        s.runner.rule("herdr.dev", 0, "installed");
        s.runner
            .capture_hangs
            .lock()
            .unwrap()
            .push("herdr --version".into());
        let plan = plan(&s.ctx, &["herdr"]);
        let (tx, mut rx) = events();
        let (ctl_tx, ctl_rx) = watch::channel(Control::default());
        let handle = tokio::spawn(execute(plan, ctx_of(&s), State::default(), tx, ctl_rx));
        // The install step ran; detection afterwards hangs.
        loop {
            match rx.recv().await.unwrap() {
                Event::Line(_, l) if l.contains("herdr.dev") => break,
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        ctl_tx.send_modify(|c| {
            c.stop = true;
            c.cancel_seq += 1;
        });
        let (rec, _) = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("the cancel did not reach the check")
            .unwrap();
        assert_eq!(outcomes(&rec), vec![("herdr", "cancelled")]);
    }

    #[tokio::test]
    async fn cancelling_reaches_a_running_check() {
        let s = setup();
        s.runner
            .capture_hangs
            .lock()
            .unwrap()
            .push("slow-check".into());
        s.runner.rule("undo-", 0, "");
        let u = Unit {
            steps: vec![UnitStep {
                label: "a".into(),
                cmd: Some("undo-a".into()),
                only_if: Some("slow-check".into()),
                ..Default::default()
            }],
            ..unit("cfg", "", &[])
        };
        let (tx, mut rx) = events();
        let (ctl_tx, ctl_rx) = watch::channel(Control::default());
        let plan = Plan {
            units: vec![u],
            skipped: vec![],
        };
        let handle = tokio::spawn(execute(plan, ctx_of(&s), State::default(), tx, ctl_rx));
        while !matches!(rx.recv().await.unwrap(), Event::UnitStarted(0)) {}
        tokio::time::sleep(Duration::from_millis(50)).await;
        ctl_tx.send_modify(|c| c.cancel_seq += 1);
        let (rec, _) = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("the cancel did not reach the check")
            .unwrap();
        assert_eq!(outcomes(&rec), vec![("cfg", "cancelled")]);
        assert!(s.runner.ran().is_empty(), "{:?}", s.runner.ran());
    }

    #[tokio::test]
    async fn a_shell_env_left_behind_is_in_the_run_record() {
        let s = setup();
        // The config dir cannot be made: the shell files cannot be written.
        std::fs::create_dir_all(s.ctx.paths.config_dir.parent().unwrap()).unwrap();
        std::fs::write(&s.ctx.paths.config_dir, "").unwrap();
        s.runner.rule("ok", 0, "");
        let mut ctx = ctx_of(&s);
        ctx.shell_env = true;
        let (tx, _rx) = events();
        let (_c, ctl) = watch::channel(Control::default());
        let plan = Plan {
            units: vec![unit("a", "ok", &[])],
            skipped: vec![],
        };
        let (rec, _) = execute(plan, ctx, State::default(), tx, ctl).await;
        assert_eq!(outcomes(&rec), vec![("a", "ok")]);
        assert!(rec.shell_env_error.is_some());
        let disk = RunRecord::load(&s.ctx.paths, &s.ctx.run_id).unwrap();
        assert_eq!(disk.shell_env_error, rec.shell_env_error);
    }

    #[test]
    fn state_keeps_what_envira_changed() {
        let mut st = State::default();
        let cfg = |action| Unit {
            kind: Kind::Config,
            action,
            ..unit("cfg", "", &[])
        };
        let ok = Outcome::Ok { version: None };
        let failed = Outcome::Failed("x".into());
        let trail = |done: &[&str], ran: &[&str]| Trail {
            hint: None,
            done_steps: done.iter().map(|s| s.to_string()).collect(),
            ran: ran.iter().map(|s| s.to_string()).collect(),
        };
        let rec = |st: &State| st.configs["cfg"].clone();
        // Step a was in place already; b is envira's.
        update_state(
            &mut st,
            &cfg(Action::Apply),
            &ok,
            &trail(&["a", "b"], &["b"]),
            "1",
        );
        assert_eq!(rec(&st).changed, Some(vec!["b".to_string()]));
        // A later apply adds what it changed; a failed one too (it may have changed part).
        update_state(
            &mut st,
            &cfg(Action::Apply),
            &failed,
            &trail(&[], &["c"]),
            "2",
        );
        assert_eq!(
            rec(&st).changed,
            Some(vec!["b".to_string(), "c".to_string()])
        );
        // A revert that stops halfway drops what it undid; the config stays applied.
        update_state(
            &mut st,
            &cfg(Action::Revert),
            &failed,
            &trail(&["c"], &["c"]),
            "3",
        );
        assert!(rec(&st).applied);
        assert_eq!(rec(&st).changed, Some(vec!["b".to_string()]));
        update_state(
            &mut st,
            &cfg(Action::Revert),
            &ok,
            &trail(&["b"], &["b"]),
            "4",
        );
        assert!(!rec(&st).applied);
        assert_eq!(rec(&st).changed, Some(vec![]));
        // A record of an older envira, without the list, stays without it while applied.
        st.configs.get_mut("cfg").unwrap().changed = None;
        st.configs.get_mut("cfg").unwrap().applied = true;
        update_state(
            &mut st,
            &cfg(Action::Apply),
            &ok,
            &trail(&["a"], &["a"]),
            "5",
        );
        assert_eq!(rec(&st).changed, None);
        assert_eq!(st.config_changes()["cfg"], None);
    }

    #[test]
    fn failed_install_keeps_route_of_working_installation() {
        let cat = crate::catalog::load::load(&[crate::catalog::load::embedded_layer()])
            .unwrap()
            .catalog;
        let facts = Facts::sample(std::path::Path::new("/home/user"));
        let apt_entry = cat.tools["bat"]
            .install
            .iter()
            .find(|e| e.method.as_deref() == Some("apt"))
            .unwrap();
        let release_entry = cat.tools["bat"]
            .install
            .iter()
            .find(|e| e.method.as_deref() == Some("github-release"))
            .unwrap();
        let apt_key = crate::plan::entry_key(apt_entry);
        let release_key = crate::plan::entry_key(release_entry);

        let mut st = State::default();
        st.tools.insert(
            "bat".into(),
            ToolRecord {
                method: Some("apt".into()),
                entry: Some(apt_key.clone()),
                scope: Some(Scope::System),
                version: Some("0.24.0".into()),
                installed_at: Some("2026-12-01T00:00:00Z".into()),
                last_result: LastResult::Ok,
                last_error: None,
                last_run: Some("r1".into()),
            },
        );

        let user_release = Unit {
            kind: Kind::Tool,
            action: Action::Install,
            via: "github-release".into(),
            entry: release_key.clone(),
            scope: Scope::User,
            ..unit("bat", "", &[])
        };
        update_state(
            &mut st,
            &user_release,
            &Outcome::Failed("download failed".into()),
            &Trail::default(),
            "r2",
        );

        let rec = &st.tools["bat"];
        assert_eq!(rec.method.as_deref(), Some("apt"));
        assert_eq!(rec.scope, Some(Scope::System));
        assert_eq!(rec.entry.as_deref(), Some(apt_key.as_str()));
        assert_eq!(rec.version.as_deref(), Some("0.24.0"));
        assert_eq!(rec.installed_at.as_deref(), Some("2026-12-01T00:00:00Z"));
        assert_eq!(rec.last_result, LastResult::Failed);
        assert_eq!(rec.last_error.as_deref(), Some("download failed"));
        assert_eq!(rec.last_run.as_deref(), Some("r2"));

        // Future route lookup still targets the working system apt installation.
        let route = crate::plan::route_for(
            &cat,
            &facts,
            "bat",
            rec.method.as_deref().unwrap(),
            rec.entry.as_deref(),
            rec.scope,
            true,
        )
        .unwrap();
        assert_eq!((route.via.as_str(), route.scope), ("apt", Scope::System));

        // A first-time failed install records the failure without claiming a route.
        let first_fail = Unit {
            kind: Kind::Tool,
            action: Action::Install,
            via: "github-release".into(),
            entry: "k".into(),
            scope: Scope::User,
            ..unit("fd", "", &[])
        };
        update_state(
            &mut st,
            &first_fail,
            &Outcome::Failed("network".into()),
            &Trail::default(),
            "r2",
        );
        let fd = &st.tools["fd"];
        assert_eq!(fd.method, None);
        assert_eq!(fd.entry, None);
        assert_eq!(fd.scope, None);
        assert_eq!(fd.installed_at, None);
        assert_eq!(fd.last_result, LastResult::Failed);
        assert_eq!(fd.last_error.as_deref(), Some("network"));

        // A subsequent successful user install updates the route cleanly.
        update_state(
            &mut st,
            &user_release,
            &Outcome::Ok {
                version: Some("0.25.0".into()),
            },
            &Trail::default(),
            "r3",
        );
        let rec = &st.tools["bat"];
        assert_eq!(rec.method.as_deref(), Some("github-release"));
        assert_eq!(rec.scope, Some(Scope::User));
        assert_eq!(rec.entry.as_deref(), Some(release_key.as_str()));
        assert_eq!(rec.version.as_deref(), Some("0.25.0"));
        assert_eq!(rec.last_result, LastResult::Ok);
        assert_eq!(rec.last_error, None);
        assert_eq!(rec.last_run.as_deref(), Some("r3"));
    }

    #[tokio::test]
    async fn an_apply_notes_each_step_before_it_runs() {
        let s = setup();
        // Every command succeeds, the config's checks after the apply too.
        s.runner.rule("", 0, "");
        let u = Unit {
            kind: Kind::Config,
            action: Action::Apply,
            steps: vec![UnitStep {
                label: "a".into(),
                key: "a".into(),
                cmd: Some("set-a".into()),
                ..Default::default()
            }],
            ..unit("git-settings", "", &[])
        };
        // What an apply that died left in an earlier run.
        let old = s.ctx.paths.run_dir("20261029-130000");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(state::applying_file(&old, "other"), "\"x\"\n").unwrap();
        let loaded = State::load(&s.ctx.paths).unwrap().unwrap();
        let (tx, _rx) = events();
        let (_ctl_tx, ctl_rx) = watch::channel(Control::default());
        let plan = Plan {
            units: vec![u],
            skipped: vec![],
        };
        let (rec, st) = execute(plan, ctx_of(&s), loaded, tx, ctl_rx).await;
        assert_eq!(outcomes(&rec), vec![("git-settings", "ok")]);
        assert_eq!(
            st.configs["git-settings"].changed,
            Some(vec!["a".to_string()])
        );
        // Saved with the state, the notes are gone: none would come back after a revert.
        assert!(state::unfinished_applies(&s.ctx.paths).is_empty());
        let disk = State::load(&s.ctx.paths).unwrap().unwrap();
        assert_eq!(disk.configs["other"].changed, Some(vec!["x".to_string()]));
        assert_eq!(
            disk.configs["git-settings"].changed,
            Some(vec!["a".to_string()])
        );
    }

    #[tokio::test]
    async fn a_revert_the_catalog_does_not_describe_fails() {
        let s = setup();
        s.runner.rule("undo-", 0, "");
        let u = Unit {
            steps: vec![
                UnitStep {
                    label: "a".into(),
                    key: "a".into(),
                    cmd: Some("undo-a".into()),
                    ..Default::default()
                },
                UnitStep {
                    label: "b".into(),
                    key: "b".into(),
                    ..Default::default()
                },
            ],
            ..unit("cfg", "", &[])
        };
        let (rec, _, _) = run(
            &s,
            Plan {
                units: vec![u],
                skipped: vec![],
            },
        )
        .await;
        assert_eq!(outcomes(&rec), vec![("cfg", "failed")]);
        let detail = rec.units[0].detail.clone().unwrap();
        assert!(detail.contains("undo it by hand"), "{detail}");
        // What it got through stays done for the retry.
        assert_eq!(rec.units[0].done_steps, ["a"]);
    }

    #[tokio::test]
    async fn a_revert_that_stopped_halfway_resumes_where_it_failed() {
        let s = setup();
        let step = |l: &str| UnitStep {
            label: l.into(),
            key: l.into(),
            cmd: Some(format!("undo-{l}")),
            only_if: Some(format!("in-place-{l}")),
            ..Default::default()
        };
        let revert = |steps: Vec<UnitStep>| Plan {
            units: vec![Unit {
                steps,
                ..unit("cfg", "", &[])
            }],
            skipped: vec![],
        };
        // Undoing b fails: the record keeps that a got through.
        s.runner
            .rule("undo-b", 1, "error: busy")
            .rule("undo-", 0, "")
            .rule("in-place-", 0, "");
        let plain = |v: Vec<UnitStep>| -> Vec<UnitStep> {
            v.into_iter()
                .map(|s| UnitStep { only_if: None, ..s })
                .collect()
        };
        let (rec, _, _) = run(&s, revert(plain(vec![step("a"), step("b"), step("c")]))).await;
        assert_eq!(outcomes(&rec), vec![("cfg", "failed")]);
        assert_eq!(rec.units[0].done_steps, ["a"]);
        // The same progress is on disk as it happens, for a run envira does not live to record.
        let dir = s.ctx.paths.run_dir(&s.ctx.run_id);
        assert_eq!(state::read_progress(&dir, "cfg"), ["a"]);
        // The retry starts at b, as it is (it may have undone part of its change); c only runs
        // while its change is in place, and it no longer is.
        s.runner
            .rules
            .lock()
            .unwrap()
            .retain(|(n, ..)| n != "undo-b");
        s.runner
            .rules
            .lock()
            .unwrap()
            .insert(0, ("in-place-c".into(), 1, String::new()));
        s.runner.log.lock().unwrap().clear();
        let (steps, resumed) = crate::plan::resume_revert(
            vec![step("a"), step("b"), step("c")],
            &rec.units[0].done_steps,
        );
        // b fails again: the record still has a, which this run left out.
        s.runner
            .rules
            .lock()
            .unwrap()
            .insert(0, ("undo-b".into(), 1, String::new()));
        let mut plan = revert(steps.clone());
        plan.units[0].resumed = resumed.clone();
        // The record written before anything runs already has them.
        assert_eq!(
            RunRecord::planned(&plan, "r", "retry").units[0].done_steps,
            resumed
        );
        let (rec, _, _) = run(&s, plan).await;
        assert_eq!(rec.units[0].done_steps, ["a"]);
        // Then it goes through.
        s.runner.rules.lock().unwrap().remove(0);
        s.runner.log.lock().unwrap().clear();
        let mut plan = revert(steps);
        plan.units[0].resumed = resumed;
        let (rec, _, events) = run(&s, plan).await;
        assert_eq!(outcomes(&rec), vec![("cfg", "ok")]);
        assert_eq!(s.runner.ran(), ["undo-b"]);
        assert!(rec.units[0].done_steps.is_empty());
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Event::Line(_, l) if l.contains("c · nothing to undo")))
        );
    }

    #[tokio::test]
    async fn units_wait_for_their_dependencies() {
        let s = setup();
        s.runner.rule("ok", 0, "").rule("boom", 1, "error: boom");
        let units = vec![
            unit("a", "ok a", &[]),
            unit("b", "ok b", &["a"]),
            unit("c", "boom c", &[]),
            unit("d", "ok d", &["c"]),
            unit("e", "ok e", &["b", "a"]),
        ];
        let mut ctx = ctx_of(&s);
        ctx.jobs = 4;
        let plan = Plan {
            units,
            skipped: vec![],
        };
        let (tx, mut rx) = events();
        let (_ctl_tx, ctl_rx) = watch::channel(Control::default());
        let (rec, _) = execute(plan, ctx, State::default(), tx, ctl_rx).await;
        let mut events = Vec::new();
        while let Ok(e) = rx.try_recv() {
            events.push(e);
        }
        assert_eq!(
            outcomes(&rec),
            vec![
                ("a", "ok"),
                ("b", "ok"),
                ("c", "failed"),
                ("d", "blocked"),
                ("e", "ok")
            ]
        );
        let pos = |want: &dyn Fn(&Event) -> bool| events.iter().position(want).unwrap();
        let finished =
            |i: usize| move |e: &Event| matches!(e, Event::UnitFinished(j, ..) if *j == i);
        let start = |i: usize| move |e: &Event| matches!(e, Event::UnitStarted(j) if *j == i);
        assert!(pos(&finished(0)) < pos(&start(1)));
        assert!(pos(&finished(1)) < pos(&start(4)));
        // a and c had no dependencies and started before either finished.
        assert!(pos(&start(2)) < pos(&finished(0)));
        assert!(!started(&events).contains(&3));
    }
}
