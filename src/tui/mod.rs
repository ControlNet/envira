//! Terminal UI: one event channel fed by input, a ticker, detection and the executor; the UI
//! only folds events into `App` and redraws, so it never blocks on work.

pub mod app;
pub mod theme;
pub mod ui;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event as TermEvent, EventStream, KeyEventKind, MouseEventKind};
use futures::StreamExt;
use ratatui::DefaultTerminal;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::app::Session;
use crate::exec::{self, Control};
use crate::latest::{self, Fetch, Latest};
use crate::plan::Plan;
use crate::selfupdate;
use crate::state::{self, State};
use crate::status::{self, Snapshot};
use app::{App, Cmd};
use theme::Theme;

enum AppEvent {
    Term(TermEvent),
    Tick,
    /// From detection number `.0` (see [`DETECTION`]).
    Snapshot(u64, Box<Snapshot>, Option<State>),
    Latest(u64, BTreeMap<String, Latest>),
    /// A newer envira release, if any.
    SelfLatest(Option<String>),
    Exec(exec::Event),
    /// The run task ended without sending `Event::Finished`.
    ExecClosed,
    Error(String),
    /// SIGTERM or SIGHUP (the terminal went away).
    Terminate,
    /// The shell environment written for run `.0` (the files changed), or why not.
    ShellEnv(String, Result<Vec<String>, String>),
    /// What sudo said to the password typed in the dialog, with the password when it took it.
    Sudo(
        crate::sudo_prompt::Check,
        Option<crate::sudo_prompt::Secret>,
    ),
}

/// What SIGTERM/SIGHUP need besides the UI loop, which can be stuck writing to a terminal that
/// stopped reading (flow control, a stalled SSH connection): the running plan's control, and
/// whether its record is final.
#[derive(Default)]
struct Shutdown {
    run: std::sync::Mutex<Option<(watch::Sender<Control>, Arc<AtomicBool>)>>,
    /// Self-update may be replacing the binary: wait for it.
    away: AtomicBool,
}

impl Shutdown {
    fn settled(&self) -> bool {
        let run_done = self
            .run
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|(_, done)| done.load(Ordering::SeqCst));
        run_done && !self.away.load(Ordering::SeqCst)
    }
}

/// SIGTERM/SIGHUP: cancels the running steps here, then tells the UI loop. Once nothing is left
/// to record, the UI loop gets a few seconds to restore the terminal and leave; if it is stuck
/// on the terminal, envira leaves without it (128 + signal).
fn spawn_signals(tx: mpsc::UnboundedSender<AppEvent>, shutdown: Arc<Shutdown>) {
    use tokio::signal::unix::{SignalKind, signal};
    tokio::spawn(async move {
        let (Ok(mut term), Ok(mut hup)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::hangup()),
        ) else {
            return;
        };
        loop {
            let sig = tokio::select! {
                _ = term.recv() => libc::SIGTERM,
                _ = hup.recv() => libc::SIGHUP,
            };
            if let Some((ctl, _)) = shutdown.run.lock().unwrap().as_ref() {
                ctl.send_modify(|c| {
                    c.stop = true;
                    c.cancel_seq += 1;
                });
            }
            let _ = tx.send(AppEvent::Terminate);
            let shutdown = shutdown.clone();
            tokio::spawn(async move {
                while !shutdown.settled() {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
                std::process::exit(128 + sig);
            });
        }
    });
}

pub async fn run(sess: Session) -> Result<i32> {
    let theme = Theme::detect();
    let mut terminal = init();
    // ratatui's hook restores the screen on a panic; the mouse must be released too.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        mouse(false);
        hook(info);
    }));
    let res = event_loop(&mut terminal, sess, theme).await;
    restore();
    res
}

/// Clicks and the wheel are on unless `ENVIRA_MOUSE=0`.
fn mouse_on() -> bool {
    std::env::var("ENVIRA_MOUSE").map_or(true, |v| v != "0")
}

