//! Requirement tests for the `nixos-update` CLI.
//!
//! The shell helpers this tool replaces (nix/home/bash.nix) drive git, nix,
//! sudo, nixos-rebuild, home-manager and ai-commit. Every test puts stubs for
//! those commands on PATH; a stub appends its invocation to a log, so the
//! assertions pin the exact command sequence, its order, each step's working
//! directory and the proxy environment it runs with.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use nixos_update::{nested_inputs, wants_rebase};

const PROXY_ENV: &str = "HTTPS_PROXY=http://127.0.0.1:20174;https_proxy=http://127.0.0.1:20174;NIX_SSL_CERT_FILE=/var/lib/nono/bundle.crt;SSL_CERT_FILE=/var/lib/nono/bundle.crt";
const NO_PROXY_ENV: &str = "HTTPS_PROXY=<unset>;https_proxy=<unset>;NIX_SSL_CERT_FILE=<unset>;SSL_CERT_FILE=<unset>";
const NIX: &str = "nix --extra-experimental-features nix-command flakes";
const PRESERVE: &str = "--preserve-env=HTTPS_PROXY,https_proxy,NIX_SSL_CERT_FILE,SSL_CERT_FILE";

/// `nix flake metadata --json` output for a lock whose `shared` node has two
/// follows inputs (`nixpkgs`, `nixpkgs-brave`) and three direct inputs.
const METADATA: &str = r#"{
  "locks": {
    "nodes": {
      "root": { "inputs": { "shared": "shared" } },
      "shared": {
        "inputs": {
          "nixpkgs": ["nixpkgs"],
          "nixpkgs-brave": ["cached", "nixpkgs-brave"],
          "swls-flake": "swls-flake",
          "tmux-flake": "tmux-flake",
          "nvim-ai-complete-flake": "nvim-ai-complete-flake"
        }
      }
    }
  }
}"#;

const METADATA_WITHOUT_DIRECT_INPUTS: &str = r#"{
  "locks": { "nodes": { "shared": { "inputs": { "nixpkgs": ["nixpkgs"] } } } }
}"#;

const LOG: &str = r#"name=${0##*/}
{
  printf '@name %s\n' "$name"
  printf '@cwd %s\n' "$PWD"
  printf '@env HTTPS_PROXY=%s;https_proxy=%s;NIX_SSL_CERT_FILE=%s;SSL_CERT_FILE=%s\n' \
    "${HTTPS_PROXY-<unset>}" "${https_proxy-<unset>}" \
    "${NIX_SSL_CERT_FILE-<unset>}" "${SSL_CERT_FILE-<unset>}"
  for a in "$@"; do printf '@arg %s\n' "$a"; done
  printf '@end\n'
} >> "$STUB_LOG"
"#;

const GIT_STUB: &str = r#"case "$*" in
  *symbolic-ref*)
    if [ -n "$STUB_GIT_DETACHED" ]; then exit 1; fi
    exit 0 ;;
  *"rev-list --count HEAD..origin/main"*)
    printf '%s\n' "${STUB_GIT_BEHIND:-0}"
    exit 0 ;;
  *"rev-list --count origin/main..HEAD"*)
    printf '%s\n' "${STUB_GIT_AHEAD:-0}"
    exit 0 ;;
  *"status --porcelain"*)
    if [ -n "$STUB_GIT_STATUS" ]; then printf '%s\n' "$STUB_GIT_STATUS"; fi
    exit 0 ;;
  *"diff --cached --name-only"*)
    if [ -n "$STUB_GIT_STAGED" ]; then printf '%s\n' "$STUB_GIT_STAGED"; fi
    exit 0 ;;
  *"log --oneline"*)
    printf 'abc1234 some commit\n'
    exit 0 ;;
esac
if [ -n "$STUB_GIT_FAIL" ]; then
  case "$*" in *"$STUB_GIT_FAIL"*) exit 1 ;; esac
fi
exit 0
"#;

const NIX_STUB: &str = r#"case "$*" in
  *"flake metadata --json"*)
    while IFS= read -r line || [ -n "$line" ]; do printf '%s\n' "$line"; done < "$STUB_METADATA_JSON"
    exit 0 ;;
