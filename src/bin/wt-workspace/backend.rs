use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use worktrunk::path::sanitize_for_filename;
use worktrunk::shell_exec::Cmd;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(super) enum Backend {
    Native,
    Ovnfs,
    Layerfs,
    External,
}

#[derive(Debug, Deserialize)]
pub(super) struct Created {
    pub path: PathBuf,
    pub workspace: Option<String>,
}

fn component(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(['-', '.'])
        && !name.ends_with(".lock")
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || "-_.".contains(c))
        && sanitize_for_filename(name) == name
}

fn validate(
    name: &str,
    backend: Backend,
    project: Option<&str>,
    provider: Option<&Path>,
) -> Result<()> {
    ensure!(
        name != "HEAD"
            && (backend == Backend::Native || !name.contains('/'))
            && name.split('/').all(component),
        "Invalid workspace name: {name:?}"
    );
    ensure!(
        project.is_some() == (backend == Backend::Layerfs),
        "--project is required for LayerFS and cannot be used with other backends"
    );
    if let Some(project) = project {
        ensure!(
            project
                .split_once('/')
                .is_some_and(|(store, id)| component(store) && component(id)),
            "Expected --project STORE/PROJECT"
        );
    }
    ensure!(
        provider.is_some() == (backend == Backend::External),
        "--provider is required for external and cannot be used with other backends"
    );
    if let Some(program) = provider {
        ensure!(program.is_absolute(), "--provider must be an absolute path");
    }
    Ok(())
}

fn capture(root: &Path, program: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Cmd::new(program)
        .args(args)
        .current_dir(root)
        .scrub_git_discovery_env()
        .run()
        .with_context(|| format!("Cannot run {}", program.display()))?;
    if !output.status.success() {
        // A failed switch can still report a successfully created worktree.
        let result = serde_json::from_slice::<serde_json::Value>(&output.stdout).ok();
        let location = result
            .as_ref()
            .and_then(|v| v["path"].as_str().or_else(|| v["workspace"].as_str()))
            .map(|p| format!(" (check {p:?})"))
            .unwrap_or_default();
        anyhow::bail!(
            "{} failed ({}){location}: {}",
            program.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim_end()
        );
    }
    Ok(output.stdout)
}

fn native_output(stdout: &[u8], name: &str) -> Result<Created> {
    #[derive(Deserialize)]
    struct Switch {
        action: String,
        branch: String,
        created_branch: bool,
        path: PathBuf,
    }
    let result: Switch = serde_json::from_slice(stdout).context("Invalid switch result")?;
    ensure!(
        result.action == "created" && result.created_branch && result.branch == name,
        "Worktrunk did not create the requested branch {name:?}"
    );
    Ok(Created {
        path: result.path,
        workspace: None,
    })
}

fn destination(root: &Path, result: Created) -> Result<Created> {
    let path = &result.path;
    ensure!(
        path.is_absolute(),
        "Expected an absolute workspace path: {path:?}"
    );
    let resolved = dunce::canonicalize(path)
        .with_context(|| format!("Workspace is not accessible on this host: {path:?}"))?;
    ensure!(resolved.is_dir(), "Not a workspace directory: {resolved:?}");
    ensure!(resolved != root, "Backend returned the source directory");
    // Keep the provider’s mounted drive letter; canonicalizing it to UNC changes Git trust checks.
    Ok(result)
}

