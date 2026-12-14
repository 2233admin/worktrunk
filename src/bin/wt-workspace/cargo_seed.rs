//! Snapshot existing Cargo libraries, never the entire ignored build tree.
//! The caller holds the repository cache lock until publication or verification finishes.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::Path;
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use worktrunk::shell_exec::Cmd;

use super::cache::{bytes, clone_file, hex_digest, metadata, sha256, verify};

fn capture(cmd: Cmd, what: &str) -> Result<Vec<u8>> {
    let output = cmd
        .scrub_git_discovery_env()
        .run()
        .with_context(|| what.to_owned())?;
    ensure!(
        output.status.success(),
        "{what} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim_end()
    );
    Ok(output.stdout)
}

pub(super) fn key(root: &Path) -> Result<String> {
    let mut digest = Sha256::new();
    let mut field = |data: &[u8]| {
        digest.update((data.len() as u64).to_le_bytes());
        digest.update(data);
    };
    field(b"worktrunk-cargo-seed-2");
    for name in ["Cargo.lock", "Cargo.toml"] {
        field(&fs::read(root.join(name)).with_context(|| format!("cannot read {name}"))?);
    }
    let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    for program in [rustc, "cargo".into()] {
        field(&capture(
            Cmd::new(program).current_dir(root).arg("-vV"),
            "toolchain query",
        )?);
    }
    let cargo_home = env::var_os("CARGO_HOME")
        .map(|p| root.join(p))
        .or_else(|| home::home_dir().map(|p| p.join(".cargo")));
    for dir in root.ancestors().map(|p| p.join(".cargo")).chain(cargo_home) {
        for name in ["config", "config.toml"] {
            let config = dir.join(name);
            if config.try_exists()? {
                field(name.as_bytes());
                field(&fs::read(config)?);
            }
        }
    }
    let settings: BTreeMap<_, _> = env::vars_os()
        .filter(|(k, _)| {
            let k = k.to_string_lossy();
            !matches!(
                k.as_ref(),
                "CARGO_TARGET_DIR" | "CARGO_BUILD_TARGET_DIR" | "CARGO_BUILD_BUILD_DIR"
            ) && [
                "RUST",
                "CARGO_BUILD_",
                "CARGO_TARGET_",
                "CARGO_PROFILE_",
                "CARGO_ENCODED_RUSTFLAGS",
                "CARGO_HOME",
                "CC",
                "CXX",
                "AR",
            ]
            .iter()
            .any(|prefix| k.starts_with(*prefix))
        })
        .collect();
    for (name, value) in settings {
        field(name.as_encoded_bytes());
        field(value.as_encoded_bytes());
    }
    Ok(hex_digest(digest))
}

fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

#[derive(Debug, PartialEq, Eq)]
struct Library<'a> {
    package: &'a str,
    name: &'a str,
    source: &'a str,
}

fn libraries(graph: &Value) -> Result<Vec<Library<'_>>> {
    let members = graph["workspace_members"]
        .as_array()
        .context("missing Cargo members")?;
    let mut local = BTreeSet::new();
    let mut candidates = Vec::new();
    for package in graph["packages"]
        .as_array()
        .context("missing Cargo packages")?
    {
        let name = package["name"].as_str().context("missing package name")?;
        let external = !members.contains(&package["id"])
            && package["source"].as_str().is_some_and(|s| {
                ["registry+", "sparse+", "git+"]
                    .iter()
                    .any(|prefix| s.starts_with(*prefix))
            });
        if !external {
            local.insert(normalize(name));
        }
        for target in package["targets"]
            .as_array()
            .context("missing Cargo targets")?
        {
            let lib = target["name"].as_str().context("missing target name")?;
            if !external {
                local.insert(normalize(lib));
            } else if identifier(name)
                && identifier(lib)
                && matches!(target["kind"][0].as_str(), Some("lib" | "rlib"))
            {
                candidates.push(Library {
                    package: name,
                    name: lib,
                    source: target["src_path"]
                        .as_str()
                        .context("missing library source")?,
                });
            }
        }
    }
    candidates.retain(|lib| {
        !local.contains(&normalize(lib.package)) && !local.contains(&normalize(lib.name))
    });
    Ok(candidates)
}