/// Button and wheel reports only (1000, SGR 1006): no motion events, so moving the pointer
/// costs nothing, even over SSH.
fn mouse(on: bool) {
    use std::io::Write;
    if !mouse_on() {
        return;
    }
    let seq: &[u8] = if on {
        b"\x1b[?1000h\x1b[?1006h"
    } else {
        b"\x1b[?1006l\x1b[?1000l"
    };
    let mut out = std::io::stdout();
    let _ = out.write_all(seq);
    let _ = out.flush();
}

fn init() -> DefaultTerminal {
    let t = ratatui::init();
    mouse(true);
    t
}

fn restore() {
    mouse(false);
    ratatui::restore();
}

fn spawn_input(tx: mpsc::UnboundedSender<AppEvent>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut events = EventStream::new();
        while let Some(Ok(ev)) = events.next().await {
            if let TermEvent::Mouse(m) = &ev
                && matches!(m.kind, MouseEventKind::Moved | MouseEventKind::Drag(_))
            {
                continue;
            }
            if tx.send(AppEvent::Term(ev)).is_err() {
                break;
            }
        }
    })
}

/// The latest detection started: the snapshot of an earlier one that ends later is older.
static DETECTION: AtomicU64 = AtomicU64::new(0);
/// The latest detection that checks latest versions online: an earlier one still checking when
/// another starts (`r`, after a run) must not put its older answers over the newer ones, on
/// screen or in the cache. A detection from the cache alone leaves it to finish.
static FETCHING: AtomicU64 = AtomicU64::new(0);

fn current_detection(n: u64) -> bool {
    DETECTION.load(Ordering::SeqCst) == n
}

fn current_fetch(n: u64) -> bool {
    FETCHING.load(Ordering::SeqCst) == n
}

/// Detects everything and sends the snapshot (with cached latest versions), then checks latest
/// versions per `fetch` and sends those answers.
/// `prefer_system` is the TUI's current scope choice (`S`), which can differ from `--scope`.
fn spawn_detect(
    sess: &Session,
    tx: mpsc::UnboundedSender<AppEvent>,
    fetch: Fetch,
    prefer_system: bool,
) {
    let (cat, facts, runner, paths) = (
        sess.catalog.clone(),
        sess.facts.clone(),
        sess.runner.clone(),
        sess.paths.clone(),
    );
    let n = DETECTION.fetch_add(1, Ordering::SeqCst) + 1;
    if fetch != Fetch::CacheOnly {
        FETCHING.store(n, Ordering::SeqCst);
    }
    tokio::spawn(async move {
        let state = match State::load(&paths) {
            Ok(s) => s,
            Err(e) => {
                let _ = tx.send(AppEvent::Error(format!("{e:#}")));
                None
            }
        };
        let mut snap =
            status::snapshot(&cat, &facts, state.as_ref(), runner.as_ref(), prefer_system).await;
        let mut cache = latest::Cache::load(&paths);
        let cached = latest::check(
            &cat,
            &facts,
            &snap,
            runner.as_ref(),
            &mut cache,
            Fetch::CacheOnly,
        )
        .await;
        snap.apply_latest(&cached);
        let fresh = (fetch != Fetch::CacheOnly).then(|| snap.clone());
        if tx
            .send(AppEvent::Snapshot(n, Box::new(snap), state))
            .is_err()
        {
            return;
        }
        if let Some(snap) = fresh {
            let answers =
                latest::check(&cat, &facts, &snap, runner.as_ref(), &mut cache, fetch).await;
            if !current_fetch(n) {
                return;
            }
            let _ = cache.save(&paths, &facts);
            let _ = tx.send(AppEvent::Latest(n, answers));
        }
    });
}

/// Looks for a newer envira release (`selfupdate::newer`), off the UI thread.
fn spawn_self_check(sess: &Session, tx: mpsc::UnboundedSender<AppEvent>, fetch: Fetch) {
    let (paths, facts) = (sess.paths.clone(), sess.facts.clone());
    tokio::task::spawn_blocking(move || {
        let _ = tx.send(AppEvent::SelfLatest(selfupdate::newer(
            &paths, &facts, fetch,
        )));
    });
}

