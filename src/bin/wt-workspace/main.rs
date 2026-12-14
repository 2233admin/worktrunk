//! The companion leaves `wt switch` unchanged. Only explicit cache operations
//! lock the common Git directory's private seed store, never an agent session.

mod backend;
mod cache;
mod cargo_seed;
mod lifecycle;
mod stores;

use std::ffi::OsString;
use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use clap::{Parser, ValueEnum};
use serde_json::{Value, json};
use worktrunk::git::ErrorExt;
use worktrunk::shell_exec::{Cmd, init_startup};
use worktrunk::styling::{eprintln, error_message};

use backend::Backend;

const DEFAULT_BUDGET: u64 = 10 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Reuse {
    Cargo,
    Pnpm,
    Uv,
}

#[derive(Debug, Parser)]
#[command(
    name = "wt-workspace",
    about = "Create workspaces and manage repository build seeds"
)]
enum Cli {
    /// Create a workspace and optionally run a program there.
    Create {
        name: String,
        #[arg(long, value_enum, default_value = "native")]
        backend: Backend,
        /// Accept that OVNFS can expose ignored files such as .env to the workspace.
        #[arg(long)]
        allow_ignored: bool,
        /// Explicit LayerFS store/project (not a Git URL).
        #[arg(long)]
        project: Option<String>,
        /// Absolute executable path for the external backend.
        #[arg(long)]
        provider: Option<PathBuf>,
        /// Restore Cargo artifacts or provision dependencies offline (native only).
        #[arg(long, value_enum)]
        reuse: Option<Reuse>,
        /// Program and arguments, passed directly after --.
        #[arg(last = true, num_args = 1.., value_name = "PROGRAM")]
        program: Vec<OsString>,
    },
    /// Seed existing debug dependencies using offline Cargo metadata, without rebuilding.
    Warm {
        /// Maximum logical bytes across published repository seeds.
        #[arg(long, default_value_t = DEFAULT_BUDGET, value_name = "BYTES")]
        budget: u64,
    },
    /// Show native worktrees and logical seed usage.
    Status {
        #[arg(long, default_value_t = DEFAULT_BUDGET, value_name = "BYTES")]
        budget: u64,
    },
    /// Probe copy-on-write support between the seed store and this worktree.
    Doctor,
    /// Preview cleanup or remove one verified seed, never a worktree.
    Clean {
        #[arg(long, required_unless_present = "key", conflicts_with = "key")]
        dry_run: bool,
        #[arg(long)]
        key: Option<String>,
    },
}

fn wt() -> Result<PathBuf> {
    let name = if cfg!(windows) { "git-wt.exe" } else { "wt" };
    let path = std::env::current_exe()?.with_file_name(name);
    ensure!(path.is_file(), "Install {name} beside wt-workspace");
    Ok(path)
}

fn git_path(flag: &str) -> Result<PathBuf> {
    let output = Cmd::new("git")
        .args(["rev-parse", "--path-format=absolute", flag])
        .run()
        .context("Failed to run git rev-parse")?;
    ensure!(
        output.status.success(),
        "git rev-parse {flag}: {}",
        String::from_utf8_lossy(&output.stderr).trim_end()
    );
    let raw = std::str::from_utf8(&output.stdout)?;
    let path = raw.strip_suffix('\n').unwrap_or(raw);
    let path = Path::new(path.strip_suffix('\r').unwrap_or(path));
    ensure!(
        path.is_absolute(),
        "Git did not return an absolute path for {flag}"
    );
    dunce::canonicalize(path).with_context(|| format!("Cannot resolve {}", path.display()))
}

fn require_plain(path: &Path, metadata: &Metadata) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            metadata.file_attributes() & 0x400 == 0,
            "Refusing reparse point {}",
            path.display()
        );
    }
    ensure!(!metadata.is_symlink(), "Refusing link {}", path.display());
    Ok(())
}

fn check_if_present(path: &Path, directory: bool) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            require_plain(path, &meta)?;
            ensure!(
                if directory {
                    meta.is_dir()
                } else {
                    meta.is_file()
                },
                "Unexpected file type at {}",
                path.display()
            );
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn inspect_cache(operation: impl FnOnce(&Path) -> Result<Value>) -> Result<Value> {
    let dir = git_path("--git-common-dir")?.join("wt-workspace-seeds");
    check_if_present(&dir, true)?;
    operation(&dir)
}

fn with_cache(operation: impl FnOnce(&Path) -> Result<Value>) -> Result<Value> {
    let common = git_path("--git-common-dir")?;
    let lock_path = common.join("wt-workspace.lock");
    check_if_present(&lock_path, false)?;
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    lock.lock()
        .context("Failed to lock repository build seeds")?;
    let dir = common.join("wt-workspace-seeds");
    match fs::create_dir(&dir) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::AlreadyExists => check_if_present(&dir, true)?,
        Err(err) => return Err(err.into()),
    }
    operation(&dir)
}

fn agent_command(root: &Path, program: &[OsString]) -> Result<Cmd> {
    let (executable, args) = program
        .split_first()
        .context("Expected a program after --")?;
    let target = root.join("target");
    let venv = root.join(".venv");
    check_if_present(&target, true)?;
    check_if_present(&venv, true)?;
    Ok(Cmd::new(executable)
        .args(args)
        .current_dir(root)
        .scrub_git_discovery_env()
        .env("CARGO_TARGET_DIR", &target)
        .env("CARGO_BUILD_TARGET_DIR", &target)
        .env("CARGO_BUILD_BUILD_DIR", target)
        .env_remove("VIRTUAL_ENV")
        .env("UV_PROJECT_ENVIRONMENT", venv))
}