pub(super) fn create(
    root: &Path,
    name: &str,
    backend: Backend,
    project: Option<&str>,
    provider: Option<&Path>,
) -> Result<Created> {
    validate(name, backend, project, provider)?;
    let root = dunce::canonicalize(root).context("Cannot resolve source directory")?;
    let run = |program: &Path, args: &[&str]| capture(&root, program, args);
    let created = match backend {
        Backend::Native => {
            let stdout = run(
                &super::wt()?,
                &[
                    "switch",
                    "--create",
                    name,
                    "--base=HEAD",
                    "--no-cd",
                    "--no-hooks",
                    "--format=json",
                ],
            )?;
            native_output(&stdout, name).with_context(|| format!("Inspect branch {name:?}"))?
        }
        Backend::Ovnfs => {
            let stdout = run(
                Path::new("ovnfs"),
                &["new", "--name", name, "--rev", "HEAD"],
            )?;
            let text = std::str::from_utf8(&stdout).context("Invalid OVNFS path encoding")?;
            let path = text
                .strip_suffix("\r\n")
                .or_else(|| text.strip_suffix('\n'))
                .unwrap_or(text);
            ensure!(!path.contains(['\r', '\n']), "Expected one path from OVNFS");
            Created {
                path: PathBuf::from(path),
                workspace: None,
            }
        }
        Backend::Layerfs => {
            let project = project.context("Missing LayerFS project")?;
            let cli = Path::new("layerfs");
            run(cli, &["branch", "fork", project, name])?;
            let stdout = run(
                cli,
                &["workspace", "mount", project, name, "--host", "--json"],
            )
            .with_context(|| {
                format!("LayerFS branch {project}:{name} was created; inspect it before retrying")
            })?;
            let result: Created = serde_json::from_slice(&stdout).with_context(|| {
                format!("Invalid mount result; inspect LayerFS branch {project}:{name}")
            })?;
            let handle = result
                .workspace
                .as_deref()
                .context("LayerFS did not return a workspace handle")?;
            ensure!(
                !handle.trim().is_empty(),
                "LayerFS returned an empty workspace handle"
            );
            let recovery = format!("LayerFS mounted {handle:?}; inspect it on the mount host");
            return destination(&root, result).context(recovery);
        }
        Backend::External => {
            let program = provider.context("Missing external provider")?;
            let stdout = run(program, &["create", name])?;
            serde_json::from_slice(&stdout)
                .context("Invalid provider result; expected JSON with path")?
        }
    };
    destination(&root, created).with_context(|| format!("Inspect {backend:?} workspace {name:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_must_create_the_requested_branch() {
        let mut result = serde_json::json!({
            "action": "created", "branch": "feature", "created_branch": true,
            "path": "work tree", "base_branch": "HEAD"
        });
        let parse =
            |value: &serde_json::Value| native_output(value.to_string().as_bytes(), "feature");
        assert_eq!(parse(&result).unwrap().path, Path::new("work tree"));
        for (key, wrong) in [
            ("action", serde_json::json!("existing")),
            ("branch", serde_json::json!("other")),
            ("created_branch", serde_json::json!(false)),
        ] {
            let saved = result[key].take();
            result[key] = wrong;
            assert!(parse(&result).is_err());
            result[key] = saved;
        }
    }

    #[test]
    fn rejects_unsafe_names_and_backend_mismatches_before_creation() {
        for name in [
            "",
            "..",
            "a/../b",
            "a\\b",
            "a//b",
            "-x",
            "HEAD",
            "pr:2",
            "task.lock",
        ] {
            assert!(validate(name, Backend::Native, None, None).is_err());
        }
        assert!(validate("fix/a", Backend::Native, None, None).is_ok());
        assert!(validate("fix/a", Backend::Ovnfs, None, None).is_err());
        assert!(validate("a", Backend::Layerfs, None, None).is_err());
        assert!(validate("a", Backend::Layerfs, Some("store/../repo"), None).is_err());
        assert!(validate("a", Backend::Layerfs, Some("store/repo"), None).is_ok());
        assert!(validate("a", Backend::Native, Some("store/repo"), None).is_err());
        assert!(validate("a", Backend::External, None, Some(Path::new("./provider"))).is_err());
    }

    #[test]
    fn refuses_invalid_workspace_locations() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let check = |path: PathBuf| {
            destination(
                &root,
                Created {
                    path,
                    workspace: None,
                },
            )
        };
        assert!(check(root.join(".")).is_err());
        assert!(check(PathBuf::from("relative")).is_err());
        assert!(check(root.join("absent")).is_err());
        std::fs::write(root.join("file"), b"content").unwrap();
        assert!(check(root.join("file")).is_err());
        let other = tempfile::tempdir().unwrap();
        assert_eq!(
            check(other.path().to_owned()).unwrap().path,
            dunce::canonicalize(other.path()).unwrap()
        );
    }
}
