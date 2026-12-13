# envira

Set up a development machine from a declarative catalog: zsh with oh-my-zsh and the mzz-ys theme,
language toolchains (Rust, Go, Node.js, Python), modern terminal tools, editors, coding agents and
monitors. About 100 tools and 20 configs.

envira shows what is installed, missing, outdated or drifted, installs what is missing with its
dependencies, updates tools in place, and applies or reverts configs. It runs as a TUI or as plain
commands for scripts and Dockerfiles.

- Linux x86_64 and aarch64: Ubuntu/Debian, Fedora/RHEL, Arch/Manjaro, openSUSE. A single static
  binary with no dependencies.
- macOS (Apple Silicon and Intel), with Homebrew.
- With or without sudo: without it, envira picks user-scope routes.

![envira dashboard: bundles, tools with installed and latest versions, and what is selected](https://raw.githubusercontent.com/ControlNet/envira/main/assets/tui-dashboard.webp)

## Install

```shell
# install into ~/.local/bin (checks its SHA-256) and open envira
curl -fsSL https://boot.controlnet.space/envira | bash
# install and run a command instead, e.g. in a Dockerfile or CI (no terminal needed)
curl -fsSL https://boot.controlnet.space/envira | bash -s -- install full -y
# or from PyPI
pipx install envira        # or: uv tool install envira
# or from crates.io: the release binary, or a build from source (Rust 1.93+ and a C compiler)
cargo binstall envira      # or: cargo install --locked envira
```

`envira self-update` updates envira itself, the same way it was installed (release binary,
pipx, uv, pip or cargo). envira mentions a newer release after commands and in the TUI header
(`U` there updates it); it never updates on its own. `ENVIRA_NO_UPDATE_CHECK=1` turns the
check off, and it is skipped in CI.

## Use

```shell
envira                     # the TUI: pick bundles, review the plan, watch it run
envira status              # what is installed, missing, outdated or drifted
envira install full        # a bundle: installs it, and this machine follows it
envira install             # later: whatever the followed bundles miss (new catalog items too)
envira install bat yazi    # some tools or configs, with their dependencies (not followed)
envira plan                # what `envira install` would do, without doing it
envira update              # update outdated tools in place (GitHub tools link their release notes)
envira retry               # retry what failed or was blocked in the last run
envira self-update         # update envira itself (--check, --version 0.1.1 to go back)
envira log / explain <id>  # logs of the last run; why an item has its status
envira doctor              # machine facts, catalog layers, PATH, shell integration
envira doctor --fix        # also rewrite missing shell setup and adopt tools installed by hand
envira export > my.toml    # this machine's bundles and items, as a file
envira install --from my.toml  # on another machine: install the same set
```

`envira export` writes only the bundles this machine follows and the tools and configs envira
installed outside them, nothing about the machine itself. On import, ids the catalog no longer
has are skipped with a warning.

Before anything runs, the plan lists each step, why it is there, and the exact commands:

![envira plan review: ordered steps with their dependencies and commands](https://raw.githubusercontent.com/ControlNet/envira/main/assets/tui-plan.webp)

A failed step only blocks what depends on it. Network failures are retried, and `r` (or
`envira retry`) runs what is left once the cause is fixed:

![envira run with one failed step and its blocked dependents](https://raw.githubusercontent.com/ControlNet/envira/main/assets/tui-failed-run.webp)

Bundles (`envira install <bundle>`):

| Bundle | What it covers |
|---|---|
| `full` | Everything the legacy `run.sh` sets up (all bundles below except `extras`) |
| `user` | What the legacy `run_user.sh` sets up without sudo |
| `base` | Distribution packages every machine gets |
| `shell` | zsh, oh-my-zsh, theme, plugins, tmux and git settings |
| `toolchains` | Rust, Go, Node.js, Python and JavaScript toolchains |
| `terminal` | Daily terminal tools (bat, fzf, lazygit, ripgrep, yazi, zoxide, …) |
| `editors` | Neovim, clipboard bridge and LaTeX language server |
| `ai-agents` | Coding agents and their settings (codex runs with full access, see below) |
| `monitoring` | System, GPU and network monitors |
| `containers` | Docker, its setup and container tools |
| `data-science` | Miniconda, Jupyter and the Hugging Face CLI |
| `secrets` | Infisical CLI and ienv |
| `system` | Kernel and system settings |
| `extras` | Older or redundant tools from the legacy scripts |

- `ai-agents` sets codex to `sandbox_mode = "danger-full-access"` and
  `approval_policy = "never"` (the `codex-full-access` config): codex runs every command as you,
  with no sandbox and without asking. To keep codex's own sandbox, install `codex` on its own
  instead of following the bundle. `envira config revert codex-full-access` puts back the values
  you had, but while the machine follows `ai-agents`, the next `envira install` sets them again.
- With sudo, packages go system-wide; without it, envira picks user-scope routes. When a plan
  needs sudo and sudo asks for a password, envira asks for it before the plan runs (in the TUI,
  a dialog over the plan), with **Use user mode** next to it: the plan made again without sudo.
  Items that have a user-scope route take it (bat from its GitHub release into `~/.local/bin`
  instead of apt), the others are left out, and no password is asked. An update of a tool
  installed system-wide puts a user-scope copy ahead of it on `PATH`.
- `--scope user` is user mode from the start; `--scope system` uses sudo without offering it
  (also where envira cannot tell that sudo is allowed, e.g. a sudoers rule for one user).
  The password is asked on the terminal also with `-y` or piped input (`curl … | bash`); only
  where there is no terminal at all (CI, cron) envira plans in user mode, unless
  `--scope system` is given.
- macOS: install [Homebrew](https://brew.sh) first; envira uses it for most tools and does not
  install it itself. Without it, only tools with another route (cargo, pipx, npm, vendor scripts)
  are available. Linux-only items (Docker, the default-shell and sysctl configs) show as n/a.
  On Intel Macs envira itself runs, but Homebrew no longer publishes Intel packages for most
  formulae, compilers included: `brew install bat` there first builds Rust from source, which
  can take hours. Tools with a cargo, pipx, npm or vendor-script route avoid that.
- envira uses the catalog published at `boot.controlnet.space/envira/catalog.toml`, so new tools
  arrive without a new release. It is cached for an hour, and it falls back to the cache and
  then to the catalog built into the binary. `--no-remote` uses only the built-in one.
- Your own items go in `~/.config/envira/catalog.d/*.toml`. `envira catalog schema` prints the
  format, and `envira catalog check` validates it.
- Variables for the install script: `ENVIRA_VERSION=v0.1.6` pins a release,
  `ENVIRA_INSTALL_DIR` changes where it puts the binary, and `ENVIRA_NO_LAUNCH=1` only installs.

### JSON output for scripts

`--json` prints JSON on stdout and nothing else:

- `status`, `plan`, `doctor`, `explain <id>`, `log`, `log --list`, `update --check`, `adopt`,
  `export`, `catalog check` and `catalog show` print one JSON document. `doctor --fix` needs
  `-y` with `--json` and adds a `fixes` list.
- `install`, `update`, `retry`, `config apply` and `config revert` print one object per line
  (NDJSON), each with an `event` key:
  - `plan` comes first. A run then prints `unit_started`, `line` (`-q` keeps only envira's own
    lines), `unit_finished` with its `outcome` (`ok`, `failed`, `blocked`, `cancelled`,
    `skipped`), `shell_env`, and last `finished` with the run record. `notice` can come at
    any point, also before `plan`.
  - With nothing to run or with `--dry-run`, the stream is only the `plan`. `retry` after a
    run that only left the shell environment behind prints a `notice` and a `shell_env`, and
    `config revert --forget` prints `forgotten` with the `ids`.
  - Without `-y` a run stops with `confirmation_required` before it asks anything. With
    `-y`, a plan that needs sudo asks for its password on the terminal (not on stdout), as
    without `--json`; `--scope user` plans without sudo. The first Ctrl-C lets the running steps finish, the
    second cancels them; SIGTERM cancels them at once. Either way the stream ends with
    `finished`.
  - The exit code is 0 when everything succeeded and 1 when a unit or the shell environment
    failed; the `unit_finished` and `finished` events say which.
- A command that cannot run prints `{"event": "error", "code": …, "message": …}` and exits
  with 2. The codes are `unknown_item`, `not_a_config`, `no_runs`, `run_locked`,
  `sudo_required`, `confirmation_required`, and `error` for anything else; a cancelled sudo
  password prompt prints `aborted` and exits with 1. Invalid arguments are reported by the
  argument parser on stderr, as usual.

```shell
envira install bat fd -y --json --scope user | jq -c 'select(.event == "unit_finished")'
```

The prompt that `shell` sets up (the mzz-ys theme):

![theme](https://raw.githubusercontent.com/ControlNet/envira/main/assets/theme_preview.jpg)

## Docker

```dockerfile
FROM ubuntu:24.04

RUN apt-get update \
 && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends ca-certificates curl sudo zsh \
 && rm -rf /var/lib/apt/lists/* \
 && useradd -m -s /bin/zsh user \
 && echo "user ALL=(ALL) NOPASSWD: ALL" > /etc/sudoers.d/user

USER user
WORKDIR /home/user
RUN curl -fsSL https://boot.controlnet.space/envira | bash -s -- install full -y

CMD ["/bin/zsh"]
```

This is the setup the CI integration tests use: a normal user with passwordless sudo. For a user
without sudo, drop `sudo` and the sudoers line and install `user` instead.

## Legacy scripts

The shell scripts envira replaces. They still work and are still served.

```shell
curl -fsSL https://boot.controlnet.space/ | bash        # if you have sudo permission
curl -fsSL https://boot.controlnet.space/user | bash    # if you don't have sudo permission
curl -fsSL https://boot.controlnet.space/verify | bash  # verify the installation
```

Full tools and configurations in Docker with the legacy scripts:
```dockerfile
FROM ubuntu:22.04

WORKDIR /root

RUN apt-get update -y
RUN DEBIAN_FRONTEND=noninteractive TZ=Etc/UTC apt-get install -o DPkg::Options::="--force-confnew" -y tzdata
RUN DEBIAN_FRONTEND=noninteractive apt-get install -y iputils-ping net-tools python3-venv apt-utils make openssh-server gedit vim git git-lfs curl wget zsh gcc make perl build-essential libfuse2 python3-pip screen fzf tmux ncdu bat pipx xsel screenfetch neofetch p7zip-full unzip tigervnc-standalone-server tigervnc-common tigervnc-xorg-extension

RUN curl -fsSL https://boot.controlnet.space/user | bash

CMD ["/bin/zsh"]
```

Minimal oh-my-zsh setup without extra tools:
```dockerfile
# Setup environment
RUN sh -c "$(wget -O- https://github.com/deluan/zsh-in-docker/releases/download/v1.1.5/zsh-in-docker.sh)" -- \
    -t robbyrussell \
    -p https://github.com/zsh-users/zsh-autosuggestions \
    -p https://github.com/zsh-users/zsh-syntax-highlighting

# download theme
RUN curl -fsSL https://raw.githubusercontent.com/ControlNet/my-zsh-theme-env/main/files/mzz-ys.zsh-theme > /root/.oh-my-zsh/themes/mzz-ys.zsh-theme

# modify the .zshrc file to change the theme and add plugins
RUN cat /root/.zshrc | sed 's/ZSH_THEME=\"robbyrussell\"/ZSH_THEME=\"mzz-ys\"\nZSH_DISABLE_COMPFIX=\"true\"/' \
    | sed 's/plugins=(git)/plugins=(git zsh-autosuggestions zsh-syntax-highlighting)/' > /root/temp.zshrc
RUN mv /root/temp.zshrc /root/.zshrc

# setup git alias
RUN git config --global alias.lsd "log --graph --decorate --pretty=oneline --abbrev-commit --all"

# hide conda prefix
RUN echo "changeps1: false" >> /root/.condarc
```

What `run.sh` does, step by step:

1. Checks the Linux distribution and installs a set of common development tools using the appropriate package manager.
2. Installs pipx, a tool for installing and running Python applications in isolated environments.
3. Downloads and installs bat, a cat clone with syntax highlighting and Git integration.
4. Installs Node.js using nvm (Node Version Manager).
5. Downloads and installs ctop, a top-like interface for container metrics.
6. Installs neofetch, a command-line system information tool.
7. Sets up tmux with a specific color scheme.
8. Installs oh-my-zsh, a framework for managing Zsh configuration.
9. Changes the default shell to Zsh.
10. Downloads a specific Zsh theme and modifies the .zshrc file to use this theme and add plugins.
11. Disables oh-my-zsh auto-update notifications.
12. Installs additional Zsh plugins for autosuggestions and syntax highlighting.
13. Sets up Git history visualization and credential storage.
14. Installs Miniconda, a free minimal installer for conda.
15. Sets up the Rust programming language and Go programming language environments.
16. Installs lazygit, a simple terminal UI for git commands.
17. Installs neovim, a highly configurable text editor.
18. Sets up LunarVim, a distribution of Neovim.
19. Installs a faster solver for conda.
20. Installs the Meslo font.
21. Installs Docker and sets up the user to run Docker commands without sudo.
22. Installs lazydocker, a simple terminal UI for Docker.
23. Installs lemonade, a remote operation utility.
24. Installs ZeroTier, a global P2P VPN.
25. Installs several utilities (lsd, git-delta, duf, dust, fd, ripgrep, gping, procs, xh, uv, speedtest-cli, gdown, zoxide, micro, scc, viu, pm2) and sets up aliases for some of them.
26. Installs several system monitoring tools (bottom, nvitop, bpytop, bandwhich).

If your sudo credential times out during a long installation, `run.sh` refreshes sudo credentials
in the background after the first sudo prompt.

## License

AGPL 3.0 - see [LICENSE](https://github.com/ControlNet/envira/blob/main/LICENSE) file for details.
