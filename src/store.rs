//! Unified content-addressed canonical store for YYLO Ledger v1.
//!
//! Layout under `<root>`:
//! - `objects/sha256/<aa>/<sha256>` — immutable content-addressed blobs
//! - `records/<aa>/<id>.jsonl`      — append-only per-record revision history
//! - `wal.jsonl`                    — append-only global write-ahead log for incremental indexing
//! - `index.sqlite`                 — disposable derived SQLite + FTS5 trigram index
//! - `tmp/`                         — scratch space for atomic staging

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
const LOCK_EX: i32 = 2;
#[cfg(unix)]
const LOCK_UN: i32 = 8;

#[cfg(unix)]
extern "C" {
    fn flock(fd: i32, operation: i32) -> i32;
}

/// RAII guard for the store's advisory exclusive write lock (`<root>/locks/write.lock`).
/// Releases the OS `flock` lock automatically on `Drop`.
pub struct WriteLockGuard {
    _file: File,
}

/// Alias for `WriteLockGuard`.
pub type WriteLock = WriteLockGuard;

impl Drop for WriteLockGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            // SAFETY: `self._file` owns a live file descriptor; `LOCK_UN` unlocks it.
            unsafe {
                flock(self._file.as_raw_fd(), LOCK_UN);
            }
        }
    }
}

use crate::git;
use crate::index::LedgerIndex;
use crate::json::{revision_from_json, revision_to_json};
use crate::secrets;
use crate::sha256;
use crate::types::{
    make_slug, validate_media_type, validate_record_id, RecordKind, RecordRevision, RecordStatus,
    Relation,
};