esac
if [ -n "$STUB_NIX_FAIL" ]; then
  case "$*" in *"$STUB_NIX_FAIL"*) exit 1 ;; esac
fi
exit 0
"#;

const SUDO_STUB: &str = r#"while [ $# -gt 0 ]; do
  case "$1" in
    --preserve-env=*|-v) shift ;;
    *) break ;;
  esac
done
if [ -n "$STUB_SUDO_FAIL" ]; then exit 1; fi
if [ $# -eq 0 ]; then exit 0; fi
exec "$@"
"#;

const AI_COMMIT_STUB: &str = r#"if [ -n "$STUB_AI_COMMIT_FAIL" ]; then exit 1; fi
if [ -n "$STUB_AI_COMMIT_MSG" ]; then printf '%s\n' "$STUB_AI_COMMIT_MSG"; fi
exit 0
"#;

const PLAIN_STUB: &str = r#"if [ -n "$STUB_PLAIN_FAIL" ] && [ "$STUB_PLAIN_FAIL" = "$name" ]; then exit 1; fi
exit 0
"#;

#[derive(Debug, Clone, PartialEq)]
struct Record {
    name: String,
    cwd: String,
    env: String,
    args: Vec<String>,
}

impl Record {
    fn sig(&self) -> String {
        if self.args.is_empty() {
            self.name.clone()
        } else {
            format!("{} {}", self.name, self.args.join(" "))
        }
    }
}

fn parse_log(log: &str) -> Vec<Record> {
    let mut records = Vec::new();
    let mut current: Option<Record> = None;
    for line in log.lines() {
        let (tag, value) = line.split_once(' ').unwrap_or((line, ""));
        match tag {
            "@name" => {
                current = Some(Record {
                    name: value.to_string(),
                    cwd: String::new(),
                    env: String::new(),
                    args: Vec::new(),
                })
            }
            "@cwd" => {
                if let Some(record) = current.as_mut() {
                    record.cwd = value.to_string();
                }
            }
            "@env" => {
                if let Some(record) = current.as_mut() {
                    record.env = value.to_string();
                }
            }
            "@arg" => {
                if let Some(record) = current.as_mut() {
                    record.args.push(value.to_string());
                }
            }
            "@end" => {
                if let Some(record) = current.take() {
                    records.push(record);
                }
            }
            _ => {}
        }
    }
    records
}

fn write_stub(bin: &Path, command: &str) {
    let body = match command {
        "git" => GIT_STUB,
        "nix" => NIX_STUB,
        "sudo" => SUDO_STUB,
        "ai-commit" => AI_COMMIT_STUB,
        _ => PLAIN_STUB,
    };
    let path = bin.join(command);
    fs::write(&path, format!("#!/bin/sh\n{LOG}{body}")).unwrap();
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&path, permissions).unwrap();
}

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

struct Fixture {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    bin: PathBuf,
    log: PathBuf,
    meta: PathBuf,
}

impl Fixture {
    fn new(commands: &[&str]) -> Self {
        Self::with_metadata(commands, METADATA)
    }

    fn with_metadata(commands: &[&str], metadata: &str) -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().to_path_buf();
        let home = root.join("home");
        let dotfiles = home.join("projects/personal/dotfiles");
        fs::create_dir_all(dotfiles.join("nix")).unwrap();
        fs::create_dir_all(dotfiles.join("submodules/shared")).unwrap();

        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for command in commands {
            write_stub(&bin, command);
        }

        let log = root.join("stub.log");
        let meta = root.join("metadata.json");
        fs::write(&meta, metadata).unwrap();

