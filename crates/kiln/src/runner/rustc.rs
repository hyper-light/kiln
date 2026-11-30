//! `kiln rustc` (docs/ci.md W24-R09; AD-2): a `RUSTC_WRAPPER` backed by a bounded, content-addressed
//! local CAS (`$KILN_RUSTC_CACHE`, or `~/.cache/kiln/rustc`, capped by `KILN_RUSTC_CACHE_MAX`,
//! 16 GiB by default). Outputs are deduplicated by SHA-256 under `blobs/<2>/<2>/<sha256>`, restored
//! with native CoW reflink (`clone_file_cow`) when supported or safe copy fallback, verified on
//! read, written atomically (temp+rename), and evicted by value-density (`saved_ms / bytes`) when
//! over quota. `$KILN_RUSTC_LOG`, when set, gets a line for each invocation.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;

use kiln_ci::work::rustc::{self as key, Invocation, Parsed};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// Default bounded disk quota for `kiln rustc` CAS (16 GiB; overridable via `KILN_RUSTC_CACHE_MAX`).
pub const DEFAULT_RUSTC_CACHE_MAX: u64 = 16 << 30;
/// Maximum recent path-sets kept per weak key (matches work ledger `PATH_SETS = 8`).
const MAX_PATH_SETS: usize = 8;

/// What a run of a weak key read: its inputs (paths remapped) and its `env-dep`s.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Reads {
    inputs: Vec<String>,
    env: BTreeMap<String, Option<String>>,
}

/// Content-addressed manifest for one strong rustc entry.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct EntryManifest {
    /// Non-`.d` compiled artifacts: `(filename, sha256_hex)`.
    blobs: Vec<(String, String)>,
    /// Remapped `.d` dep-info files stored inline: `(filename, remapped_text)`.
    dep_files: Vec<(String, String)>,
    /// Captured stderr diagnostics.
    stderr: Vec<u8>,
    /// Total output bytes (for value-density quota eviction).
    bytes: u64,
    /// Original compile duration in ms.
    ms: u64,
    /// Replay hit counter.
    hits: u64,
    /// Last access timestamp (Unix seconds).
    last_used: i64,
}