fn print_json(value: &Value) -> Result<()> {
    writeln!(io::stdout().lock(), "{value}")?;
    Ok(())
}

fn validate(cli: &Cli) -> Result<()> {
    if let Cli::Create {
        backend,
        reuse,
        allow_ignored,
        ..
    } = cli
    {
        ensure!(
            reuse.is_none() || *backend == Backend::Native,
            "--reuse requires the native backend"
        );
        ensure!(
            *backend != Backend::Ovnfs || *allow_ignored,
            "OVNFS can inherit ignored files such as .env; pass --allow-ignored to accept this"
        );
        ensure!(
            !allow_ignored || *backend == Backend::Ovnfs,
            "--allow-ignored requires --backend ovnfs"
        );
    }
    Ok(())
}

fn dispatch(cli: Cli) -> Result<()> {
    validate(&cli)?;
    let root = git_path("--show-toplevel")?;
    let value = match cli {
        Cli::Create {
            name,
            backend,
            project,
            provider,
            reuse,
            program,
            ..
        } => {
            let created = backend::create(
                &root,
                &name,
                backend,
                project.as_deref(),
                provider.as_deref(),
            )?;
            let path = &created.path;
            let mut result = json!({
                "backend": backend.to_possible_value().context("Unknown backend")?.get_name(),
                "path": path,
                "workspace": created.workspace,
            });
            if !program.is_empty() {
                eprintln!("{result}");
            }
            if let Some(mode) = reuse {
                let prepared = match mode {
                    Reuse::Cargo => with_cache(|dir| cache::restore(path, dir)),
                    Reuse::Pnpm => stores::pnpm(path).map(|()| json!("pnpm")),
                    Reuse::Uv => stores::uv(path).map(|()| json!("uv")),
                };
                result["reuse"] =
                    prepared.with_context(|| format!("Workspace created: {result}"))?;
            }
            if !program.is_empty() {
                return agent_command(path, &program)?
                    .inherit_stdin()
                    .hand_off_terminal()
                    .propagate_sigpipe()
                    .stream();
            }
            result
        }
        Cli::Warm { budget } => with_cache(|dir| cargo_seed::warm(&root, dir, budget))?,
        Cli::Status { budget } => inspect_cache(|dir| lifecycle::status(&root, dir, budget))?,
        Cli::Doctor => with_cache(|dir| cache::doctor(&root, dir))?,
        Cli::Clean { dry_run: true, .. } => {
            inspect_cache(|dir| lifecycle::clean(&root, dir, true, None))?
        }
        Cli::Clean { dry_run, key } => {
            with_cache(|dir| lifecycle::clean(&root, dir, dry_run, key.as_deref()))?
        }
    };
    print_json(&value)
}

fn run() -> Result<()> {
    init_startup().context("Failed to initialize process execution")?;
    let cli = Cli::parse();
    #[cfg(unix)]
    let _operation = worktrunk::signal_forwarder::CommandOperation::start()?;
    dispatch(cli)?;
    #[cfg(unix)]
    worktrunk::signal_forwarder::check_cancelled()?;
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{}", error_message(format!("{error:#}")));
        std::process::exit(error.exit_status());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_keep_their_own_flags_and_argument_boundaries() {
        for agent in ["omp", "claude", "codex"] {
            let args = [agent, "--project", "two words", "--", "$HOME; touch file"];
            let cli = Cli::try_parse_from(
                ["wt-workspace", "create", "topic", "--"]
                    .into_iter()
                    .chain(args),
            )
            .unwrap();
            let Cli::Create {
                program, project, ..
            } = cli
            else {
                panic!()
            };
            assert_eq!(program, args.map(OsString::from));
            assert!(project.is_none());
        }
        assert!(Cli::try_parse_from(["wt-workspace", "create", "topic", "codex"]).is_err());
    }

    #[test]
    fn reuse_cannot_smuggle_a_seed_into_another_backend() {
        for backend in ["layerfs", "ovnfs", "external", "native"] {
            let cli = Cli::try_parse_from([
                "wt-workspace",
                "create",
                "topic",
                "--backend",
                backend,
                "--reuse",
                "cargo",
            ])
            .unwrap();
            assert_eq!(validate(&cli).is_ok(), backend == "native");
        }
    }

    #[test]
    fn agents_get_private_outputs_and_discover_git_from_their_worktree() {
        use std::ffi::OsStr;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let cmd = agent_command(root, &["agent.exe".into(), "two words".into()])
            .unwrap()
            .into_command()
            .unwrap();
        assert_eq!(cmd.get_current_dir(), Some(root));
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            [OsStr::new("two words")]
        );
        let env = cmd.get_envs().collect::<std::collections::BTreeMap<_, _>>();
        for key in [
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_TARGET_DIR",
            "CARGO_BUILD_BUILD_DIR",
        ] {
            assert_eq!(env[OsStr::new(key)], Some(root.join("target").as_os_str()));
        }
        assert_eq!(
            env[OsStr::new("UV_PROJECT_ENVIRONMENT")],
            Some(root.join(".venv").as_os_str())
        );
        assert_eq!(env[OsStr::new("VIRTUAL_ENV")], None);
        assert_eq!(env[OsStr::new("GIT_DIR")], None);
    }

    #[test]
    fn cleaning_requires_a_single_explicit_action() {
        assert!(Cli::try_parse_from(["wt-workspace", "clean"]).is_err());
        assert!(Cli::try_parse_from(["wt-workspace", "clean", "--dry-run", "--key", "x"]).is_err());
        assert!(matches!(
            Cli::try_parse_from(["wt-workspace", "clean", "--dry-run"]),
            Ok(Cli::Clean {
                dry_run: true,
                key: None
            })
        ));
    }
}
