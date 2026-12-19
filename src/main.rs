mod app;
mod apt;
mod askpass;
mod catalog;
mod cli;
mod commands;
mod diagnose;
mod exec;
mod facts;
mod fetch;
mod files;
mod fs;
mod json;
mod latest;
mod net;
mod plan;
mod runner;
mod selfupdate;
mod shellenv;
mod state;
mod status;
mod sudo_prompt;
mod template;
mod tui;
mod version;

use clap::Parser;

use cli::{Cli, Command, ConfigCmd};

fn main() {
    // sudo asking a run's steps for the password (see `askpass`).
    if let Some(code) = askpass::helper_main() {
        std::process::exit(code);
    }
    let cli = Cli::parse();
    let json = cli.command.as_ref().is_some_and(Command::json);
    if reads_only(&cli.command) {
        // SAFETY: called before any thread starts; restores the default action.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }
    let code = match run(cli) {
        Ok(c) => c,
        Err(e) if json => {
            json::emit(&json::error(&e));
            2
        }
        Err(e) => {
            eprintln!("envira: {e:#}");
            2
        }
    };
    std::process::exit(code);
}

/// Read-only commands end quietly when the reader goes away (`envira doctor | head`), as other
/// Unix tools do; Rust ignores SIGPIPE, so printing would panic instead. Commands that change the
/// machine keep ignoring it: a closed pipe must not kill an install halfway.
fn reads_only(c: &Option<Command>) -> bool {
    matches!(
        c,
        None | Some(
            Command::Status { .. }
                | Command::Plan { .. }
                | Command::Log { .. }
                | Command::Explain { .. }
                | Command::Doctor { fix: false, .. }
                | Command::Export { .. }
                | Command::Catalog { .. }
        )
    )
}

/// Commands that must not contact the network (`update --offline`).
fn is_offline(c: &Option<Command>) -> bool {
    matches!(c, Some(Command::Update { offline: true, .. }))
}

/// Commands that end by mentioning a newer envira (on a terminal; see `selfupdate::notice`).
fn should_notice(c: &Option<Command>) -> bool {
    matches!(
        c,
        Some(
            Command::Status { .. }
                | Command::Install { .. }
                | Command::Update { offline: false, .. }
                | Command::Retry { .. }
                | Command::Adopt { .. }
        )
    ) && !c.as_ref().is_some_and(Command::json)
}

fn run(cli: Cli) -> anyhow::Result<i32> {
    // Commands called from templates run without a catalog or async runtime.
    match &cli.command {
        Some(Command::Fs { cmd }) => return commands::fs_cmd(cmd),
        Some(Command::FetchRelease {
            repo,
            assets,
            bins,
            to,
            tag,
            install_with,
        }) => {
            fetch::run(&fetch::FetchArgs {
                repo: repo.clone(),
                assets: assets.clone(),
                bins: bins.clone(),
                to: fs::expand(&to.display().to_string()),
                tag: tag.clone(),
                install_with: install_with.split_whitespace().map(String::from).collect(),
            })?;
            return Ok(0);
        }
        Some(Command::AptRefresh { max_age }) => {
            let max_age = max_age.map_or(apt::MAX_AGE, std::time::Duration::from_secs);
            return apt::run(&apt::Paths::default(), max_age);
        }
        Some(Command::Catalog { cmd }) => return commands::catalog_cmd(&cli.global, cmd),
        // Without the catalog: it must work when the published catalog needs a newer envira.
        Some(Command::SelfUpdate { check, version, .. }) => {
            let opts = selfupdate::Opts {
                check: *check,
                version: version.clone(),
            };
            return Ok(match selfupdate::run(&opts)? {
                selfupdate::Outcome::Unchanged(code) => code,
                selfupdate::Outcome::Updated(_) => 0,
            });
        }
        _ => {}
    }
    let offline = is_offline(&cli.command);
    let notice = should_notice(&cli.command);
    // The work is waiting on processes and sockets: a few workers do, where one per core made
    // ~60 threads (and a 4 GB VIRT from their malloc arenas) on big machines.
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().min(4));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()?;
    let code = rt.block_on(async {
        let sess = app::Session::open(&cli.global, offline)?;
        let (paths, facts, budget) = (sess.paths.clone(), sess.facts.clone(), sess.budget.clone());
        let code = match cli.command {
            None if std::io::IsTerminal::is_terminal(&std::io::stdout()) => tui::run(sess).await,
            None => commands::status(&sess, false, false, false).await,
            Some(Command::Status {
                json,
                latest,
                refresh,
            }) => commands::status(&sess, json, latest || refresh, refresh).await,
            Some(Command::Update {
                items,
                check,
                refresh,
                offline,
                run,
            }) => commands::update(&sess, &items, check, refresh, offline, &run).await,
            Some(Command::Adopt {
                items,
                dry_run,
                json,
            }) => commands::adopt(&sess, &items, dry_run, json).await,
            Some(Command::Install {
                from: Some(path),
                force,
                run,
                ..
            }) => commands::install_from(&sess, &path, force, &run).await,
            Some(Command::Install {
                items, force, run, ..
            }) => commands::install(&sess, &items, force, &run).await,
            Some(Command::Retry { run }) => commands::retry(&sess, &run).await,
            Some(Command::Config {
                cmd: ConfigCmd::Apply { items, run },
            }) => commands::config(&sess, &items, false, &run).await,
            Some(Command::Config {
                cmd:
                    ConfigCmd::Revert {
                        items,
                        forget: true,
                        run,
                    },
            }) => commands::forget_configs(&sess, &items, &run),
            Some(Command::Config {
                cmd: ConfigCmd::Revert { items, run, .. },
            }) => commands::config(&sess, &items, true, &run).await,
            Some(Command::Plan {
                items,
                script,
                json,
            }) => commands::plan_cmd(&sess, &items, script, json).await,
            Some(Command::Env) => commands::env_cmd(&sess, false).await,
            Some(Command::Log {
                list: true, json, ..
            }) => commands::log_list(&sess, json),
            Some(Command::Log {
                item, run, json, ..
            }) => commands::log(&sess, item.as_deref(), run.as_deref(), json),
            Some(Command::Doctor { json, fix, yes }) => {
                commands::doctor(&sess, json, fix, yes).await
            }
            Some(Command::Export { file, json }) => commands::export(&sess, file.as_deref(), json),
            Some(Command::Explain { item, json }) => commands::explain(&sess, &item, json).await,
            Some(
                Command::Fs { .. }
                | Command::FetchRelease { .. }
                | Command::AptRefresh { .. }
                | Command::Catalog { .. }
                | Command::SelfUpdate { .. },
            ) => {
                unreachable!()
            }
        };
        let _ = budget.save(&facts);
        let code = code?;
        if notice {
            let _ = tokio::task::spawn_blocking(move || selfupdate::notice(&paths, &facts)).await;
        }
        Ok(code)
    });
    // Not waiting for blocking tasks still going: a run told to end leaves its output to a
    // reader that may never read it (see `run_plan`).
    rt.shutdown_background();
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_fix_is_not_read_only() {
        let plain = Cli::try_parse_from(["envira", "doctor"]).unwrap();
        assert!(reads_only(&plain.command));
        let fix = Cli::try_parse_from(["envira", "doctor", "--fix", "-y", "--json"]).unwrap();
        assert!(!reads_only(&fix.command));
        assert!(fix.command.as_ref().is_some_and(Command::json));
    }

    #[test]
    fn offline_update_disables_release_notice() {
        let off = Cli::try_parse_from(["envira", "update", "--offline"]).unwrap();
        assert!(is_offline(&off.command));
        assert!(!should_notice(&off.command));
        let off_check = Cli::try_parse_from(["envira", "update", "--offline", "--check"]).unwrap();
        assert!(is_offline(&off_check.command));
        assert!(!should_notice(&off_check.command));
        let online = Cli::try_parse_from(["envira", "update", "--check"]).unwrap();
        assert!(!is_offline(&online.command));
        assert!(should_notice(&online.command));
        let online_json = Cli::try_parse_from(["envira", "update", "--check", "--json"]).unwrap();
        assert!(!is_offline(&online_json.command));
        assert!(!should_notice(&online_json.command));
    }
}