fn sha256_file(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect())
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", crate::util::new_id()));
    let res = std::fs::write(&tmp, data).and_then(|()| std::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn blob_path(cache_root: &Path, digest: &str) -> PathBuf {
    cache_root
        .join("blobs")
        .join(digest.get(0..2).unwrap_or("00"))
        .join(digest.get(2..4).unwrap_or("00"))
        .join(digest)
}

fn put_cas_blob(cache_root: &Path, src: &Path) -> anyhow::Result<(String, u64)> {
    let bytes = std::fs::read(src)?;
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let digest: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    let dst = blob_path(cache_root, &digest);
    if !dst.is_file() {
        write_atomic(&dst, &bytes)?;
    }
    Ok((digest, size))
}

fn restore_cas_blob(cache_root: &Path, digest: &str, to: &Path) -> anyhow::Result<bool> {
    let src = blob_path(cache_root, digest);
    if !src.is_file() {
        return Ok(false);
    }
    // Verify integrity before exposing cached artifact to cargo.
    if sha256_file(&src).as_deref() != Some(digest) {
        let _ = std::fs::remove_file(&src);
        return Ok(false);
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _ = std::fs::remove_file(to);
    if super::warm::clone_file_cow(&src, to).is_err() {
        std::fs::copy(&src, to)?;
    }
    Ok(true)
}

fn quota_bytes() -> u64 {
    std::env::var("KILN_RUSTC_CACHE_MAX")
        .ok()
        .and_then(|v| super::cache::parse_size(&v))
        .unwrap_or(DEFAULT_RUSTC_CACHE_MAX)
}

/// Enforces bounded disk quota `max_bytes` on the rustc CAS using value-density eviction
/// (`ms * (hits + 1) / bytes`), then sweeps unreferenced blobs under `blobs/`.
pub fn enforce_quota(cache_root: &Path, max_bytes: u64) -> usize {
    let entries_root = cache_root.join("entries");
    let mut all: Vec<(PathBuf, EntryManifest)> = Vec::new();
    for weak_dir in std::fs::read_dir(&entries_root).into_iter().flatten().flatten() {
        if !weak_dir.path().is_dir() {
            continue;
        }
        for file in std::fs::read_dir(weak_dir.path()).into_iter().flatten().flatten() {
            let p = file.path();
            if p.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Ok(raw) = std::fs::read(&p)
                && let Ok(m) = serde_json::from_slice::<EntryManifest>(&raw)
            {
                all.push((p, m));
            }
        }
    }
    let mut total: u64 = all.iter().map(|(_, m)| m.bytes).sum();
    if total <= max_bytes {
        return 0;
    }
    // Lowest value-density (time saved per byte) evicted first, breaking ties by oldest last_used.
    all.sort_by(|(_, a), (_, b)| {
        let score = |m: &EntryManifest| -> u128 {
            let saved = u128::from(m.ms.max(1)).saturating_mul(u128::from(m.hits.saturating_add(1)));
            saved.saturating_mul(1_000_000) / u128::from(m.bytes.max(1))
        };
        score(a).cmp(&score(b)).then_with(|| a.last_used.cmp(&b.last_used))
    });
    let mut evicted = 0usize;
    let mut surviving_blobs: HashSet<String> = HashSet::new();
    for (path, manifest) in all {
        if total > max_bytes && std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(manifest.bytes);
            evicted = evicted.saturating_add(1);
            continue;
        }
        for (_, d) in &manifest.blobs {
            surviving_blobs.insert(d.clone());
        }
    }
    // Sweep unreferenced CAS blobs once entries are pruned.
    if evicted > 0 {
        for a in std::fs::read_dir(cache_root.join("blobs")).into_iter().flatten().flatten() {
            for b in std::fs::read_dir(a.path()).into_iter().flatten().flatten() {
                for f in std::fs::read_dir(b.path()).into_iter().flatten().flatten() {
                    let name = f.file_name().to_string_lossy().to_string();
                    if !name.ends_with(".tmp") && !surviving_blobs.contains(&name) {
                        let _ = std::fs::remove_file(f.path());
                    }
                }
            }
        }
    }
    evicted
}

fn load_reads_list(cache_root: &Path, weak: &str) -> Vec<Reads> {
    let path = cache_root.join("weak").join(format!("{weak}.json"));
    if let Ok(raw) = std::fs::read(&path) {
        if let Ok(list) = serde_json::from_slice::<Vec<Reads>>(&raw) {
            return list;
        }
        if let Ok(one) = serde_json::from_slice::<Reads>(&raw) {
            return vec![one];
        }
    }
    Vec::new()
}

fn save_reads_list(cache_root: &Path, weak: &str, latest: Reads) -> std::io::Result<()> {
    let mut list = load_reads_list(cache_root, weak);
    list.retain(|r| *r != latest);
    list.insert(0, latest);
    list.truncate(MAX_PATH_SETS);
    let path = cache_root.join("weak").join(format!("{weak}.json"));
    let bytes = serde_json::to_vec(&list).map_err(std::io::Error::other)?;
    write_atomic(&path, &bytes)
}

fn log(line: &str) {
    if let Some(p) = std::env::var_os("KILN_RUSTC_LOG")
        && let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p)
    {
        let _ = writeln!(f, "{line}");
    }
}

fn code(status: Option<i32>) -> ExitCode {
    ExitCode::from(u8::try_from(status.unwrap_or(1)).unwrap_or(1))
}

/// Runs rustc as it is.
fn direct(rustc: &OsString, args: &[OsString]) -> ExitCode {
    match Command::new(rustc).args(args).status() {
        Ok(s) => code(s.code()),
        Err(e) => {
            eprintln!("kiln rustc: running {}: {e}", rustc.to_string_lossy());
            ExitCode::FAILURE
        }
    }
}