        Fixture {
            _tmp: tmp,
            home,
            bin,
            log,
            meta,
        }
    }

    fn dotfiles(&self) -> String {
        format!("{}/projects/personal/dotfiles", self.home.display())
    }

    fn nix_dir(&self) -> String {
        format!("{}/nix", self.dotfiles())
    }

    fn shared(&self) -> String {
        format!("{}/submodules/shared", self.dotfiles())
    }

    fn run(&self, command_args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_nixos-update"));
        command
            .args(command_args)
            .current_dir(self.home.parent().unwrap())
            .env("HOME", &self.home)
            .env("PATH", format!("{}:/usr/bin:/bin", self.bin.display()))
            .env("STUB_LOG", &self.log)
            .env("STUB_METADATA_JSON", &self.meta)
            .stdin(Stdio::null());
        // The proxy variables are part of what the tests assert on, so start
        // every run from a baseline where the tool's own environment does not
        // already carry them.
        for key in [
            "HTTPS_PROXY",
            "https_proxy",
            "NIX_SSL_CERT_FILE",
            "SSL_CERT_FILE",
        ] {
            command.env_remove(key);
        }
        for (key, value) in env {
            command.env(key, value);
        }
        command.output().expect("run nixos-update")
    }

    fn records(&self) -> Vec<Record> {
        parse_log(&fs::read_to_string(&self.log).unwrap_or_default())
    }

    fn sigs(&self) -> Vec<String> {
        self.records().iter().map(Record::sig).collect()
    }

    /// The hm-switch sequence for a clean shared submodule that is not ahead
    /// of origin, a dotfiles tree that is not behind, nothing staged in
    /// dotfiles, and home-manager on PATH.
    fn hm_switch_sigs(&self) -> Vec<String> {
        let dotfiles = self.dotfiles();
        let shared = self.shared();
        vec![
            format!("git -C {dotfiles} fetch origin main"),
            format!("git -C {dotfiles} rev-list --count HEAD..origin/main"),
            format!("git -C {shared} symbolic-ref -q HEAD"),
            format!("git -C {shared} status --porcelain"),
            format!("git -C {shared} fetch origin main"),
            format!("git -C {shared} rebase origin/main"),
            format!("git -C {shared} rev-list --count origin/main..HEAD"),
            format!("{NIX} flake lock --update-input shared {}/", self.nix_dir()),
            format!("git -C {dotfiles} add submodules/shared nix/flake.lock"),
            format!("git -C {dotfiles} diff --cached --name-only"),
            format!("home-manager switch --flake {}#antonym -b hm-backup", self.nix_dir()),
        ]
    }
}

fn assert_success(out: &Output) {
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).to_string()
}

#[test]
fn proxy_env_prints_the_four_exports_and_runs_nothing() {
    let fx = Fixture::new(&[]);
    let out = fx.run(&["proxy-env"], &[]);
    assert_success(&out);
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        vec![
            r#"export HTTPS_PROXY="http://127.0.0.1:20174""#,
            r#"export https_proxy="http://127.0.0.1:20174""#,
            r#"export NIX_SSL_CERT_FILE="/var/lib/nono/bundle.crt""#,
            r#"export SSL_CERT_FILE="/var/lib/nono/bundle.crt""#,
        ]
    );
    assert!(fx.records().is_empty(), "proxy-env must not run anything");
}

#[test]
fn switch_runs_nixos_rebuild_switch_with_preserved_proxy_env() {
    let fx = Fixture::new(&["sudo", "nixos-rebuild"]);
    let out = fx.run(&["switch"], &[]);
    assert_success(&out);

    let records = fx.records();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].name, "sudo");
    assert_eq!(
        records[0].args,
        args(&[
            PRESERVE,
            "nixos-rebuild",
            "switch",
            "--flake",
            fx.nix_dir().as_str()
        ])
    );
    assert_eq!(records[0].env, PROXY_ENV);
    assert_eq!(records[1].name, "nixos-rebuild");
    assert_eq!(
        records[1].args,
        args(&["switch", "--flake", fx.nix_dir().as_str()])
    );
    assert_eq!(records[1].env, PROXY_ENV);
}

#[test]
fn switch_offline_leaves_the_proxy_alone() {
    let fx = Fixture::new(&["sudo", "nixos-rebuild"]);
    let out = fx.run(&["switch-offline"], &[]);
    assert_success(&out);

    let records = fx.records();
    assert_eq!(records.len(), 2);
    assert_eq!(
        records[0].args,
        args(&[
            "nixos-rebuild",
            "switch",
            "--offline",
            "--flake",
            fx.nix_dir().as_str()
        ])
    );
    assert_eq!(records[0].env, NO_PROXY_ENV);
    assert_eq!(
        records[1].args,
        args(&[
            "switch",
            "--offline",
            "--flake",
            fx.nix_dir().as_str()
        ])
    );
    assert_eq!(records[1].env, NO_PROXY_ENV);
}

