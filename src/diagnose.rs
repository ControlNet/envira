//! Recognises common causes in the output of a failed step, to tell the user what to do and to
//! decide whether retrying the step can help.

use regex::Regex;
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnosis {
    /// Short name, e.g. `network`.
    pub kind: &'static str,
    pub hint: &'static str,
    /// Retrying the same step may succeed (network hiccup, a lock held by another process).
    pub transient: bool,
}

struct Rule {
    re: &'static str,
    kind: &'static str,
    hint: &'static str,
    transient: bool,
}

/// First match wins, so specific causes come before generic ones.
const RULES: &[Rule] = &[
    Rule {
        re: r"(?i)API rate limit exceeded|HTTP 403 from GitHub|rate limit",
        kind: "rate limit",
        hint: "GitHub's API rate limit is used up; set GITHUB_TOKEN (any read-only token) or wait an hour",
        transient: false,
    },
    Rule {
        re: r"(?i)No space left on device|not enough free space|ENOSPC",
        kind: "disk full",
        hint: "the disk is full; free some space (`df -h`, `ncdu`) and retry",
        transient: false,
    },
    Rule {
        re: r"Could not get lock /var/lib/(dpkg|apt)|Unable to acquire the dpkg frontend lock|is another process using it\?|waiting for cache lock",
        kind: "package manager busy",
        hint: "another package manager (often unattended-upgrades) holds the lock; envira retries, or wait and run `envira retry`",
        transient: true,
    },
    Rule {
        re: r"externally-managed-environment",
        kind: "PEP 668",
        hint: "the system Python refuses pip installs; use pipx/uv, or PIP_BREAK_SYSTEM_PACKAGES=1 for this tool",
        transient: false,
    },
    Rule {
        re: concat!(
            r"(?i)",
            r"curl: \((5|6|7|16|18|28|35|52|55|56|92)\)",
            r"|RPC failed;(?: HTTP \d+)? curl (5|6|7|16|18|28|35|52|55|56|92)\b",
            r"|GnuTLS recv error",
            r"|fatal: early EOF",
            r"|Temporary failure in name resolution",
            r"|Temporary failure resolving '",
            r"|Could not resolve host",
            r"|Could not connect to ",
            r"|Connection failed",
            r"|Connection reset by peer",
            r"|Connection timed out",
            r"|Connection refused",
            r"|Network is unreachable",
            r"|TLS handshake timeout",
            r"|unexpected EOF",
            r"|error sending request",
            r"|operation timed out",
            r"|read timed out|ReadTimeoutError|ConnectTimeoutError",
            r"|i/o timeout",
            r"|stream error: stream ID \d+",
            r"|(?-i:\b(?:ECONNRESET|ETIMEDOUT|ECONNREFUSED|EAI_AGAIN|ENETUNREACH|EHOSTUNREACH|ESOCKETTIMEDOUT)\b)",
            r"|socket hang up",
            r"|The requested URL returned error: 5\d\d",
            r"|HTTP 5\d\d|HTTP 429",
            r"|502 Bad Gateway|503 Service Unavailable|504 Gateway Time-?out",
        ),
        kind: "network",
        hint: "a download failed on the network; envira retries, or check the connection/proxy and run `envira retry`",
        transient: true,
    },
    Rule {
        re: r"linker `cc` not found|needs a C compiler \(cc\)|failed to find tool .cc.|C compiler cannot create executables|no acceptable C compiler found",
        kind: "no C compiler",
        hint: "building from source needs a C compiler; install one with `envira install build-tools` (needs sudo), then run `envira retry`",
        transient: false,
    },
    Rule {
        re: r"The requested URL returned error: 404|HTTP 404|has no asset matching|404 Not Found",
        kind: "not found",
        hint: "a download URL or release asset does not exist (renamed upstream?); the catalog entry needs an update",
        transient: false,
    },
    Rule {
        re: r"sudo: a password is required|sudo: a terminal is required|is not in the sudoers file",
        kind: "sudo",
        hint: "sudo is not available without a password here; run envira from a terminal, or use --scope user",
        transient: false,
    },
    Rule {
        re: r"Permission denied|Operation not permitted|EACCES",
        kind: "permission",
        hint: "a file or directory is not writable by this user; check its owner (a root-owned file in your home?)",
        transient: false,
    },
    Rule {
        re: r"(?i)command not found|: not found$",
        kind: "missing command",
        hint: "a command the step needs is missing; install its dependency first (see `envira explain <id>`)",
        transient: false,
    },
];