const MAX_BODY_PREVIEW_BYTES: usize = 256 * 1024;
const BASE62_ALPHABET: &[u8; 62] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct CreateRecordRequest {
    pub id: Option<String>,
    pub kind: RecordKind,
    pub profile: String,
    pub title: String,
    pub status: RecordStatus,
    pub tags: Vec<String>,
    pub blocked_by: Vec<String>,
    pub relations: Vec<Relation>,
    pub content: Vec<u8>,
    pub media_type: String,
    pub provenance: BTreeMap<String, String>,
    pub message: String,
    pub commit_hash: Option<String>,
    pub check_secrets: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DoctorReport {
    pub records_checked: usize,
    pub revisions_checked: usize,
    pub objects_verified: usize,
    pub wal_bytes: u64,
    pub index_wal_offset: u64,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct LedgerStore {
    pub root: PathBuf,
    pub cwd: PathBuf,
}

impl LedgerStore {
    /// Resolve and open a `LedgerStore` using `git::resolve_ledger_dir(cwd, explicit_dir)`
    /// (explicit path -> `YYLO_LEDGER_DIR` -> `<git_common_dir>/yylo-ledger` -> `<cwd>/.yylo/ledger`).
    pub fn open(cwd: &Path, explicit_dir: Option<&Path>) -> Result<Self, String> {
        if let Some(dir) = explicit_dir {
            if dir.as_os_str().is_empty() {
                return Err("ledger directory path cannot be empty".to_string());
            }
        }
        let cwd_buf = cwd.to_path_buf();
        let resolved = git::resolve_ledger_dir(&cwd_buf, explicit_dir);
        let root = if resolved.is_absolute() {
            resolved
        } else {
            cwd_buf.join(resolved)
        };

        Ok(Self {
            root,
            cwd: cwd_buf,
        })
    }

    /// Create the canonical directory layout (`root`, `objects/sha256`, `records`, `tmp`, `locks`).
    pub fn ensure_layout(&self) -> Result<(), String> {
        let dirs = [
            self.root.clone(),
            self.root.join("objects").join("sha256"),
            self.root.join("records"),
            self.root.join("tmp"),
            self.root.join("locks"),
        ];
        for dir in &dirs {
            fs::create_dir_all(dir)
                .map_err(|e| format!("failed to create directory '{}': {e}", dir.display()))?;
        }
        Ok(())
    }

    /// Acquire an exclusive advisory write lock on `<root>/locks/write.lock` via `flock(LOCK_EX)`.
    /// Creates `<root>/locks/` as needed and retries automatically on `EINTR`.
    pub fn acquire_write_lock(&self) -> Result<WriteLockGuard, String> {
        let locks_dir = self.root.join("locks");
        fs::create_dir_all(&locks_dir).map_err(|e| {
            format!(
                "failed to create locks directory '{}': {e}",
                locks_dir.display()
            )
        })?;
        let lock_path = locks_dir.join("write.lock");
        let file = open_private_options()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|e| format!("failed to open write lock '{}': {e}", lock_path.display()))?;

        #[cfg(unix)]
        loop {
            // SAFETY: `file` is a valid open file descriptor; `LOCK_EX` blocks until acquired.
            let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX) };
            if rc == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!(
                "failed to acquire write lock '{}': {err}",
                lock_path.display()
            ));
        }
        #[cfg(not(unix))]
        file.lock().map_err(|err| {
            format!(
                "failed to acquire write lock '{}': {err}",
                lock_path.display()
            )
        })?;

        Ok(WriteLockGuard { _file: file })
    }

    /// Current UTC timestamp formatted as RFC3339 with millisecond precision
    /// (e.g. `2026-12-25T23:30:01.123Z`).
    pub fn now_iso8601() -> String {
        let dur = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        format_unix_millis_iso8601(dur.as_secs(), dur.subsec_millis())
    }

    /// Generate a unique `<prefix><6 base62 chars>` identifier using `/dev/urandom`
    /// with a time + pid + atomic-counter fallback, avoiding case-insensitive collisions.
    pub fn generate_id(&self, kind: RecordKind) -> String {
        let prefix = kind.id_prefix();
        for _ in 0..16 {
            let suffix = random_base62_6();
            let candidate = format!("{prefix}{suffix}");
            if let Ok(path) = self.record_path(&candidate) {
                let case_hit = self
                    .find_case_collision_in_shard(&candidate)
                    .ok()
                    .flatten()
                    .is_some();
                if !path.exists() && !case_hit {
                    return candidate;
                }
            } else {
                return candidate;
            }
        }
        format!("{prefix}{}", random_base62_6())
    }

    /// Check `records/<shard>/` for any existing record whose ID matches `id`
    /// case-insensitively (protects both case-insensitive macOS APFS and case-sensitive
    /// Linux stores that may sync to macOS via `git-sync`).
    pub fn find_case_collision_in_shard(&self, id: &str) -> Result<Option<String>, String> {
        validate_record_id(id)?;
        let shard = id[..2].to_ascii_lowercase();
        let shard_dir = self.root.join("records").join(shard);
        if !shard_dir.is_dir() {
            return Ok(None);
        }
        let entries = fs::read_dir(&shard_dir).map_err(|e| {
            format!(
                "failed to scan record shard '{}': {e}",
                shard_dir.display()
            )
        })?;
        for entry in entries.flatten() {
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            let Some(stem) = name.strip_suffix(".jsonl") else {
                continue;
            };
            if stem.eq_ignore_ascii_case(id) {
                return Ok(Some(stem.to_string()));
            }
        }
        Ok(None)
    }

    /// Scan `records/<shard>/*.jsonl` once into a map of
    /// `id.to_ascii_lowercase() -> canonical_id` for O(1) duplicate and
    /// case-insensitive collision checks during bulk import.
    pub(crate) fn scan_existing_record_ids(&self) -> Result<HashMap<String, String>, String> {
        let mut map = HashMap::new();
        let records_dir = self.root.join("records");
        if !records_dir.is_dir() {
            return Ok(map);
        }
        let shard_entries = fs::read_dir(&records_dir).map_err(|e| {
            format!(
                "failed to scan records directory '{}': {e}",
                records_dir.display()
            )
        })?;
        for shard_entry in shard_entries.flatten() {
            let shard_path = shard_entry.path();
            if !shard_path.is_dir() {
                continue;
            }
            let entries = fs::read_dir(&shard_path).map_err(|e| {
                format!(
                    "failed to scan record shard '{}': {e}",
                    shard_path.display()
                )
            })?;
            for entry in entries.flatten() {
                let name_os = entry.file_name();
                let Some(name) = name_os.to_str() else {
                    continue;
                };
                let Some(stem) = name.strip_suffix(".jsonl") else {
                    continue;
                };
                if !stem.is_empty() {
                    map.insert(stem.to_ascii_lowercase(), stem.to_string());
                }
            }
        }
        Ok(map)
    }

    /// Validate a 64-hex-char SHA-256 digest and return `objects/sha256/<aa>/<sha256>`.
    pub fn object_path(&self, sha256_hex: &str) -> Result<PathBuf, String> {
        if sha256_hex.len() != 64 || !sha256_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("invalid sha256 digest: '{sha256_hex}'"));
        }
        let lower = sha256_hex.to_ascii_lowercase();
        let shard = &lower[..2];
        Ok(self
            .root
            .join("objects")
            .join("sha256")
            .join(shard)
            .join(&lower))
    }

    /// Validate `id` and return `records/<aa>/<id>.jsonl` where `<aa>` is the first 2 lowercase chars.
    pub fn record_path(&self, id: &str) -> Result<PathBuf, String> {
        validate_record_id(id)?;
        let shard = id[..2].to_ascii_lowercase();
        Ok(self
            .root
            .join("records")
            .join(shard)
            .join(format!("{id}.jsonl")))
    }

    /// Path to the global append-only write-ahead log (`wal.jsonl`).
    pub fn wal_path(&self) -> PathBuf {
        self.root.join("wal.jsonl")
    }

    /// Path to the derived SQLite index (`index.sqlite`).
    pub fn index_path(&self) -> PathBuf {
        self.root.join("index.sqlite")
    }

    /// Content-address and atomically persist `content` into `objects/sha256/<aa>/<sha256>`.
    /// Verifies existing blobs by SHA-256 (not just length) and atomically heals any
    /// corrupted existing blob on disk.
    pub fn put_object(&self, content: &[u8], check_secrets: bool) -> Result<(String, u64), String> {
        self.put_object_inner(content, check_secrets, true)
    }

    /// Bulk-import variant of `put_object`: preserves identical secret scanning, SHA-256
    /// verification, corruption healing, `0o600` permissions, and atomic temp+link/rename,
    /// while skipping per-blob `sync_data()` (durability is finalized once by `BulkImportWriter::finish`).
    pub(crate) fn put_object_bulk(
        &self,
        content: &[u8],
        check_secrets: bool,
    ) -> Result<(String, u64), String> {
        self.put_object_inner(content, check_secrets, false)
    }

    fn put_object_inner(
        &self,
        content: &[u8],
        check_secrets: bool,
        sync_data: bool,
    ) -> Result<(String, u64), String> {
        if check_secrets {
            secrets::scan_for_secrets(content)?;
        }
        let digest = sha256::sha256_hex(content);
        let size = content.len() as u64;
        let path = self.object_path(&digest)?;

        let mut heal_existing = false;
        if let Ok(meta) = fs::metadata(&path) {
            if meta.is_file() {
                if verify_file_sha256(&path, &digest, Some(size)).is_ok() {
                    return Ok((digest, size));
                }
                // Existing object on disk is corrupt (wrong length or same-length bit-rot):
                // overwrite atomically with the verified content to heal the store.
                heal_existing = true;
            }
        }

        let parent = path
            .parent()
            .ok_or_else(|| format!("object path '{}' has no parent", path.display()))?;
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "failed to create object shard directory '{}': {e}",
                parent.display()
            )
        })?;

        let pid = std::process::id();
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let tmp_path = parent.join(format!(".tmp-{digest}-{pid}-{seq}-{nanos}"));

        let write_res = (|| -> Result<(), String> {
            let mut file = open_private_options()
                .write(true)
                .create_new(true)
                .open(&tmp_path)
                .map_err(|e| {
                    format!(
                        "failed to create temp object '{}': {e}",
                        tmp_path.display()
                    )
                })?;
            file.write_all(content)
                .map_err(|e| format!("failed to write temp object '{}': {e}", tmp_path.display()))?;
            file.flush()
                .map_err(|e| format!("failed to flush temp object '{}': {e}", tmp_path.display()))?;
            if sync_data {
                file.sync_data()
                    .map_err(|e| format!("failed to sync temp object '{}': {e}", tmp_path.display()))?;
            }
            Ok(())
        })();

        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        if heal_existing || !sync_data {
            if let Err(rename_err) = fs::rename(&tmp_path, &path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!(
                    "failed to move temp object into '{}': {rename_err}",
                    path.display()
                ));
            }
            return Ok((digest, size));
        }

        // Prefer hard_link (write-once semantics: never overwrites an existing verified blob).
        match fs::hard_link(&tmp_path, &path) {
            Ok(()) => {
                let _ = fs::remove_file(&tmp_path);
                Ok((digest, size))
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // Verify the existing blob is genuinely intact; if corrupt, heal atomically.
                if verify_file_sha256(&path, &digest, Some(size)).is_ok() {
                    let _ = fs::remove_file(&tmp_path);
                    Ok((digest, size))
                } else if let Err(rename_err) = fs::rename(&tmp_path, &path) {
                    let _ = fs::remove_file(&tmp_path);
                    Err(format!(
                        "failed to heal corrupt object '{}': {rename_err}",
                        path.display()
                    ))
                } else {
                    Ok((digest, size))
                }
            }
            Err(_) => {
                // Fallback to atomic rename on filesystems without hard links.
                if let Err(rename_err) = fs::rename(&tmp_path, &path) {
                    let _ = fs::remove_file(&tmp_path);
                    return Err(format!(
                        "failed to move temp object into '{}': {rename_err}",
                        path.display()
                    ));
                }
                Ok((digest, size))
            }
        }
    }

    /// Read raw bytes for an immutable object by SHA-256 digest.
    pub fn read_object(&self, sha256_hex: &str) -> Result<Vec<u8>, String> {
        let path = self.object_path(sha256_hex)?;
        fs::read(&path)
            .map_err(|e| format!("failed to read object '{}': {e}", path.display()))
    }

    /// Read raw bytes and verify both byte length and SHA-256 digest match expectations.
    pub fn verify_object(&self, sha256_hex: &str, expected_size: u64) -> Result<Vec<u8>, String> {
        let expected_lower = sha256_hex.to_ascii_lowercase();
        let bytes = self.read_object(&expected_lower)?;
        if bytes.len() as u64 != expected_size {
            return Err(format!(
                "object '{expected_lower}' size mismatch: expected {expected_size} bytes, got {}",
                bytes.len()
            ));
        }
        let actual = sha256::sha256_hex(&bytes);
        if actual != expected_lower {
            return Err(format!(
                "object '{expected_lower}' sha256 mismatch: computed '{actual}'"
            ));
        }
        Ok(bytes)
    }

    /// Verify an object's byte length and SHA-256 digest in O(1) memory (64 KiB chunks).
    pub fn verify_object_streaming(
        &self,
        sha256_hex: &str,
        expected_size: Option<u64>,
    ) -> Result<u64, String> {
        let expected_lower = sha256_hex.to_ascii_lowercase();
        let path = self.object_path(&expected_lower)?;
        verify_file_sha256(&path, &expected_lower, expected_size)
    }

    /// Bounded read of up to `MAX_BODY_PREVIEW_BYTES` of UTF-8 text preview from an object blob.
    /// Short-circuits immediately without opening the file for non-text media types, and never
    /// allocates more than ~256 KiB even for multi-gigabyte text objects.
    pub fn read_body_text_preview(
        &self,
        sha256_hex: &str,
        media_type: &str,
    ) -> Result<String, String> {
        if !is_text_media_type(media_type) {
            return Ok(String::new());
        }
        let path = self.object_path(sha256_hex)?;
        let file = File::open(&path)
            .map_err(|e| format!("failed to open object '{}': {e}", path.display()))?;
        let mut buf = Vec::new();
        // Read up to MAX_BODY_PREVIEW_BYTES + 1 so body_text_preview knows if truncation occurred.
        file.take((MAX_BODY_PREVIEW_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| format!("failed to read object preview '{}': {e}", path.display()))?;
        Ok(Self::body_text_preview(&buf, media_type))
    }

    /// Create revision 1 of a new record under the store write lock using `create_new(true)`
    /// to prevent TOCTOU duplicate creation, store its content blob, append to WAL, and
    /// incrementally update the SQLite FTS5 index.
    pub fn create_record(&self, req: CreateRecordRequest) -> Result<RecordRevision, String> {
        self.ensure_layout()?;
        let _lock = self.acquire_write_lock()?;

        let id = match req.id {
            Some(explicit_id) => {
                validate_record_id(&explicit_id)?;
                explicit_id
            }
            None => self.generate_id(req.kind),
        };

        if let Some(existing_id) = self.find_case_collision_in_shard(&id)? {
            if existing_id == id {
                return Err(format!("RECORD_EXISTS: record already exists: '{id}'"));
            }
            return Err(format!(
                "RECORD_EXISTS: record id '{id}' collides case-insensitively with existing record '{existing_id}'"
            ));
        }
        let rec_path = self.record_path(&id)?;
        if rec_path.exists() {
            return Err(format!("RECORD_EXISTS: record already exists: '{id}'"));
        }

        let media_type = if req.media_type.trim().is_empty() {
            "text/markdown".to_string()
        } else {
            validate_media_type(&req.media_type)?
        };
        let blocked_by = self.validate_blocked_by(&id, &req.blocked_by)?;

        let (content_sha256, content_size) = self.put_object(&req.content, req.check_secrets)?;
        let git_prov = git::read_git_provenance(&self.cwd);

        let title = if req.title.trim().is_empty() {
            id.clone()
        } else {
            req.title.trim().to_string()
        };
        let profile = if req.profile.trim().is_empty() {
            "default".to_string()
        } else {
            req.profile.trim().to_string()
        };
        let slug = make_slug(&id, &title);
        let now = Self::now_iso8601();

        let rev = RecordRevision {
            id,
            kind: req.kind,
            profile,
            title,
            slug,
            status: req.status,
            tags: req.tags,
            blocked_by,
            relations: req.relations,
            revision: 1,
            content_sha256,
            content_size,
            media_type,
            created_at: now.clone(),
            updated_at: now,
            git_head: git_prov.head_sha,
            git_ref: git_prov.head_ref,
            provenance: req.provenance,
            message: req.message,
            commit_hash: req.commit_hash,
            agent_response: None,
        };

        let body_text = Self::body_text_preview(&req.content, &rev.media_type);
        let (wal_before, wal_after, payload_len) =
            self.write_revision_wal_only(&rev, true)?;
        self.update_index_after_append(&rev, &body_text, wal_before, wal_after, payload_len)?;
        Ok(rev)
    }

    /// Append a revision while the caller already holds `WriteLockGuard`, updating
    /// `records/<aa>/<id>.jsonl`, `wal.jsonl`, and `index.sqlite`.
    pub fn append_revision_locked(
        &self,
        _guard: &WriteLockGuard,
        rev: &RecordRevision,
        body_text: &str,
    ) -> Result<(), String> {
        let (wal_before, wal_after, payload_len) =
            self.write_revision_wal_only(rev, false)?;
        self.update_index_after_append(rev, body_text, wal_before, wal_after, payload_len)
    }

    /// Acquire the store write lock and append a revision JSON line to `records/<aa>/<id>.jsonl`
    /// and `wal.jsonl`, then incrementally upsert into `LedgerIndex`.
    pub fn append_revision(&self, rev: &RecordRevision, body_text: &str) -> Result<(), String> {
        let guard = self.acquire_write_lock()?;
        self.append_revision_locked(&guard, rev, body_text)
    }

    fn update_index_after_append(
        &self,
        rev: &RecordRevision,
        body_text: &str,
        wal_before: u64,
        wal_after: u64,
        payload_len: usize,
    ) -> Result<(), String> {
        let index = LedgerIndex::open(self)?;
        if wal_after == wal_before.saturating_add(payload_len as u64) {
            index.upsert_revision_checked(self, rev, body_text, wal_before, wal_after)?;
        } else {
            index.sync_from_wal(self)?;
        }
        Ok(())
    }

    /// Create a high-throughput bulk writer gated by an already-acquired `WriteLockGuard`.
    /// Intended strictly for `import_legacy_juno_task`.
    pub(crate) fn bulk_import_writer<'a>(
        &'a self,
        guard: &'a WriteLockGuard,
    ) -> BulkImportWriter<'a> {
        BulkImportWriter {
            store: self,
            _guard: guard,
            created_shards: HashSet::new(),
            wal_buf: Vec::new(),
        }
    }

    fn write_revision_wal_only(
        &self,
        rev: &RecordRevision,
        create_new_record: bool,
    ) -> Result<(u64, u64, usize), String> {
        validate_record_id(&rev.id)?;
        let line = revision_to_json(rev);
        if line.contains('\n') || line.contains('\r') {
            return Err("serialized revision JSON unexpectedly contained a newline".to_string());
        }
        let mut payload = String::with_capacity(line.len() + 1);
        payload.push_str(&line);
        payload.push('\n');
        let payload_len = payload.len();

        let rec_path = self.record_path(&rev.id)?;
        if let Some(parent) = rec_path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create record shard directory '{}': {e}",
                    parent.display()
                )
            })?;
        }
        {
            let mut rec_file = if create_new_record {
                open_private_options()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(&rec_path)
                    .map_err(|e| {
                        if e.kind() == std::io::ErrorKind::AlreadyExists {
                            format!("RECORD_EXISTS: record already exists: '{}'", rev.id)
                        } else {
                            format!("failed to create record file '{}': {e}", rec_path.display())
                        }
                    })?
            } else {
                open_private_options()
                    .create(true)
                    .read(true)
                    .write(true)
                    .open(&rec_path)
                    .map_err(|e| {
                        format!("failed to open record file '{}': {e}", rec_path.display())
                    })?
            };
            if !create_new_record {
                let good_len = truncate_incomplete_jsonl_tail(&mut rec_file, &rec_path)?;
                if good_len > 0 {
                    // Verify existing record file belongs to the exact same ID (protects macOS
                    // APFS against case-collision appends) and that revision is strictly monotonic.
                    if let Some(last_existing) = read_last_complete_revision(&mut rec_file, &rec_path)? {
                        if last_existing.id != rev.id {
                            return Err(format!(
                                "RECORD_EXISTS: refusing to append record '{}' into case-colliding file owned by '{}'",
                                rev.id, last_existing.id
                            ));
                        }
                        if rev.revision <= last_existing.revision {
                            return Err(format!(
                                "REVISION_CONFLICT: non-monotonic revision {} after {} for record '{}'",
                                rev.revision, last_existing.revision, rev.id
                            ));
                        }
                    }
                }
            }
            rec_file
                .seek(SeekFrom::End(0))
                .map_err(|e| format!("failed to seek record '{}': {e}", rec_path.display()))?;
            rec_file
                .write_all(payload.as_bytes())
                .map_err(|e| format!("failed to write record '{}': {e}", rec_path.display()))?;
            rec_file
                .flush()
                .map_err(|e| format!("failed to flush record '{}': {e}", rec_path.display()))?;
            rec_file
                .sync_data()
                .map_err(|e| format!("failed to sync record '{}': {e}", rec_path.display()))?;
        }

        let wal_path = self.wal_path();
        if let Some(parent) = wal_path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create ledger root directory '{}': {e}",
                    parent.display()
                )
            })?;
        }
        let mut wal_file = open_private_options()
            .create(true)
            .read(true)
            .write(true)
            .open(&wal_path)
            .map_err(|e| format!("failed to open WAL '{}': {e}", wal_path.display()))?;
        let wal_before = truncate_incomplete_jsonl_tail(&mut wal_file, &wal_path)?;
        wal_file
            .seek(SeekFrom::End(0))
            .map_err(|e| format!("failed to seek WAL '{}': {e}", wal_path.display()))?;
        wal_file
            .write_all(payload.as_bytes())
            .map_err(|e| format!("failed to append WAL '{}': {e}", wal_path.display()))?;
        wal_file
            .flush()
            .map_err(|e| format!("failed to flush WAL '{}': {e}", wal_path.display()))?;
        wal_file
            .sync_data()
            .map_err(|e| format!("failed to sync WAL '{}': {e}", wal_path.display()))?;
        let wal_after = wal_file
            .metadata()
            .map(|m| m.len())
            .unwrap_or(wal_before.saturating_add(payload_len as u64));

        Ok((wal_before, wal_after, payload_len))
    }

    /// Validate, trim, and deduplicate `blocked_by` IDs for `record_id`, rejecting
    /// direct self-blocking and transitive dependency cycles (bounded by a visited set
    /// so even pre-existing corrupt cyclic data cannot cause infinite traversal).
    pub fn validate_blocked_by(
        &self,
        record_id: &str,
        blocked_by: &[String],
    ) -> Result<Vec<String>, String> {
        let mut cleaned = Vec::with_capacity(blocked_by.len());
        let mut seen = HashSet::new();
        for raw in blocked_by {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            validate_record_id(trimmed)?;
            if trimmed == record_id {
                return Err(format!(
                    "DEPENDENCY_CYCLE: record '{record_id}' cannot be blocked by itself"
                ));
            }
            if seen.insert(trimmed.to_string()) {
                cleaned.push(trimmed.to_string());
            }
        }

        // Check whether any proposed blocker transitively depends on `record_id`.
        for root_blocker in &cleaned {
            let mut stack = vec![root_blocker.clone()];
            let mut visited: HashSet<String> = HashSet::new();
            while let Some(cur) = stack.pop() {
                if cur == record_id {
                    return Err(format!(
                        "DEPENDENCY_CYCLE: adding blocker '{root_blocker}' to '{record_id}' creates a circular dependency"
                    ));
                }
                if !visited.insert(cur.clone()) {
                    continue;
                }
                if let Ok(rec) = self.get_record(&cur, None) {
                    for upstream in rec.blocked_by {
                        if upstream == record_id {
                            return Err(format!(
                                "DEPENDENCY_CYCLE: adding blocker '{root_blocker}' to '{record_id}' creates a circular dependency"
                            ));
                        }
                        if !visited.contains(&upstream) {
                            stack.push(upstream);
                        }
                    }
                }
            }
        }

        Ok(cleaned)
    }

    /// O(1) direct file read of `records/<aa>/<id>.jsonl`.
    /// Returns the latest revision when `rev` is `None`, or the matching revision when `Some(r)`.
    pub fn get_record(&self, id: &str, rev: Option<u64>) -> Result<RecordRevision, String> {
        if rev == Some(0) {
            return Err("revision must be >= 1".to_string());
        }
        let path = self.record_path(id)?;
        let content = fs::read_to_string(&path).map_err(|e| {
            format!(
                "RECORD_NOT_FOUND: record '{id}' not found ({}): {e} (hint: run 'yylo-ledger search <query>' or 'yylo-ledger list --limit 20')",
                path.display()
            )
        })?;

        match rev {
            None => {
                let last_line = content
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty())
                    .ok_or_else(|| format!("record file for '{id}' has no revisions"))?;
                let parsed = revision_from_json(last_line)
                    .map_err(|e| format!("corrupt revision in '{}': {e}", path.display()))?;
                if parsed.id != id {
                    return Err(format!(
                        "RECORD_NOT_FOUND: record '{id}' not found (hint: run 'yylo-ledger search <query>' or 'yylo-ledger list --limit 20')"
                    ));
                }
                Ok(parsed)
            }
            Some(target_rev) => {
                let mut saw_any = false;
                for line in content.lines() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let parsed = revision_from_json(line)
                        .map_err(|e| format!("corrupt revision in '{}': {e}", path.display()))?;
                    if !saw_any {
                        saw_any = true;
                        if parsed.id != id {
                            return Err(format!(
                                "RECORD_NOT_FOUND: record '{id}' not found (hint: run 'yylo-ledger search <query>' or 'yylo-ledger list --limit 20')"
                            ));
                        }
                    }
                    if parsed.revision == target_rev {
                        return Ok(parsed);
                    }
                }
                Err(format!(
                    "RECORD_NOT_FOUND: revision {target_rev} not found for record '{id}' (hint: run 'yylo-ledger history {id}' to list available revisions)"
                ))
            }
        }
    }

    /// Read all revisions of `id` in append order.
    pub fn get_history(&self, id: &str) -> Result<Vec<RecordRevision>, String> {
        let path = self.record_path(id)?;
        let content = fs::read_to_string(&path).map_err(|e| {
            format!(
                "RECORD_NOT_FOUND: record '{id}' not found ({}): {e} (hint: run 'yylo-ledger search <query>' or 'yylo-ledger list --limit 20')",
                path.display()
            )
        })?;
        let mut history = Vec::new();
        for (idx, line) in content.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let parsed = revision_from_json(line).map_err(|e| {
                format!(
                    "corrupt revision on line {} of '{}': {e}",
                    idx + 1,
                    path.display()
                )
            })?;
            if history.is_empty() && parsed.id != id {
                return Err(format!(
                    "RECORD_NOT_FOUND: record '{id}' not found (hint: run 'yylo-ledger search <query>' or 'yylo-ledger list --limit 20')"
                ));
            }
            history.push(parsed);
        }
        if history.is_empty() {
            return Err(format!("record file for '{id}' has no revisions"));
        }
        Ok(history)
    }

    /// Resolve a record ID or canonical slug to its record ID.
    /// Fast-path O(1) direct check when `id_or_slug` matches an existing record ID exactly
    /// (safe on case-insensitive filesystems such as macOS APFS).
    pub fn resolve_identity(&self, id_or_slug: &str) -> Result<String, String> {
        let trimmed = id_or_slug.trim();
        if trimmed.is_empty() {
            return Err("record identifier cannot be empty".to_string());
        }
        if validate_record_id(trimmed).is_ok() && self.get_record(trimmed, None).is_ok() {
            return Ok(trimmed.to_string());
        }

        let index = LedgerIndex::open(self)?;
        if let Some(found) = index.find_id_by_slug(self, trimmed)? {
            return Ok(found);
        }

        Err(format!(
            "RECORD_NOT_FOUND: record not found for id or slug '{trimmed}' (hint: run 'yylo-ledger search <query>' or 'yylo-ledger list --limit 20')"
        ))
    }

    /// Return true when `media_type` represents UTF-8 textual content suitable for FTS indexing.
    pub fn is_text_media_type(media_type: &str) -> bool {
        is_text_media_type(media_type)
    }

    /// Extract up to 256 KiB of UTF-8 text preview for FTS indexing.
    /// Returns an empty string for binary media types or non-UTF-8 content.
    pub fn body_text_preview(content: &[u8], media_type: &str) -> String {
        if content.is_empty() || !is_text_media_type(media_type) {
            return String::new();
        }
        let truncated = content.len() > MAX_BODY_PREVIEW_BYTES;
        let slice = &content[..content.len().min(MAX_BODY_PREVIEW_BYTES)];
        if slice.contains(&0) {
            return String::new();
        }
        match std::str::from_utf8(slice) {
            Ok(s) => s.to_string(),
            Err(err) => {
                // If we cut in the middle of a multi-byte UTF-8 sequence at the 256 KiB cap,
                // keep the valid UTF-8 prefix.
                if truncated && err.error_len().is_none() {
                    match std::str::from_utf8(&slice[..err.valid_up_to()]) {
                        Ok(s) => s.to_string(),
                        Err(_) => String::new(),
                    }
                } else {
                    String::new()
                }
            }
        }
    }

    /// Verify every record JSONL file, every referenced SHA-256 object, and WAL vs index offset.
    pub fn doctor(&self) -> Result<DoctorReport, String> {
        let mut report = DoctorReport::default();
        let records_dir = self.root.join("records");

        let mut verified_objects: HashSet<String> = HashSet::new();

        if records_dir.is_dir() {
            let mut shard_dirs = Vec::new();
            match fs::read_dir(&records_dir) {
                Ok(entries) => {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.is_dir() {
                            shard_dirs.push(path);
                        }
                    }
                }
                Err(e) => {
                    report.errors.push(format!(
                        "failed to read records directory '{}': {e}",
                        records_dir.display()
                    ));
                }
            }
            shard_dirs.sort();

            for shard_dir in shard_dirs {
                let mut record_files = Vec::new();
                match fs::read_dir(&shard_dir) {
                    Ok(entries) => {
                        for entry in entries.flatten() {
                            let path = entry.path();
                            if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                                record_files.push(path);
                            }
                        }
                    }
                    Err(e) => {
                        report.errors.push(format!(
                            "failed to read shard directory '{}': {e}",
                            shard_dir.display()
                        ));
                        continue;
                    }
                }
                record_files.sort();

                for rec_file in record_files {
                    report.records_checked += 1;
                    let expected_id = rec_file
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string();

                    let raw_rec = match fs::read(&rec_file) {
                        Ok(b) => b,
                        Err(e) => {
                            report.errors.push(format!(
                                "failed to read '{}': {e}",
                                rec_file.display()
                            ));
                            continue;
                        }
                    };
                    if !raw_rec.is_empty() && !raw_rec.ends_with(b"\n") {
                        report.errors.push(format!(
                            "{}: trailing line is missing newline terminator (possible crash-truncated record tail)",
                            rec_file.display()
                        ));
                    }
                    let content = match std::str::from_utf8(&raw_rec) {
                        Ok(c) => c,
                        Err(e) => {
                            report.errors.push(format!(
                                "{}: record file contains invalid UTF-8: {e}",
                                rec_file.display()
                            ));
                            continue;
                        }
                    };

                    let mut last_rev = 0u64;
                    let mut line_count = 0usize;
                    for (idx, line) in content.lines().enumerate() {
                        if line.trim().is_empty() {
                            continue;
                        }
                        line_count += 1;
                        match revision_from_json(line) {
                            Ok(rev) => {
                                report.revisions_checked += 1;
                                if rev.id != expected_id {
                                    report.errors.push(format!(
                                        "{}:{}: record id '{}' does not match filename '{}'",
                                        rec_file.display(),
                                        idx + 1,
                                        rev.id,
                                        expected_id
                                    ));
                                }
                                if rev.revision <= last_rev {
                                    report.errors.push(format!(
                                        "{}:{}: non-monotonic revision {} after {}",
                                        rec_file.display(),
                                        idx + 1,
                                        rev.revision,
                                        last_rev
                                    ));
                                }
                                last_rev = rev.revision;

                                let sha_lower = rev.content_sha256.to_ascii_lowercase();
                                if verified_objects.contains(&sha_lower) {
                                    // Already hash-verified; still confirm recorded size matches disk.
                                    if let Ok(obj_path) = self.object_path(&sha_lower) {
                                        match fs::metadata(&obj_path) {
                                            Ok(meta) if meta.len() != rev.content_size => {
                                                report.errors.push(format!(
                                                    "{}:{}: object '{}' size mismatch (expected {}, disk {})",
                                                    rec_file.display(),
                                                    idx + 1,
                                                    sha_lower,
                                                    rev.content_size,
                                                    meta.len()
                                                ));
                                            }
                                            Ok(_) => {}
                                            Err(e) => {
                                                report.errors.push(format!(
                                                    "{}:{}: missing object '{}': {e}",
                                                    rec_file.display(),
                                                    idx + 1,
                                                    sha_lower
                                                ));
                                            }
                                        }
                                    }
                                } else {
                                    match self
                                        .verify_object_streaming(&sha_lower, Some(rev.content_size))
                                    {
                                        Ok(_) => {
                                            verified_objects.insert(sha_lower);
                                            report.objects_verified += 1;
                                        }
                                        Err(e) => {
                                            report.errors.push(format!(
                                                "{}:{}: {e}",
                                                rec_file.display(),
                                                idx + 1
                                            ));
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                report.errors.push(format!(
                                    "{}:{}: invalid revision JSON: {e}",
                                    rec_file.display(),
                                    idx + 1
                                ));
                            }
                        }
                    }

                    if line_count == 0 {
                        report.errors.push(format!(
                            "{}: record file contains no revisions",
                            rec_file.display()
                        ));
                    }
                }
            }
        }

        // Also hash-verify EVERY object file present on disk under `objects/sha256/`,
        // including unreferenced/orphan objects, so same-length corruption can never hide.
        let objects_root = self.root.join("objects").join("sha256");
        if objects_root.is_dir() {
            let mut obj_shards = Vec::new();
            if let Ok(entries) = fs::read_dir(&objects_root) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        obj_shards.push(path);
                    }
                }
            }
            obj_shards.sort();
            for shard_dir in obj_shards {
                let shard_name = shard_dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                let mut obj_files = Vec::new();
                if let Ok(entries) = fs::read_dir(&shard_dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.is_file() {
                            obj_files.push(path);
                        }
                    }
                }
                obj_files.sort();
                for obj_path in obj_files {
                    let Some(fname) = obj_path.file_name().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    if fname.starts_with(".tmp-") {
                        continue;
                    }
                    if fname.len() != 64 || !fname.bytes().all(|b| b.is_ascii_hexdigit()) {
                        report.errors.push(format!(
                            "{}: non-canonical object filename in objects/sha256",
                            obj_path.display()
                        ));
                        continue;
                    }
                    let lower = fname.to_ascii_lowercase();
                    if !lower.starts_with(&shard_name) {
                        report.errors.push(format!(
                            "{}: object shard '{}' does not match digest prefix '{}'",
                            obj_path.display(),
                            shard_name,
                            &lower[..2]
                        ));
                        continue;
                    }
                    if verified_objects.contains(&lower) {
                        continue;
                    }
                    match verify_file_sha256(&obj_path, &lower, None) {
                        Ok(_) => {
                            verified_objects.insert(lower);
                            report.objects_verified += 1;
                        }
                        Err(e) => {
                            report
                                .errors
                                .push(format!("{}: {e}", obj_path.display()));
                        }
                    }
                }
            }
        }

        let wal_path = self.wal_path();
        report.wal_bytes = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        if wal_path.exists() {
            match fs::read(&wal_path) {
                Ok(raw_wal) => {
                    if !raw_wal.is_empty() && !raw_wal.ends_with(b"\n") {
                        report.errors.push(format!(
                            "{}: trailing line is missing newline terminator (possible crash-truncated WAL tail)",
                            wal_path.display()
                        ));
                    }
                    match std::str::from_utf8(&raw_wal) {
                        Ok(wal_text) => {
                            for (idx, line) in wal_text.lines().enumerate() {
                                if line.trim().is_empty() {
                                    continue;
                                }
                                if let Err(e) = revision_from_json(line) {
                                    report.errors.push(format!(
                                        "{}:{}: corrupt WAL revision JSON: {e}",
                                        wal_path.display(),
                                        idx + 1
                                    ));
                                }
                            }
                        }
                        Err(e) => {
                            report.errors.push(format!(
                                "{}: WAL contains invalid UTF-8: {e}",
                                wal_path.display()
                            ));
                        }
                    }
                }
                Err(e) => {
                    report.errors.push(format!(
                        "failed to read WAL '{}': {e}",
                        wal_path.display()
                    ));
                }
            }
        }

        if self.index_path().exists() {
            match LedgerIndex::open(self) {
                Ok(idx) => {
                    report.index_wal_offset = idx.current_wal_offset();
                    if report.index_wal_offset > report.wal_bytes {
                        report.errors.push(format!(
                            "index wal_offset ({}) exceeds wal.jsonl size ({})",
                            report.index_wal_offset, report.wal_bytes
                        ));
                    }
                }
                Err(e) => {
                    report
                        .errors
                        .push(format!("failed to open index.sqlite: {e}"));
                }
            }
        } else {
            report.index_wal_offset = 0;
        }

        Ok(report)
    }
}