#[test]
fn boot_runs_nixos_rebuild_boot_with_preserved_proxy_env() {
    let fx = Fixture::new(&["sudo", "nixos-rebuild"]);
    let out = fx.run(&["boot"], &[]);
    assert_success(&out);

    let records = fx.records();
    assert_eq!(records.len(), 2);
    assert_eq!(
        records[0].args,
        args(&[
            PRESERVE,
            "nixos-rebuild",
            "boot",
            "--flake",
            fx.nix_dir().as_str()
        ])
    );
    assert_eq!(records[0].env, PROXY_ENV);
    assert_eq!(
        records[1].args,
        args(&["boot", "--flake", fx.nix_dir().as_str()])
    );
}

#[test]
fn full_switch_runs_the_system_switch_then_hm_switch() {
    let fx = Fixture::new(&["sudo", "nixos-rebuild", "git", "nix", "home-manager"]);
    let out = fx.run(&["full-switch"], &[]);
    assert_success(&out);

    let mut expected = vec![
        format!(
            "sudo {PRESERVE} nixos-rebuild switch --flake {}",
            fx.nix_dir()
        ),
        format!("nixos-rebuild switch --flake {}", fx.nix_dir()),
    ];
    expected.extend(fx.hm_switch_sigs());
    assert_eq!(fx.sigs(), expected);

    let records = fx.records();
    assert_eq!(records[0].env, PROXY_ENV, "sudo must carry the proxy env");
    assert_eq!(records[2].env, NO_PROXY_ENV, "dotfiles fetch runs before the proxy env");
    assert_eq!(records[4].env, PROXY_ENV, "shared steps run with the proxy env");
    assert_eq!(records[9].env, PROXY_ENV, "the shared pin update needs the proxy");
    assert_eq!(records[12].env, PROXY_ENV, "home-manager needs the proxy");
}

#[test]
fn full_switch_stops_when_the_system_switch_fails() {
    let fx = Fixture::new(&["sudo", "nixos-rebuild", "git", "nix", "home-manager"]);
    let out = fx.run(&["full-switch"], &[("STUB_PLAIN_FAIL", "nixos-rebuild")]);
    assert!(!out.status.success());

    assert_eq!(
        fx.sigs(),
        vec![
            format!(
                "sudo {PRESERVE} nixos-rebuild switch --flake {}",
                fx.nix_dir()
            ),
            format!("nixos-rebuild switch --flake {}", fx.nix_dir()),
        ]
    );
}

#[test]
fn hm_switch_pins_shared_and_switches_home_manager() {
    let fx = Fixture::new(&["git", "nix", "home-manager"]);
    let out = fx.run(&["hm-switch"], &[]);
    assert_success(&out);
    assert_eq!(fx.sigs(), fx.hm_switch_sigs());
}

#[test]
fn hm_switch_commits_a_dirty_shared_with_the_ai_commit_message_and_pushes() {
    let fx = Fixture::new(&["git", "nix", "ai-commit", "home-manager"]);
    let out = fx.run(
        &["hm-switch"],
        &[
            ("STUB_GIT_STATUS", " M flake.lock"),
            ("STUB_AI_COMMIT_MSG", "chore: update flake inputs"),
            ("STUB_GIT_AHEAD", "1"),
        ],
    );
    assert_success(&out);

    let shared = fx.shared();
    let mut expected = vec![
        format!("git -C {} fetch origin main", fx.dotfiles()),
        format!("git -C {} rev-list --count HEAD..origin/main", fx.dotfiles()),
        format!("git -C {shared} symbolic-ref -q HEAD"),
        format!("git -C {shared} status --porcelain"),
        format!("git -C {shared} add -A"),
        "ai-commit".to_string(),
        format!("git -C {shared} commit -m chore: update flake inputs"),
        format!("git -C {shared} fetch origin main"),
        format!("git -C {shared} rebase origin/main"),
        format!("git -C {shared} rev-list --count origin/main..HEAD"),
        format!("git -C {shared} push origin main"),
        format!("{NIX} flake lock --update-input shared {}/", fx.nix_dir()),
        format!("git -C {} add submodules/shared nix/flake.lock", fx.dotfiles()),
        format!("git -C {} diff --cached --name-only", fx.dotfiles()),
        format!("home-manager switch --flake {}#antonym -b hm-backup", fx.nix_dir()),
    ];
    expected.shrink_to_fit();
    assert_eq!(fx.sigs(), expected);

    let records = fx.records();
    assert_eq!(records[5].name, "ai-commit");
    assert_eq!(records[5].cwd, shared, "ai-commit runs inside the shared submodule");
}