/// `kiln rustc <rustc> <args>`.
pub fn main(argv: &[OsString]) -> ExitCode {
    let Some((rustc, rest)) = argv.split_first() else {
        eprintln!("kiln rustc: usage: kiln rustc <rustc> <args>");
        return ExitCode::FAILURE;
    };
    let Some(args) = rest.iter().map(|a| a.to_str().map(str::to_owned)).collect::<Option<Vec<String>>>() else {
        return direct(rustc, rest);
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut remaps = vec![(cwd.to_string_lossy().into_owned(), "/ws".to_owned())];
    if let Some(home) = std::env::var_os("CARGO_HOME").or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo").into_os_string())) {
        remaps.push((home.to_string_lossy().into_owned(), "/cargo".to_owned()));
    }
    // The build's own folder (`target/debug`), wherever the target is: `--out-dir` is its `deps`, or
    // a build script's `build/<package>`.
    let base = args.iter().position(|a| a == "--out-dir").and_then(|i| args.get(i + 1)).and_then(|o| {
        o.rsplit_once("/build/").map(|(b, _)| b.to_owned()).or_else(|| o.strip_suffix("/deps").map(str::to_owned)).or_else(|| Path::new(o).parent().map(|p| p.to_string_lossy().into_owned()))
    });
    if let Some(b) = base {
        remaps.insert(0, (b, "/out".to_owned()));
    }
    let inv = match key::parse(&args, &remaps) {
        Parsed::Cache(inv) => inv,
        Parsed::Direct(why) => {
            log(&format!("direct {}: {why}", args.iter().position(|a| a == "--crate-name").and_then(|i| args.get(i + 1)).map_or("-", String::as_str)));
            return direct(rustc, rest);
        }
    };
    // A build script's probe (`autocfg`'s, `proc-macro2`'s): no unit of cargo's, and nothing kept.
    if inv.extra_filename.is_empty() && inv.out_dir.contains("/build/") {
        log(&format!("direct {}: a build script's probe", inv.crate_name));
        return direct(rustc, rest);
    }
    match cached(rustc, &args, &inv, &remaps) {
        Ok(c) => c,
        Err(e) => {
            log(&format!("direct {}: {e:#}", inv.crate_name));
            direct(rustc, rest)
        }
    }
}

fn root() -> PathBuf {
    std::env::var_os("KILN_RUSTC_CACHE").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache/kiln/rustc"))).unwrap_or_else(|| PathBuf::from(".kiln-rustc"))
}

/// A remapped path back in this build.
fn unmap(path: &str, remaps: &[(String, String)]) -> String {
    remaps.iter().find_map(|(from, to)| path.strip_prefix(to.as_str()).filter(|r| r.is_empty() || r.starts_with('/')).map(|r| format!("{from}{r}"))).unwrap_or_else(|| path.to_owned())
}

/// A path remapped, as keys keep it.
fn map(path: &str, remaps: &[(String, String)]) -> String {
    remaps.iter().find_map(|(from, to)| path.strip_prefix(from.as_str()).filter(|r| r.is_empty() || r.starts_with('/')).map(|r| format!("{to}{r}"))).unwrap_or_else(|| path.to_owned())
}

/// The digests of `inputs` (remapped) as they are now: a missing one is `absent`.
fn now(inputs: &[String], remaps: &[(String, String)]) -> BTreeMap<String, String> {
    inputs.iter().map(|p| (p.clone(), sha256_file(Path::new(&unmap(p, remaps))).unwrap_or_else(|| "absent".into()))).collect()
}

fn try_restore_entry(cache_root: &Path, weak: &str, strong: &str, out_dir: &Path, remaps: &[(String, String)]) -> anyhow::Result<Option<Vec<u8>>> {
    let manifest_path = cache_root.join("entries").join(weak).join(format!("{strong}.json"));
    let Ok(raw) = std::fs::read(&manifest_path) else { return Ok(None) };
    let Ok(mut manifest) = serde_json::from_slice::<EntryManifest>(&raw) else {
        let _ = std::fs::remove_file(&manifest_path);
        return Ok(None);
    };
    for (name, digest) in &manifest.blobs {
        if !restore_cas_blob(cache_root, digest, &out_dir.join(name))? {
            return Ok(None);
        }
    }
    for (name, text) in &manifest.dep_files {
        let mut back = text.clone();
        for (from, to) in remaps {
            back = back.replace(&format!("{to}/"), &format!("{from}/"));
        }
        std::fs::write(out_dir.join(name), back)?;
    }
    manifest.hits = manifest.hits.saturating_add(1);
    manifest.last_used = crate::util::now_unix();
    if let Ok(updated) = serde_json::to_vec(&manifest) {
        let _ = write_atomic(&manifest_path, &updated);
    }
    Ok(Some(manifest.stderr))
}