/// High-throughput bulk writer gated by `&WriteLockGuard` for `import_legacy_juno_task`.
///
/// Writes all revisions of each newly imported record in a single `create_new(true)` open+write
/// (strict `0o600` mode, no per-record `sync_data`), buffers all WAL lines in memory, and
/// appends + flushes + `sync_data()`s `wal.jsonl` once on `finish()`.
pub(crate) struct BulkImportWriter<'a> {
    store: &'a LedgerStore,
    _guard: &'a WriteLockGuard,
    created_shards: HashSet<String>,
    wal_buf: Vec<u8>,
}

impl<'a> BulkImportWriter<'a> {
    /// Atomically create `records/<aa>/<id>.jsonl` with all `revisions` in a single write
    /// and buffer their WAL lines for the final bulk WAL sync.
    pub(crate) fn write_record_revisions(
        &mut self,
        revisions: &[RecordRevision],
    ) -> Result<(), String> {
        if revisions.is_empty() {
            return Err("cannot write empty revision list".to_string());
        }
        let record_id = &revisions[0].id;
        validate_record_id(record_id)?;

        let mut rec_payload = Vec::with_capacity(revisions.len() * 512);
        let mut last_rev = 0u64;
        for rev in revisions {
            if rev.id != *record_id {
                return Err(format!(
                    "inconsistent record id '{}' in bulk batch for '{}'",
                    rev.id, record_id
                ));
            }
            if rev.revision <= last_rev {
                return Err(format!(
                    "REVISION_CONFLICT: non-monotonic revision {} after {} for record '{}'",
                    rev.revision, last_rev, record_id
                ));
            }
            last_rev = rev.revision;
            let line = revision_to_json(rev);
            if line.contains('\n') || line.contains('\r') {
                return Err(
                    "serialized revision JSON unexpectedly contained a newline".to_string()
                );
            }
            rec_payload.extend_from_slice(line.as_bytes());
            rec_payload.push(b'\n');
        }

        let shard = record_id[..2].to_ascii_lowercase();
        let rec_path = self.store.record_path(record_id)?;
        if !self.created_shards.contains(&shard) {
            if let Some(parent) = rec_path.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    format!(
                        "failed to create record shard directory '{}': {e}",
                        parent.display()
                    )
                })?;
            }
            self.created_shards.insert(shard);
        }

        let mut rec_file = open_private_options()
            .write(true)
            .create_new(true)
            .open(&rec_path)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    format!("RECORD_EXISTS: record already exists: '{record_id}'")
                } else {
                    format!("failed to create record file '{}': {e}", rec_path.display())
                }
            })?;

        if let Err(e) = rec_file
            .write_all(&rec_payload)
            .and_then(|()| rec_file.flush())
        {
            drop(rec_file);
            let _ = fs::remove_file(&rec_path);
            return Err(format!(
                "failed to write record '{}': {e}",
                rec_path.display()
            ));
        }

        self.wal_buf.extend_from_slice(&rec_payload);
        Ok(())
    }

    /// Append all buffered WAL lines to `wal.jsonl` and perform a single `flush()` + `sync_data()`.
    /// Returns `Ok(true)` if any WAL bytes were written, or `Ok(false)` when empty.
    pub(crate) fn finish(self) -> Result<bool, String> {
        if self.wal_buf.is_empty() {
            return Ok(false);
        }
        let wal_path = self.store.wal_path();
        if let Some(parent) = wal_path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create ledger root directory '{}': {e}",
                    parent.display()
                )
            })?;
        }
        let mut wal_file = open_private_options()
            .create(true)
            .read(true)
            .write(true)
            .open(&wal_path)
            .map_err(|e| format!("failed to open WAL '{}': {e}", wal_path.display()))?;
        truncate_incomplete_jsonl_tail(&mut wal_file, &wal_path)?;
        wal_file
            .seek(SeekFrom::End(0))
            .map_err(|e| format!("failed to seek WAL '{}': {e}", wal_path.display()))?;
        wal_file
            .write_all(&self.wal_buf)
            .map_err(|e| format!("failed to append bulk WAL '{}': {e}", wal_path.display()))?;
        wal_file
            .flush()
            .map_err(|e| format!("failed to flush bulk WAL '{}': {e}", wal_path.display()))?;
        wal_file
            .sync_data()
            .map_err(|e| format!("failed to sync bulk WAL '{}': {e}", wal_path.display()))?;
        Ok(true)
    }
}