#[test]
fn hm_switch_commits_staged_dotfiles_changes_with_ai_commit() {
    let fx = Fixture::new(&["git", "nix", "ai-commit", "home-manager"]);
    let out = fx.run(&["hm-switch"], &[("STUB_GIT_STAGED", "nix/flake.lock")]);
    assert_success(&out);

    let mut expected = fx.hm_switch_sigs();
    let home_manager = expected.pop().unwrap();
    expected.push("ai-commit --commit".to_string());
    expected.push(home_manager);
    assert_eq!(fx.sigs(), expected);

    let records = fx.records();
    let ai_commit = records
        .iter()
        .find(|record| record.name == "ai-commit")
        .expect("ai-commit --commit");
    assert_eq!(ai_commit.cwd, fx.dotfiles());
}

#[test]
fn hm_switch_aborts_when_the_dotfiles_fetch_fails() {
    let fx = Fixture::new(&["git", "nix", "home-manager"]);
    let out = fx.run(&["hm-switch"], &[("STUB_GIT_FAIL", "dotfiles fetch")]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("dotfiles fetch failed"));
    assert_eq!(
        fx.sigs(),
        vec![format!("git -C {} fetch origin main", fx.dotfiles())]
    );
}

#[test]
fn hm_switch_aborts_when_shared_is_detached() {
    let fx = Fixture::new(&["git", "nix", "home-manager"]);
    let out = fx.run(&["hm-switch"], &[("STUB_GIT_DETACHED", "1")]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("detached"));

    let dotfiles = fx.dotfiles();
    assert_eq!(
        fx.sigs(),
        vec![
            format!("git -C {dotfiles} fetch origin main"),
            format!("git -C {dotfiles} rev-list --count HEAD..origin/main"),
            format!("git -C {} symbolic-ref -q HEAD", fx.shared()),
        ]
    );
}

#[test]
fn hm_switch_aborts_when_ai_commit_fails() {
    let fx = Fixture::new(&["git", "nix", "ai-commit", "home-manager"]);
    let out = fx.run(
        &["hm-switch"],
        &[
            ("STUB_GIT_STATUS", " M flake.lock"),
            ("STUB_AI_COMMIT_FAIL", "1"),
        ],
    );
    assert!(!out.status.success());
    assert!(stderr(&out).contains("ai-commit failed for shared"));

    let sigs = fx.sigs();
    assert!(sigs.iter().any(|sig| sig.ends_with("add -A")));
    assert!(!sigs.iter().any(|sig| sig.contains("commit -m")));
    assert!(!sigs.iter().any(|sig| sig.contains("push origin main")));
    assert!(!sigs.iter().any(|sig| sig.starts_with("home-manager")));
}

#[test]
fn hm_switch_aborts_when_ai_commit_returns_no_message() {
    let fx = Fixture::new(&["git", "nix", "ai-commit", "home-manager"]);
    let out = fx.run(&["hm-switch"], &[("STUB_GIT_STATUS", " M flake.lock")]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("no commit message for shared"));
    assert!(!fx.sigs().iter().any(|sig| sig.contains("commit -m")));
}

