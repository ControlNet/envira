pub mod load;
pub mod remote;
pub mod schema;
pub mod validate;

pub use load::Loaded;
pub use schema::*;

use std::path::PathBuf;

use anyhow::Result;

/// Where to read catalog layers from.
#[derive(Debug, Clone, Default)]
pub struct CatalogOptions {
    /// Replaces the embedded snapshot as the base layer (`--catalog`, `ENVIRA_CATALOG`).
    pub explicit: Vec<PathBuf>,
    /// `~/.config/envira/catalog.d`; skipped when it does not exist.
    pub overlay: Option<PathBuf>,
    /// The published catalog, used instead of the embedded snapshot when it can be.
    pub remote: Option<remote::Remote>,
    /// Do not contact the network: use the cached remote catalog if present, else embedded.
    pub offline: bool,
}

pub fn load_catalog(opts: &CatalogOptions) -> Result<Loaded> {
    let mut layers = Vec::new();
    let mut warning = None;
    if opts.explicit.is_empty() {
        let base = opts.remote.as_ref().and_then(|r| {
            let (layer, w) = if opts.offline {
                remote::cached_layer(r)
            } else {
                remote::remote_layer(r, std::time::SystemTime::now(), remote::http_fetch)
            };
            warning = w;
            layer
        });
        layers.push(base.unwrap_or_else(load::embedded_layer));
    } else {
        for p in &opts.explicit {
            layers.push(load::path_layer("explicit", p)?);
        }
    }
    if let Some(dir) = &opts.overlay
        && dir.is_dir()
    {
        layers.push(load::path_layer("overlay", dir)?);
    }
    let mut loaded = load::load(&layers)?;
    loaded.warnings.extend(warning);
    Ok(loaded)
}

impl Catalog {
    /// Ids of tools and configs in display order: category, then id.
    pub fn item_ids(&self) -> Vec<String> {
        let mut v: Vec<(String, String)> = self
            .tools
            .iter()
            .map(|(id, t)| (t.category.clone().unwrap_or_default(), id.clone()))
            .chain(
                self.configs
                    .iter()
                    .map(|(id, c)| (c.category.clone().unwrap_or_default(), id.clone())),
            )
            .collect();
        v.sort();
        v.into_iter().map(|(_, id)| id).collect()
    }

    pub fn category(&self, id: &str) -> &str {
        self.tools
            .get(id)
            .and_then(|t| t.category.as_deref())
            .or_else(|| self.configs.get(id).and_then(|c| c.category.as_deref()))
            .unwrap_or("other")
    }

    pub fn desc(&self, id: &str) -> &str {
        self.tools
            .get(id)
            .and_then(|t| t.desc.as_deref())
            .or_else(|| self.configs.get(id).and_then(|c| c.desc.as_deref()))
            .unwrap_or("")
    }

    /// Whether `from` depends on `target`, directly or not, through any install entry.
    pub fn depends_on(&self, from: &str, target: &str) -> bool {
        from != target && validate::reaches(self, from, target, &mut Vec::new())
    }

    /// Item-level dependencies of a tool or config.
    pub fn depends(&self, id: &str) -> &[String] {
        self.tools
            .get(id)
            .map(|t| t.depends.as_slice())
            .or_else(|| self.configs.get(id).map(|c| c.depends.as_slice()))
            .unwrap_or(&[])
    }

    /// Items of a bundle including those of nested bundles, in order and without duplicates.
    pub fn bundle_items(&self, id: &str) -> Vec<String> {
        fn walk(cat: &Catalog, id: &str, seen: &mut Vec<String>, out: &mut Vec<String>) {
            if seen.iter().any(|s| s == id) {
                return;
            }
            seen.push(id.to_string());
            let Some(b) = cat.bundles.get(id) else { return };
            for i in &b.items {
                if !out.contains(i) {
                    out.push(i.clone());
                }
            }
            for nested in &b.bundles {
                walk(cat, nested, seen, out);
            }
        }
        let mut out = Vec::new();
        walk(self, id, &mut Vec::new(), &mut out);
        out
    }

    pub fn bundle_name<'a>(&'a self, id: &'a str) -> &'a str {
        self.bundles
            .get(id)
            .and_then(|b| b.name.as_deref())
            .unwrap_or(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    use crate::facts::Facts;
    use crate::plan::{Planner, config_steps};
    use crate::state::Scope;

    fn embedded() -> Catalog {
        load::load(&[load::embedded_layer()]).unwrap().catalog
    }

    fn write_exec(path: &std::path::Path, body: &str) {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn ncdu_user_install_creates_missing_bin_dir() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let fakebin = dir.path().join("fakebin");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&fakebin).unwrap();
        std::fs::create_dir_all(&work).unwrap();

        // Build a small tar.gz archive containing a dummy `ncdu` executable.
        let archive = dir.path().join("ncdu.tar.gz");
        {
            let f = std::fs::File::create(&archive).unwrap();
            let enc = flate2::write::GzEncoder::new(f, flate2::Compression::default());
            let mut tar = tar::Builder::new(enc);
            let data = b"#!/bin/sh\necho ncdu 2.9.1\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(&mut header, "ncdu", &data[..]).unwrap();
            tar.into_inner().unwrap().finish().unwrap();
        }
        write_exec(
            &fakebin.join("curl"),
            &format!("#!/bin/sh\ncat '{}'\n", archive.display()),
        );

        let cat = embedded();
        let facts = Facts::sample(&home).without_sudo();
        let present: BTreeSet<String> = ["curl".into()].into();
        let plan = Planner::new(&cat, &facts, &present).plan(&["ncdu".into()], false);
        assert_eq!(plan.units.len(), 1);
        let cmd = plan.units[0].steps[0].cmd.as_deref().unwrap();

        let bin_dir = home.join(".local/bin");
        assert!(!bin_dir.exists());
        let out = Command::new("bash")
            .args(["-eo", "pipefail", "-c", cmd])
            .current_dir(&work)
            .env("HOME", &home)
            .env("PATH", format!("{}:/usr/bin:/bin", fakebin.display()))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "ncdu install failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(bin_dir.join("ncdu").is_file());
    }

    #[test]
    fn gotify_install_renames_binary_in_gobin_or_gopath() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let fakebin = dir.path().join("fakebin");
        let work = dir.path().join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&fakebin).unwrap();
        std::fs::create_dir_all(&work).unwrap();

