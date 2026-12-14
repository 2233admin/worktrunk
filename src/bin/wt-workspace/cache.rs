//! Validate a locked, immutable Cargo generation, then publish a private clone.
//! Manifest keys are compared to directory entries, never used to construct paths.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use path_slash::PathExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use worktrunk::copy::{
    CopyMode, copy_dir_recursive_with_mode, copy_leaf_with_mode, supports_reflink,
};
use worktrunk::progress::{DataCopy, Progress};
use worktrunk::shell_exec::Cmd;

type Manifest = BTreeMap<String, String>;

pub(super) fn metadata(path: &Path) -> Result<fs::Metadata> {
    let meta = path
        .symlink_metadata()
        .with_context(|| format!("Inspecting {}", path.display()))?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        ensure!(
            meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "Reparse point in cache: {}",
            path.display()
        );
    }
    ensure!(
        meta.is_file() || meta.is_dir(),
        "Link or special file in cache: {}",
        path.display()
    );
    Ok(meta)
}

fn scan(root: &Path, mut visit: impl FnMut(&Path, bool) -> Result<()>) -> Result<u64> {
    let mut total = 0u64;
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        let meta = metadata(&path)?;
        visit(&path, meta.is_dir())?;
        if meta.is_dir() {
            for entry in fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        } else {
            total = total
                .checked_add(meta.len())
                .context("Cache size exceeds u64")?;
        }
    }
    Ok(total)
}

pub(super) fn bytes(path: &Path) -> Result<u64> {
    scan(path, |_, _| Ok(()))
}

pub(super) fn hex_digest(hash: Sha256) -> String {
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(64);
    for b in hash.finalize().iter() {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

pub(super) fn sha256(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hex_digest(hash));
        }
        hash.update(&buf[..n]);
    }
}

fn load_manifest(dir: &Path) -> Result<Manifest> {
    ensure!(
        metadata(dir)?.is_dir(),
        "Expected a Cargo generation directory"
    );
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        ensure!(
            name == "target" || name == "manifest.json",
            "Unexpected cache entry: {name:?}"
        );
    }
    let path = dir.join("manifest.json");
    ensure!(
        metadata(&path)?.is_file(),
        "Expected a regular cache manifest"
    );
    let manifest: Manifest = serde_json::from_slice(&fs::read(path)?)?;
    ensure!(!manifest.is_empty(), "Empty cache manifest");
    let allowed = regex::Regex::new(concat!(
        r"\Adebug/(?:(?:deps|build/[A-Za-z0-9_-]+/[0-9a-f]{16}/out)/",
        r"lib[A-Za-z0-9_-]+-[0-9a-f]{16}\.(?:rlib|rmeta)",
        r"|(?:\.fingerprint/[A-Za-z0-9_-]+-[0-9a-f]{16}|build/[A-Za-z0-9_-]+/[0-9a-f]{16}/fingerprint)/",
        r"(?:invoked\.timestamp|dep-lib-[A-Za-z0-9_-]+|lib-[A-Za-z0-9_-]+(?:\.json)?))\z"
    ))?;
    for (name, digest) in &manifest {
        ensure!(
            allowed.is_match(name),
            "Unsupported Cargo artifact: {name:?}"
        );
        ensure!(
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "Invalid checksum for {name}"
        );
    }
    Ok(manifest)
}

fn check_target(target: &Path, manifest: &Manifest, hash_files: bool) -> Result<u64> {
    let mut dirs = BTreeSet::new();
    for name in manifest.keys() {
        for (i, _) in name.match_indices('/') {
            dirs.insert(&name[..i]);
        }
    }
    let mut files = 0;
    let size = scan(target, |path, is_dir| {
        if path == target {
            ensure!(is_dir, "Expected a Cargo target directory");
            return Ok(());
        }
        let rel = path
            .strip_prefix(target)?
            .to_slash()
            .context("Non-UTF-8 cache path")?;
        if is_dir {
            ensure!(
                dirs.contains(rel.as_ref()),
                "Unexpected directory in cache: {rel}"
            );
        } else {
            let expected = manifest
                .get(rel.as_ref())
                .with_context(|| format!("Unexpected file in cache: {rel}"))?;
            if hash_files {
                ensure!(&sha256(path)? == expected, "Checksum mismatch: {rel}");
            }
            files += 1;
        }
        Ok(())
    })?;
    ensure!(files == manifest.len(), "Missing files in Cargo cache");
    Ok(size)
}

