# Whole-project review and fixes (2026-12-19, after 0.1.8)

Codex (`gpt-6.3-astra`, high effort, read-only) reviewed the whole repository at df19762 and
reported 34 findings. Most were inferred from the code, not reproduced. Each was checked
against the code and the notes in this directory. Three agy workers then fixed the confirmed
ones, each in its own worktree with a failing test first.

## Fixed

- **Forget sticks.** `config revert --forget` also removes that config's `<run>/<id>.applying`
  journals (`State::forget_configs`), so `State::load` no longer brings the record back. `retry`
  drops revert targets whose record is gone or empty (`RetryTargets::retain_reverts`), and
  `Planner::revert` needs a record on retry as well. A legacy record (`changed = None`) still
  reverts in full.
- **Repeated targets.** `config revert x x` plans x once; repeated skipped install/update
  targets are listed once.
- **Relative env dirs.** `ENVIRA_STATE_DIR`, `ENVIRA_CONFIG_DIR`, `ENVIRA_CACHE_DIR` and the XDG
  fallbacks are made absolute against the starting directory in `Paths::new`. Before, a child
  `envira fs` ran in the unit's temp dir and wrote its backups there.
- **Failed installs keep the route.** A failed or cancelled install/update keeps method, entry,
  scope, version and `installed_at` of the last successful install, and records only the result,
  error and run.
- **doctor.** `rc_duplicates` reports `~/<rc>:<line>: <what matched>` (`export K`, `alias x`, a
  path), never the value. Exports whose rendered value refers to the variable itself
  (`${K:-}`, e.g. the Infisical credentials) are not reported: the user's line is the source.
- **Text plan** shows every line of a multi-line step, not only the first.
- **`plan --script`.** `mktemp -d` and `cd` failures exit the unit's subshell (under `set -e` a
  failure inside an `&&` list does not stop the script); the trap is set after mktemp succeeds.
- **`update` with names.** `--check` lists only the expanded selection, and latest-version
  queries cover only it.
- **`update --offline`** loads the cached remote catalog (else the embedded one) with no HTTP
  request (`remote::cached_layer`), and shows no release notice.
- **Unknown installed version.** A tool whose installed version cannot be read is no longer
  "up to date": automatic updates skip it as "installed version unknown", `update --check` lists
  it under unknown, and `update <id>` runs its updater (as it already did for an unknown latest).
- **Forced installs** wire dependencies between forced targets whatever the argument order.
- **Catalog validation** errors when a bundle id equals a tool or config id.
- **`status --json`** returns a write error instead of panicking.
- **`fs line`** refuses to replace a line that opens a multi-line value (unclosed `(` or quote,
  trailing `\`), e.g. a multi-line `plugins=(`, and names the file and line.
- **Catalog:** ncdu's user install creates `{bin_dir}`; gotify renames `cli` in `go env GOBIN`
  (else `GOPATH/bin`); the `zellij-config` check also needs the locked Ctrl-b → Tmux and
  Enter/Esc → Locked bindings that `fix_zellij_kdl.py` writes.
- **askpass** links its helper to the live executable path (Linux appends ` (deleted)` after a
  self-update replaced the binary).
- **TUI** first-run adoption keeps the seen set (as CLI adoption does).
- **envira.sh** prints progress on stderr, so `… | bash -s -- status --json | jq` works.
- **Workflows.** `release` and `verify-crate` run only for a tag push, not a manual (TestPyPI)
  dispatch. `release-web` deploys only from main pushes: a tag run finishing after a newer main
  push would have put the older catalog back (user's decision).

## Left as it is

- **The user's decisions:** the `ienv.sh` cache is shared across project/env/path; the legacy
  `run.sh`/`run_user.sh` remove `~/neofetch` and `./yay` even when the clone failed.
- **yay in user mode.** The AUR route runs `makepkg -si`, which calls sudo itself, and is not
  marked system scope. A worker's fix (system scope, plus a root path that builds as `{user}`
  and installs with `pacman -U`) was dropped. It was one long shell line that only a mocked test
  covered, and catalog edits go live at once. A cleaner fix needs the build unprivileged and the
  install through `{sudo}`.
- **Deliberate design:** the OpenCode revert restores whole files (the documented keep/restore
  model). `ENVIRA_NO_LAUNCH` with arguments still runs envira, because the arguments are an
  explicit request.
- **Contrived or race-only cases,** deferred:
  - a forgotten config's backup reused by a later apply;
  - a stale revert confirmation while another process reverts;
  - shell-env regeneration racing an install;
  - doctor adoption racing a new adoptable tool;
  - an OpenCode revert resumed after the second restore failed;
  - run pruning after the clock went back;
  - `update docker` rerunning the vendor script;
  - `bat-link` over a hand-installed `/usr/local/bin/bat` without `batcat`.
