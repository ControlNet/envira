# Whole-project review and fixes (2026-12-11, after 0.1.7)

A read-through of the whole repository found no severe code defect. What it did find, and what
was done about it:

## Fixed

- **Dependency advisories.** `serde_json` and `url` had RUSTSEC advisories and four crates in
  `Cargo.lock` were yanked. They were updated one by one (`cargo update -p ...`), and
  `rust.yaml` now has an `advisories` job (`cargo deny --locked check advisories`, configured
  by `deny.toml`). chrono's "unmaintained" notice is ignored there with a reason: it has no
  fixed version and replacing chrono was not worth it.
- **Network failures were only recognised in curl's wording.** A failed step is retried only
  when `diagnose::diagnose` calls it transient, and the `network` rule was case-sensitive and
  matched little beyond curl. Go (`stream error: stream ID`, `i/o timeout`), npm (`ECONNRESET`
  and friends), git (`RPC failed; curl 56`, `early EOF`), pip (`Read timed out`) and apt
  (`Connection failed`, `Could not connect to`) now count. The rule is case-insensitive, except
  the `E...` codes. apt's and git's 404/403 must not match: the tests in `diagnose.rs` list them.
- **TUI.**
  - Scrolling the run log (PgUp, wheel) and the detail panel (`J`) had no upper limit. The
    draw now records how far each can go (`scroll_max`, `detail_max`), like the plan panels.
  - User mode stayed on after a user-mode plan ran, so the Selected panel previewed without
    sudo while Enter planned with it. `App::start_run` and `App::leave_plan` reset it.
  - Following a bundle saved the TUI's whole in-memory list and dropped a bundle another
    envira process had followed since. `Cmd::SaveBundle` now carries one bundle and the save
    applies that one change inside `State::update`.
  - The plan stays in `App::plan` until the run really starts (`App::start_run`), so a sudo
    prompt that comes late (the ticket ran out) keeps the plan title and the selection.
    The `Cmd::StartRun` handler skips a command whose plan is gone or has a prompt open.
  - A run task that ends without `Event::Finished` (a panic) sets `done` through a drop guard
    and the closed channel ends the run on screen (`App::on_exec_closed`).
  - `Shutdown::away` covers only `selfupdate::run`, not the prompts after it: SIGTERM at
    "Press enter to go back" ends envira after the usual 3 s (exit 143). Checked with a pty.
- **noexec temp dirs.** `envira.sh` and the sudo path of `self-update` ran the download from
  the temp dir to read `--version`; with `/tmp` mounted noexec that failed with "does not run
  on this machine". Both now run it from the directory it is installed into
  (see `envira-self-update.md`).
- **CI.**
  - `rust.yaml` runs weekly (Sunday), so upstream breakage of catalog entries shows without a
    push; its cargo commands use `--locked`.
  - The weekly legacy test tries its container a second time before failing: four red weeks
    in a row were single network errors in scripts that do not retry.
  - `lagacy_test.yaml` is now `legacy_test.yaml`.
  - `cargo-binstall` and `gh-action-pypi-publish` are pinned by commit; the `actions/*`
    actions were moved to their Node 24 majors.
  - The catalog deploy gate in `release_web.yaml` checks every release at or above
    `min_envira`, not only the latest.
- **Small things.** The zellij config and the legacy scripts fetch `fix_zellij_kdl.py` from
  `main` (the `master` URL only worked through GitHub's rename redirect; the config's step key
  comes from its `revert`, so applied machines see no change). `as_script` puts `then`/`fi`
  and `}` on their own lines. `status::probe_config` resolves `scope = "any"` with the
  planner's `resolve_scope`.

## Upstream breakage the first CI run after the fixes showed

Both were unrelated to the fixes; the weekly `rust.yaml` run is there to catch this kind.

- **omp** (`curl -fsSL https://omp.sh/install | sh`) now needs the `openssl` command to verify
  its download; Fedora's container image has none. The catalog got an `openssl` tool (in the
  `base` bundle) and omp depends on it. In user mode the administrator provides it
  (`tests/integration/full.sh`).
- **LunarVim was removed from the catalog** (the user's decision). Neovim 0.13.0 (2026-12-09)
  dropped `vim.tbl_add_reverse_lookup`, which LunarVim 1.4 calls at start: the installer hung
  until envira's 30-minute step timeout on every distribution, and `lvim` did not start.
  LunarVim's last release is 1.4.0 (May 2024, branch `release-1.4/neovim-0.9`) and its last
  commit is from June 2025. Its `master` branch installs and starts on 0.13 but logs errors
  from its LSP setup. Pinning an old Neovim for it was rejected: it would hold everyone's
  Neovim back for an opt-in extra. The legacy scripts still try to install it, and
  `verify.sh` keeps `check_optional_cmd "lvim"`; the test `catalog_covers_verify_sh` names
  `lvim` as the one command the catalog no longer provides. No catalog entry declares `lanes`
  any more; the field stays in the schema.

## Left as it is

- `envira fs` edits rewrite a CRLF file with LF line endings. Config files in a home directory
  are not CRLF in practice.
- `softprops/action-gh-release@v2` still runs on Node 20.
- apt prints `404  Not Found` with two spaces, which the `not found` rule does not match, so
  that failure gets no hint (it is not retried either).

## How the fixes were made

Four agents (agy, in Herdr panes), each in its own worktree and branch with a written brief:
findings, expected behaviour, the files it owns, how to validate, and "commit, do not push".
Each wrote a report file. Their diffs were read before merging; one fix was replaced by a
smaller one and text-matching tests on the workflow files were dropped.