fn cached(rustc: &OsString, args: &[String], inv: &Invocation, remaps: &[(String, String)]) -> anyhow::Result<ExitCode> {
    let toolchain = Command::new(rustc).arg("-vV").output()?;
    anyhow::ensure!(toolchain.status.success(), "`rustc -vV` failed");
    let toolchain = String::from_utf8_lossy(&toolchain.stdout).into_owned();
    let digests: BTreeMap<String, String> = inv.externs.iter().map(|(_, p)| (p.clone(), sha256_file(Path::new(p)).unwrap_or_else(|| "absent".into()))).collect();
    let env: BTreeMap<String, String> = std::env::vars()
        .filter(|(k, _)| k.starts_with("CARGO_PKG_") || matches!(k.as_str(), "CARGO_CRATE_NAME" | "CARGO_MANIFEST_DIR" | "CARGO_PRIMARY_PACKAGE" | "OUT_DIR"))
        .map(|(k, v)| (k, map(&v, remaps)))
        .collect();
    let weak = key::weak(&toolchain, inv, &digests, &env);
    let cache_root = root();
    let stem = format!("{}{}", inv.crate_name, inv.extra_filename);

    // Check up to MAX_PATH_SETS recent path-sets newest-first (zero thrashing across feature sets).
    for reads in load_reads_list(&cache_root, &weak) {
        let env_now: BTreeMap<String, Option<String>> = reads.env.keys().map(|k| (k.clone(), std::env::var(k).ok().map(|v| map(&v, remaps)))).collect();
        let strong = key::strong(&weak, &now(&reads.inputs, remaps), &env_now);
        if let Some(said) = try_restore_entry(&cache_root, &weak, &strong, Path::new(&inv.out_dir), remaps)? {
            let _ = std::io::stderr().write_all(&said);
            log(&format!("hit {stem}"));
            return Ok(ExitCode::SUCCESS);
        }
    }

    // A miss: rustc runs, its paths remapped as the key's are so its outputs are the same from any
    // checkout or target folder, its diagnostics passed on as they come and kept.
    let started = Instant::now();
    let mut child = Command::new(rustc).args(args).args(remaps.iter().map(|(from, to)| format!("--remap-path-prefix={from}={to}"))).stderr(Stdio::piped()).spawn()?;
    let mut said = Vec::new();
    if let Some(mut err) = child.stderr.take() {
        let mut buf = [0u8; 8192];
        loop {
            let n = std::io::Read::read(&mut err, &mut buf)?;
            if n == 0 {
                break;
            }
            let got = buf.get(..n).unwrap_or_default();
            let _ = std::io::stderr().write_all(got);
            said.extend_from_slice(got);
        }
    }
    let status = child.wait()?;
    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    log(&format!("miss {stem}"));
    if !status.success() {
        return Ok(code(status.code()));
    }
    let Ok(d) = std::fs::read_to_string(Path::new(&inv.out_dir).join(format!("{stem}.d"))) else { return Ok(ExitCode::SUCCESS) };
    let Ok(dep) = kiln_ci::work::pathset::dep_info(&d) else { return Ok(ExitCode::SUCCESS) };
    let cwd = std::env::current_dir().unwrap_or_default();
    let inputs: Vec<String> = dep.inputs.iter().map(|p| map(&cwd.join(p).to_string_lossy(), remaps)).collect();
    // A variable's value as keys keep it: a path in it remapped (`OUT_DIR`, `CARGO_MANIFEST_DIR`).
    let env = dep.env.iter().map(|(k, v)| (k.clone(), v.as_ref().map(|v| map(v, remaps)))).collect();
    let reads = Reads { inputs, env };
    let strong = key::strong(&weak, &now(&reads.inputs, remaps), &reads.env);

    let mut manifest = EntryManifest {
        blobs: Vec::new(),
        dep_files: Vec::new(),
        stderr: said,
        bytes: 0,
        ms: ms.max(1),
        hits: 0,
        last_used: crate::util::now_unix(),
    };
    for e in std::fs::read_dir(&inv.out_dir)? {
        let e = e?;
        let name = e.file_name();
        let n = name.to_string_lossy();
        if !(n.starts_with(&stem) || n.starts_with(&format!("lib{stem}"))) || !e.file_type()?.is_file() {
            continue;
        }
        if n.ends_with(".d") {
            let mut text = std::fs::read_to_string(e.path())?;
            for (from, to) in remaps {
                text = text.replace(&format!("{from}/"), &format!("{to}/"));
            }
            manifest.bytes = manifest.bytes.saturating_add(u64::try_from(text.len()).unwrap_or(0));
            manifest.dep_files.push((n.into_owned(), text));
        } else {
            let (digest, sz) = put_cas_blob(&cache_root, &e.path())?;
            manifest.bytes = manifest.bytes.saturating_add(sz);
            manifest.blobs.push((n.into_owned(), digest));
        }
    }
    let manifest_path = cache_root.join("entries").join(&weak).join(format!("{strong}.json"));
    write_atomic(&manifest_path, &serde_json::to_vec(&manifest)?)?;
    save_reads_list(&cache_root, &weak, reads)?;
    let _ = enforce_quota(&cache_root, quota_bytes());
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AD-2: Bounded rustc CAS deduplicates identical compiled artifacts, verifies SHA-256 on
    /// restore, preserves `.d` remapping, and evicts lowest value-density entries + sweeps orphan blobs.
    #[test]
    fn ad2_rustc_bounded_cas_dedup_verify_and_value_density_eviction() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let cache = dir.path().join("rustc-cas");
        let src = dir.path().join("src");
        let out = dir.path().join("out");
        std::fs::create_dir_all(&src)?;
        std::fs::create_dir_all(&out)?;

        // Store two entries sharing one identical `.rlib` blob, plus one expensive entry and one cheap big entry.
        let rlib = src.join("libfoo.rlib");
        let big_cheap = src.join("libcheap.rlib");
        std::fs::write(&rlib, vec![0xABu8; 4096])?;
        std::fs::write(&big_cheap, vec![0xCDu8; 8192])?;

        let (d_foo, sz_foo) = put_cas_blob(&cache, &rlib)?;
        let (d_foo2, _) = put_cas_blob(&cache, &rlib)?;
        assert_eq!(d_foo, d_foo2, "identical artifact deduplicates to one CAS blob");
        let (d_cheap, sz_cheap) = put_cas_blob(&cache, &big_cheap)?;

        let valuable = EntryManifest {
            blobs: vec![("libfoo.rlib".into(), d_foo.clone())],
            dep_files: vec![("foo.d".into(), "/out/libfoo.rlib: /ws/src/lib.rs\n".into())],
            stderr: b"warning: ok\n".to_vec(),
            bytes: sz_foo,
            ms: 12_000,
            hits: 5,
            last_used: 100,
        };
        let cheap = EntryManifest {
            blobs: vec![("libcheap.rlib".into(), d_cheap.clone())],
            dep_files: Vec::new(),
            stderr: Vec::new(),
            bytes: sz_cheap,
            ms: 50,
            hits: 0,
            last_used: 200,
        };
        write_atomic(&cache.join("entries/w1/s_valuable.json"), &serde_json::to_vec(&valuable)?)?;
        write_atomic(&cache.join("entries/w2/s_cheap.json"), &serde_json::to_vec(&cheap)?)?;

        // Restore valuable entry and verify remapped `.d` file and bytes.
        let remaps = vec![(out.to_string_lossy().into_owned(), "/out".into()), (src.to_string_lossy().into_owned(), "/ws".into())];
        let stderr = try_restore_entry(&cache, "w1", "s_valuable", &out, &remaps)?.ok_or_else(|| anyhow::anyhow!("expected hit"))?;
        assert_eq!(stderr, b"warning: ok\n");
        assert_eq!(std::fs::read(out.join("libfoo.rlib"))?, vec![0xABu8; 4096]);
        assert!(std::fs::read_to_string(out.join("foo.d"))?.contains(&format!("{}/src/lib.rs", src.display())));

        // Quota eviction keeps the high value-density entry (12s * 7 / 4KiB) and evicts the cheap
        // 8 KiB entry (50ms / 8KiB) EVEN THOUGH the cheap entry has a newer `last_used`, sweeping its blob!
        let evicted = enforce_quota(&cache, sz_foo + 100);
        assert_eq!(evicted, 1);
        assert!(cache.join("entries/w1/s_valuable.json").is_file(), "high value-density entry kept");
        assert!(!cache.join("entries/w2/s_cheap.json").exists(), "low value-density entry evicted");
        assert!(blob_path(&cache, &d_foo).is_file(), "referenced blob preserved");
        assert!(!blob_path(&cache, &d_cheap).exists(), "unreferenced evicted blob swept");

        // Corrupt the remaining CAS blob -> restore detects mismatch and returns None (miss), never corrupt bytes.
        std::fs::write(blob_path(&cache, &d_foo), b"corrupted")?;
        assert!(try_restore_entry(&cache, "w1", "s_valuable", &out, &remaps)?.is_none());
        Ok(())
    }
}