fn normalize(name: &str) -> String {
    name.replace('-', "_").to_ascii_lowercase()
}

fn references(dep_info: &str, source: &str) -> bool {
    // rustc escapes spaces in Make dependencies; a drive-letter colon is not a rule separator.
    let Some((_, inputs)) = dep_info
        .lines()
        .next()
        .and_then(|line| line.split_once(": "))
    else {
        return false;
    };
    let expected = source.replace('\\', "/").replace(' ', "\0");
    inputs
        .replace("\\ ", "\0")
        .replace('\\', "/")
        .split_ascii_whitespace()
        .any(|input| input == expected)
}

fn present(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => {
            metadata(path)?;
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 16
        && hash
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn admit(
    build: &Path,
    lib: &Library<'_>,
    hash: &str,
    modern: bool,
    files: &mut BTreeSet<String>,
) -> Result<()> {
    let Library {
        package,
        name,
        source,
    } = *lib;
    let (fp, out) = if modern {
        let unit = format!("debug/build/{package}/{hash}");
        (format!("{unit}/fingerprint"), format!("{unit}/out"))
    } else {
        (
            format!("debug/.fingerprint/{package}-{hash}"),
            "debug/deps".to_owned(),
        )
    };
    if !present(&build.join(&fp))? || !present(&build.join(&out))? {
        return Ok(());
    }
    let rlib = format!("{out}/lib{name}-{hash}.rlib");
    let rmeta = format!("{out}/lib{name}-{hash}.rmeta");
    let rule = format!("{out}/{name}-{hash}.d");
    let marker = format!("{fp}/lib-{name}");
    let description = format!("{marker}.json");
    let dep = format!("{fp}/dep-lib-{name}");
    let stamp = format!("{fp}/invoked.timestamp");
    for path in [&rlib, &rule, &marker, &description, &dep, &stamp] {
        if !present(&build.join(path))? {
            return Ok(());
        }
    }
    if !references(&fs::read_to_string(build.join(rule))?, source) {
        return Ok(());
    }
    let fingerprint: Value = serde_json::from_slice(&fs::read(build.join(&description))?)?;
    let check = &fingerprint["local"][0]["CheckDepInfo"]["dep_info"];
    if !fingerprint["path"].is_u64()
        || !fingerprint["rustc"].is_u64()
        || fingerprint["compile_kind"] != 0
        || !check
            .as_str()
            .is_some_and(|path| path.replace('\\', "/") == dep)
        || !valid_hash(fs::read_to_string(build.join(&marker))?.trim())
    {
        return Ok(());
    }
    files.extend([rlib, marker, description, dep, stamp]);
    if present(&build.join(&rmeta))? {
        files.insert(rmeta);
    }
    Ok(())
}

fn select(build: &Path, libs: &[Library<'_>]) -> Result<BTreeSet<String>> {
    let mut files = BTreeSet::new();
    let legacy = build.join("debug/.fingerprint");
    if present(&legacy)? {
        let mut by_name = BTreeMap::<_, Vec<_>>::new();
        for lib in libs {
            by_name.entry(lib.package).or_default().push(lib);
        }
        for entry in fs::read_dir(legacy)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some((package, hash)) = name.to_str().and_then(|s| s.rsplit_once('-'))
                && valid_hash(hash)
                && let Some(candidates) = by_name.get(package)
            {
                for lib in candidates {
                    admit(build, lib, hash, false, &mut files)?;
                }
            }
        }
    }
    let modern = build.join("debug/build");
    if present(&modern)? {
        for lib in libs {
            let dir = modern.join(lib.package);
            if !present(&dir)? {
                continue;
            }
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let name = entry.file_name();
                if let Some(hash) = name.to_str().filter(|h| valid_hash(h)) {
                    metadata(&entry.path())?;
                    admit(build, lib, hash, true, &mut files)?;
                }
            }
        }
    }
    ensure!(
        !files.is_empty(),
        "no eligible debug libraries; build the trusted workspace first"
    );
    Ok(files)
}

fn stamp(path: &Path) -> Result<(u64, SystemTime)> {
    let meta = metadata(path)?;
    ensure!(
        meta.is_file(),
        "expected a regular artifact: {}",
        path.display()
    );
    Ok((meta.len(), meta.modified()?))
}

pub(super) fn warm(root: &Path, repo_cache: &Path, budget: u64) -> Result<Value> {
    let id = key(root)?;
    let dest = repo_cache.join(&id);
    let used = bytes(repo_cache)?;
    ensure!(
        used <= budget,
        "repository cache exceeds the {budget}-byte budget"
    );
    if dest.try_exists()? {
        verify(&dest)?;
        return Ok(json!({"key":id, "published":false, "cache_bytes":used}));
    }
    let graph: Value = serde_json::from_slice(&capture(
        Cmd::new("cargo").current_dir(root).args([
            "metadata",
            "--offline",
            "--locked",
            "--format-version",
            "1",
        ]),
        "cargo metadata",
    )?)?;
    let workspace = graph["workspace_root"]
        .as_str()
        .context("missing workspace root")?;
    ensure!(
        dunce::canonicalize(workspace)? == root,
        "run warm at the Cargo workspace root"
    );
    let build = graph["build_directory"]
        .as_str()
        .or_else(|| graph["target_directory"].as_str())
        .map(Path::new)
        .filter(|p| p.is_absolute())
        .context("missing Cargo build directory")?;
    ensure!(
        metadata(build)?.is_dir() && metadata(&build.join("debug"))?.is_dir(),
        "expected a prebuilt Cargo debug directory"
    );
    let lock = build.join("debug/.cargo-lock");
    let _guard = if present(&lock)? {
        let file = fs::File::open(lock)?;
        file.try_lock_shared()
            .context("Cargo is building; retry warm when it finishes")?;
        Some(file)
    } else {
        None
    };
    let libs = libraries(&graph)?;
    let selected = select(build, &libs)?;
    let mut remaining = budget - used;
    let mut files = BTreeMap::new();
    let mut stamps = BTreeMap::new();
    for relative in &selected {
        let src = build.join(relative);
        let before = stamp(&src)?;
        remaining = remaining
            .checked_sub(before.0)
            .context("Cargo seed exceeds the remaining cache budget")?;
        files.insert(relative, sha256(&src)?);
        stamps.insert(relative, before);
    }
    let manifest = serde_json::to_vec(&files)?;
    ensure!(
        manifest.len() as u64 <= remaining,
        "Cargo manifest exceeds the remaining cache budget"
    );
    let stage = tempfile::tempdir_in(repo_cache)?;
    let target = stage.path().join("target");
    for relative in &selected {
        let src = build.join(relative);
        let out = target.join(relative);
        fs::create_dir_all(out.parent().context("invalid seed destination")?)?;
        clone_file(&src, &out, stage.path())?;
    }
    fs::write(stage.path().join("manifest.json"), manifest)?;
    verify(stage.path())?;
    ensure!(
        selected == select(build, &libs)?,
        "Cargo output changed during warm"
    );
    for (relative, before) in stamps {
        ensure!(
            stamp(&build.join(relative))? == before,
            "Cargo output changed: {relative}"
        );
    }
    ensure!(
        id == key(root)?,
        "Cargo inputs changed during warm; no seed published"
    );
    let total = bytes(repo_cache)?;
    ensure!(
        total <= budget,
        "publishing would use {total} bytes; budget is {budget} bytes"
    );
    renamore::rename_exclusive(stage.path(), &dest)
        .context("cannot publish Cargo seed without overwriting")?;
    let _ = stage.keep();
    Ok(
        json!({"key":id, "published":true, "source":build, "files":files.len(), "cache_bytes":total}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_package_or_local_target_with_same_name_blocks_reuse() {
        let graph = json!({"workspace_members":["root"], "packages":[
            {"id":"root", "name":"my-crate", "source":null, "targets":[{"name":"other"}]},
            {"id":"local", "name":"patch", "source":null, "targets":[{"name":"patched"}]},
            {"id":"a", "name":"my_crate", "source":"registry+a", "targets":[{"name":"mine","kind":["lib"],"src_path":"a"}]},
            {"id":"b", "name":"b", "source":"git+b", "targets":[{"name":"other","kind":["lib"],"src_path":"b"}]},
            {"id":"c", "name":"c", "source":"registry+c", "targets":[{"name":"patched","kind":["lib"],"src_path":"c"}]},
            {"id":"d", "name":"d", "source":"registry+d", "targets":[{"name":"d","kind":["lib"],"src_path":"d"},{"name":"build","kind":["custom-build"]}]}
        ]});
        assert_eq!(
            libraries(&graph).unwrap(),
            [Library {
                package: "d",
                name: "d",
                source: "d"
            }]
        );
    }

    #[test]
    fn dependency_rule_requires_the_exact_external_source() {
        let rule = r"F:/out\lib.d: C:\Program\ Files\cargo\src\lib.rs C:\other.rs";
        assert!(references(rule, "C:/Program Files/cargo/src/lib.rs"));
        assert!(!references(rule, "C:/Program Files/cargo/src/lib"));
        assert!(!references(rule, "C:/local/src/lib.rs"));
    }

    #[test]
    fn split_layout_requires_external_source_and_only_seeds_libraries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = "debug/build/itoa/3570c804c188290a";
        let unit = temp.path().join(base);
        for dir in ["fingerprint", "out", "run"] {
            fs::create_dir_all(unit.join(dir))?;
        }
        let source = "C:/Cargo Home/registry/src/index/itoa-1.0.19/src/lib.rs";
        let libs = [Library {
            package: "itoa",
            name: "itoa",
            source,
        }];
        let rule = unit.join("out/itoa-3570c804c188290a.d");
        fs::write(
            &rule,
            r"F:/cache\debug\build\itoa/3570c804c188290a\out\itoa-3570c804c188290a.d: C:\Cargo\ Home\registry\src\index\itoa-1.0.19\src\lib.rs C:\Cargo\ Home\registry\src\index\itoa-1.0.19\src\u128_ext.rs",
        )?;
        let fingerprint = json!({
            "rustc": 27, "path": 51, "compile_kind": 0, "rustflags": [],
            "local": [{"CheckDepInfo": {
                "dep_info": r"debug\build\itoa/3570c804c188290a\fingerprint\dep-lib-itoa",
                "fingerprint": "mtime"
            }}]
        });
        fs::write(
            unit.join("fingerprint/lib-itoa.json"),
            serde_json::to_vec(&fingerprint)?,
        )?;
        fs::write(unit.join("fingerprint/lib-itoa"), "0123456789abcdef")?;
        for path in [
            "fingerprint/dep-lib-itoa",
            "fingerprint/invoked.timestamp",
            "out/libitoa-3570c804c188290a.rlib",
            "out/libitoa-3570c804c188290a.rmeta",
            "fingerprint/output-lib-itoa",
            "out/.env",
            "out/build-script-build.exe",
            "run/credentials.json",
            "out/libitoa-3570c804c188290a.dll",
        ] {
            fs::write(unit.join(path), b"fixture")?;
        }
        let expected = [
            "fingerprint/lib-itoa",
            "fingerprint/lib-itoa.json",
            "fingerprint/dep-lib-itoa",
            "fingerprint/invoked.timestamp",
            "out/libitoa-3570c804c188290a.rlib",
            "out/libitoa-3570c804c188290a.rmeta",
        ]
        .map(|path| format!("{base}/{path}"));
        assert_eq!(select(temp.path(), &libs)?, BTreeSet::from(expected));
        fs::write(rule, r"F:/cache\itoa.d: C:\local\itoa\src\lib.rs")?;
        assert!(select(temp.path(), &libs).is_err());
        Ok(())
    }
}
