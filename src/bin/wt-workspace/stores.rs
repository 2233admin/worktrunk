//! Recreate dependency trees from native stores, never from a sibling checkout.
//! Only for trusted, standalone projects in a newly created native worktree.

use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::process::Stdio;

use anyhow::{Context, Result, ensure};
use worktrunk::shell_exec::Cmd;

fn require_absent(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("Cannot inspect {}", path.display())),
        Ok(_) => anyhow::bail!("Cannot provision with {} present", path.display()),
    }
}

fn require_plain(path: &Path, directory: bool) -> Result<()> {
    let meta =
        fs::symlink_metadata(path).with_context(|| format!("Cannot inspect {}", path.display()))?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            meta.file_attributes() & 0x400 == 0,
            "Reparse point: {}",
            path.display()
        );
    }
    ensure!(
        if directory {
            meta.is_dir()
        } else {
            meta.is_file()
        },
        "Unexpected file type: {}",
        path.display()
    );
    Ok(())
}

fn install(root: &Path, tool: &str, output: &str, cmd: Cmd) -> Result<()> {
    let dest = root.join(output);
    require_absent(&dest)?;
    cmd.current_dir(root)
        .scrub_git_discovery_env()
        .stdout(Stdio::from(io::stderr()))
        .forward_signals()
        .propagate_sigpipe()
        .stream()
        .with_context(|| format!("Offline {tool} provisioning failed in {}", root.display()))?;
    require_plain(&dest, true)
}

pub(super) fn pnpm(root: &Path) -> Result<()> {
    require_plain(root, true)?;
    for name in ["package.json", "pnpm-lock.yaml"] {
        require_plain(&root.join(name), false)?;
    }
    require_absent(&root.join(".npmrc"))?;
    for dir in root.ancestors() {
        require_absent(&dir.join("pnpm-workspace.yaml"))?;
    }
    let project: serde_json::Value = serde_json::from_slice(&fs::read(root.join("package.json"))?)?;
    ensure!(
        project.get("workspaces").is_none(),
        "Expected a standalone pnpm project"
    );
    let cmd = Cmd::new("pnpm")
        .env("COREPACK_ENABLE_NETWORK", "0")
        .env("COREPACK_ENABLE_AUTO_PIN", "0")
        .env("CI", "true")
        .args([
            "install",
            "--offline",
            "--frozen-lockfile",
            "--ignore-scripts",
            "--ignore-pnpmfile",
            "--ignore-workspace",
            "--config.update-notifier=false",
            "--config.manage-package-manager-versions=false",
            "--config.global=false",
            "--config.enable-global-virtual-store=false",
            "--config.node-linker=isolated",
            "--config.modules-dir=node_modules",
            "--config.virtual-store-dir=node_modules/.pnpm",
            "--config.lockfile-dir=.",
            "--config.package-import-method=clone",
        ]);
    install(root, "pnpm", "node_modules", cmd)
}

pub(super) fn uv(root: &Path) -> Result<()> {
    require_plain(root, true)?;
    for name in ["pyproject.toml", "uv.lock"] {
        require_plain(&root.join(name), false)?;
    }
    require_absent(&root.join("uv.toml"))?;
    for parent in root.ancestors().skip(1) {
        require_absent(&parent.join("pyproject.toml"))?;
    }
    let project: toml::Value = toml::from_str(&fs::read_to_string(root.join("pyproject.toml"))?)?;
    ensure!(
        project.get("project").is_some()
            && project
                .get("tool")
                .and_then(|t| t.get("uv"))
                .and_then(|uv| uv.get("workspace"))
                .is_none(),
        "Expected a standalone uv project"
    );
    let cmd = Cmd::new("uv")
        .env_remove("VIRTUAL_ENV")
        .env_remove("CONDA_PREFIX")
        .env_remove("UV_ACTIVE")
        .env_remove("UV_DIRECTORY")
        .env_remove("UV_PROJECT")
        .env_remove("UV_CONFIG_FILE")
        .env("UV_PROJECT_ENVIRONMENT", root.join(".venv"))
        .args([
            "sync",
            "--project",
            ".",
            "--locked",
            "--offline",
            "--no-config",
            "--no-python-downloads",
            "--no-build",
            "--no-install-project",
            "--link-mode",
            "clone",
        ]);
    install(root, "uv", ".venv", cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_tree_is_not_reprovisioned() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let dest = dir.path().join("node_modules");
        fs::create_dir(&dest)?;
        fs::write(dest.join("local"), b"keep")?;
        assert!(require_absent(&dest).is_err());
        assert_eq!(fs::read(dest.join("local"))?, b"keep");
        Ok(())
    }

    #[test]
    fn pnpm_redirect_is_rejected_before_install() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("package.json"), "{}")?;
        fs::write(root.join("pnpm-lock.yaml"), "")?;
        fs::write(root.join(".npmrc"), "modules-dir=../shared")?;
        assert!(pnpm(root).unwrap_err().to_string().contains(".npmrc"));
        assert!(!root.join("node_modules").try_exists()?);
        Ok(())
    }

    #[test]
    fn parent_uv_workspace_is_not_selected() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("child");
        fs::create_dir(&root)?;
        let parent = dir.path().join("pyproject.toml");
        fs::write(&parent, "[tool.uv.workspace]\nmembers=['child']")?;
        fs::write(root.join("pyproject.toml"), "[project]\nname='child'")?;
        fs::write(root.join("uv.lock"), "")?;
        assert!(
            uv(&root)
                .unwrap_err()
                .to_string()
                .contains(&*parent.to_string_lossy())
        );
        assert!(!root.join(".venv").try_exists()?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn dangling_output_link_is_not_a_fresh_destination() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let link = dir.path().join(".venv");
        std::os::unix::fs::symlink("../missing", &link)?;
        assert!(require_absent(&link).is_err());
        Ok(())
    }
}