async fn event_loop(term: &mut DefaultTerminal, mut sess: Session, theme: Theme) -> Result<i32> {
    let (tx, mut rx) = mpsc::unbounded_channel::<AppEvent>();
    let mut input = spawn_input(tx.clone());
    let shutdown = Arc::new(Shutdown::default());
    spawn_signals(tx.clone(), shutdown.clone());
    {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_millis(200));
            loop {
                iv.tick().await;
                if tx.send(AppEvent::Tick).is_err() {
                    break;
                }
            }
        });
    }
    spawn_detect(&sess, tx.clone(), Fetch::IfStale, sess.prefer_system());
    spawn_self_check(&sess, tx.clone(), Fetch::IfStale);
    let mut app = App::new(
        &sess.loaded,
        sess.catalog.clone(),
        sess.facts.clone(),
        sess.paths.clone(),
        sess.prefer_system(),
    );
    app.checking_latest = true;
    app.scope_fixed = sess.global.scope.is_some();
    let mut keepalive: Option<JoinHandle<()>> = None;
    // sudo's password, from the dialog to the run that needs it, and its helper during the run.
    let mut password: Option<crate::sudo_prompt::Secret> = None;
    let mut askpass: Option<crate::askpass::Askpass> = None;
    // The running plan's events, read here and not forwarded: while the screen is busy they
    // wait in their own bounded queue.
    let mut exec_rx: Option<exec::EventRx> = None;
    // The terminal failed while a run was going: it is being cancelled, and envira leaves with
    // this error once the run is recorded.
    let mut broken: Option<std::io::Error> = None;

    loop {
        // After SIGHUP the terminal is gone; keep winding the run down without drawing.
        if let Err(e) = term.draw(|f| ui::draw(f, &app, &theme))
            && !app.quitting
        {
            // Leaving now would drop the run halfway, its steps still running: stop it first.
            if app.terminate() {
                return Err(e.into());
            }
            broken = Some(e);
        }
        let first = tokio::select! {
            ev = rx.recv() => match ev {
                Some(ev) => ev,
                None => return Ok(0),
            },
            ev = next_exec(&mut exec_rx) => ev.map_or(AppEvent::ExecClosed, AppEvent::Exec),
        };
        // Fold what is already queued into one redraw (fast installer output), up to a limit
        // so keys and redraws keep coming during a flood.
        let mut batch = vec![first];
        while batch.len() < BATCH
            && let Ok(ev) = rx.try_recv()
        {
            batch.push(ev);
        }
        if let Some(erx) = &mut exec_rx {
            while batch.len() < BATCH
                && let Ok(ev) = erx.try_recv()
            {
                batch.push(AppEvent::Exec(ev));
            }
        }
        let mut cmds = Vec::new();
        for ev in batch {
            match ev {
                AppEvent::Term(TermEvent::Key(k)) if k.kind == KeyEventKind::Press => {
                    cmds.extend(app.on_key(k))
                }
                AppEvent::Term(TermEvent::Mouse(m)) => cmds.extend(app.on_mouse(m)),
                AppEvent::Term(_) => {}
                AppEvent::Tick => app.tick += 1,
                AppEvent::Snapshot(n, s, st) if current_detection(n) => app.on_snapshot(*s, st),
                AppEvent::Latest(n, a) if current_fetch(n) => app.on_latest(a),
                AppEvent::Snapshot(..) | AppEvent::Latest(..) => {}
                AppEvent::SelfLatest(v) => app.on_self_latest(v),
                AppEvent::Exec(e) => {
                    let finished = matches!(e, exec::Event::Finished(_));
                    if finished {
                        exec_rx = None;
                        if let Some(k) = keepalive.take() {
                            k.abort();
                        }
                        drop(askpass.take());
                    }
                    let after = app.on_exec(e);
                    if finished && app.quitting {
                        return match broken.take() {
                            Some(e) => Err(e.into()),
                            None => Ok(1),
                        };
                    }
                    cmds.extend(after);
                }
                AppEvent::ExecClosed => {
                    exec_rx = None;
                    if let Some(k) = keepalive.take() {
                        k.abort();
                    }
                    drop(askpass.take());
                    let after = app.on_exec_closed();
                    if app.quitting {
                        return match broken.take() {
                            Some(e) => Err(e.into()),
                            None => Ok(1),
                        };
                    }
                    cmds.extend(after);
                }
                AppEvent::ShellEnv(id, r) => app.on_shell_env(id, r),
                AppEvent::Sudo(check, pw) => {
                    password = pw;
                    cmds.extend(app.on_sudo(check));
                }
                AppEvent::Terminate => {
                    if app.terminate() {
                        return Ok(1);
                    }
                }
                AppEvent::Error(e) => {
                    app.detecting = false;
                    app.notify(e);
                }
            }
        }
        for cmd in cmds {
            match cmd {
                Cmd::Quit => return Ok(0),
                Cmd::Refresh(fetch) => {
                    app.detecting = true;
                    app.checking_latest |= fetch != Fetch::CacheOnly;
                    spawn_detect(&sess, tx.clone(), fetch, app.prefer_system);
                    if fetch != Fetch::CacheOnly {
                        spawn_self_check(&sess, tx.clone(), fetch);
                    }
                }
                Cmd::Reload => match sess.reload() {
                    Ok(()) => {
                        app.catalog = sess.catalog.clone();
                        app.catalog_warnings = sess.loaded.warnings.clone();
                        match app::catalog_warning(&app.catalog_warnings) {
                            Some(w) => app.warn(w),
                            None => app.notify("Catalog reloaded"),
                        }
                        spawn_detect(&sess, tx.clone(), Fetch::CacheOnly, app.prefer_system);
                    }
                    Err(e) => {
                        app.detecting = false;
                        app.notify(format!("{e:#}").lines().next().unwrap_or("").to_string());
                    }
                },
                Cmd::SelfUpdate => {
                    let (msg, updated) = self_update(term, &mut input, &tx, &shutdown.away).await?;
                    if updated {
                        // This process is still the old version; the next start is the new one.
                        app.self_latest = None;
                        app.self_updated = true;
                    }
                    if let Some(msg) = msg {
                        app.warn(msg);
                    }
                }
                Cmd::SaveBundle {
                    bundle,
                    follow,
                    seen,
                } => {
                    save_bundle(&sess.paths, &sess.facts, &mut app, bundle, follow, seen);
                }
                Cmd::Adopt { records, seen } => {
                    save_adopt(&sess.paths, &sess.facts, &mut app, records, seen);
                }
                Cmd::WriteShellEnv(run_id) => {
                    let (tx, ctx) = (tx.clone(), sess.exec_ctx("env".into(), true));
                    tokio::spawn(async move {
                        let r = exec::regenerate_shell_env(&ctx).await;
                        if r.is_ok()
                            && let Ok(mut rec) = state::RunRecord::load(&ctx.paths, &run_id)
                        {
                            // `envira retry` and the next start no longer offer it.
                            rec.shell_env_error = None;
                            let _ = rec.save(&ctx.paths, &ctx.facts);
                        }
                        let _ = tx.send(AppEvent::ShellEnv(run_id, r));
                    });
                }
                Cmd::ExportScript(plan) => {
                    let f = sess.paths.state_dir.join("plan.sh");
                    match state::write_atomic(
                        &f,
                        crate::plan::as_script(&plan).as_bytes(),
                        &sess.facts,
                    ) {
                        Ok(()) => app.notify(format!("Saved {}", f.display())),
                        Err(e) => app.notify(format!("{e:#}")),
                    }
                }
                Cmd::Sudo(password) => {
                    let tx = tx.clone();
                    tokio::task::spawn_blocking(move || {
                        let check = crate::sudo_prompt::check(&password);
                        let keep = (check == crate::sudo_prompt::Check::Ok).then_some(password);
                        let _ = tx.send(AppEvent::Sudo(check, keep));
                    });
                }
                Cmd::StartRun { plan, command } => {
                    if app.plan.is_none() || app.sudo.is_some() {
                        continue;
                    }
                    let lock = match state::RunLock::acquire(&sess.paths, &sess.facts) {
                        Ok(l) => l,
                        Err(e) => {
                            password = None;
                            app.leave_plan();
                            app.notify(format!("{e:#}"));
                            continue;
                        }
                    };
                    if plan.needs_sudo(&sess.facts) {
                        // The password typed in the dialog goes to the steps' sudo.
                        match password.take() {
                            Some(pw) => match crate::askpass::Askpass::start(pw) {
                                Ok(a) => askpass = Some(a),
                                Err(e) => {
                                    app.leave_plan();
                                    app.notify(format!(
                                        "cannot hand sudo's password to the steps: {e}"
                                    ));
                                    continue;
                                }
                            },
                            // sudo wants a password after all (a ticket from this terminal,
                            // which steps do not see, or one that ran out): ask in the dialog.
                            None if !crate::app::sudo_without_password() => {
                                drop(lock);
                                app.ask_sudo();
                                continue;
                            }
                            None => {}
                        }
                        keepalive = Some(crate::app::sudo_keepalive());
                    }
                    exec_rx = Some(start_run(&sess, &mut app, plan, command, lock, &shutdown));
                }
            }
        }
    }
}