pub(super) fn verify(dir: &Path) -> Result<Manifest> {
    let manifest = load_manifest(dir)?;
    check_target(&dir.join("target"), &manifest, true)?;
    Ok(manifest)
}

fn require_real_reflinks() -> Result<()> {
    ensure!(
        std::env::var_os("WORKTRUNK_TEST_REFLINK").is_none(),
        "Unset WORKTRUNK_TEST_REFLINK before using the workspace cache"
    );
    Ok(())
}

pub(super) fn clone_file(src: &Path, dest: &Path, stage_root: &Path) -> Result<()> {
    require_real_reflinks()?;
    let meta = metadata(src)?;
    ensure!(
        meta.is_file(),
        "Expected a regular Cargo artifact: {}",
        src.display()
    );
    let copied = copy_leaf_with_mode(src, dest, Some(stage_root), false, CopyMode::ReflinkOnly)?;
    ensure!(
        matches!(copied, Some((_, DataCopy::Reflinked))),
        "Could not reflink {} to {}",
        src.display(),
        dest.display()
    );
    let cloned = metadata(dest)?;
    ensure!(
        cloned.is_file() && cloned.len() == meta.len() && cloned.modified()? == meta.modified()?,
        "Cargo artifact metadata changed while cloning {}",
        src.display()
    );
    Ok(())
}

fn probe(root: &Path, repo_cache: &Path) -> Result<bool> {
    require_real_reflinks()?;
    supports_reflink(repo_cache, root)
}

pub(super) fn doctor(root: &Path, repo_cache: &Path) -> Result<Value> {
    Ok(json!({"source": repo_cache, "destination": root, "reflink": probe(root, repo_cache)?}))
}