fn compiled() -> &'static [(Regex, &'static Rule)] {
    static C: OnceLock<Vec<(Regex, &'static Rule)>> = OnceLock::new();
    C.get_or_init(|| {
        RULES
            .iter()
            .map(|r| (Regex::new(r.re).expect("valid rule regex"), r))
            .collect()
    })
}

/// Diagnoses the last lines of a failed step's output (envira's own `[envira]` lines are
/// ignored, except fetch-release's errors which are what failed).
pub fn diagnose<S: AsRef<str>>(lines: &[S]) -> Option<Diagnosis> {
    let tail = &lines[lines.len().saturating_sub(40)..];
    for (re, rule) in compiled() {
        let hit = tail.iter().any(|l| {
            let l = l.as_ref();
            !l.starts_with("[envira] ") && !l.starts_with("$ ") && re.is_match(l)
        });
        if hit {
            return Some(Diagnosis {
                kind: rule.kind,
                hint: rule.hint,
                transient: rule.transient,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(log: &str) -> Option<(&'static str, bool)> {
        let lines: Vec<&str> = log.lines().collect();
        diagnose(&lines).map(|d| (d.kind, d.transient))
    }

    #[test]
    fn recognises_real_failures() {
        assert_eq!(
            kind("curl: (56) OpenSSL SSL_read: Connection reset by peer, errno 104"),
            Some(("network", true))
        );
        assert_eq!(
            kind("curl: (6) Could not resolve host: fnm.vercel.app"),
            Some(("network", true))
        );
        assert_eq!(
            kind("curl: (22) The requested URL returned error: 503"),
            Some(("network", true))
        );
        assert_eq!(
            kind("curl: (22) The requested URL returned error: 404"),
            Some(("not found", false))
        );
        assert_eq!(
            kind(
                "envira: HTTP 403 from GitHub: API rate limit exceeded for 1.2.3.4. (set GITHUB_TOKEN to raise the rate limit)"
            ),
            Some(("rate limit", false))
        );
        assert_eq!(
            kind(
                "E: Could not get lock /var/lib/dpkg/lock-frontend. It is held by process 812 (unattended-upgr)\nE: Unable to acquire the dpkg frontend lock (/var/lib/dpkg/lock-frontend), is another process using it?"
            ),
            Some(("package manager busy", true))
        );
        assert_eq!(
            kind(
                "error: externally-managed-environment\n\n× This environment is externally managed"
            ),
            Some(("PEP 668", false))
        );
        assert_eq!(
            kind("tar: go/bin/go: Cannot write: No space left on device"),
            Some(("disk full", false))
        );
        assert_eq!(
            kind("mkdir: cannot create directory '/usr/local/lib/x': Permission denied"),
            Some(("permission", false))
        );
        assert_eq!(
            kind("bash: line 1: cargo: command not found"),
            Some(("missing command", false))
        );
        assert_eq!(kind("sudo: a password is required"), Some(("sudo", false)));
        // cargo install without gcc/build-essential (real output).
        assert_eq!(
            kind(
                "error: linker `cc` not found\n  |\n  = note: No such file or directory (os error 2)\nerror: could not compile `quote` (build script) due to 1 previous error"
            ),
            Some(("no C compiler", false))
        );
        // The cargo method when binstall found no prebuilt binary and `cc` is missing.
        assert_eq!(
            kind(
                "cargo-binstall: ERROR Fatal error:\n  × For crate du-dust: Fallback to cargo-install is disabled\nenvira: no prebuilt binary was installed, and building from source needs a C compiler (cc)"
            ),
            Some(("no C compiler", false))
        );
        // A blocked download is still the network's fault, so it is retried.
        assert_eq!(
            kind(
                "cargo-binstall:  WARN resolve: Error while downloading and extracting from fetcher github.com: Failed to download from remote: could not GET https://github.com/bootandy/dust/releases/download/v1.2.7/dust-v1.2.7-x86_64-unknown-linux-gnu.tar.gz: error sending request for url (https://github.com/bootandy/dust/releases/download/v1.2.7/dust-v1.2.7-x86_64-unknown-linux-gnu.tar.gz)\nenvira: no prebuilt binary was installed, and building from source needs a C compiler (cc)"
            ),
            Some(("network", true))
        );
        assert_eq!(kind("error: could not compile `foo`"), None);
    }

    #[test]
    fn recognises_non_curl_network_failures() {
        let cases = [
            // Go HTTP/2 stream error and dial/read failures.
            r#"go: github.com/go-openapi/validate@v0.17.0: read "https://proxy.golang.org/github.com/go-openapi/validate/@v/v0.17.0.zip": stream error: stream ID 129; INTERNAL_ERROR; received from peer"#,
            r#"go: github.com/x/y@latest: Get "https://proxy.golang.org/github.com/x/y/@v/list": dial tcp 142.250.1.1:443: i/o timeout"#,
            "read tcp 10.0.0.2:5555->142.250.1.1:443: read: connection reset by peer",
            // npm / Node.js transport errors.
            "npm error code ECONNRESET",
            "npm error network request to https://registry.npmjs.org/pm2 failed, reason: connect ETIMEDOUT 104.16.0.1:443",
            "npm error network request to https://registry.npmjs.org/pm2 failed, reason: socket hang up",
            "npm error code EAI_AGAIN",
            // git transport errors.
            "error: RPC failed; curl 56 GnuTLS recv error (-54): Error in the pull function.",
            "error: RPC failed; HTTP 200 curl 18 transfer closed with outstanding read data remaining",
            "fatal: unable to access 'https://github.com/org/repo.git/': GnuTLS recv error (-110): The TLS connection was non-properly terminated.",
            "fatal: early EOF",
            // Python / pip / urllib3 timeouts.
            r#"ReadTimeoutError("HTTPSConnectionPool(host='files.pythonhosted.org', port=443): Read timed out.")"#,
            // apt fetch/connect failures.
            "E: Failed to fetch http://archive.ubuntu.com/ubuntu/pool/main/x.deb  Connection failed [IP: 91.189.91.82 80]",
            "Err:5 http://archive.ubuntu.com/ubuntu noble/main amd64 x  Could not connect to archive.ubuntu.com:80, connection timed out",
            "Err:1 http://archive.ubuntu.com/ubuntu noble InRelease\n  Temporary failure resolving 'archive.ubuntu.com'",
            // Case-insensitive match keeps plain connection refused behaviour.
            "connect: connection refused",
        ];
        for log in cases {
            assert_eq!(kind(log), Some(("network", true)), "log: {log}");
        }
    }

    #[test]
    fn network_rule_does_not_swallow_other_failures() {
        // apt and git 404s must not turn into transient network errors.
        assert_eq!(
            kind(
                "E: Failed to fetch http://archive.ubuntu.com/ubuntu/pool/main/x.deb  404  Not Found [IP: 91.189.91.82 80]"
            ),
            None
        );
        assert_eq!(
            kind(
                "E: Failed to fetch http://archive.ubuntu.com/ubuntu/pool/main/x.deb 404 Not Found"
            ),
            Some(("not found", false))
        );
        assert_eq!(
            kind("error: RPC failed; HTTP 404 curl 22 The requested URL returned error: 404"),
            Some(("not found", false))
        );
        assert_eq!(
            kind("npm error 404 Not Found - GET https://registry.npmjs.org/nope - Not found"),
            Some(("not found", false))
        );
        // Permanent HTTP/tool/build failures stay non-transient.
        for log in [
            "E: Failed to fetch http://archive.ubuntu.com/ubuntu/pool/main/x.deb  403  Forbidden [IP: 91.189.91.82 80]",
            "error: RPC failed; HTTP 403 curl 22 The requested URL returned error: 403",
            "npm error code E404",
            "npm error code ERESOLVE",
            "go: github.com/x/y@v1.0.0: reading github.com/x/y/go.mod: unknown revision v1.0.0",
            "fatal: repository 'https://github.com/org/nonexistent.git/' not found",
            "error[E0425]: cannot find value `foo` in this scope",
            "Could not resolve './missing.js'",
        ] {
            assert_eq!(kind(log), None, "log: {log}");
        }
        // Specific rules ahead of `network` keep priority.
        assert_eq!(
            kind("HTTP 429\nAPI rate limit exceeded"),
            Some(("rate limit", false))
        );
        assert_eq!(
            kind("tar: Unexpected EOF in archive\ntar: Cannot write: No space left on device"),
            Some(("disk full", false))
        );
        assert_eq!(
            kind(
                "E: Could not get lock /var/lib/apt/lists/lock\nE: Failed to fetch http://archive.ubuntu.com/x  Connection failed"
            ),
            Some(("package manager busy", true))
        );
        assert_eq!(
            kind("error: externally-managed-environment"),
            Some(("PEP 668", false))
        );
        // Rules after `network` keep their diagnosis.
        assert_eq!(kind("npm error code EACCES"), Some(("permission", false)));
        assert_eq!(kind("sudo: a password is required"), Some(("sudo", false)));
        assert_eq!(
            kind("bash: line 1: go: command not found"),
            Some(("missing command", false))
        );
    }

    #[test]
    fn ignores_envira_lines_and_old_output() {
        // The echoed command mentions curl but did not fail on the network.
        assert_eq!(kind("$ curl -fsSL https://x | bash\nboom"), None);
        let mut lines = vec!["curl: (7) Failed to connect".to_string()];
        lines.extend((0..50).map(|i| format!("line {i}")));
        assert_eq!(diagnose(&lines), None);
    }
}