/// `envira self-update` on the normal screen, then offers
/// to restart into the new binary. Returns a toast for when it comes back to the TUI, and
/// whether the binary was replaced.
async fn self_update(
    term: &mut DefaultTerminal,
    input: &mut JoinHandle<()>,
    tx: &mpsc::UnboundedSender<AppEvent>,
    away: &AtomicBool,
) -> Result<(Option<String>, bool)> {
    input.abort();
    restore();
    let opts = selfupdate::Opts {
        check: false,
        version: None,
    };
    // Only while the binary may be being replaced: the prompts after it do not hold up SIGTERM.
    away.store(true, Ordering::SeqCst);
    let res = tokio::task::spawn_blocking(move || selfupdate::run(&opts)).await;
    away.store(false, Ordering::SeqCst);
    let res = res?;
    let updated = matches!(res, Ok(selfupdate::Outcome::Updated(_)));
    let toast = match res {
        Ok(selfupdate::Outcome::Updated(exe)) => {
            if ask("Restart envira now? [Y/n] ", true) {
                use std::os::unix::process::CommandExt;
                // Only returns when the exec failed.
                let e = std::process::Command::new(&exe)
                    .args(std::env::args_os().skip(1))
                    .exec();
                Some(format!("could not restart {}: {e}", exe.display()))
            } else {
                Some("envira was updated: restart it to use the new version".into())
            }
        }
        Ok(selfupdate::Outcome::Unchanged(_)) => {
            ask("Press enter to go back to envira ", true);
            None
        }
        Err(e) => {
            eprintln!("envira: {e:#}");
            ask("Press enter to go back to envira ", true);
            Some("envira was not updated".into())
        }
    };
    *term = init();
    term.clear()?;
    *input = spawn_input(tx.clone());
    Ok((toast, updated))
}

