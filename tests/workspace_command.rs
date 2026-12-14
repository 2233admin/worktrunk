//! Exercise the installed companion boundary without using a developer checkout.
use std::process::Command;

use worktrunk::testing::TestRepo;

fn companion(repo: &TestRepo) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_wt-workspace"));
    repo.configure_wt_cmd(&mut cmd);
    cmd.current_dir(repo.root_path());
    cmd
}

#[test]
fn invalid_providers_fail_before_creating_a_native_branch() {
    let repo = TestRepo::with_initial_commit();
    for provider in ["external", "layerfs", "ovnfs"] {
        let result = companion(&repo)
            .args(["create", "topic", "--backend", provider])
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
        assert!(
            repo.git_command()
                .args(["branch", "--list", "topic"])
                .run()
                .unwrap()
                .stdout
                .is_empty()
        );
    }
}

#[test]
#[cfg(any(not(windows), feature = "git-wt"))]
fn native_create_and_clean_preview_keep_private_files_private() {
    let repo = TestRepo::with_initial_commit();
    use std::{fs, path::Path};
    let root = repo.root_path();
    fs::write(root.join(".env"), "private").unwrap();
    fs::write(root.join(".git/info/exclude"), ".env\n").unwrap();
    let output = companion(&repo).args(["create", "topic"]).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let created: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(created["backend"], "native");
    let work = Path::new(created["path"].as_str().unwrap());
    assert_eq!(fs::read_to_string(work.join("file.txt")).unwrap(), "hello");
    assert!(!work.join(".env").exists());
    fs::write(work.join("file.txt"), "local").unwrap();
    let result = companion(&repo)
        .args(["clean", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(fs::read_to_string(work.join("file.txt")).unwrap(), "local");
    assert_eq!(fs::read_to_string(root.join("file.txt")).unwrap(), "hello");
    assert!(!root.join(".git/wt-workspace-seeds").exists());
    assert!(!root.join(".git/wt-workspace.lock").exists());
}

#[test]
#[cfg(any(not(windows), feature = "git-wt"))]
fn child_stdout_and_failure_reach_the_caller() {
    let repo = TestRepo::with_initial_commit();
    let output = companion(&repo)
        .args(["create", "caller", "--", "git", "branch", "--show-current"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "caller");
    let failed = companion(&repo)
        .args([
            "create",
            "failure",
            "--",
            "git",
            "rev-parse",
            "--verify",
            "refs/heads/missing",
        ])
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(128));
}