        // Stub `go` that installs into GOBIN when set, else GOPATH/bin.
        write_exec(
            &fakebin.join("go"),
            concat!(
                "#!/bin/sh\n",
                "set -eu\n",
                "case \"$1 ${2:-}\" in\n",
                "  'env GOBIN') printf '%s\\n' \"${GOBIN:-}\" ;;\n",
                "  'env GOPATH') printf '%s\\n' \"${GOPATH:-$HOME/go}\" ;;\n",
                "  'install '*) d=\"${GOBIN:-${GOPATH:-$HOME/go}/bin}\"; mkdir -p \"$d\"; printf 'gotify-bin' > \"$d/cli\" ;;\n",
                "  *) exit 1 ;;\n",
                "esac\n",
            ),
        );

        let cat = embedded();
        let facts = Facts::sample(&home).without_sudo();
        let present: BTreeSet<String> = ["go".into()].into();
        let plan = Planner::new(&cat, &facts, &present).plan(&["gotify".into()], false);
        assert_eq!(plan.units.len(), 1);
        let cmd = plan.units[0].steps[0].cmd.as_deref().unwrap();
        let path_env = format!("{}:/usr/bin:/bin", fakebin.display());

        // Case 1: GOBIN is set; an unrelated GOPATH/bin/cli must not be touched.
        let gobin = home.join(".local/bin");
        let gopath = home.join("go");
        std::fs::create_dir_all(gopath.join("bin")).unwrap();
        std::fs::write(gopath.join("bin/cli"), "unrelated").unwrap();
        let out = Command::new("bash")
            .args(["-eo", "pipefail", "-c", cmd])
            .current_dir(&work)
            .env("HOME", &home)
            .env("PATH", &path_env)
            .env("GOBIN", &gobin)
            .env("GOPATH", &gopath)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "gotify install with GOBIN failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(gobin.join("gotify")).unwrap(),
            "gotify-bin"
        );
        assert!(!gobin.join("cli").exists());
        assert_eq!(
            std::fs::read_to_string(gopath.join("bin/cli")).unwrap(),
            "unrelated"
        );
        assert!(!gopath.join("bin/gotify").exists());

        // Case 2: GOBIN is unset; falls back to GOPATH/bin.
        let gopath2 = home.join("custom-go");
        let out = Command::new("bash")
            .args(["-eo", "pipefail", "-c", cmd])
            .current_dir(&work)
            .env("HOME", &home)
            .env("PATH", &path_env)
            .env_remove("GOBIN")
            .env("GOPATH", &gopath2)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "gotify install without GOBIN failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(gopath2.join("bin/gotify")).unwrap(),
            "gotify-bin"
        );
        assert!(!gopath2.join("bin/cli").exists());
    }

    #[test]
    fn zellij_config_check_requires_keybinds_from_fixer() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cfg = home.join(".config/zellij/config.kdl");
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();

        let cat = embedded();
        let facts = Facts::sample(&home).without_sudo();
        let steps = config_steps(&cat, &facts, "zellij-config", Scope::User).unwrap();
        let check = steps[0].check.as_deref().unwrap();

        let passes = |content: &str| {
            std::fs::write(&cfg, content).unwrap();
            Command::new("bash")
                .args(["-eo", "pipefail", "-c", check])
                .env("HOME", &home)
                .status()
                .unwrap()
                .success()
        };

        // Only default_mode without bindings must not pass.
        assert!(!passes("default_mode \"locked\"\n"));

        // Stock keybinds with default_mode uncommented still return to Normal, not Locked.
        assert!(!passes(concat!(
            "default_mode \"locked\"\n",
            "keybinds {\n",
            "    shared_except \"normal\" \"locked\" {\n",
            "        bind \"Enter\" \"Esc\" { SwitchToMode \"Normal\"; }\n",
            "    }\n",
            "    shared_except \"tmux\" \"locked\" {\n",
            "        bind \"Ctrl b\" { SwitchToMode \"Tmux\"; }\n",
            "    }\n",
            "}\n",
        )));

        // Missing Ctrl-b -> Tmux binding must not pass.
        assert!(!passes(concat!(
            "default_mode \"locked\"\n",
            "keybinds {\n",
            "    shared_except \"normal\" \"locked\" {\n",
            "        bind \"Enter\" \"Esc\" { SwitchToMode \"Locked\"; }\n",
            "    }\n",
            "}\n",
        )));

        // Output produced by fix_zellij_kdl.py passes.
        assert!(passes(concat!(
            "default_mode \"locked\"\n",
            "keybinds {\n",
            "    locked {\n",
            "        bind \"Ctrl b\" { SwitchToMode \"Tmux\"; }\n",
            "    }\n",
            "    tmux {\n",
            "        bind \"Ctrl b\" { Write 2; SwitchToMode \"Locked\"; }\n",
            "    }\n",
            "    shared_except \"normal\" \"locked\" {\n",
            "        bind \"Enter\" \"Esc\" { SwitchToMode \"Locked\"; }\n",
            "    }\n",
            "}\n",
        )));
    }
}