/// Reads a yes/no answer from the terminal; `default` on a bare enter.
fn ask(prompt: &str, default: bool) -> bool {
    use std::io::Write;
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    if std::io::stdin().read_line(&mut answer).is_err() {
        return default;
    }
    match answer.trim() {
        "" => default,
        a => matches!(a, "y" | "Y" | "yes"),
    }
}

/// Events handled before the next redraw, at most.
const BATCH: usize = 2048;

async fn next_exec(rx: &mut Option<exec::EventRx>) -> Option<exec::Event> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Starts the plan; returns its events.
fn start_run(
    sess: &Session,
    app: &mut App,
    plan: Plan,
    command: String,
    lock: state::RunLock,
    shutdown: &Shutdown,
) -> exec::EventRx {
    let (ctl_tx, ctl_rx) = watch::channel(Control::default());
    let (etx, erx) = exec::events();
    let ctx = sess.exec_ctx(command, true);
    let run_id = ctx.run_id.clone();
    lock.mark_run(&run_id);
    // The state on disk, read under the run lock: `app.state` is from the last scan, and a
    // run finished since (retry with `r` right away) would lose that run's records.
    let st = match sess.state() {
        Ok(Some(st)) => st,
        _ => app.state.clone().unwrap_or_default(),
    };
    app.state = Some(st.clone());
    let run = plan.clone();
    spawn_run(shutdown, ctl_tx.clone(), async move {
        let _lock = lock;
        let _ = exec::execute(run, ctx, st, etx, ctl_rx).await;
    });
    app.start_run(plan, run_id, Some(ctl_tx));
    erx
}