/// Build `OpenOptions` with owner-only (`0o600`) creation mode at `open(2)` time on Unix,
/// eliminating any `0o644` TOCTOU permission window before `chmod`.
fn open_private_options() -> OpenOptions {
    #[allow(unused_mut)]
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts
}

/// Stream-hash `path` in 64 KiB chunks (O(1) memory) and verify both optional `expected_size`
/// and `expected_hex_lower` SHA-256 digest.
fn verify_file_sha256(
    path: &Path,
    expected_hex_lower: &str,
    expected_size: Option<u64>,
) -> Result<u64, String> {
    let mut file = File::open(path)
        .map_err(|e| format!("failed to read object '{}': {e}", path.display()))?;
    let mut hasher = sha256::Sha256Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("failed to read object '{}': {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    if let Some(exp) = expected_size {
        if total != exp {
            return Err(format!(
                "object '{expected_hex_lower}' size mismatch: expected {exp} bytes, got {total}"
            ));
        }
    }
    let actual = hasher.finalize_hex();
    if actual != expected_hex_lower {
        return Err(format!(
            "object '{expected_hex_lower}' sha256 mismatch: computed '{actual}'"
        ));
    }
    Ok(total)
}

/// Read the last non-empty JSON revision line from an already-open record `.jsonl` file.
fn read_last_complete_revision(
    file: &mut File,
    path: &Path,
) -> Result<Option<RecordRevision>, String> {
    file.seek(SeekFrom::Start(0))
        .map_err(|e| format!("failed to seek '{}': {e}", path.display()))?;
    let mut content = String::new();
    file.read_to_string(&mut content)
        .map_err(|e| format!("failed to read '{}': {e}", path.display()))?;
    let Some(last_line) = content.lines().rev().find(|l| !l.trim().is_empty()) else {
        return Ok(None);
    };
    let parsed = revision_from_json(last_line)
        .map_err(|e| format!("corrupt revision in '{}': {e}", path.display()))?;
    Ok(Some(parsed))
}

