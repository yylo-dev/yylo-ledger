//! Automated orphan-ref Git persistence (`refs/yylo/ledger`).
//!
//! Uses pure Git plumbing with a private temporary `GIT_INDEX_FILE` inside
//! `<store.root>/tmp/` so the user's `.git/index`, `HEAD`, and working tree
//! are never touched.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::git::read_git_provenance;
use crate::store::LedgerStore;
use crate::types::validate_record_id;

pub const LEDGER_REF: &str = "refs/yylo/ledger";
const IMMUTABLE_OBJECTS_PREFIX: &str = "objects/sha256/";
const MAX_REF_CAS_ATTEMPTS: usize = 3;

static TEMP_INDEX_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSyncCommit {
    pub ref_name: String,
    pub commit_sha: String,
    pub tree_sha: String,
    pub files_staged: usize,
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSyncStatus {
    pub in_git_repo: bool,
    pub ref_name: String,
    pub ref_sha: Option<String>,
    pub ledger_files: usize,
    pub auto_enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSyncLogEntry {
    pub sha: String,
    pub timestamp: String,
    pub subject: String,
}

struct TempIndexGuard {
    path: PathBuf,
}

impl TempIndexGuard {
    fn new(store_root: &Path) -> Result<Self, String> {
        let tmp_dir = store_root.join("tmp");
        fs::create_dir_all(&tmp_dir)
            .map_err(|e| format!("failed to create tmp directory '{}': {e}", tmp_dir.display()))?;
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = TEMP_INDEX_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = tmp_dir.join(format!("git-index.{pid}.{nanos}.{seq}"));
        // Ensure the index file does not pre-exist (a 0-byte index file is invalid to Git).
        let _ = fs::remove_file(&path);
        Ok(Self { path })
    }
}

impl Drop for TempIndexGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let mut lock_os = self.path.as_os_str().to_os_string();
        lock_os.push(".lock");
        let _ = fs::remove_file(PathBuf::from(lock_os));
    }
}

/// Returns `true` by default so mutating Ledger operations automatically snapshot
/// canonical files to `refs/yylo/ledger` in the background. Set `YYLO_LEDGER_GIT_AUTO`
/// to `"0"`, `"false"`, `"off"`, or `"no"` to opt out.
pub fn auto_flush_enabled() -> bool {
    match std::env::var("YYLO_LEDGER_GIT_AUTO") {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        Err(_) => true,
    }
}