/// Marks a run task done on drop, including when it unwinds on a panic.
struct DoneGuard(Arc<AtomicBool>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn spawn_run<F>(shutdown: &Shutdown, ctl_tx: watch::Sender<Control>, fut: F) -> JoinHandle<()>
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let done = Arc::new(AtomicBool::new(false));
    *shutdown.run.lock().unwrap() = Some((ctl_tx, done.clone()));
    tokio::spawn(async move {
        let _done = DoneGuard(done);
        fut.await;
    })
}

fn save_bundle(
    paths: &state::Paths,
    facts: &crate::facts::Facts,
    app: &mut App,
    bundle: String,
    follow: bool,
    seen: std::collections::BTreeSet<String>,
) {
    match State::update(paths, facts, |st| {
        if follow {
            if !st.bundles.contains(&bundle) {
                st.bundles.push(bundle);
            }
        } else {
            st.bundles.retain(|b| b != &bundle);
        }
        st.seen.extend(seen);
    }) {
        Ok(st) => app.state = Some(st),
        Err(e) => app.notify(format!("could not save state: {e:#}")),
    }
}

fn save_adopt(
    paths: &state::Paths,
    facts: &crate::facts::Facts,
    app: &mut App,
    records: Vec<(String, crate::state::ToolRecord)>,
    seen: std::collections::BTreeSet<String>,
) {
    // Not while a run goes on: it saves the tools it read when it started.
    let saved = state::RunLock::acquire(paths, facts).and_then(|_lock| {
        State::update(paths, facts, |st| {
            st.tools.extend(records);
            st.seen.extend(seen);
        })
    });
    match saved {
        Ok(st) => app.state = Some(st),
        Err(e) => app.notify(format!("not adopted: {e:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    #[test]
    fn bundle_follow_and_unfollow_keep_bundles_added_by_another_process() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app::tests::app();
        a.paths = state::Paths {
            state_dir: dir.path().join("state"),
            config_dir: dir.path().join("config"),
            cache_dir: dir.path().join("cache"),
        };
        // Initial state on disk matches the TUI's in-memory state: ["terminal"].
        let (paths, facts) = (a.paths.clone(), a.facts.clone());
        a.state.as_ref().unwrap().save(&paths, &facts).unwrap();

        // Another envira process follows "base" meanwhile (like `envira install base -y`).
        State::update(&paths, &facts, |st| {
            st.bundles.push("base".into());
        })
        .unwrap();

        // TUI follows "ai-agents": "base" from disk must stay on disk and in the TUI.
        a.focus = app::Focus::Bundles;
        a.bundle_cursor = a
            .bundle_ids()
            .iter()
            .position(|b| b == "ai-agents")
            .unwrap();
        let cmds = a.on_key(key(KeyCode::Char(' ')));
        for cmd in cmds {
            if let Cmd::SaveBundle {
                bundle,
                follow,
                seen,
            } = cmd
            {
                save_bundle(&paths, &facts, &mut a, bundle, follow, seen);
            }
        }
        let disk = State::load(&paths).unwrap().unwrap();
        assert_eq!(disk.bundles, vec!["terminal", "base", "ai-agents"]);
        assert!(a.subscribed("terminal"));
        assert!(a.subscribed("base"));
        assert!(a.subscribed("ai-agents"));

        // Another process follows "shell" before the TUI unfollows "terminal".
        State::update(&paths, &facts, |st| {
            st.bundles.push("shell".into());
        })
        .unwrap();
        a.bundle_cursor = a.bundle_ids().iter().position(|b| b == "terminal").unwrap();
        let cmds = a.on_key(key(KeyCode::Char(' ')));
        for cmd in cmds {
            if let Cmd::SaveBundle {
                bundle,
                follow,
                seen,
            } = cmd
            {
                save_bundle(&paths, &facts, &mut a, bundle, follow, seen);
            }
        }
        let disk = State::load(&paths).unwrap().unwrap();
        assert_eq!(disk.bundles, vec!["base", "ai-agents", "shell"]);
        assert!(!a.subscribed("terminal"));
        assert!(a.subscribed("base"));
        assert!(a.subscribed("ai-agents"));
        assert!(a.subscribed("shell"));

        // Another process already followed "editors" before the TUI follows it: no duplicate.
        State::update(&paths, &facts, |st| {
            st.bundles.push("editors".into());
        })
        .unwrap();
        a.bundle_cursor = a.bundle_ids().iter().position(|b| b == "editors").unwrap();
        for cmd in a.on_key(key(KeyCode::Char(' '))) {
            if let Cmd::SaveBundle {
                bundle,
                follow,
                seen,
            } = cmd
            {
                save_bundle(&paths, &facts, &mut a, bundle, follow, seen);
            }
        }
        let disk = State::load(&paths).unwrap().unwrap();
        assert_eq!(disk.bundles, vec!["base", "ai-agents", "shell", "editors"]);
    }

    #[test]
    fn first_run_adopt_keeps_the_catalog_seen_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app::tests::app();
        a.paths = state::Paths {
            state_dir: dir.path().join("state"),
            config_dir: dir.path().join("config"),
            cache_dir: dir.path().join("cache"),
        };
        let (paths, facts) = (a.paths.clone(), a.facts.clone());

        // First run with no state.toml on disk yet.
        let mut snap = a.snap.clone().unwrap();
        snap.first_run = true;
        for i in &mut snap.items {
            i.desired = false;
        }
        a.screen = app::Screen::Loading;
        a.state = None;
        a.selected.clear();
        a.on_snapshot(snap, None);
        assert!(State::load(&paths).unwrap().is_none());

        a.focus = app::Focus::Items;
        let target_idx = a
            .rows()
            .iter()
            .position(|i| i.adoption().is_some())
            .unwrap();
        let target_id = a.rows()[target_idx].id.clone();
        a.cursor = target_idx;
        for cmd in a.on_key(key(KeyCode::Char('A'))) {
            if let Cmd::Adopt { records, seen } = cmd {
                save_adopt(&paths, &facts, &mut a, records, seen);
            }
        }

        let disk = State::load(&paths).unwrap().unwrap();
        assert!(disk.is_managed(&target_id));
        for id in a.catalog.item_ids() {
            assert!(
                disk.seen.contains(&id),
                "{id} missing from seen set after first-run adopt"
            );
        }
        assert!(a.state.as_ref().unwrap().seen.contains("codex"));
    }

    #[tokio::test]
    async fn panicking_run_task_still_settles_shutdown() {
        let shutdown = Shutdown::default();
        let (ctl_tx, _ctl_rx) = watch::channel(Control::default());
        let (etx, erx) = exec::events();
        let mut exec_rx = Some(erx);
        let handle = spawn_run(&shutdown, ctl_tx, async move {
            let _etx = etx;
            panic!("boom");
        });
        assert!(handle.await.unwrap_err().is_panic());
        assert!(
            shutdown.settled(),
            "shutdown stayed unsettled after run task panicked"
        );
        assert!(next_exec(&mut exec_rx).await.is_none());
    }
}
