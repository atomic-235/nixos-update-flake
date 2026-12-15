//! NixOS and home-manager update and switch helpers.
//!
//! One binary for the commands that used to be shell functions in
//! `nix/home/bash.nix`: the nono proxy exports, the system switch, the
//! home-manager switch (which commits and pushes the shared submodule and
//! re-pins it) and the full update that refreshes every flake input.

use std::env;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};

use nixos_update::{nested_inputs, wants_rebase};

const PROXY_URL: &str = "http://127.0.0.1:20174";
const PROXY_CA: &str = "/var/lib/nono/bundle.crt";
const PRESERVED: &str = "HTTPS_PROXY,https_proxy,NIX_SSL_CERT_FILE,SSL_CERT_FILE";
const NIX_FEATURES: &str = "nix-command flakes";
const HOME_MANAGER_ATTR: &str = "antonym";
const SYSTEM_PATH: &str = "/run/current-system";

#[derive(Parser)]
#[command(
    about = "NixOS and home-manager update and switch helpers.",
    disable_version_flag = true
)]
struct Cli {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// print the nono proxy exports, for eval in a shell
    ProxyEnv,
    /// nixos-rebuild switch, with the proxy env preserved through sudo
    Switch,
    /// nixos-rebuild switch --offline
    SwitchOffline,
    /// nixos-rebuild boot, with the proxy env preserved through sudo
    Boot,
    /// commit and push the shared submodule, re-pin it, switch home-manager
    HmSwitch,
    /// home-manager switch --offline
    HmSwitchOffline,
    /// switch the system, then home-manager
    FullSwitch,
    /// update every flake input, switch, and diff the system closure
    Update,
}

struct Paths {
    dotfiles: PathBuf,
    nix_dir: PathBuf,
    shared: PathBuf,
}

impl Paths {
    fn new() -> Result<Self> {
        let home = env::var_os("HOME").context("HOME is not set")?;
        let dotfiles = Path::new(&home).join("projects/personal/dotfiles");
        let nix_dir = dotfiles.join("nix");
        let shared = dotfiles.join("submodules/shared");
        Ok(Paths {
            dotfiles,
            nix_dir,
            shared,
        })
    }
}

fn proxy_env() -> [(&'static str, &'static str); 4] {
    [
        ("HTTPS_PROXY", PROXY_URL),
        ("https_proxy", PROXY_URL),
        ("NIX_SSL_CERT_FILE", PROXY_CA),
        ("SSL_CERT_FILE", PROXY_CA),
    ]
}

/// Builds child commands, with or without the nono proxy environment.
struct Runner {
    proxy: bool,
}

impl Runner {
    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        if self.proxy {
            for (key, value) in proxy_env() {
                command.env(key, value);
            }
        }
        command
    }

    fn nix(&self) -> Command {
        let mut command = self.command("nix");
        command
            .arg("--extra-experimental-features")
            .arg(NIX_FEATURES);
        command
    }

    fn git(&self, repo: &Path) -> Command {
        let mut command = self.command("git");
        command.arg("-C").arg(repo);
        command
    }
}

fn run(command: &mut Command, failure: &str) -> Result<()> {
    let status = command
        .status()
        .with_context(|| format!("failed to start {}", command.get_program().to_string_lossy()))?;
    if !status.success() {
        bail!("{failure}");
    }
    Ok(())
}

/// Runs a command and returns its stdout with trailing newlines removed, the
/// way `$(...)` does in the shell. Stderr stays on the terminal.
fn capture(command: &mut Command, failure: &str) -> Result<String> {
    let output = command
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("failed to start {}", command.get_program().to_string_lossy()))?;
    if !output.status.success() {
        bail!("{failure}");
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end_matches('\n')
        .to_string())
}

fn which(program: &str) -> Option<PathBuf> {
    env::var_os("PATH").and_then(|path| {
        env::split_paths(&path)
            .map(|dir| dir.join(program))
            .find(|candidate| {
                fs::metadata(candidate)
                    .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
                    .unwrap_or(false)
            })
    })
}

fn nixos_rebuild(paths: &Paths, action: &str, offline: bool) -> Result<()> {
    let runner = Runner { proxy: !offline };
    let mut command = runner.command("sudo");
    if !offline {
        command.arg(format!("--preserve-env={PRESERVED}"));
    }
    command.arg("nixos-rebuild").arg(action);
    if offline {
        command.arg("--offline");
    }
    command.arg("--flake").arg(&paths.nix_dir);
    run(
        &mut command,
        &format!("nixos-update: nixos-rebuild {action} failed"),
    )
}