#[test]
fn hm_switch_skips_the_dotfiles_pull_when_not_interactive() {
    let fx = Fixture::new(&["git", "nix", "home-manager"]);
    let out = fx.run(&["hm-switch"], &[("STUB_GIT_BEHIND", "2")]);
    assert_success(&out);
    assert!(stderr(&out).contains("not interactive"));

    let dotfiles = fx.dotfiles();
    let sigs = fx.sigs();
    let expected_head = vec![
        format!("git -C {dotfiles} fetch origin main"),
        format!("git -C {dotfiles} rev-list --count HEAD..origin/main"),
        format!("git -C {dotfiles} log --oneline --no-decorate -5 HEAD..origin/main"),
    ];
    assert_eq!(sigs[..3], expected_head[..]);
    assert!(!sigs.iter().any(|sig| sig.contains("pull --rebase")));
    assert!(sigs.iter().any(|sig| sig.starts_with("home-manager")));
}

#[test]
fn hm_switch_falls_back_to_nix_run_when_home_manager_is_missing() {
    let fx = Fixture::new(&["git", "nix"]);
    let out = fx.run(&["hm-switch"], &[]);
    assert_success(&out);

    let mut expected = fx.hm_switch_sigs();
    expected.pop();
    expected.push(format!(
        "{NIX} run nixpkgs#home-manager -- switch --flake {}#antonym -b hm-backup",
        fx.nix_dir()
    ));
    assert_eq!(fx.sigs(), expected);
}

#[test]
fn hm_switch_offline_switches_home_manager_and_touches_nothing_else() {
    let fx = Fixture::new(&["git", "nix", "home-manager"]);
    let out = fx.run(&["hm-switch-offline"], &[]);
    assert_success(&out);
    assert_eq!(
        fx.sigs(),
        vec![format!(
            "home-manager switch --offline --flake {}#antonym -b hm-backup",
            fx.nix_dir()
        )]
    );
    assert_eq!(fx.records()[0].env, NO_PROXY_ENV);
}

#[test]
fn hm_switch_offline_falls_back_to_nix_run() {
    let fx = Fixture::new(&["nix"]);
    let out = fx.run(&["hm-switch-offline"], &[]);
    assert_success(&out);
    assert_eq!(
        fx.sigs(),
        vec![format!(
            "{NIX} run nixpkgs#home-manager -- switch --offline --flake {}#antonym -b hm-backup",
            fx.nix_dir()
        )]
    );
}

#[test]
fn update_refreshes_shared_lock_before_dotfiles_and_switches() {
    let fx = Fixture::new(&["sudo", "nix", "git", "nixos-rebuild", "home-manager"]);
    let out = fx.run(&["update"], &[]);
    assert_success(&out);

    let dir = fx.nix_dir();
    let shared = fx.shared();
    let mut expected = vec![
        "sudo -v".to_string(),
        format!("{NIX} flake metadata --json {dir}"),
        format!(
            "{NIX} flake update --flake {shared} nvim-ai-complete-flake swls-flake tmux-flake"
        ),
        format!("{NIX} flake update --flake {dir}"),
        format!(
            "{NIX} flake update --flake {dir} shared/nvim-ai-complete-flake shared/swls-flake shared/tmux-flake"
        ),
        format!("sudo {PRESERVE} nixos-rebuild switch --flake {dir}"),
        format!("nixos-rebuild switch --flake {dir}"),
    ];
    expected.extend(fx.hm_switch_sigs());
    let previous_system = fs::canonicalize("/run/current-system")
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    expected.push(format!(
        "nix store diff-closures {previous_system} /run/current-system"
    ));
    assert_eq!(fx.sigs(), expected);

    let records = fx.records();
    assert_eq!(records[0].env, NO_PROXY_ENV, "sudo -v runs before the proxy env");
    assert_eq!(records[1].env, PROXY_ENV);
    assert_eq!(records[2].env, PROXY_ENV);
}

#[test]
fn update_without_direct_shared_inputs_updates_without_names() {
    let fx = Fixture::with_metadata(
        &["sudo", "nix", "git", "nixos-rebuild", "home-manager"],
        METADATA_WITHOUT_DIRECT_INPUTS,
    );
    let out = fx.run(&["update"], &[]);
    assert_success(&out);

    let dir = fx.nix_dir();
    let sigs = fx.sigs();
    assert_eq!(sigs[2], format!("{NIX} flake update --flake {}", fx.shared()));
    assert_eq!(sigs[3], format!("{NIX} flake update --flake {dir}"));
    assert_eq!(sigs[4], format!("{NIX} flake update --flake {dir}"));
}