/// If an existing non-empty JSONL file does not end with `'\n'` (e.g. due to a crash mid-write),
/// truncate back to the last complete newline boundary so subsequent appends never concatenate
/// a valid JSON record onto corrupt partial bytes. Returns the resulting file length.
fn truncate_incomplete_jsonl_tail(file: &mut File, path: &Path) -> Result<u64, String> {
    let len = file
        .metadata()
        .map_err(|e| format!("failed to stat '{}': {e}", path.display()))?
        .len();
    if len == 0 {
        return Ok(0);
    }

    file.seek(SeekFrom::Start(len - 1))
        .map_err(|e| format!("failed to seek '{}': {e}", path.display()))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)
        .map_err(|e| format!("failed to inspect tail of '{}': {e}", path.display()))?;
    if last[0] == b'\n' {
        return Ok(len);
    }

    // Scan backwards in 64 KiB chunks to find the last complete newline boundary.
    const CHUNK_SIZE: u64 = 64 * 1024;
    let mut scan_end = len;
    let mut good_len = 0u64;
    let mut buf = Vec::new();
    while scan_end > 0 {
        let start = scan_end.saturating_sub(CHUNK_SIZE);
        let chunk_len = (scan_end - start) as usize;
        buf.resize(chunk_len, 0);
        file.seek(SeekFrom::Start(start))
            .map_err(|e| format!("failed to seek '{}': {e}", path.display()))?;
        file.read_exact(&mut buf)
            .map_err(|e| format!("failed to read tail of '{}': {e}", path.display()))?;
        if let Some(rel) = buf.iter().rposition(|&b| b == b'\n') {
            good_len = start + (rel as u64) + 1;
            break;
        }
        scan_end = start;
    }

    file.set_len(good_len)
        .map_err(|e| format!("failed to truncate incomplete tail of '{}': {e}", path.display()))?;
    file.sync_data()
        .map_err(|e| format!("failed to sync truncated '{}': {e}", path.display()))?;
    Ok(good_len)
}

/// Return true when `media_type` represents textual content suitable for FTS indexing.
pub fn is_text_media_type(media_type: &str) -> bool {
    let lower = media_type.trim().to_ascii_lowercase();
    let mime = lower.split(';').next().unwrap_or("").trim();
    if mime.is_empty() || mime.starts_with("text/") {
        return true;
    }
    matches!(
        mime,
        "application/json"
            | "application/x-ndjson"
            | "application/jsonl"
            | "application/yaml"
            | "application/x-yaml"
            | "application/toml"
            | "application/xml"
            | "application/javascript"
            | "application/typescript"
            | "application/sql"
            | "application/x-sh"
    ) || mime.ends_with("+json")
        || mime.ends_with("+xml")
        || mime.ends_with("+yaml")
}