pub(super) fn restore(root: &Path, repo_cache: &Path) -> Result<Value> {
    let dest = root.join("target");
    ensure!(
        matches!(dest.symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound),
        "Cargo target must be absent: {}",
        dest.display()
    );
    let git = || Cmd::new("git").current_dir(root).scrub_git_discovery_env();
    let tracked = git()
        .args(["ls-files", "--cached", "-z", "--", "target"])
        .run()?;
    ensure!(
        tracked.status.success() && tracked.stdout.is_empty(),
        "Cannot restore over tracked files"
    );
    let ignored = git()
        .args(["check-ignore", "--quiet", "--", "target/"])
        .run()?;
    ensure!(
        ignored.status.success(),
        "Cargo target/ must be ignored by Git"
    );
    ensure!(
        probe(root, repo_cache)?,
        "Reflinks unavailable from repository cache to worktree"
    );

    let key = super::cargo_seed::key(root)?;
    let generation = repo_cache.join(&key);
    let manifest = load_manifest(&generation)?;
    let source = generation.join("target");
    // Only hash the staged result: these are the actual bytes Cargo will consume.
    let expected = check_target(&source, &manifest, false)?;
    let stage = tempfile::Builder::new()
        .prefix(".wt-restore-")
        .tempdir_in(root)?;
    let staged = stage.path().join("target");
    let progress = Progress::disabled();
    let skipped = copy_dir_recursive_with_mode(
        &source,
        &staged,
        Some(stage.path()),
        false,
        CopyMode::ReflinkOnly,
        &progress,
    )?;
    let (files, bytes) = progress.totals();
    let (reflinked, written) = progress.copy_split();
    ensure!(
        skipped == 0
            && written == 0
            && reflinked == files
            && files == manifest.len()
            && bytes == expected,
        "Incomplete Cargo clone: {skipped} skipped, {reflinked} reflinked, {written} written"
    );
    ensure!(
        check_target(&staged, &manifest, true)? == expected,
        "Cargo cache size changed"
    );
    renamore::rename_exclusive(&staged, &dest)
        .context("Publishing private Cargo target without replacing existing files")?;
    Ok(
        json!({"key": key, "files": files, "bytes": bytes, "reflinked": reflinked, "written": written}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "debug/deps/libsample-1234567890abcdef.rlib";

    #[test]
    fn hashes_all_32_bytes_with_leading_zeroes() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        fs::write(file.path(), b"abc")?;
        assert_eq!(
            sha256(file.path())?,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        Ok(())
    }

    fn generation() -> Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("target").join(FILE);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, b"data")?;
        let manifest = BTreeMap::from([(FILE, sha256(&path)?)]);
        fs::write(
            dir.path().join("manifest.json"),
            serde_json::to_vec(&manifest)?,
        )?;
        Ok(dir)
    }

    #[test]
    fn admits_split_cargo_layout_but_not_diagnostics() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let base = "debug/build/itoa/3570c804c188290a";
        let mut manifest = Manifest::new();
        for leaf in [
            "out/libitoa-3570c804c188290a.rlib",
            "fingerprint/lib-itoa.json",
        ] {
            let name = format!("{base}/{leaf}");
            let path = dir.path().join("target").join(&name);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(&path, b"data")?;
            manifest.insert(name, sha256(&path)?);
        }
        let index = dir.path().join("manifest.json");
        fs::write(&index, serde_json::to_vec(&manifest)?)?;
        assert_eq!(verify(dir.path())?, manifest);
        for leaf in [
            "out/itoa-3570c804c188290a.d",
            "fingerprint/output-lib-itoa",
            "out/itoa-3570c804c188290a.dll",
        ] {
            let name = format!("{base}/{leaf}");
            let invalid = BTreeMap::from([(name, "0".repeat(64))]);
            fs::write(&index, serde_json::to_vec(&invalid)?)?;
            assert!(load_manifest(dir.path()).is_err());
        }
        Ok(())
    }

    #[test]
    fn detects_same_size_tampering_and_missing_files() -> Result<()> {
        let dir = generation()?;
        let path = dir.path().join("target").join(FILE);
        verify(dir.path())?;
        fs::write(&path, b"edit")?;
        assert!(verify(dir.path()).is_err());
        fs::remove_file(path)?;
        assert!(verify(dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn counts_unlisted_files_but_refuses_to_restore_or_clean_them() -> Result<()> {
        let dir = generation()?;
        let target = dir.path().join("target");
        fs::write(target.join(".env"), b"secret")?;
        assert_eq!(bytes(&target)?, 10);
        assert!(verify(dir.path()).is_err());
        fs::remove_file(target.join(".env"))?;
        fs::create_dir(dir.path().join("unrelated"))?;
        assert!(verify(dir.path()).is_err());
        Ok(())
    }

    #[test]
    fn rejects_escape_paths_and_non_dependency_outputs() -> Result<()> {
        let dir = generation()?;
        for name in [
            "../target/file",
            "/etc/passwd",
            r"C:\file",
            "debug/deps/a:secret",
            "debug/app.exe",
            "debug/.env",
        ] {
            let bad = BTreeMap::from([(name, "0".repeat(64))]);
            fs::write(dir.path().join("manifest.json"), serde_json::to_vec(&bad)?)?;
            assert!(load_manifest(dir.path()).is_err(), "{name}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_links_even_to_matching_bytes() -> Result<()> {
        let dir = generation()?;
        let path = dir.path().join("target").join(FILE);
        let outside = tempfile::NamedTempFile::new()?;
        fs::write(outside.path(), b"data")?;
        fs::remove_file(&path)?;
        std::os::unix::fs::symlink(outside.path(), path)?;
        assert!(verify(dir.path()).is_err());
        assert!(bytes(dir.path()).is_err());
        Ok(())
    }
}