#[test]
fn update_stops_when_sudo_validation_fails() {
    let fx = Fixture::new(&["sudo", "nix", "git", "nixos-rebuild", "home-manager"]);
    let out = fx.run(&["update"], &[("STUB_SUDO_FAIL", "1")]);
    assert!(!out.status.success());
    assert_eq!(fx.sigs(), vec!["sudo -v".to_string()]);
}

#[test]
fn update_stops_when_the_shared_lock_update_fails() {
    let fx = Fixture::new(&["sudo", "nix", "git", "nixos-rebuild", "home-manager"]);
    let out = fx.run(&["update"], &[("STUB_NIX_FAIL", "submodules/shared")]);
    assert!(!out.status.success());

    let dir = fx.nix_dir();
    assert_eq!(
        fx.sigs(),
        vec![
            "sudo -v".to_string(),
            format!("{NIX} flake metadata --json {dir}"),
            format!(
                "{NIX} flake update --flake {} nvim-ai-complete-flake swls-flake tmux-flake",
                fx.shared()
            ),
        ]
    );
}

#[test]
fn update_stops_when_the_dotfiles_lock_update_fails() {
    let fx = Fixture::new(&["sudo", "nix", "git", "nixos-rebuild", "home-manager"]);
    let fail = format!("flake update --flake {}", fx.nix_dir());
    let out = fx.run(&["update"], &[("STUB_NIX_FAIL", fail.as_str())]);
    assert!(!out.status.success());

    let dir = fx.nix_dir();
    assert_eq!(
        fx.sigs(),
        vec![
            "sudo -v".to_string(),
            format!("{NIX} flake metadata --json {dir}"),
            format!(
                "{NIX} flake update --flake {} nvim-ai-complete-flake swls-flake tmux-flake",
                fx.shared()
            ),
            format!("{NIX} flake update --flake {dir}"),
        ]
    );
}

#[test]
fn update_announces_every_phase_on_stderr() {
    let fx = Fixture::new(&["sudo", "nix", "git", "nixos-rebuild", "home-manager"]);
    let out = fx.run(&["update"], &[]);
    assert_success(&out);

    let log = stderr(&out);
    let phases = [
        "nixos-update: refreshing shared lock (nvim-ai-complete-flake, swls-flake, tmux-flake)",
        "nixos-update: updating dotfiles lock",
        "nixos-update: updating shared inputs",
        "nixos-update: switching",
        "nixos-update: diffing system closures",
    ];
    let mut rest = log.as_str();
    for phase in phases {
        let index = rest
            .find(phase)
            .unwrap_or_else(|| panic!("missing {phase:?} in stderr:\n{log}"));
        rest = &rest[index + phase.len()..];
    }
}

#[test]
fn nested_inputs_lists_direct_shared_inputs_without_nixpkgs() {
    assert_eq!(
        nested_inputs(METADATA),
        args(&[
            "shared/nvim-ai-complete-flake",
            "shared/swls-flake",
            "shared/tmux-flake"
        ])
    );
}

#[test]
fn nested_inputs_is_empty_without_direct_inputs() {
    assert!(nested_inputs(METADATA_WITHOUT_DIRECT_INPUTS).is_empty());
}

#[test]
fn nested_inputs_is_empty_for_unusable_metadata() {
    assert!(nested_inputs("not json").is_empty());
    assert!(nested_inputs("{}").is_empty());
}

#[test]
fn rebase_is_confirmed_only_by_y_or_yes() {
    for answer in ["y", "Y", "yes", "yEs", "YES", "Yes"] {
        assert!(wants_rebase(answer), "{answer:?} should confirm");
    }
    for answer in ["", "n", "N", "no", " y", "y ", "yes please", "yeah"] {
        assert!(!wants_rebase(answer), "{answer:?} should not confirm");
    }
}