/// Howard Hinnant's civil-from-days algorithm for exact proleptic Gregorian calendar dates.
fn format_unix_millis_iso8601(unix_secs: u64, millis: u32) -> String {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z"
    )
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

fn random_base62_6() -> String {
    let mut raw = [0u8; 6];
    let got_urandom = File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut raw))
        .is_ok();

    if !got_urandom {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let pid = std::process::id() as u64;
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut x = nanos
            ^ pid.wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ seq.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        for slot in &mut raw {
            // SplitMix64 mixing step
            x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = x;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^= z >> 31;
            *slot = (z & 0xFF) as u8;
        }
    }

    let mut out = String::with_capacity(6);
    for b in raw {
        out.push(BASE62_ALPHABET[(b as usize) % 62] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    fn make_temp_store(label: &str) -> (PathBuf, LedgerStore) {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = env::temp_dir().join(format!("yylo_ledger_store_test_{label}_{pid}_{seq}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        let ledger_dir = dir.join(".yylo-ledger");
        let store = LedgerStore::open(&dir, Some(&ledger_dir)).expect("open store");
        store.ensure_layout().expect("ensure layout");
        (dir, store)
    }

    #[test]
    fn civil_date_and_iso8601_accuracy() {
        assert_eq!(format_unix_millis_iso8601(0, 0), "1970-01-01T00:00:00.000Z");
        // 2000-02-29T12:34:56.789Z = 11016 days * 86400 + 12*3600 + 34*60 + 56
        assert_eq!(
            format_unix_millis_iso8601(11_016 * 86_400 + 45_296, 789),
            "2000-02-29T12:34:56.789Z"
        );
        // 2024-02-29T00:00:00.000Z = 19782 days
        assert_eq!(
            format_unix_millis_iso8601(19_782 * 86_400, 5),
            "2024-02-29T00:00:00.005Z"
        );
        // 2026-12-25T23:30:01.123Z = 20812 days * 86400 + 23*3600 + 30*60 + 1
        assert_eq!(
            format_unix_millis_iso8601(20_812 * 86_400 + 84_601, 123),
            "2026-12-25T23:30:01.123Z"
        );
        let now = LedgerStore::now_iso8601();
        assert_eq!(now.len(), 24);
        assert!(now.ends_with('Z'));
    }

    #[test]
    fn put_read_verify_object_and_secret_rejection() {
        let (dir, store) = make_temp_store("objects");

        let data = b"hello content-addressed world\n";
        let (sha, size) = store.put_object(data, true).expect("put object");
        assert_eq!(size, data.len() as u64);
        assert_eq!(sha.len(), 64);

        // Deduplicated put succeeds cleanly.
        let (sha2, size2) = store.put_object(data, true).expect("dedup put");
        assert_eq!(sha, sha2);
        assert_eq!(size, size2);

        let read_back = store.verify_object(&sha, size).expect("verify object");
        assert_eq!(read_back, data);

        // Wrong expected size fails verification.
        assert!(store.verify_object(&sha, size + 1).is_err());

        // Secret scanning blocks private key when enabled, allows when disabled.
        let secret_blob = b"-----BEGIN RSA PRIVATE KEY-----\nMIIE...\n";
        assert!(store.put_object(secret_blob, true).is_err());
        assert!(store.put_object(secret_blob, false).is_ok());

        // Path traversal / invalid digest rejected.
        assert!(store.object_path("../etc/passwd").is_err());
        assert!(store.record_path("../bad").is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_get_history_resolve_and_doctor() {
        let (dir, store) = make_temp_store("lifecycle");

        let rev1 = store
            .create_record(CreateRecordRequest {
                id: None,
                kind: RecordKind::Task,
                profile: "task".to_string(),
                title: "Implement Zero Crate Store".to_string(),
                status: RecordStatus::Todo,
                tags: vec!["rust".to_string(), "p0".to_string()],
                blocked_by: vec![],
                relations: vec![],
                content: b"# Details\nFast storage layer.\n".to_vec(),
                media_type: "text/markdown".to_string(),
                provenance: BTreeMap::new(),
                message: "initial creation".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect("create record");

        assert!(rev1.id.starts_with("task_"));
        assert_eq!(rev1.revision, 1);

        // Duplicate explicit ID must fail.
        let dup = store.create_record(CreateRecordRequest {
            id: Some(rev1.id.clone()),
            kind: RecordKind::Task,
            profile: "task".to_string(),
            title: "Duplicate".to_string(),
            status: RecordStatus::Todo,
            tags: vec![],
            blocked_by: vec![],
            relations: vec![],
            content: b"dup".to_vec(),
            media_type: "text/markdown".to_string(),
            provenance: BTreeMap::new(),
            message: String::new(),
            commit_hash: None,
            check_secrets: true,
        });
        assert!(dup.is_err());

        // Append rev 2.
        let (sha2, size2) = store
            .put_object(b"# Updated\nNow in progress.\n", true)
            .expect("put rev2");
        let mut rev2 = rev1.clone();
        rev2.revision = 2;
        rev2.status = RecordStatus::InProgress;
        rev2.content_sha256 = sha2;
        rev2.content_size = size2;
        rev2.updated_at = LedgerStore::now_iso8601();
        rev2.message = "started work".to_string();
        store
            .append_revision(&rev2, "# Updated\nNow in progress.\n")
            .expect("append rev2");

        // Direct get latest and get specific revisions.
        let latest = store.get_record(&rev1.id, None).expect("get latest");
        assert_eq!(latest.revision, 2);
        assert_eq!(latest.status, RecordStatus::InProgress);

        let r1 = store.get_record(&rev1.id, Some(1)).expect("get rev 1");
        assert_eq!(r1.revision, 1);
        assert_eq!(r1.status, RecordStatus::Todo);
        assert!(store.get_record(&rev1.id, Some(99)).is_err());

        let hist = store.get_history(&rev1.id).expect("history");
        assert_eq!(hist.len(), 2);

        // Resolve by ID and by slug.
        assert_eq!(store.resolve_identity(&rev1.id).expect("resolve id"), rev1.id);
        assert_eq!(
            store.resolve_identity(&rev1.slug).expect("resolve slug"),
            rev1.id
        );

        // Doctor verifies everything cleanly.
        let report = store.doctor().expect("doctor");
        assert_eq!(report.records_checked, 1);
        assert_eq!(report.revisions_checked, 2);
        assert_eq!(report.objects_verified, 2);
        assert!(report.wal_bytes > 0);
        assert_eq!(report.wal_bytes, report.index_wal_offset);
        assert!(report.errors.is_empty(), "errors: {:?}", report.errors);

        // Corrupt an object on disk and verify doctor catches it.
        let obj_path = store.object_path(&rev2.content_sha256).expect("obj path");
        fs::write(&obj_path, b"corrupted payload bytes!!!").expect("corrupt object");
        let bad_report = store.doctor().expect("doctor after corruption");
        assert!(!bad_report.errors.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn body_preview_handles_text_binary_and_utf8_truncation() {
        assert_eq!(
            LedgerStore::body_text_preview(b"hello world", "text/markdown"),
            "hello world"
        );
        assert_eq!(
            LedgerStore::body_text_preview(b"{\"a\":1}", "application/json"),
            "{\"a\":1}"
        );
        assert_eq!(
            LedgerStore::body_text_preview(b"\x89PNG\r\n\x1a\n", "image/png"),
            ""
        );
        assert_eq!(
            LedgerStore::body_text_preview(b"abc\0def", "text/plain"),
            ""
        );

        // Multi-byte UTF-8 right across the 256 KiB boundary must not panic.
        let mut big = vec![b'a'; MAX_BODY_PREVIEW_BYTES - 1];
        big.extend_from_slice("é".as_bytes()); // 2-byte UTF-8 char straddling boundary
        let preview = LedgerStore::body_text_preview(&big, "text/plain");
        assert_eq!(preview.len(), MAX_BODY_PREVIEW_BYTES - 1);
    }

    #[test]
    fn concurrent_write_lock_serializes_creates_and_cas_appends() {
        use crate::types::SearchFilter;
        use std::sync::{Arc, Barrier};
        use std::thread;

        let (dir, store) = make_temp_store("concurrent_lock");
        let shared = Arc::new(store);

        // Create one shared record that all threads will race to update under the write lock.
        let base = shared
            .create_record(CreateRecordRequest {
                id: Some("task_shared".to_string()),
                kind: RecordKind::Task,
                profile: "task".to_string(),
                title: "Shared Counter".to_string(),
                status: RecordStatus::Todo,
                tags: vec!["concurrent".to_string()],
                blocked_by: vec![],
                relations: vec![],
                content: b"rev 1".to_vec(),
                media_type: "text/plain".to_string(),
                provenance: BTreeMap::new(),
                message: "init".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect("create shared");
        assert_eq!(base.revision, 1);

        let num_threads = 6usize;
        let barrier = Arc::new(Barrier::new(num_threads));
        let mut handles = Vec::new();

        for tid in 0..num_threads {
            let st = Arc::clone(&shared);
            let bar = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                bar.wait();

                // 1. Race to create the same explicit ID ("task_race01"): exactly 1 must succeed.
                let race_create = st.create_record(CreateRecordRequest {
                    id: Some("task_race01".to_string()),
                    kind: RecordKind::Task,
                    profile: "task".to_string(),
                    title: format!("Racer {tid}"),
                    status: RecordStatus::Todo,
                    tags: vec![],
                    blocked_by: vec![],
                    relations: vec![],
                    content: format!("created by thread {tid}").into_bytes(),
                    media_type: "text/plain".to_string(),
                    provenance: BTreeMap::new(),
                    message: "race".to_string(),
                    commit_hash: None,
                    check_secrets: true,
                });

                // 2. Create a unique record per thread.
                st.create_record(CreateRecordRequest {
                    id: Some(format!("task_thr_{tid}")),
                    kind: RecordKind::Task,
                    profile: "task".to_string(),
                    title: format!("Worker {tid}"),
                    status: RecordStatus::InProgress,
                    tags: vec!["worker".to_string()],
                    blocked_by: vec![],
                    relations: vec![],
                    content: format!("body {tid}").into_bytes(),
                    media_type: "text/plain".to_string(),
                    provenance: BTreeMap::new(),
                    message: "worker init".to_string(),
                    commit_hash: None,
                    check_secrets: true,
                })
                .expect("unique thread create");

                // 3. Locked CAS-style read-modify-append on `task_shared`.
                {
                    let guard = st.acquire_write_lock().expect("acquire write lock");
                    let cur = st.get_record("task_shared", None).expect("get shared");
                    let body = format!("updated by thread {tid} -> rev {}", cur.revision + 1);
                    let (sha, size) = st.put_object(body.as_bytes(), true).expect("put body");
                    let mut next = cur.clone();
                    next.revision = cur.revision + 1;
                    next.content_sha256 = sha;
                    next.content_size = size;
                    next.updated_at = LedgerStore::now_iso8601();
                    next.message = format!("thread {tid}");
                    st.append_revision_locked(&guard, &next, &body)
                        .expect("append locked");
                }

                race_create.is_ok()
            }));
        }

        let mut race_winners = 0usize;
        for h in handles {
            if h.join().expect("thread join") {
                race_winners += 1;
            }
        }
        assert_eq!(
            race_winners, 1,
            "create_new(true) + write lock must allow exactly one winner for duplicate ID"
        );

        let hist = shared.get_history("task_shared").expect("shared history");
        assert_eq!(hist.len(), 1 + num_threads);
        for (idx, rev) in hist.iter().enumerate() {
            assert_eq!(rev.revision, (idx + 1) as u64);
        }

        // Doctor and SQLite index must be 100% consistent after concurrent writes.
        let report = shared.doctor().expect("doctor");
        assert!(report.errors.is_empty(), "doctor errors: {:?}", report.errors);
        assert_eq!(report.records_checked, 2 + num_threads);
        assert_eq!(report.wal_bytes, report.index_wal_offset);

        let index = LedgerIndex::open(&shared).expect("open index");
        let all = index
            .search(
                &shared,
                &SearchFilter {
                    limit: 50,
                    ..Default::default()
                },
            )
            .expect("search all");
        assert_eq!(all.len(), 2 + num_threads);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_truncated_wal_tail_is_healed_on_next_append_and_detected_by_doctor() {
        use crate::types::SearchFilter;
        let (dir, store) = make_temp_store("wal_tail_heal");

        let t1 = store
            .create_record(CreateRecordRequest {
                id: Some("task_tail01".to_string()),
                kind: RecordKind::Task,
                profile: "task".to_string(),
                title: "First Task".to_string(),
                status: RecordStatus::Todo,
                tags: vec![],
                blocked_by: vec![],
                relations: vec![],
                content: b"first body".to_vec(),
                media_type: "text/plain".to_string(),
                provenance: BTreeMap::new(),
                message: "init".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect("create t1");

        // Simulate crash leaving partial non-UTF-8 non-newline-terminated tail in wal.jsonl.
        {
            let mut f = OpenOptions::new()
                .append(true)
                .open(store.wal_path())
                .expect("open wal");
            f.write_all(b"{\"id\":\"partial_crash_\xff").expect("write partial tail");
        }

        // Doctor MUST detect the partial/corrupt WAL tail before healing.
        let bad_doc = store.doctor().expect("doctor on partial wal");
        assert!(
            !bad_doc.errors.is_empty(),
            "doctor must flag crash-truncated WAL tail"
        );

        // Creating a second record MUST cleanly truncate the incomplete tail and NOT brick the WAL!
        let t2 = store
            .create_record(CreateRecordRequest {
                id: Some("task_tail02".to_string()),
                kind: RecordKind::Task,
                profile: "task".to_string(),
                title: "Second Task After Crash".to_string(),
                status: RecordStatus::Todo,
                tags: vec![],
                blocked_by: vec![],
                relations: vec![],
                content: b"recovered cleanly".to_vec(),
                media_type: "text/plain".to_string(),
                provenance: BTreeMap::new(),
                message: "after crash".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect("create t2 after partial WAL tail must succeed");

        let index = LedgerIndex::open(&store).expect("open index");
        let hits = index
            .search(
                &store,
                &SearchFilter {
                    query: Some("recovered".to_string()),
                    ..Default::default()
                },
            )
            .expect("search after recovery");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, t2.id);

        let good_doc = store.doctor().expect("doctor after recovery");
        assert!(
            good_doc.errors.is_empty(),
            "doctor errors after WAL healing: {:?}",
            good_doc.errors
        );
        assert_eq!(good_doc.records_checked, 2);
        assert_eq!(t1.id, "task_tail01");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let wal_mode = fs::metadata(store.wal_path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(wal_mode, 0o600, "wal.jsonl must have 0o600 permissions");
            let obj_path = store.object_path(&t2.content_sha256).unwrap();
            let obj_mode = fs::metadata(&obj_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(obj_mode, 0o600, "object blob must have 0o600 permissions");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_dependency_cycles_invalid_media_type_and_case_mismatched_ids() {
        let (dir, store) = make_temp_store("cycles_and_case");

        // Self-blocking rejected on create.
        let self_block = store.create_record(CreateRecordRequest {
            id: Some("task_self01".to_string()),
            kind: RecordKind::Task,
            profile: "task".to_string(),
            title: "Self Blocked".to_string(),
            status: RecordStatus::Todo,
            tags: vec![],
            blocked_by: vec!["task_self01".to_string()],
            relations: vec![],
            content: b"x".to_vec(),
            media_type: "text/plain".to_string(),
            provenance: BTreeMap::new(),
            message: "init".to_string(),
            commit_hash: None,
            check_secrets: true,
        });
        assert!(
            self_block.unwrap_err().contains("DEPENDENCY_CYCLE"),
            "self-blocking must fail with DEPENDENCY_CYCLE"
        );

        // Invalid media_type rejected on create.
        let bad_mt = store.create_record(CreateRecordRequest {
            id: Some("task_badmt1".to_string()),
            kind: RecordKind::Task,
            profile: "task".to_string(),
            title: "Bad MT".to_string(),
            status: RecordStatus::Todo,
            tags: vec![],
            blocked_by: vec![],
            relations: vec![],
            content: b"x".to_vec(),
            media_type: "notamimetype".to_string(),
            provenance: BTreeMap::new(),
            message: "init".to_string(),
            commit_hash: None,
            check_secrets: true,
        });
        assert!(bad_mt.unwrap_err().contains("media_type"));

        // Create mixed-case ID and verify wrong-case lookup is rejected (even on case-insensitive APFS!).
        let created = store
            .create_record(CreateRecordRequest {
                id: Some("task_MixCase".to_string()),
                kind: RecordKind::Task,
                profile: "task".to_string(),
                title: "Mixed Case".to_string(),
                status: RecordStatus::Todo,
                tags: vec![],
                blocked_by: vec![],
                relations: vec![],
                content: b"case test".to_vec(),
                media_type: "text/plain".to_string(),
                provenance: BTreeMap::new(),
                message: "init".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect("create mixed case");
        assert_eq!(created.id, "task_MixCase");
        assert!(store.get_record("task_mixcase", None).is_err());
        assert!(store.get_history("task_mixcase").is_err());
        assert!(store.resolve_identity("task_mixcase").is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn put_object_verifies_and_heals_same_length_and_wrong_length_corrupt_blobs() {
        let (dir, store) = make_temp_store("heal_blobs");
        let original = b"hello_immutable_content_12345";
        let (sha, size) = store.put_object(original, true).expect("initial put");
        let obj_path = store.object_path(&sha).expect("obj path");

        // 1. Corrupt in-place with SAME length -> put_object MUST verify SHA-256 and heal it!
        let same_len_corrupt = b"XXXXX_corrupted_content_99999";
        assert_eq!(same_len_corrupt.len(), original.len());
        fs::write(&obj_path, same_len_corrupt).expect("corrupt same-len");
        assert!(store.verify_object(&sha, size).is_err());

        let (sha2, size2) = store.put_object(original, true).expect("heal same-len");
        assert_eq!(sha2, sha);
        assert_eq!(size2, size);
        assert_eq!(
            store.verify_object(&sha, size).expect("healed same-len must verify"),
            original
        );

        // 2. Corrupt in-place with DIFFERENT length -> put_object MUST NOT leave corrupt file!
        fs::write(&obj_path, b"short").expect("corrupt short");
        assert!(store.verify_object(&sha, size).is_err());

        store.put_object(original, true).expect("heal short");
        assert_eq!(
            store.verify_object(&sha, size).expect("healed short must verify"),
            original
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_and_case_colliding_ids_rejected_with_record_exists_and_monotonic_guard() {
        let (dir, store) = make_temp_store("dup_case_monotonic");
        let created = store
            .create_record(CreateRecordRequest {
                id: Some("task_abc123".to_string()),
                kind: RecordKind::Task,
                profile: "task".to_string(),
                title: "Original".to_string(),
                status: RecordStatus::Todo,
                tags: vec![],
                blocked_by: vec![],
                relations: vec![],
                content: b"v1".to_vec(),
                media_type: "text/plain".to_string(),
                provenance: BTreeMap::new(),
                message: "init".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect("create original");

        // 1. Exact duplicate ID fails with RECORD_EXISTS.
        let dup_err = store
            .create_record(CreateRecordRequest {
                id: Some("task_abc123".to_string()),
                kind: RecordKind::Task,
                profile: "task".to_string(),
                title: "Dup".to_string(),
                status: RecordStatus::Todo,
                tags: vec![],
                blocked_by: vec![],
                relations: vec![],
                content: b"dup".to_vec(),
                media_type: "text/plain".to_string(),
                provenance: BTreeMap::new(),
                message: "dup".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect_err("duplicate id must fail");
        assert!(dup_err.contains("RECORD_EXISTS"), "got: {dup_err}");

        // 2. Case-colliding ID (`task_AbC123`) fails cleanly with RECORD_EXISTS on ALL OSes.
        let case_err = store
            .create_record(CreateRecordRequest {
                id: Some("task_AbC123".to_string()),
                kind: RecordKind::Task,
                profile: "task".to_string(),
                title: "Case Collision".to_string(),
                status: RecordStatus::Todo,
                tags: vec![],
                blocked_by: vec![],
                relations: vec![],
                content: b"case".to_vec(),
                media_type: "text/plain".to_string(),
                provenance: BTreeMap::new(),
                message: "case".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect_err("case-colliding id must fail");
        assert!(case_err.contains("RECORD_EXISTS"), "got: {case_err}");

        // 3. Appending a case-colliding revision via append_revision must NOT corrupt task_abc123.jsonl.
        let mut bad_case_rev = created.clone();
        bad_case_rev.id = "task_AbC123".to_string();
        bad_case_rev.revision = 2;
        let append_case = store.append_revision(&bad_case_rev, "v1");
        if cfg!(target_os = "macos") {
            assert!(
                append_case.is_err(),
                "APFS append with mismatched case ID must fail"
            );
        }

        // 4. Non-monotonic revision append (rev 1 after rev 1) must be rejected.
        let non_mono = store
            .append_revision(&created, "v1")
            .expect_err("non-monotonic rev append must fail");
        assert!(non_mono.contains("REVISION_CONFLICT"), "got: {non_mono}");

        // Original record remains completely intact with 1 revision.
        assert_eq!(store.get_history("task_abc123").unwrap().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn doctor_detects_missing_record_newline_and_unreferenced_corrupt_objects_and_0600_perms() {
        let (dir, store) = make_temp_store("doctor_deep");
        let rec = store
            .create_record(CreateRecordRequest {
                id: Some("doc_doc01".to_string()),
                kind: RecordKind::Doc,
                profile: "wiki".to_string(),
                title: "Doc Check".to_string(),
                status: RecordStatus::Todo,
                tags: vec![],
                blocked_by: vec![],
                relations: vec![],
                content: b"clean body".to_vec(),
                media_type: "text/markdown".to_string(),
                provenance: BTreeMap::new(),
                message: "init".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect("create doc");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for p in [
                store.record_path(&rec.id).unwrap(),
                store.wal_path(),
                store.object_path(&rec.content_sha256).unwrap(),
                store.root.join("locks").join("write.lock"),
            ] {
                let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "expected 0o600 on {}", p.display());
            }
        }

        // 1. Place an UNREFERENCED corrupted object in objects/sha256 -> doctor MUST catch it!
        let (orphan_sha, _) = store.put_object(b"orphan_original_12", true).expect("orphan put");
        let orphan_path = store.object_path(&orphan_sha).unwrap();
        fs::write(&orphan_path, b"orphan_corrupt__99").expect("same-len corrupt orphan");
        let rep1 = store.doctor().expect("doctor on corrupt orphan");
        assert!(
            rep1.errors.iter().any(|e| e.contains("sha256 mismatch")),
            "doctor must detect same-length corruption in unreferenced objects: {:?}",
            rep1.errors
        );
        // Heal orphan via put_object.
        store.put_object(b"orphan_original_12", true).expect("heal orphan");
        assert!(store.doctor().unwrap().errors.is_empty());

        // 2. Strip trailing '\n' from record JSONL -> doctor MUST flag it (otherwise next edit would truncate it!).
        let rec_path = store.record_path(&rec.id).unwrap();
        let raw = fs::read(&rec_path).unwrap();
        assert!(raw.ends_with(b"\n"));
        fs::write(&rec_path, &raw[..raw.len() - 1]).unwrap();
        let rep2 = store.doctor().expect("doctor on missing record newline");
        assert!(
            rep2.errors.iter().any(|e| e.contains("missing newline terminator")),
            "doctor must flag record JSONL missing trailing newline: {:?}",
            rep2.errors
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_body_text_preview_skips_binary_and_bounds_large_text() {
        let (dir, store) = make_temp_store("preview_bounded");
        let (bin_sha, _) = store.put_object(&[0x89, b'P', b'N', b'G', 0x00, 0xff], false).unwrap();
        // Delete binary blob from disk to PROVE read_body_text_preview never even opens it!
        fs::remove_file(store.object_path(&bin_sha).unwrap()).unwrap();
        assert_eq!(
            store
                .read_body_text_preview(&bin_sha, "application/octet-stream")
                .expect("binary preview must short-circuit"),
            ""
        );

        // Large text blob (> 256 KiB) is read boundedly and cleanly truncated at valid UTF-8.
        let big = "a".repeat(MAX_BODY_PREVIEW_BYTES + 10_000);
        let (txt_sha, _) = store.put_object(big.as_bytes(), false).unwrap();
        let preview = store
            .read_body_text_preview(&txt_sha, "text/plain")
            .expect("bounded text preview");
        assert_eq!(preview.len(), MAX_BODY_PREVIEW_BYTES);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bulk_import_writer_and_put_object_bulk_preserve_integrity_and_heal_corruption() {
        let (dir, store) = make_temp_store("bulk_writer");

        let payload_v1 = b"bulk payload revision 1";
        let payload_v2 = b"bulk payload revision 2";
        let (sha1, size1) = store.put_object_bulk(payload_v1, true).expect("bulk put v1");
        let (sha2, size2) = store.put_object_bulk(payload_v2, true).expect("bulk put v2");

        // Secret scanning still applies when check_secrets == true.
        assert!(store
            .put_object_bulk(b"-----BEGIN RSA PRIVATE KEY-----\nMIIE...\n", true)
            .is_err());

        // Corrupt v1 in-place with same length and verify put_object_bulk heals it.
        let obj_path1 = store.object_path(&sha1).unwrap();
        fs::write(&obj_path1, b"CORRUPT_PAYLOAD_REV_001").unwrap();
        let (healed_sha, healed_size) = store
            .put_object_bulk(payload_v1, true)
            .expect("heal corrupt blob via put_object_bulk");
        assert_eq!(healed_sha, sha1);
        assert_eq!(healed_size, size1);
        assert_eq!(store.verify_object(&sha1, size1).unwrap(), payload_v1);

        let rev1 = RecordRevision {
            id: "doc_bulk01".to_string(),
            kind: RecordKind::Doc,
            profile: "wiki".to_string(),
            title: "Bulk Doc v1".to_string(),
            slug: "doc_bulk01-bulk-doc-v1".to_string(),
            status: RecordStatus::Todo,
            tags: vec!["bulk".to_string()],
            blocked_by: vec![],
            relations: vec![],
            revision: 1,
            content_sha256: sha1,
            content_size: size1,
            media_type: "text/markdown".to_string(),
            created_at: "2026-10-01T00:00:00.000Z".to_string(),
            updated_at: "2026-10-01T00:00:00.000Z".to_string(),
            git_head: None,
            git_ref: None,
            provenance: BTreeMap::new(),
            message: "rev 1".to_string(),
            commit_hash: None,
            agent_response: None,
        };
        let mut rev2 = rev1.clone();
        rev2.revision = 2;
        rev2.title = "Bulk Doc v2".to_string();
        rev2.content_sha256 = sha2;
        rev2.content_size = size2;
        rev2.updated_at = "2026-10-02T00:00:00.000Z".to_string();
        rev2.message = "rev 2".to_string();

        {
            let guard = store.acquire_write_lock().expect("write lock");
            let mut writer = store.bulk_import_writer(&guard);

            // Non-monotonic batch is rejected before creating any file.
            assert!(writer.write_record_revisions(&[rev2.clone(), rev1.clone()]).is_err());

            writer
                .write_record_revisions(&[rev1.clone(), rev2.clone()])
                .expect("write 2 revisions");

            // Duplicate create_new on same ID fails cleanly with RECORD_EXISTS.
            let dup_err = writer.write_record_revisions(&[rev1]).unwrap_err();
            assert!(dup_err.contains("RECORD_EXISTS"), "unexpected: {dup_err}");

            assert!(writer.finish().expect("finish bulk writer"));
        }

        let scanned = store.scan_existing_record_ids().expect("scan existing");
        assert_eq!(
            scanned.get("doc_bulk01").map(String::as_str),
            Some("doc_bulk01")
        );

        let index = LedgerIndex::open(&store).expect("open index");
        index.sync_from_wal(&store).expect("sync wal");

        let hist = store.get_history("doc_bulk01").expect("history");
        assert_eq!(hist.len(), 2);
        assert_eq!(hist[0].revision, 1);
        assert_eq!(hist[1].revision, 2);

        let doctor = store.doctor().expect("doctor");
        assert!(doctor.errors.is_empty(), "doctor errors: {:?}", doctor.errors);
        assert_eq!(doctor.records_checked, 1);
        assert_eq!(doctor.revisions_checked, 2);
        assert_eq!(doctor.objects_verified, 2);
        assert_eq!(doctor.wal_bytes, doctor.index_wal_offset);

        let _ = fs::remove_dir_all(&dir);
    }
}
