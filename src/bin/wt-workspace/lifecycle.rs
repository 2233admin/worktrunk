//! Native worktrees are only inspected. Cleanup owns one immutable cache generation,
//! under the same repository lock used by publication and restore.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use worktrunk::shell_exec::Cmd;

use super::{cache, wt};

fn native_json(root: &Path, args: &[&str]) -> Result<Value> {
    let output = Cmd::new(wt()?)
        .current_dir(root)
        .scrub_git_discovery_env()
        .args(args)
        .arg("--format=json")
        .run()
        .context("Cannot inspect native worktrees")?;
    ensure!(
        output.status.success(),
        "Worktrunk {} failed ({}): {}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    serde_json::from_slice(&output.stdout).context("Invalid JSON from Worktrunk")
}

fn generation_key(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn inventory(repo_cache: &Path) -> Result<(u64, BTreeMap<String, u64>)> {
    let mut total = 0_u64;
    let mut generations = BTreeMap::new();
    if !repo_cache.try_exists()? {
        return Ok((total, generations));
    }
    for entry in fs::read_dir(repo_cache)? {
        let entry = entry?;
        let size = cache::bytes(&entry.path())?;
        total = total.checked_add(size).context("Cache size overflow")?;
        if entry.file_type()?.is_dir()
            && let Ok(name) = entry.file_name().into_string()
            && generation_key(&name)
        {
            generations.insert(name, size);
        }
    }
    Ok((total, generations))
}

pub(super) fn status(root: &Path, repo_cache: &Path, budget: u64) -> Result<Value> {
    let (total, generations) = inventory(repo_cache)?;
    let native = native_json(root, &["list", "--config-set", "list.full=false"])?;
    Ok(json!({
        "native": native,
        "cache": {
            "path": repo_cache, "logical_bytes": total, "budget_bytes": budget,
            "over_budget": total > budget, "generations": generations,
        }
    }))
}

pub(super) fn clean(
    root: &Path,
    repo_cache: &Path,
    dry_run: bool,
    key: Option<&str>,
) -> Result<Value> {
    if let Some(key) = key {
        ensure!(
            generation_key(key),
            "Expected a 64-digit lowercase hex cache key"
        );
    }
    if dry_run {
        let (total, mut generations) = inventory(repo_cache)?;
        if let Some(key) = key {
            cache::verify(&repo_cache.join(key))?;
            generations.retain(|name, _| name == key);
        }
        let preview = native_json(root, &["step", "prune", "--dry-run"])?;
        return Ok(json!({
            "dry_run": true, "native_prune_preview_only": preview,
            "cache_logical_bytes": total, "generations": generations,
        }));
    }

    let key = key.context("Pass --key to delete one cache generation, or --dry-run to preview")?;
    let dir = repo_cache.join(key);
    let files = cache::verify(&dir)?;
    let size = cache::bytes(&dir)?;

    // Detach under the lock before deletion. Never follow manifest paths through
    // a directory that can be replaced by a link. Keep the quarantine on error.
    let staging = tempfile::Builder::new()
        .prefix(".clean-")
        .tempdir_in(repo_cache)?;
    let detached = staging.path().join(key);
    renamore::rename_exclusive(&dir, &detached).context("Cannot detach cache generation")?;
    let staging = staging.keep();
    let purge = || -> Result<()> {
        ensure!(
            cache::verify(&detached)? == files,
            "Cache changed during cleanup"
        );
        fs::remove_dir_all(&detached)?;
        fs::remove_dir(&staging)?;
        Ok(())
    };
    purge().with_context(|| format!("Cleanup interrupted; inspect {}", staging.display()))?;
    Ok(json!({ "removed": key, "logical_bytes": size }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use worktrunk::testing::test_tempdir;

    const FILE: &str = "debug/deps/libserde-0123456789abcdef.rlib";

    fn seed(cache: &Path, key: &str) {
        let dir = cache.join(key);
        fs::create_dir_all(dir.join("target/debug/deps")).unwrap();
        fs::write(dir.join("target").join(FILE), b"compiled").unwrap();
        let digest = cache::sha256(&dir.join("target").join(FILE)).unwrap();
        fs::write(
            dir.join("manifest.json"),
            json!({(FILE): digest}).to_string(),
        )
        .unwrap();
    }

    #[test]
    fn removal_requires_one_exact_key_and_preserves_other_generations() {
        let tmp = test_tempdir();
        let cache = tmp.path().join("cache");
        let key = "a".repeat(64);
        let other = "b".repeat(64);
        seed(&cache, &key);
        seed(&cache, &other);
        fs::write(tmp.path().join("untracked"), b"work").unwrap();
        for invalid in [None, Some("../cache"), Some(""), Some(&*"A".repeat(64))] {
            assert!(clean(tmp.path(), &cache, false, invalid).is_err());
        }
        let (total, entries) = inventory(&cache).unwrap();
        assert_eq!(total, 2 * entries[&key]);
        let result = clean(tmp.path(), &cache, false, Some(&key)).unwrap();
        assert_eq!(result["logical_bytes"], entries[&key]);
        assert!(!cache.join(key).exists());
        assert_eq!(
            fs::read(cache.join(other).join("target").join(FILE)).unwrap(),
            b"compiled"
        );
        assert_eq!(fs::read(tmp.path().join("untracked")).unwrap(), b"work");
    }

    #[test]
    fn changed_or_unlisted_files_prevent_removal() {
        let tmp = test_tempdir();
        let key = "c".repeat(64);
        let cache = tmp.path();
        for name in [FILE, "debug/deps/new-file"] {
            let generation = cache.join(&key);
            seed(cache, &key);
            let path = generation.join("target").join(name);
            fs::write(&path, b"keep").unwrap();
            assert!(clean(cache, cache, false, Some(&key)).is_err());
            assert_eq!(fs::read(path).unwrap(), b"keep");
            assert!(generation.join("target").join(FILE).is_file());
            assert!(generation.join("manifest.json").is_file());
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_generation_link_to_another_directory() {
        let tmp = test_tempdir();
        let key = "d".repeat(64);
        let cache = tmp.path().join("cache");
        fs::create_dir(&cache).unwrap();
        seed(tmp.path(), &key);
        let outside = tmp.path().join(&key);
        std::os::unix::fs::symlink(&outside, cache.join(&key)).unwrap();
        assert!(clean(tmp.path(), &cache, false, Some(&key)).is_err());
        assert_eq!(
            fs::read(outside.join("target").join(FILE)).unwrap(),
            b"compiled"
        );
    }
}