fn home_manager_switch(paths: &Paths, runner: &Runner, offline: bool) -> Result<()> {
    let flake = format!("{}#{HOME_MANAGER_ATTR}", paths.nix_dir.display());
    let failure = "hm-switch: home-manager switch failed";

    if which("home-manager").is_some() {
        let mut command = runner.command("home-manager");
        command.arg("switch");
        if offline {
            command.arg("--offline");
        }
        command.arg("--flake").arg(&flake).args(["-b", "hm-backup"]);
        return run(&mut command, failure);
    }

    eprintln!("home-manager not found, bootstrapping via nix run...");
    let mut command = runner.nix();
    command.args(["run", "nixpkgs#home-manager", "--", "switch"]);
    if offline {
        command.arg("--offline");
    }
    command.arg("--flake").arg(&flake).args(["-b", "hm-backup"]);
    run(&mut command, failure)
}

fn hm_switch(paths: &Paths, offline: bool) -> Result<()> {
    if offline {
        return home_manager_switch(paths, &Runner { proxy: false }, true);
    }

    // 0. Dotfiles: scheduled update jobs can push flake.lock. Offer a rebase.
    let plain = Runner { proxy: false };
    run(
        &mut plain.git(&paths.dotfiles).args(["fetch", "origin", "main"]),
        "hm-switch: dotfiles fetch failed",
    )?;
    let behind = capture(
        &mut plain
            .git(&paths.dotfiles)
            .args(["rev-list", "--count", "HEAD..origin/main"]),
        "hm-switch: dotfiles rev-list failed",
    )?;
    let behind: u64 = behind.trim().parse().unwrap_or(0);
    if behind > 0 {
        eprintln!("hm-switch: dotfiles is {behind} commit(s) behind origin/main:");
        let _ = plain
            .git(&paths.dotfiles)
            .args([
                "log",
                "--oneline",
                "--no-decorate",
                "-5",
                "HEAD..origin/main",
            ])
            .status();
        if io::stdin().is_terminal() {
            eprint!("hm-switch: pull/rebase dotfiles now? [y/N] ");
            let _ = io::stderr().flush();
            let mut answer = String::new();
            io::stdin()
                .read_line(&mut answer)
                .context("hm-switch: could not read the answer")?;
            if wants_rebase(answer.trim_end_matches('\n')) {
                run(
                    &mut plain
                        .git(&paths.dotfiles)
                        .args(["pull", "--rebase", "--autostash", "origin", "main"]),
                    "hm-switch: dotfiles rebase failed; if nix/flake.lock conflicted, regenerate it with 'nix flake lock' and rerun",
                )?;
            }
        } else {
            eprintln!("hm-switch: not interactive; skipping dotfiles pull");
        }
    }

    // 0b. Nix fetches go through the nono proxy: private flake inputs are
    // authenticated by the proxy's GitHub route, not by a user token file.
    let runner = Runner { proxy: true };

    // 1. Shared submodule: commit local changes, rebase on origin/main, push.
    let on_branch = runner
        .git(&paths.shared)
        .args(["symbolic-ref", "-q", "HEAD"])
        .stdout(Stdio::null())
        .status()
        .context("hm-switch: failed to start git")?;
    if !on_branch.success() {
        bail!("hm-switch: shared submodule is detached; switch it to main first");
    }

    let status = capture(
        &mut runner.git(&paths.shared).args(["status", "--porcelain"]),
        "hm-switch: shared status failed",
    )?;
    if !status.is_empty() {
        run(
            &mut runner.git(&paths.shared).args(["add", "-A"]),
            "hm-switch: shared add failed",
        )?;
        let mut ai_commit = runner.command("ai-commit");
        ai_commit.current_dir(&paths.shared);
        let message = capture(&mut ai_commit, "hm-switch: ai-commit failed for shared")?;
        if message.is_empty() {
            bail!("hm-switch: no commit message for shared changes");
        }
        run(
            &mut runner
                .git(&paths.shared)
                .arg("commit")
                .arg("-m")
                .arg(&message),
            "hm-switch: shared commit failed",
        )?;
    }

    run(
        &mut runner.git(&paths.shared).args(["fetch", "origin", "main"]),
        "hm-switch: shared fetch failed",
    )?;
    run(
        &mut runner.git(&paths.shared).args(["rebase", "origin/main"]),
        "hm-switch: shared rebase failed; resolve it, then rerun",
    )?;
    let ahead = capture(
        &mut runner
            .git(&paths.shared)
            .args(["rev-list", "--count", "origin/main..HEAD"]),
        "hm-switch: shared rev-list failed",
    )?;
    if ahead.trim().parse::<u64>().unwrap_or(0) > 0 {
        run(
            &mut runner.git(&paths.shared).args(["push", "origin", "main"]),
            "hm-switch: shared push failed",
        )?;
    }

    // Pin shared with --update-input: `flake update shared` would re-resolve
    // shared's whole subtree from shared's own lock and snap the nested
    // release flakes (venice-mcp, tmux, ...) back to it.
    run(
        &mut runner
            .nix()
            .args(["flake", "lock", "--update-input", "shared"])
            .arg(format!("{}/", paths.nix_dir.display())),
        "hm-switch: shared pin update failed",
    )?;

    run(
        &mut runner
            .git(&paths.dotfiles)
            .args(["add", "submodules/shared", "nix/flake.lock"]),
        "hm-switch: dotfiles add failed",
    )?;
    let staged = capture(
        &mut runner
            .git(&paths.dotfiles)
            .args(["diff", "--cached", "--name-only"]),
        "hm-switch: dotfiles diff failed",
    )?;
    if !staged.is_empty() {
        let mut ai_commit = runner.command("ai-commit");
        ai_commit.arg("--commit").current_dir(&paths.dotfiles);
        let _ = ai_commit.status();
    }

    // 2. Switch
    home_manager_switch(paths, &runner, false)
}