/// Best-effort non-blocking background snapshot when `auto_flush_enabled()` is true.
pub fn spawn_auto_flush(store: &LedgerStore, message: &str) {
    if !auto_flush_enabled() {
        return;
    }
    if resolve_git_common_dir(&store.cwd).is_none() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let _ = Command::new(exe)
        .arg("--dir")
        .arg(&store.root)
        .arg("git-sync")
        .arg("--commit")
        .arg("--quiet")
        .arg("-m")
        .arg(message)
        .current_dir(&store.cwd)
        .env("YYLO_LEDGER_GIT_AUTO", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// Build a `git` plumbing command isolated from inherited Git hook environment
/// variables (`GIT_DIR`, `GIT_COMMON_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, etc.).
fn git_plumbing_cmd(common_dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .arg("--git-dir")
        .arg(common_dir);
    cmd
}

fn env_is_nonempty(key: &str) -> bool {
    std::env::var_os(key)
        .map(|v| !v.to_string_lossy().trim().is_empty())
        .unwrap_or(false)
}

/// Snapshot canonical Ledger files into orphan ref `refs/yylo/ledger` without
/// touching the working tree, `HEAD`, or `.git/index`.
pub fn commit_snapshot(store: &LedgerStore, message: &str) -> Result<GitSyncCommit, String> {
    commit_snapshot_impl(store, message).map(|(commit, _, _)| commit)
}

/// Internal implementation of [`commit_snapshot`] that also returns
/// `(reused_objects, hashed_files)` counts for incremental-hashing verification.
fn commit_snapshot_impl(
    store: &LedgerStore,
    message: &str,
) -> Result<(GitSyncCommit, usize, usize), String> {
    let common_dir = require_git_common_dir(&store.cwd)?;

    // Hold the store write lock across snapshot collection, tree creation, and
    // ref update so concurrent writers/syncers are strictly linearized and a
    // CAS retry can NEVER commit a stale tree over a newer snapshot.
    let _lock = store.acquire_write_lock()?;
    let rel_files = collect_canonical_files(&store.root)?;
    let temp_index = TempIndexGuard::new(&store.root)?;

    let mut reused_objects = 0usize;
    let mut hashed_files = 0usize;

    if !rel_files.is_empty() {
        // Reuse existing Git blob OIDs for immutable content-addressed
        // `objects/sha256/*` files already present in `refs/yylo/ledger^{tree}`
        // so large artifact stores never re-hash existing immutable blobs.
        let parent_blobs = if let Some(parent_tree) =
            rev_parse_optional(&common_dir, &format!("{LEDGER_REF}^{{tree}}"))?
        {
            read_tree_blobs(&common_dir, &parent_tree)?
        } else {
            HashMap::new()
        };

        let mut entries: Vec<(String, String)> = Vec::with_capacity(rel_files.len());
        let mut to_hash_indices: Vec<usize> = Vec::new();
        let mut to_hash_paths: Vec<String> = Vec::new();

        for (idx, rel) in rel_files.iter().enumerate() {
            if rel.starts_with(IMMUTABLE_OBJECTS_PREFIX) {
                if let Some(existing_oid) = parent_blobs.get(rel) {
                    entries.push((rel.clone(), existing_oid.clone()));
                    reused_objects += 1;
                    continue;
                }
            }
            entries.push((rel.clone(), String::new()));
            to_hash_indices.push(idx);
            to_hash_paths.push(rel.clone());
        }

        if !to_hash_paths.is_empty() {
            let oids = hash_objects_batched(&common_dir, &store.root, &to_hash_paths)?;
            if oids.len() != to_hash_paths.len() {
                return Err(format!(
                    "git hash-object returned {} oids for {} files",
                    oids.len(),
                    to_hash_paths.len()
                ));
            }
            hashed_files = oids.len();
            for (idx, oid) in to_hash_indices.into_iter().zip(oids.into_iter()) {
                entries[idx].1 = oid;
            }
        }

        stage_entries_in_temp_index(&common_dir, &temp_index.path, &entries)?;
    }

    let tree_sha = write_tree(&common_dir, &temp_index.path)?;

    let commit_msg = if message.trim().is_empty() {
        "yylo-ledger snapshot"
    } else {
        message
    };

    let mut last_err = String::new();
    for attempt in 0..MAX_REF_CAS_ATTEMPTS {
        let parent_commit = rev_parse_optional(&common_dir, &format!("{LEDGER_REF}^{{commit}}"))?;
        let parent_tree = rev_parse_optional(&common_dir, &format!("{LEDGER_REF}^{{tree}}"))?;

        if let (Some(existing_commit), Some(existing_tree)) =
            (parent_commit.as_ref(), parent_tree.as_ref())
        {
            if existing_tree == &tree_sha {
                return Ok((
                    GitSyncCommit {
                        ref_name: LEDGER_REF.to_string(),
                        commit_sha: existing_commit.clone(),
                        tree_sha,
                        files_staged: rel_files.len(),
                        changed: false,
                    },
                    reused_objects,
                    hashed_files,
                ));
            }
        }

        let new_commit = commit_tree(&common_dir, &tree_sha, parent_commit.as_deref(), commit_msg)?;
        match update_ref(&common_dir, LEDGER_REF, &new_commit, parent_commit.as_deref()) {
            Ok(()) => {
                return Ok((
                    GitSyncCommit {
                        ref_name: LEDGER_REF.to_string(),
                        commit_sha: new_commit,
                        tree_sha,
                        files_staged: rel_files.len(),
                        changed: true,
                    },
                    reused_objects,
                    hashed_files,
                ));
            }
            Err(err) => {
                let is_cas_race = is_ref_cas_contention(&err)
                    || rev_parse_optional(&common_dir, &format!("{LEDGER_REF}^{{commit}}"))
                        .ok()
                        .flatten()
                        != parent_commit;
                last_err = err;
                if !is_cas_race || attempt + 1 >= MAX_REF_CAS_ATTEMPTS {
                    return Err(last_err);
                }
            }
        }
    }

    Err(last_err)
}

/// Inspect current Git sync status for the Ledger store.
pub fn status(store: &LedgerStore) -> Result<GitSyncStatus, String> {
    let rel_files = collect_canonical_files(&store.root)?;
    let common_dir = resolve_git_common_dir(&store.cwd);
    let (in_git_repo, ref_sha) = match common_dir {
        Some(dir) => {
            let sha = rev_parse_optional(&dir, &format!("{LEDGER_REF}^{{commit}}"))?;
            (true, sha)
        }
        None => (false, None),
    };
    Ok(GitSyncStatus {
        in_git_repo,
        ref_name: LEDGER_REF.to_string(),
        ref_sha,
        ledger_files: rel_files.len(),
        auto_enabled: auto_flush_enabled(),
    })
}

/// Return up to `limit` most recent snapshot commits on `refs/yylo/ledger`.
pub fn log(store: &LedgerStore, limit: usize) -> Result<Vec<GitSyncLogEntry>, String> {
    let common_dir = require_git_common_dir(&store.cwd)?;
    if limit == 0 {
        return Ok(Vec::new());
    }
    if rev_parse_optional(&common_dir, &format!("{LEDGER_REF}^{{commit}}"))?.is_none() {
        return Ok(Vec::new());
    }

    let output = git_plumbing_cmd(&common_dir)
        .arg("log")
        .arg("-n")
        .arg(limit.to_string())
        .arg("--format=%H%x1f%aI%x1f%s")
        .arg(LEDGER_REF)
        .output()
        .map_err(|e| format!("failed to run git log: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("git log failed: {stderr}"));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut entries = Vec::new();
    for line in stdout.lines() {
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, '\x1f');
        let sha = parts.next().unwrap_or_default().to_string();
        let timestamp = parts.next().unwrap_or_default().to_string();
        let subject = parts.next().unwrap_or_default().to_string();
        if !sha.is_empty() {
            entries.push(GitSyncLogEntry {
                sha,
                timestamp,
                subject,
            });
        }
    }
    Ok(entries)
}

/// Fetch `refs/yylo/ledger` from a named Git remote.
pub fn fetch_remote(store: &LedgerStore, remote: &str) -> Result<String, String> {
    let remote = validate_remote_name(remote)?;
    let common_dir = require_git_common_dir(&store.cwd)?;
    let refspec = format!("{LEDGER_REF}:{LEDGER_REF}");
    let output = git_plumbing_cmd(&common_dir)
        .arg("fetch")
        .arg("--")
        .arg(remote)
        .arg(&refspec)
        .output()
        .map_err(|e| format!("failed to run git fetch: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("git fetch from '{remote}' failed: {stderr}"));
    }
    let combined = combine_output(&output.stdout, &output.stderr);
    if combined.is_empty() {
        Ok(format!("fetched {LEDGER_REF} from {remote}"))
    } else {
        Ok(combined)
    }
}

/// Push `refs/yylo/ledger` to a named Git remote.
pub fn push_remote(store: &LedgerStore, remote: &str) -> Result<String, String> {
    let remote = validate_remote_name(remote)?;
    let common_dir = require_git_common_dir(&store.cwd)?;
    let refspec = format!("{LEDGER_REF}:{LEDGER_REF}");
    let output = git_plumbing_cmd(&common_dir)
        .arg("push")
        .arg("--")
        .arg(remote)
        .arg(&refspec)
        .output()
        .map_err(|e| format!("failed to run git push: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("git push to '{remote}' failed: {stderr}"));
    }
    let combined = combine_output(&output.stdout, &output.stderr);
    if combined.is_empty() {
        Ok(format!("pushed {LEDGER_REF} to {remote}"))
    } else {
        Ok(combined)
    }
}

pub(crate) fn validate_remote_name(remote: &str) -> Result<&str, String> {
    let trimmed = remote.trim();
    if trimmed.is_empty() {
        return Err("git remote name cannot be empty".into());
    }
    if trimmed.starts_with('-')
        || trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed.starts_with('.')
        || trimmed.ends_with('.')
        || trimmed.ends_with(".lock")
        || trimmed.contains("..")
        || trimmed.contains("@{")
        || trimmed.contains("//")
    {
        return Err(format!("invalid git remote name: '{trimmed}'"));
    }
    if trimmed.bytes().any(|b| {
        b <= 0x20
            || b == 0x7f
            || matches!(b, b':' | b'\\' | b'?' | b'*' | b'[' | b'~' | b'^')
    }) {
        return Err(format!("invalid characters in git remote name: '{trimmed}'"));
    }
    Ok(trimmed)
}

fn combine_output(stdout: &[u8], stderr: &[u8]) -> String {
    let out = String::from_utf8_lossy(stdout).trim().to_string();
    let err = String::from_utf8_lossy(stderr).trim().to_string();
    match (out.is_empty(), err.is_empty()) {
        (true, true) => String::new(),
        (false, true) => out,
        (true, false) => err,
        (false, false) => format!("{out}\n{err}"),
    }
}

fn resolve_git_common_dir(cwd: &Path) -> Option<PathBuf> {
    let prov = read_git_provenance(cwd);
    let dir = prov.common_dir.or(prov.git_dir)?;
    if dir.is_absolute() {
        Some(dir)
    } else {
        Some(cwd.join(dir))
    }
}

fn require_git_common_dir(cwd: &Path) -> Result<PathBuf, String> {
    resolve_git_common_dir(cwd)
        .ok_or_else(|| format!("not inside a Git repository: '{}'", cwd.display()))
}

/// Collect canonical Ledger files (`records/<2-char>/<valid-id>.jsonl`,
/// `objects/sha256/<2-hex>/<64-hex>`, and `wal.jsonl`), strictly excluding
/// `index.sqlite*`, `tmp/`, `locks/`, symlinks, and any non-canonical or unsafe names.
fn collect_canonical_files(root: &Path) -> Result<Vec<String>, String> {
    let mut files = Vec::new();

    let records_dir = root.join("records");
    if records_dir.is_dir() {
        collect_canonical_records(&records_dir, &mut files)?;
    }

    let objects_dir = root.join("objects").join("sha256");
    if objects_dir.is_dir() {
        collect_canonical_objects(&objects_dir, &mut files)?;
    }

    let wal = root.join("wal.jsonl");
    if let Ok(meta) = fs::symlink_metadata(&wal) {
        if meta.file_type().is_file() {
            files.push("wal.jsonl".to_string());
        }
    }

    files.sort();
    Ok(files)
}

fn has_unsafe_path_chars(name: &str) -> bool {
    name.bytes()
        .any(|b| matches!(b, b'\n' | b'\r' | b'\t' | b'\0' | b'"' | b'\'' | b'/' | b'\\'))
}

fn is_valid_record_shard(name: &str) -> bool {
    name.len() == 2
        && !has_unsafe_path_chars(name)
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn is_valid_hex_lower(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn collect_canonical_records(records_dir: &Path, out: &mut Vec<String>) -> Result<(), String> {
    let shard_entries = fs::read_dir(records_dir)
        .map_err(|e| format!("failed to read directory '{}': {e}", records_dir.display()))?;
    for shard_res in shard_entries {
        let shard_entry = shard_res.map_err(|e| {
            format!(
                "failed to read directory entry in '{}': {e}",
                records_dir.display()
            )
        })?;
        let shard_ft = shard_entry
            .file_type()
            .map_err(|e| format!("failed to stat '{}': {e}", shard_entry.path().display()))?;
        if !shard_ft.is_dir() {
            continue;
        }
        let shard_os = shard_entry.file_name();
        let Some(shard) = shard_os.to_str() else {
            continue;
        };
        if !is_valid_record_shard(shard) {
            continue;
        }

        let file_entries = fs::read_dir(shard_entry.path()).map_err(|e| {
            format!(
                "failed to read directory '{}': {e}",
                shard_entry.path().display()
            )
        })?;
        for file_res in file_entries {
            let file_entry = file_res.map_err(|e| {
                format!(
                    "failed to read directory entry in '{}': {e}",
                    shard_entry.path().display()
                )
            })?;
            let ft = file_entry
                .file_type()
                .map_err(|e| format!("failed to stat '{}': {e}", file_entry.path().display()))?;
            if !ft.is_file() {
                continue;
            }
            let name_os = file_entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            if has_unsafe_path_chars(name) {
                continue;
            }
            let Some(stem) = name.strip_suffix(".jsonl") else {
                continue;
            };
            if validate_record_id(stem).is_err() {
                continue;
            }
            if stem[..2].to_ascii_lowercase() != shard {
                continue;
            }
            out.push(format!("records/{shard}/{name}"));
        }
    }
    Ok(())
}

fn collect_canonical_objects(objects_dir: &Path, out: &mut Vec<String>) -> Result<(), String> {
    let shard_entries = fs::read_dir(objects_dir)
        .map_err(|e| format!("failed to read directory '{}': {e}", objects_dir.display()))?;
    for shard_res in shard_entries {
        let shard_entry = shard_res.map_err(|e| {
            format!(
                "failed to read directory entry in '{}': {e}",
                objects_dir.display()
            )
        })?;
        let shard_ft = shard_entry
            .file_type()
            .map_err(|e| format!("failed to stat '{}': {e}", shard_entry.path().display()))?;
        if !shard_ft.is_dir() {
            continue;
        }
        let shard_os = shard_entry.file_name();
        let Some(shard) = shard_os.to_str() else {
            continue;
        };
        if !is_valid_hex_lower(shard, 2) {
            continue;
        }

        let file_entries = fs::read_dir(shard_entry.path()).map_err(|e| {
            format!(
                "failed to read directory '{}': {e}",
                shard_entry.path().display()
            )
        })?;
        for file_res in file_entries {
            let file_entry = file_res.map_err(|e| {
                format!(
                    "failed to read directory entry in '{}': {e}",
                    shard_entry.path().display()
                )
            })?;
            let ft = file_entry
                .file_type()
                .map_err(|e| format!("failed to stat '{}': {e}", file_entry.path().display()))?;
            if !ft.is_file() {
                continue;
            }
            let name_os = file_entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            if has_unsafe_path_chars(name) || !is_valid_hex_lower(name, 64) {
                continue;
            }
            if !name.starts_with(shard) {
                continue;
            }
            out.push(format!("objects/sha256/{shard}/{name}"));
        }
    }
    Ok(())
}

fn is_ref_cas_contention(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("cannot lock ref")
        || lower.contains("already exists")
        || lower.contains("expected")
        || lower.contains("is at ")
}

fn is_valid_git_oid(s: &str) -> bool {
    is_valid_hex_lower(s, 40) || is_valid_hex_lower(s, 64)
}

/// Read all blob OIDs (`rel_path -> git_blob_oid`) from an existing Git tree.
fn read_tree_blobs(common_dir: &Path, tree_spec: &str) -> Result<HashMap<String, String>, String> {
    let output = git_plumbing_cmd(common_dir)
        .arg("ls-tree")
        .arg("-r")
        .arg("-z")
        .arg(tree_spec)
        .output()
        .map_err(|e| format!("failed to run git ls-tree: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("git ls-tree failed: {stderr}"));
    }

    Ok(parse_ls_tree_blobs(&output.stdout))
}

/// Parse `git ls-tree -r -z` output (`<mode> <type> <oid>\t<path>\0`),
/// accepting only entries with `type == "blob"` and a valid SHA-1 or SHA-256 OID.
fn parse_ls_tree_blobs(raw: &[u8]) -> HashMap<String, String> {
    let mut blobs = HashMap::new();
    for entry in raw.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let Ok(text) = std::str::from_utf8(entry) else {
            continue;
        };
        let Some((meta, path)) = text.split_once('\t') else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        let mut parts = meta.split_ascii_whitespace();
        let Some(mode) = parts.next() else {
            continue;
        };
        let Some(obj_type) = parts.next() else {
            continue;
        };
        let Some(oid) = parts.next() else {
            continue;
        };
        if parts.next().is_some() {
            continue;
        }
        if mode.is_empty() || obj_type != "blob" || !is_valid_git_oid(oid) {
            continue;
        }
        blobs.insert(path.to_string(), oid.to_string());
    }
    blobs
}

fn hash_objects_batched(
    common_dir: &Path,
    store_root: &Path,
    rel_files: &[String],
) -> Result<Vec<String>, String> {
    if rel_files.is_empty() {
        return Ok(Vec::new());
    }
    let mut child = git_plumbing_cmd(common_dir)
        .arg("hash-object")
        .arg("-w")
        .arg("--no-filters")
        .arg("--stdin-paths")
        .current_dir(store_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn git hash-object: {e}"))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "failed to open stdin for git hash-object".to_string())?;

    let output = std::thread::scope(|s| -> Result<std::process::Output, String> {
        let writer = s.spawn(move || -> Result<(), String> {
            for rel in rel_files {
                stdin
                    .write_all(rel.as_bytes())
                    .and_then(|_| stdin.write_all(b"\n"))
                    .map_err(|e| format!("failed writing to git hash-object stdin: {e}"))?;
            }
            drop(stdin);
            Ok(())
        });

        let out = child
            .wait_with_output()
            .map_err(|e| format!("failed waiting on git hash-object: {e}"))?;
        let write_res = writer
            .join()
            .map_err(|_| "git hash-object writer thread panicked".to_string())?;
        // Prefer reporting git's stderr if git failed before consuming all input.
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(format!("git hash-object failed: {stderr}"));
        }
        write_res?;
        Ok(out)
    })?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let oids: Vec<String> = stdout
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    Ok(oids)
}

fn stage_entries_in_temp_index(
    common_dir: &Path,
    index_path: &Path,
    entries: &[(String, String)],
) -> Result<(), String> {
    if entries.is_empty() {
        return Ok(());
    }
    let mut child = git_plumbing_cmd(common_dir)
        .arg("update-index")
        .arg("-z")
        .arg("--index-info")
        .env("GIT_INDEX_FILE", index_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn git update-index: {e}"))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "failed to open stdin for git update-index".to_string())?;

    std::thread::scope(|s| -> Result<(), String> {
        let writer = s.spawn(move || -> Result<(), String> {
            for (rel, oid) in entries {
                write!(stdin, "100644 blob {oid}\t{rel}\0")
                    .map_err(|e| format!("failed writing to git update-index stdin: {e}"))?;
            }
            drop(stdin);
            Ok(())
        });

        let out = child
            .wait_with_output()
            .map_err(|e| format!("failed waiting on git update-index: {e}"))?;
        let write_res = writer
            .join()
            .map_err(|_| "git update-index writer thread panicked".to_string())?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(format!("git update-index failed: {stderr}"));
        }
        write_res?;
        Ok(())
    })
}

fn write_tree(common_dir: &Path, index_path: &Path) -> Result<String, String> {
    let output = git_plumbing_cmd(common_dir)
        .arg("write-tree")
        .env("GIT_INDEX_FILE", index_path)
        .output()
        .map_err(|e| format!("failed to run git write-tree: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("git write-tree failed: {stderr}"));
    }
    let tree = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if tree.is_empty() {
        return Err("git write-tree returned empty tree SHA".into());
    }
    Ok(tree)
}

fn rev_parse_optional(common_dir: &Path, spec: &str) -> Result<Option<String>, String> {
    let output = git_plumbing_cmd(common_dir)
        .arg("rev-parse")
        .arg("--verify")
        .arg("--quiet")
        .arg(spec)
        .output()
        .map_err(|e| format!("failed to run git rev-parse: {e}"))?;

    if !output.status.success() {
        return Ok(None);
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sha.is_empty() {
        Ok(None)
    } else {
        Ok(Some(sha))
    }
}

fn commit_tree(
    common_dir: &Path,
    tree_sha: &str,
    parent: Option<&str>,
    message: &str,
) -> Result<String, String> {
    let mut cmd = git_plumbing_cmd(common_dir);
    cmd.arg("commit-tree").arg(tree_sha);
    if let Some(p) = parent {
        cmd.arg("-p").arg(p);
    }
    cmd.arg("-m").arg(message);

    // Provide fallback author/committer identity if unset or empty/whitespace in env.
    if !env_is_nonempty("GIT_AUTHOR_NAME") {
        cmd.env("GIT_AUTHOR_NAME", "yylo-ledger");
    }
    if !env_is_nonempty("GIT_COMMITTER_NAME") {
        cmd.env("GIT_COMMITTER_NAME", "yylo-ledger");
    }
    if !env_is_nonempty("GIT_AUTHOR_EMAIL") {
        cmd.env("GIT_AUTHOR_EMAIL", "ledger@yylo.local");
    }
    if !env_is_nonempty("GIT_COMMITTER_EMAIL") {
        cmd.env("GIT_COMMITTER_EMAIL", "ledger@yylo.local");
    }

    let output = cmd
        .output()
        .map_err(|e| format!("failed to run git commit-tree: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("git commit-tree failed: {stderr}"));
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sha.is_empty() {
        return Err("git commit-tree returned empty commit SHA".into());
    }
    Ok(sha)
}

fn update_ref(
    common_dir: &Path,
    ref_name: &str,
    new_sha: &str,
    old_sha: Option<&str>,
) -> Result<(), String> {
    let mut cmd = git_plumbing_cmd(common_dir);
    cmd.arg("update-ref")
        .arg(ref_name)
        .arg(new_sha)
        .arg(old_sha.unwrap_or(""));
    let output = cmd
        .output()
        .map_err(|e| format!("failed to run git update-ref: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("git update-ref failed: {stderr}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::revisions::{edit_record, EditOptions};
    use crate::store::CreateRecordRequest;
    use crate::types::{RecordKind, RecordStatus};
    use std::collections::BTreeMap;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(tag: &str) -> Self {
            let pid = std::process::id();
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let seq = TEMP_INDEX_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("yylo-ledger-gitsync-{tag}-{pid}-{nanos}-{seq}"));
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn init_git_repo(dir: &Path) {
        let out = Command::new("git")
            .arg("init")
            .arg("-q")
            .current_dir(dir)
            .output()
            .expect("git init");
        assert!(out.status.success(), "git init failed: {:?}", out);
    }

    #[test]
    fn commit_snapshot_is_isolated_idempotent_and_logged() {
        let tmp = TempDirGuard::new("snapshot");
        init_git_repo(&tmp.path);

        // Place ledger inside a hidden dir (or outside tracked tree) — test `.yylo-ledger`
        // AND verify git status stays completely clean if ledger is stored outside working tree.
        let ledger_tmp = TempDirGuard::new("store");
        let store = LedgerStore::open(&tmp.path, Some(&ledger_tmp.path))
            .expect("open ledger store");

        let created = store
            .create_record(CreateRecordRequest {
                id: Some("doc_sync_test".to_string()),
                kind: RecordKind::Doc,
                profile: "wiki".to_string(),
                title: "Git Sync Test".to_string(),
                status: RecordStatus::Todo,
                tags: vec!["sync".to_string()],
                blocked_by: Vec::new(),
                relations: Vec::new(),
                content: b"initial ledger content\n".to_vec(),
                media_type: "text/markdown".to_string(),
                provenance: BTreeMap::new(),
                message: "initial create".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect("create record");

        let edited = edit_record(
            &store,
            &created.id,
            Some(b"updated ledger content\n"),
            EditOptions {
                expected_rev: Some(1),
                message: "rev 2 edit".to_string(),
                check_secrets: true,
                ..Default::default()
            },
        )
        .expect("edit record");
        assert_eq!(edited.revision, 2);

        // Create noise in tmp/ and locks/ to ensure exclusion.
        let _ = fs::create_dir_all(store.root.join("tmp"));
        let _ = fs::write(store.root.join("tmp").join("scratch.txt"), b"ignore me");
        let _ = fs::create_dir_all(store.root.join("locks"));
        let _ = fs::write(store.root.join("locks").join("write.lock"), b"lock");

        let st_before = status(&store).expect("status before");
        assert!(st_before.in_git_repo);
        assert!(st_before.ref_sha.is_none());
        assert!(st_before.ledger_files >= 3);

        let snap1 = commit_snapshot(&store, "first snapshot").expect("first commit_snapshot");
        assert!(snap1.changed);
        assert_eq!(snap1.ref_name, LEDGER_REF);
        assert!(snap1.files_staged >= 3);

        // Working tree and user index must be 100% untouched.
        let git_status = Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&tmp.path)
            .output()
            .expect("git status");
        assert!(git_status.status.success());
        assert_eq!(
            String::from_utf8_lossy(&git_status.stdout).trim(),
            "",
            "git status must stay 100% empty"
        );

        // Verify tree contents on refs/yylo/ledger.
        let ls_tree = Command::new("git")
            .args(["ls-tree", "-r", "--name-only", LEDGER_REF])
            .current_dir(&tmp.path)
            .output()
            .expect("git ls-tree");
        assert!(ls_tree.status.success());
        let tree_listing = String::from_utf8_lossy(&ls_tree.stdout);
        assert!(
            tree_listing.contains("records/do/doc_sync_test.jsonl"),
            "expected record jsonl in tree, got:\n{tree_listing}"
        );
        assert!(
            tree_listing.contains("objects/sha256/"),
            "expected immutable blobs in tree, got:\n{tree_listing}"
        );
        assert!(!tree_listing.contains("index.sqlite"));
        assert!(!tree_listing.contains("tmp/"));
        assert!(!tree_listing.contains("locks/"));

        // Second commit with no changes must be idempotent no-op.
        let snap2 = commit_snapshot(&store, "noop snapshot").expect("second commit_snapshot");
        assert!(!snap2.changed);
        assert_eq!(snap2.commit_sha, snap1.commit_sha);
        assert_eq!(snap2.tree_sha, snap1.tree_sha);

        // Make another edit and commit a second snapshot.
        edit_record(
            &store,
            &created.id,
            Some(b"third revision content\n"),
            EditOptions {
                expected_rev: Some(2),
                message: "rev 3 edit".to_string(),
                check_secrets: true,
                ..Default::default()
            },
        )
        .expect("rev 3 edit");

        let snap3 = commit_snapshot(&store, "second snapshot").expect("third commit_snapshot");
        assert!(snap3.changed);
        assert_ne!(snap3.commit_sha, snap1.commit_sha);

        let st_after = status(&store).expect("status after");
        assert!(st_after.in_git_repo);
        assert_eq!(st_after.ref_sha.as_deref(), Some(snap3.commit_sha.as_str()));

        let entries = log(&store, 10).expect("git sync log");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].sha, snap3.commit_sha);
        assert_eq!(entries[0].subject, "second snapshot");
        assert_eq!(entries[1].sha, snap1.commit_sha);
        assert_eq!(entries[1].subject, "first snapshot");
    }

    #[test]
    fn push_and_fetch_remote_roundtrip_and_non_repo_status() {
        let non_repo = TempDirGuard::new("nonrepo");
        let non_repo_store =
            LedgerStore::open(&non_repo.path, Some(&non_repo.path)).expect("open non-repo store");
        let st = status(&non_repo_store).expect("status outside git repo");
        assert!(!st.in_git_repo);
        assert!(st.ref_sha.is_none());
        assert!(commit_snapshot(&non_repo_store, "fail").is_err());

        // Set up bare remote + two repos to test push_remote & fetch_remote.
        let bare = TempDirGuard::new("bare");
        let out = Command::new("git")
            .args(["init", "--bare", "-q"])
            .current_dir(&bare.path)
            .output()
            .expect("git init --bare");
        assert!(out.status.success());

        let repo_a = TempDirGuard::new("repo-a");
        init_git_repo(&repo_a.path);
        let out = Command::new("git")
            .args(["remote", "add", "origin"])
            .arg(&bare.path)
            .current_dir(&repo_a.path)
            .output()
            .expect("remote add a");
        assert!(out.status.success());

        let store_a_dir = TempDirGuard::new("store-a");
        let store_a =
            LedgerStore::open(&repo_a.path, Some(&store_a_dir.path)).expect("open store a");
        store_a
            .create_record(CreateRecordRequest {
                id: Some("task_remote01".to_string()),
                kind: RecordKind::Task,
                profile: "default".to_string(),
                title: "Remote Sync Task".to_string(),
                status: RecordStatus::Todo,
                tags: Vec::new(),
                blocked_by: Vec::new(),
                relations: Vec::new(),
                content: b"synced across remotes\n".to_vec(),
                media_type: "text/markdown".to_string(),
                provenance: BTreeMap::new(),
                message: "create".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect("create in store a");

        let snap = commit_snapshot(&store_a, "push test").expect("commit snapshot a");
        push_remote(&store_a, "origin").expect("push to bare remote");

        let repo_b = TempDirGuard::new("repo-b");
        init_git_repo(&repo_b.path);
        let out = Command::new("git")
            .args(["remote", "add", "origin"])
            .arg(&bare.path)
            .current_dir(&repo_b.path)
            .output()
            .expect("remote add b");
        assert!(out.status.success());

        let store_b_dir = TempDirGuard::new("store-b");
        let store_b =
            LedgerStore::open(&repo_b.path, Some(&store_b_dir.path)).expect("open store b");
        fetch_remote(&store_b, "origin").expect("fetch from bare remote");

        let st_b = status(&store_b).expect("status b");
        assert!(st_b.in_git_repo);
        assert_eq!(st_b.ref_sha.as_deref(), Some(snap.commit_sha.as_str()));
    }

    #[test]
    fn canonical_file_filter_rejects_unsafe_and_non_canonical_paths() {
        let tmp = TempDirGuard::new("canonical-filter");
        let root = &tmp.path;

        // Valid canonical files
        fs::create_dir_all(root.join("records").join("do")).unwrap();
        fs::write(root.join("records").join("do").join("doc_abc123.jsonl"), b"{}\n").unwrap();
        let valid_sha = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        fs::create_dir_all(root.join("objects").join("sha256").join("01")).unwrap();
        fs::write(root.join("objects").join("sha256").join("01").join(valid_sha), b"ok").unwrap();
        fs::write(root.join("wal.jsonl"), b"{}\n").unwrap();

        // Invalid / unsafe / excluded files
        fs::write(root.join("index.sqlite"), b"db").unwrap();
        fs::write(root.join("index.sqlite-wal"), b"db").unwrap();
        fs::create_dir_all(root.join("tmp")).unwrap();
        fs::write(root.join("tmp").join("scratch"), b"x").unwrap();
        fs::create_dir_all(root.join("locks")).unwrap();
        fs::write(root.join("locks").join("write.lock"), b"x").unwrap();
        // Wrong shard prefix for record
        fs::create_dir_all(root.join("records").join("zz")).unwrap();
        fs::write(root.join("records").join("zz").join("doc_wrong.jsonl"), b"{}\n").unwrap();
        // Unsafe characters in filename (quotes, tab) — NTFS forbids these at the OS level,
        // so test the filesystem filter on Unix and unit-test the validator on all platforms.
        assert!(has_unsafe_path_chars("doc_\"bad\".jsonl"));
        assert!(has_unsafe_path_chars("doc_\tbad.jsonl"));
        #[cfg(unix)]
        {
            fs::write(root.join("records").join("do").join("doc_\"bad\".jsonl"), b"{}\n").unwrap();
            fs::write(root.join("records").join("do").join("doc_\tbad.jsonl"), b"{}\n").unwrap();
        }
        // Non-hex / wrong-length / temp object
        fs::write(root.join("objects").join("sha256").join("01").join("not-a-sha"), b"x").unwrap();
        fs::write(root.join("objects").join("sha256").join("01").join(".tmp-123"), b"x").unwrap();
        fs::create_dir_all(root.join("objects").join("sha256").join("ZZ")).unwrap();
        fs::write(root.join("objects").join("sha256").join("ZZ").join(valid_sha), b"x").unwrap();

        let files = collect_canonical_files(root).expect("collect canonical files");
        assert_eq!(
            files,
            vec![
                format!("objects/sha256/01/{valid_sha}"),
                "records/do/doc_abc123.jsonl".to_string(),
                "wal.jsonl".to_string(),
            ]
        );
    }

    #[test]
    fn update_ref_create_only_cas_rejects_duplicate_initial_create() {
        let tmp = TempDirGuard::new("cas-create");
        init_git_repo(&tmp.path);
        let common_dir = tmp.path.join(".git");
        let temp_index = TempIndexGuard::new(&tmp.path).expect("temp index");
        let empty_tree = write_tree(&common_dir, &temp_index.path).expect("empty tree");
        let c1 = commit_tree(&common_dir, &empty_tree, None, "c1").expect("c1");
        let c2 = commit_tree(&common_dir, &empty_tree, None, "c2").expect("c2");

        update_ref(&common_dir, LEDGER_REF, &c1, None).expect("initial create should succeed");
        let dup_err = update_ref(&common_dir, LEDGER_REF, &c2, None)
            .expect_err("duplicate create with empty oldvalue must fail CAS");
        assert!(
            is_ref_cas_contention(&dup_err),
            "expected CAS contention error, got: {dup_err}"
        );
    }

    #[test]
    fn linked_worktree_git_sync_commits_status_and_log_via_common_dir() {
        let main_repo = TempDirGuard::new("wt-main");
        let wt_parent = TempDirGuard::new("wt-linked");
        let wt_dir = wt_parent.path.join("feat-wt");

        init_git_repo(&main_repo.path);
        fs::write(main_repo.path.join("README.md"), "main\n").unwrap();
        assert!(Command::new("git")
            .args(["add", "README.md"])
            .current_dir(&main_repo.path)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args([
                "-c",
                "user.name=Init",
                "-c",
                "user.email=init@local",
                "commit",
                "-q",
                "-m",
                "init",
            ])
            .current_dir(&main_repo.path)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["worktree", "add", "-q", "-b", "wt-branch"])
            .arg(&wt_dir)
            .current_dir(&main_repo.path)
            .status()
            .unwrap()
            .success());

        // Store opened from linked worktree resolves into main repo's common_dir.
        let _env_guard = crate::git::tests::ENV_LOCK.lock().unwrap();
        let prev_ledger_dir = std::env::var_os("YYLO_LEDGER_DIR");
        std::env::remove_var("YYLO_LEDGER_DIR");
        let store = LedgerStore::open(&wt_dir, None).expect("open store in linked worktree");
        if let Some(v) = prev_ledger_dir {
            std::env::set_var("YYLO_LEDGER_DIR", v);
        }
        drop(_env_guard);
        store
            .create_record(CreateRecordRequest {
                id: Some("task_wt01".to_string()),
                kind: RecordKind::Task,
                profile: "task".to_string(),
                title: "Worktree Task".to_string(),
                status: RecordStatus::Todo,
                tags: vec![],
                blocked_by: vec![],
                relations: vec![],
                content: b"worktree body\n".to_vec(),
                media_type: "text/plain".to_string(),
                provenance: BTreeMap::new(),
                message: "init".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect("create record");

        let snap = commit_snapshot(&store, "worktree snapshot").expect("commit_snapshot in worktree");
        assert!(snap.changed);
        let st = status(&store).expect("status in worktree");
        assert!(st.in_git_repo);
        assert_eq!(st.ref_sha.as_deref(), Some(snap.commit_sha.as_str()));
        let entries = log(&store, 5).expect("log in worktree");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].subject, "worktree snapshot");

        // Ref must exist in main repo's common git dir and working tree must stay clean.
        let main_ref = Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", LEDGER_REF])
            .current_dir(&main_repo.path)
            .output()
            .expect("check main repo ref");
        assert!(main_ref.status.success());
        assert_eq!(
            String::from_utf8_lossy(&main_ref.stdout).trim(),
            snap.commit_sha
        );
    }

    #[test]
    fn rejects_remote_option_and_helper_injection_and_handles_unborn_head_empty_store() {
        for bad_remote in [
            "",
            "   ",
            "--upload-pack=evil",
            "-o",
            "ext::sh -c evil",
            "fd::0",
            "https://example.com/repo.git",
            "origin extra",
            "origin\nevil",
            "origin\0evil",
            "foo..bar",
            "foo@{0}",
            "/leading",
            "trailing/",
            "origin.lock",
        ] {
            assert!(
                validate_remote_name(bad_remote).is_err(),
                "remote name {bad_remote:?} must be rejected"
            );
        }
        assert_eq!(validate_remote_name("origin").unwrap(), "origin");
        assert_eq!(validate_remote_name("team/backup-1").unwrap(), "team/backup-1");

        // Brand-new `git init` repo with 0 commits (unborn HEAD) and empty ledger store.
        let repo = TempDirGuard::new("unborn-empty");
        init_git_repo(&repo.path);
        let _env_guard = crate::git::tests::ENV_LOCK.lock().unwrap();
        let prev_ledger_dir = std::env::var_os("YYLO_LEDGER_DIR");
        std::env::remove_var("YYLO_LEDGER_DIR");
        let store = LedgerStore::open(&repo.path, None).expect("open store");
        if let Some(v) = prev_ledger_dir {
            std::env::set_var("YYLO_LEDGER_DIR", v);
        }
        drop(_env_guard);

        let st_before = status(&store).expect("status before first commit");
        assert!(st_before.in_git_repo);
        assert!(st_before.ref_sha.is_none());
        assert_eq!(st_before.ledger_files, 0);

        let snap = commit_snapshot(&store, "empty initial snapshot")
            .expect("commit_snapshot on unborn HEAD empty store");
        assert!(snap.changed);
        assert_eq!(snap.files_staged, 0);
        let st_after = status(&store).expect("status after commit");
        assert_eq!(st_after.ref_sha.as_deref(), Some(snap.commit_sha.as_str()));
    }

    #[test]
    fn auto_flush_is_enabled_by_default_and_respects_opt_out_values() {
        let _env_guard = crate::git::tests::ENV_LOCK.lock().unwrap();
        let prev = std::env::var_os("YYLO_LEDGER_GIT_AUTO");

        std::env::remove_var("YYLO_LEDGER_GIT_AUTO");
        assert!(auto_flush_enabled());

        for on_val in ["", "1", "true", "TRUE", "yes", "on"] {
            std::env::set_var("YYLO_LEDGER_GIT_AUTO", on_val);
            assert!(
                auto_flush_enabled(),
                "expected auto_flush_enabled()=true for {on_val:?}"
            );
        }

        for off_val in ["0", "false", "FALSE", "off", "OFF", "no", "  0  "] {
            std::env::set_var("YYLO_LEDGER_GIT_AUTO", off_val);
            assert!(
                !auto_flush_enabled(),
                "expected auto_flush_enabled()=false for {off_val:?}"
            );
        }

        match prev {
            Some(v) => std::env::set_var("YYLO_LEDGER_GIT_AUTO", v),
            None => std::env::remove_var("YYLO_LEDGER_GIT_AUTO"),
        }
    }

    fn full_tree_from_scratch(store: &LedgerStore) -> String {
        let common_dir = require_git_common_dir(&store.cwd).expect("git common dir");
        let rel_files = collect_canonical_files(&store.root).expect("collect canonical files");
        let temp_index = TempIndexGuard::new(&store.root).expect("temp index");
        if !rel_files.is_empty() {
            let oids = hash_objects_batched(&common_dir, &store.root, &rel_files)
                .expect("full hash_objects_batched");
            assert_eq!(oids.len(), rel_files.len());
            let entries: Vec<(String, String)> =
                rel_files.into_iter().zip(oids.into_iter()).collect();
            stage_entries_in_temp_index(&common_dir, &temp_index.path, &entries)
                .expect("stage full entries");
        }
        write_tree(&common_dir, &temp_index.path).expect("write full tree")
    }

    #[test]
    fn parse_ls_tree_blobs_accepts_sha1_and_sha256_blobs_only() {
        assert!(parse_ls_tree_blobs(b"").is_empty());

        let sha1 = "0123456789abcdef0123456789abcdef01234567";
        let sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let payload = format!(
            "100644 blob {sha1}\tobjects/sha256/ab/abcd\0\
             100644 blob {sha256}\tobjects/sha256/cd/cdef\0\
             040000 tree {sha1}\tobjects\0\
             160000 commit {sha1}\tsubmod\0\
             100644 blob NOTHEX0000000000000000000000000000000000\tbad/oid\0\
             100644 blob 1234\tshort/oid\0\
             100644 blob {sha1}\t\0\
             malformed_without_tab\0\
             100644 blob {sha1} extra\ttoo/many/tokens\0"
        );

        let parsed = parse_ls_tree_blobs(payload.as_bytes());
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed.get("objects/sha256/ab/abcd").map(String::as_str),
            Some(sha1)
        );
        assert_eq!(
            parsed.get("objects/sha256/cd/cdef").map(String::as_str),
            Some(sha256)
        );
    }

    #[test]
    fn incremental_snapshot_reuses_immutable_objects_and_matches_full_tree() {
        let repo = TempDirGuard::new("inc-repo");
        init_git_repo(&repo.path);
        let store_dir = TempDirGuard::new("inc-store");
        let store = LedgerStore::open(&repo.path, Some(&store_dir.path)).expect("open store");

        let rec1 = store
            .create_record(CreateRecordRequest {
                id: Some("doc_inc01".to_string()),
                kind: RecordKind::Doc,
                profile: "wiki".to_string(),
                title: "Incremental Doc 1".to_string(),
                status: RecordStatus::Todo,
                tags: vec!["inc".to_string()],
                blocked_by: Vec::new(),
                relations: Vec::new(),
                content: b"blob one immutable payload\n".to_vec(),
                media_type: "text/markdown".to_string(),
                provenance: BTreeMap::new(),
                message: "create doc 1".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect("create doc 1");

        let rec2 = store
            .create_record(CreateRecordRequest {
                id: Some("artifact_inc02".to_string()),
                kind: RecordKind::Artifact,
                profile: "report".to_string(),
                title: "Incremental Artifact 2".to_string(),
                status: RecordStatus::Done,
                tags: Vec::new(),
                blocked_by: Vec::new(),
                relations: Vec::new(),
                content: b"blob two immutable payload\n".to_vec(),
                media_type: "text/markdown".to_string(),
                provenance: BTreeMap::new(),
                message: "create artifact 2".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect("create artifact 2");

        edit_record(
            &store,
            &rec1.id,
            Some(b"blob three rev2 payload\n"),
            EditOptions {
                expected_rev: Some(1),
                message: "rev 2".to_string(),
                check_secrets: true,
                ..Default::default()
            },
        )
        .expect("edit doc 1");

        // Snapshot 1: no prior refs/yylo/ledger, so all files must be hashed.
        let (snap1, reused1, hashed1) =
            commit_snapshot_impl(&store, "snap 1").expect("snap 1");
        assert!(snap1.changed);
        assert_eq!(reused1, 0);
        assert_eq!(hashed1, snap1.files_staged);
        assert_eq!(snap1.tree_sha, full_tree_from_scratch(&store));

        let files1 = collect_canonical_files(&store.root).expect("collect files 1");
        let obj_count1 = files1
            .iter()
            .filter(|p| p.starts_with(IMMUTABLE_OBJECTS_PREFIX))
            .count();
        assert_eq!(obj_count1, 3);

        // Snapshot 2 (no changes): all 3 existing objects/sha256/* blobs are reused (0 re-hashed).
        let (snap2, reused2, hashed2) =
            commit_snapshot_impl(&store, "snap 2 noop").expect("snap 2");
        assert!(!snap2.changed);
        assert_eq!(snap2.tree_sha, snap1.tree_sha);
        assert_eq!(snap2.commit_sha, snap1.commit_sha);
        assert_eq!(reused2, 3);
        assert_eq!(hashed2, snap2.files_staged - 3);

        // Add 1 brand-new record + 1 edit -> 2 new immutable objects (total 5: 3 old + 2 new).
        store
            .create_record(CreateRecordRequest {
                id: Some("task_inc03".to_string()),
                kind: RecordKind::Task,
                profile: "task".to_string(),
                title: "Incremental Task 3".to_string(),
                status: RecordStatus::Todo,
                tags: Vec::new(),
                blocked_by: Vec::new(),
                relations: Vec::new(),
                content: b"blob four brand new task payload\n".to_vec(),
                media_type: "text/plain".to_string(),
                provenance: BTreeMap::new(),
                message: "create task 3".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect("create task 3");

        edit_record(
            &store,
            &rec2.id,
            Some(b"blob five updated artifact payload\n"),
            EditOptions {
                expected_rev: Some(1),
                message: "rev 2 artifact".to_string(),
                check_secrets: true,
                ..Default::default()
            },
        )
        .expect("edit artifact 2");

        // Snapshot 3: the 3 pre-existing objects/sha256/* blobs MUST be reused without re-hashing,
        // and the resulting tree SHA MUST be byte-for-byte identical to hashing everything from scratch.
        let (snap3, reused3, hashed3) =
            commit_snapshot_impl(&store, "snap 3 incremental").expect("snap 3");
        assert!(snap3.changed);
        assert_eq!(reused3, 3);
        assert_eq!(hashed3, snap3.files_staged - 3);
        assert_eq!(snap3.tree_sha, full_tree_from_scratch(&store));

        // Physically verify already-snapshotted object blobs are NOT even opened by git hash-object.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked_rel = files1
                .iter()
                .find(|p| p.starts_with(IMMUTABLE_OBJECTS_PREFIX))
                .expect("at least one existing object")
                .clone();
            let locked_path = store.root.join(&locked_rel);
            fs::set_permissions(&locked_path, fs::Permissions::from_mode(0o000))
                .expect("chmod 000 existing object");

            let res = commit_snapshot_impl(&store, "snap 3b chmod000");

            // Always restore permissions immediately so cleanup and subsequent steps succeed.
            fs::set_permissions(&locked_path, fs::Permissions::from_mode(0o644))
                .expect("restore chmod 644");

            let (snap3b, reused3b, hashed3b) =
                res.expect("reused immutable object must not be read by git hash-object");
            assert!(!snap3b.changed);
            assert_eq!(snap3b.tree_sha, snap3.tree_sha);
            assert_eq!(reused3b, 5);
            assert_eq!(hashed3b, snap3b.files_staged - 5);
        }

        // Remove 1 old object file and 1 record file from disk; Snapshot 4 must drop them cleanly
        // while still reusing the remaining 4 immutable objects and matching a full from-scratch tree.
        let deleted_obj_rel = files1
            .iter()
            .find(|p| p.starts_with(IMMUTABLE_OBJECTS_PREFIX))
            .expect("existing object to delete")
            .clone();
        let deleted_rec_rel = "records/ta/task_inc03.jsonl".to_string();
        fs::remove_file(store.root.join(&deleted_obj_rel)).expect("remove object file");
        fs::remove_file(store.root.join(&deleted_rec_rel)).expect("remove record file");

        let (snap4, reused4, hashed4) =
            commit_snapshot_impl(&store, "snap 4 after delete").expect("snap 4");
        assert!(snap4.changed);
        assert_eq!(reused4, 4);
        assert_eq!(hashed4, snap4.files_staged - 4);
        assert_eq!(snap4.tree_sha, full_tree_from_scratch(&store));

        let ls_tree = Command::new("git")
            .args(["ls-tree", "-r", "--name-only", LEDGER_REF])
            .current_dir(&repo.path)
            .output()
            .expect("git ls-tree after delete");
        assert!(ls_tree.status.success());
        let listing = String::from_utf8_lossy(&ls_tree.stdout);
        assert!(
            !listing.contains(&deleted_obj_rel),
            "deleted object must be removed from tree:\n{listing}"
        );
        assert!(
            !listing.contains(&deleted_rec_rel),
            "deleted record must be removed from tree:\n{listing}"
        );
    }

    #[test]
    fn incremental_snapshot_works_on_sha256_git_repo() {
        let repo = TempDirGuard::new("sha256-repo");
        let init_out = Command::new("git")
            .args(["init", "-q", "--object-format=sha256"])
            .current_dir(&repo.path)
            .output()
            .expect("git init sha256");
        if !init_out.status.success() {
            // Older Git without SHA-256 object-format support: skip gracefully.
            return;
        }

        let store_dir = TempDirGuard::new("sha256-store");
        let store = LedgerStore::open(&repo.path, Some(&store_dir.path)).expect("open store");

        let created = store
            .create_record(CreateRecordRequest {
                id: Some("doc_sha256".to_string()),
                kind: RecordKind::Doc,
                profile: "wiki".to_string(),
                title: "SHA-256 Repo Doc".to_string(),
                status: RecordStatus::Todo,
                tags: Vec::new(),
                blocked_by: Vec::new(),
                relations: Vec::new(),
                content: b"sha256 repo initial content\n".to_vec(),
                media_type: "text/markdown".to_string(),
                provenance: BTreeMap::new(),
                message: "init".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect("create record");

        let (snap1, reused1, _) = commit_snapshot_impl(&store, "sha256 snap 1").expect("snap 1");
        assert!(snap1.changed);
        assert_eq!(snap1.tree_sha.len(), 64);
        assert_eq!(reused1, 0);
        assert_eq!(snap1.tree_sha, full_tree_from_scratch(&store));

        edit_record(
            &store,
            &created.id,
            Some(b"sha256 repo rev2 content\n"),
            EditOptions {
                expected_rev: Some(1),
                message: "rev 2".to_string(),
                check_secrets: true,
                ..Default::default()
            },
        )
        .expect("edit record");

        let (snap2, reused2, hashed2) =
            commit_snapshot_impl(&store, "sha256 snap 2").expect("snap 2");
        assert!(snap2.changed);
        assert_eq!(snap2.tree_sha.len(), 64);
        assert_eq!(reused2, 1);
        assert_eq!(hashed2, snap2.files_staged - 1);
        assert_eq!(snap2.tree_sha, full_tree_from_scratch(&store));
    }
}
