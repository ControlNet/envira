# Export/import, `doctor --fix`, release-notes links, Intel Macs (2026-12-11)

Four features added in one round, built by agy agents in Herdr panes (one worktree each) and
merged one at a time.

## `envira export` / `envira install --from`

- Code: `Selection` in `src/commands.rs` (`from_state`, `to_toml`, `load`, `resolve`),
  `commands::export`, `commands::install_from`.
- The file has two keys, `bundles` and `items`, with `deny_unknown_fields`. Nothing about the
  machine goes in it (no host, user, path, version, date or route): it is meant to be copied
  between machines and shared.
- `items` holds the tools with `installed_at` and the applied configs that no followed bundle
  covers (`Catalog::bundle_items` expands nested bundles). Ids the current catalog lacks are
  left out of an export, and skipped with a warning (a `notice` in JSON) on import. Only when
  nothing known is left does the import fail, with `unknown_item`.
- `install --from` hands the known ids to `commands::install`, so the bundles in the file
  become followed and items are installed with their dependencies, just like
  `envira install <ids...>`.
- `State.include` / `State.exclude` are never written by any command (only tests use them), so
  export ignores them.

## `envira doctor --fix`

- It fixes two things only: the shell setup (an rc file without envira's block, or a missing
  `env.sh` / `init.zsh` / `init.bash`, via `exec::regenerate_shell_env`) and adoptable tools (via
  `adopt_apply`, the core of `envira adopt` split out of it). The rc lines that duplicate the
  managed environment are still only listed: they are the user's own lines.
- `confirm_with` is shared with `run_plan`. Without `-y`, `--json` or a missing terminal fails
  with `confirmation_required` before anything changes. Exit code 1 when a fix fails or the
  user says no.
- `doctor --fix` is not in `reads_only`, so a closed pipe does not stop a fix halfway.
- The self-update check inside `doctor` is skipped under `cfg!(test)`, which keeps unit tests
  offline.

## Release-notes link on updates

- `Unit.notes` is set only for update units, by `latest::notes_url`. It turns the tool's
  `latest` query `https://api.github.com/repos/<o>/<r>/releases/latest` into
  `https://github.com/<o>/<r>/releases/latest`. No catalog field was added, so released
  versions still read the catalog.
- It is shown in the text plan (`notes …` under the unit), in the TUI's Commands panel, and in
  JSON `plan` units.

## Intel Macs

- Release asset `envira-x86_64-macos`, built natively on `macos-15-intel` (a GA runner on
  2026-12-11, next to `macos-26-intel`). GitHub deprecates the macOS 15 images on 2027-08-02
  and retires them on 2027-11-29 (actions/runner-images#15456): move both Mac jobs to
  `macos-26` / `macos-26-intel` before then.
- `selfupdate::release_asset`, the binstall override for `x86_64-apple-darwin`, `envira.sh`
  (the Intel refusal is gone) and the `release.yaml` verify matrices all cover it. Only the next
  tagged release proves the publishing path (PyPI wheel, crates binstall, release assets).
- Intel Homebrew lives in `/usr/local`: `/usr/local/bin` and `/usr/local/sbin` were added to the
  `homebrew` tool's `shell.path`. `status::managed_dirs` now skips tools whose `when` does not
  hold, so Homebrew's dirs no longer reach Linux's effective PATH.
- Homebrew no longer publishes Intel macOS bottles for most formulae (bat, fd, lazygit,
  ripgrep, zoxide have only `arm64_*` and Linux bottles), so on an Intel Mac brew builds them
  from source. `tests/integration/macos.sh` prefers formulae that still have an Intel bottle on
  x86_64, so the CI job does not compile toolchains.

## Merging notes

- export and doctor-fix both added a `#[cfg(test)] Session::fake`. The one kept takes the
  catalog as an argument, and the doctor tests pass the embedded catalog.
- A conflict whose two sides end in the same closing `}` loses that brace when both sides are
  kept: check that the file still parses after resolving.