fn full_switch(paths: &Paths) -> Result<()> {
    nixos_rebuild(paths, "switch", false)?;
    hm_switch(paths, false)
}

fn update(paths: &Paths) -> Result<()> {
    let plain = Runner { proxy: false };
    run(
        &mut plain.command("sudo").arg("-v"),
        "nixos-update: sudo -v failed",
    )?;

    let previous_system = fs::canonicalize(SYSTEM_PATH)
        .map(|path| path.display().to_string())
        .unwrap_or_default();

    let runner = Runner { proxy: true };

    // `nix flake update` only moves top-level inputs; shared's release flakes
    // are pinned by shared's own lock, so refresh them by path.
    let mut metadata_command = runner.nix();
    metadata_command
        .args(["flake", "metadata", "--json"])
        .arg(&paths.nix_dir);
    let metadata = match capture(
        &mut metadata_command,
        "nixos-update: flake metadata failed",
    ) {
        Ok(metadata) => metadata,
        Err(err) => {
            eprintln!("{err:#}; updating without nested inputs");
            String::new()
        }
    };
    let nested = nested_inputs(&metadata);

    // hm-switch re-locks shared's subtree from shared's own lock, which
    // reverts the nested update below unless that lock moves too. Refresh it
    // here and leave it dirty: hm-switch commits and pushes shared.
    let bare: Vec<&str> = nested
        .iter()
        .map(|name| name.strip_prefix("shared/").unwrap_or(name.as_str()))
        .collect();
    if bare.is_empty() {
        eprintln!("nixos-update: refreshing shared lock");
    } else {
        eprintln!("nixos-update: refreshing shared lock ({})", bare.join(", "));
    }
    run(
        &mut runner
            .nix()
            .args(["flake", "update", "--flake"])
            .arg(&paths.shared)
            .args(&bare),
        "nixos-update: shared lock update failed",
    )?;

    eprintln!("nixos-update: updating dotfiles lock");
    run(
        &mut runner
            .nix()
            .args(["flake", "update", "--flake"])
            .arg(&paths.nix_dir),
        "nixos-update: dotfiles lock update failed",
    )?;
    eprintln!("nixos-update: updating shared inputs");
    run(
        &mut runner
            .nix()
            .args(["flake", "update", "--flake"])
            .arg(&paths.nix_dir)
            .args(&nested),
        "nixos-update: nested lock update failed",
    )?;

    eprintln!("nixos-update: switching");
    full_switch(paths)?;

    eprintln!("nixos-update: diffing system closures");
    run(
        &mut runner
            .command("nix")
            .args(["store", "diff-closures"])
            .arg(&previous_system)
            .arg(SYSTEM_PATH),
        "nixos-update: closure diff failed",
    )
}

fn dispatch(action: Action) -> Result<()> {
    match action {
        Action::ProxyEnv => {
            for (key, value) in proxy_env() {
                println!("export {key}=\"{value}\"");
            }
            Ok(())
        }
        Action::Switch => nixos_rebuild(&Paths::new()?, "switch", false),
        Action::SwitchOffline => nixos_rebuild(&Paths::new()?, "switch", true),
        Action::Boot => nixos_rebuild(&Paths::new()?, "boot", false),
        Action::HmSwitch => hm_switch(&Paths::new()?, false),
        Action::HmSwitchOffline => hm_switch(&Paths::new()?, true),
        Action::FullSwitch => full_switch(&Paths::new()?),
        Action::Update => update(&Paths::new()?),
    }
}

fn main() -> ExitCode {
    match dispatch(Cli::parse().command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err:#}");
            ExitCode::FAILURE
        }
    }
}
