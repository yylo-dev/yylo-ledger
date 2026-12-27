//! First-class immutable revision engine for YYLO Ledger v1.
//!
//! Every mutation appends a new immutable `RecordRevision` referencing
//! content-addressed SHA-256 blobs. Metadata-only updates and rollbacks are
//! zero-copy (reusing existing immutable blobs).

use std::collections::BTreeMap;

use crate::diff::unified_diff;
use crate::git::read_git_provenance;
use crate::store::{LedgerStore, WriteLockGuard};
use crate::types::{make_slug, validate_media_type, validate_record_id, RecordRevision, RecordStatus};

#[derive(Debug, Clone, Default)]
pub struct EditOptions {
    pub expected_rev: Option<u64>,
    pub title: Option<String>,
    pub status: Option<RecordStatus>,
    pub tags: Option<Vec<String>>,
    pub blocked_by: Option<Vec<String>>,
    pub media_type: Option<String>,
    pub message: String,
    pub provenance: BTreeMap<String, String>,
    pub commit_hash: Option<String>,
    pub agent_response: Option<String>,
    pub check_secrets: bool,
}

/// Append a new revision to an existing record, optionally replacing its content
/// and/or updating metadata fields.
///
/// Enforces optimistic concurrency control when `opts.expected_rev` is set.
/// Performs zero-copy blob reuse when `new_content` is `None`.
pub fn edit_record(
    store: &LedgerStore,
    id: &str,
    new_content: Option<&[u8]>,
    opts: EditOptions,
) -> Result<RecordRevision, String> {
    validate_record_id(id)?;
    let lock = store.acquire_write_lock()?;
    edit_record_locked(store, &lock, id, new_content, opts)
}

fn edit_record_locked(
    store: &LedgerStore,
    lock: &WriteLockGuard,
    id: &str,
    new_content: Option<&[u8]>,
    opts: EditOptions,
) -> Result<RecordRevision, String> {
    let current = store.get_record(id, None)?;

    if let Some(exp) = opts.expected_rev {
        if current.revision != exp {
            return Err(format!(
                "REVISION_CONFLICT: expected rev {exp}, current rev is {} for record '{id}'",
                current.revision
            ));
        }
    }

    if current.status == RecordStatus::Archive
        && opts.status.unwrap_or(RecordStatus::Archive) == RecordStatus::Archive
    {
        return Err(format!(
            "RECORD_ARCHIVED: record '{id}' is archived; unarchive first (e.g. 'yylo-ledger mark {id} todo') before modifying"
        ));
    }

    if opts.check_secrets {
        if let Some(ref resp) = opts.agent_response {
            crate::secrets::scan_for_secrets(resp.as_bytes())?;
        }
    }

    let (title, slug) = match opts.title {
        Some(raw_title) => {
            let trimmed = raw_title.trim();
            if trimmed.is_empty() {
                return Err("invalid title: title must not be empty".into());
            }
            let new_title = trimmed.to_string();
            let new_slug = if new_title != current.title {
                make_slug(&current.id, &new_title)
            } else {
                current.slug.clone()
            };
            (new_title, new_slug)
        }
        None => (current.title.clone(), current.slug.clone()),
    };

    let media_type = match opts.media_type {
        Some(raw_mt) => validate_media_type(&raw_mt)?,
        None => current.media_type.clone(),
    };

    let blocked_by = match opts.blocked_by {
        Some(raw_blockers) => store.validate_blocked_by(&current.id, &raw_blockers)?,
        None => current.blocked_by.clone(),
    };

    let (content_sha256, content_size, body_text) = match new_content {
        Some(bytes) => {
            let (sha, size) = store.put_object(bytes, opts.check_secrets)?;
            let preview = LedgerStore::body_text_preview(bytes, &media_type);
            (sha, size, preview)
        }
        None => {
            // Short-circuit reading binary blobs on metadata-only edits so large
            // binary objects are never loaded into RAM.
            let preview = if LedgerStore::is_text_media_type(&media_type) {
                let existing_bytes =
                    store.verify_object(&current.content_sha256, current.content_size)?;
                LedgerStore::body_text_preview(&existing_bytes, &media_type)
            } else {
                String::new()
            };
            (current.content_sha256.clone(), current.content_size, preview)
        }
    };

    let mut merged_provenance = current.provenance.clone();
    for (k, v) in opts.provenance {
        merged_provenance.insert(k, v);
    }

    let git_prov = read_git_provenance(&store.cwd);
    let next = RecordRevision {
        id: current.id.clone(),
        kind: current.kind,
        profile: current.profile.clone(),
        title,
        slug,
        status: opts.status.unwrap_or(current.status),
        tags: opts.tags.unwrap_or_else(|| current.tags.clone()),
        blocked_by,
        relations: current.relations.clone(),
        revision: current.revision + 1,
        content_sha256,
        content_size,
        media_type,
        created_at: current.created_at.clone(),
        updated_at: LedgerStore::now_iso8601(),
        git_head: git_prov.head_sha,
        git_ref: git_prov.head_ref,
        provenance: merged_provenance,
        message: opts.message,
        commit_hash: opts.commit_hash.or_else(|| current.commit_hash.clone()),
        agent_response: opts.agent_response.or_else(|| current.agent_response.clone()),
    };

    store.append_revision_locked(lock, &next, &body_text)?;
    Ok(next)
}

/// Apply an exact-match search-and-replace patch to a UTF-8 record and append a
/// new immutable revision.
pub fn patch_record(
    store: &LedgerStore,
    id: &str,
    old_snippet: &str,
    new_snippet: &str,
    replace_all: bool,
    expected_rev: Option<u64>,
    message: String,
    provenance: BTreeMap<String, String>,
) -> Result<RecordRevision, String> {
    validate_record_id(id)?;
    if old_snippet.is_empty() {
        return Err("PATCH_INVALID: old_snippet must not be empty".into());
    }
    if old_snippet == new_snippet {
        return Err("PATCH_NOOP: old_snippet and new_snippet are identical".into());
    }

    let lock = store.acquire_write_lock()?;
    let current = store.get_record(id, None)?;
    if let Some(exp) = expected_rev {
        if current.revision != exp {
            return Err(format!(
                "REVISION_CONFLICT: expected rev {exp}, current rev is {} for record '{id}'",
                current.revision
            ));
        }
    }
    if current.status == RecordStatus::Archive {
        return Err(format!(
            "RECORD_ARCHIVED: record '{id}' is archived; unarchive first (e.g. 'yylo-ledger mark {id} todo') before patching"
        ));
    }

    let raw = store.verify_object(&current.content_sha256, current.content_size)?;
    let text = String::from_utf8(raw).map_err(|_| {
        format!(
            "PATCH_NON_UTF8: record '{id}@v{}' content is not valid UTF-8",
            current.revision
        )
    })?;

    let match_count = text.matches(old_snippet).count();
    if match_count == 0 {
        return Err(format!(
            "PATCH_NOT_FOUND: snippet not found in '{id}@v{}'",
            current.revision
        ));
    }
    if !replace_all && match_count > 1 {
        return Err(format!(
            "PATCH_AMBIGUOUS: matched {match_count} times; provide more context or pass --all"
        ));
    }

    let updated = if replace_all {
        text.replace(old_snippet, new_snippet)
    } else {
        text.replacen(old_snippet, new_snippet, 1)
    };

    edit_record_locked(
        store,
        &lock,
        id,
        Some(updated.as_bytes()),
        EditOptions {
            expected_rev: expected_rev.or(Some(current.revision)),
            message,
            provenance,
            check_secrets: true,
            ..Default::default()
        },
    )
}

/// Roll back a record to an earlier revision `target_rev` by appending a new
/// revision (`current.revision + 1`) that zero-copy references `target`'s
/// verified immutable blob.
pub fn rollback_record(
    store: &LedgerStore,
    id: &str,
    target_rev: u64,
    expected_rev: Option<u64>,
    message: String,
    provenance: BTreeMap<String, String>,
) -> Result<RecordRevision, String> {
    validate_record_id(id)?;
    if target_rev == 0 {
        return Err("target revision must be >= 1".into());
    }

    let lock = store.acquire_write_lock()?;
    let current = store.get_record(id, None)?;
    if let Some(exp) = expected_rev {
        if current.revision != exp {
            return Err(format!(
                "REVISION_CONFLICT: expected rev {exp}, current rev is {} for record '{id}'",
                current.revision
            ));
        }
    }
    if current.status == RecordStatus::Archive {
        return Err(format!(
            "RECORD_ARCHIVED: record '{id}' is archived; unarchive first (e.g. 'yylo-ledger mark {id} todo') before rolling back"
        ));
    }

    let target = store.get_record(id, Some(target_rev))?;
    if target.revision == current.revision {
        return Err(format!(
            "ROLLBACK_NOOP: record '{id}' is already at revision {target_rev}"
        ));
    }
    let blocked_by = store.validate_blocked_by(&current.id, &current.blocked_by)?;
    let target_media_type = if target.media_type.trim().is_empty() {
        "text/markdown".to_string()
    } else {
        validate_media_type(&target.media_type)?
    };
    let target_bytes = store.verify_object(&target.content_sha256, target.content_size)?;
    let body_text = LedgerStore::body_text_preview(&target_bytes, &target_media_type);

    let slug = if target.title != current.title {
        make_slug(&current.id, &target.title)
    } else {
        current.slug.clone()
    };

    let mut merged_provenance = current.provenance.clone();
    for (k, v) in provenance {
        merged_provenance.insert(k, v);
    }

    let effective_message = if message.trim().is_empty() {
        format!("rollback to rev {target_rev}")
    } else {
        message
    };

    let git_prov = read_git_provenance(&store.cwd);
    let next = RecordRevision {
        id: current.id.clone(),
        kind: current.kind,
        profile: current.profile.clone(),
        title: target.title.clone(),
        slug,
        status: current.status,
        tags: current.tags.clone(),
        blocked_by,
        relations: current.relations.clone(),
        revision: current.revision + 1,
        content_sha256: target.content_sha256.clone(),
        content_size: target.content_size,
        media_type: target_media_type,
        created_at: current.created_at.clone(),
        updated_at: LedgerStore::now_iso8601(),
        git_head: git_prov.head_sha,
        git_ref: git_prov.head_ref,
        provenance: merged_provenance,
        message: effective_message,
        commit_hash: current.commit_hash.clone(),
        agent_response: current.agent_response.clone(),
    };

    store.append_revision_locked(&lock, &next, &body_text)?;
    Ok(next)
}

/// Compute a unified diff between two revisions of a UTF-8 record.
///
/// Defaults to comparing `(latest - 1)` against `latest` (or `1` vs `1` if only
/// a single revision exists).
pub fn diff_revisions(
    store: &LedgerStore,
    id: &str,
    rev_a: Option<u64>,
    rev_b: Option<u64>,
) -> Result<String, String> {
    validate_record_id(id)?;
    let latest = store.get_record(id, None)?;
    let b = rev_b.unwrap_or(latest.revision);
    let a = rev_a.unwrap_or_else(|| b.saturating_sub(1).max(1));

    let rec_a = store.get_record(id, Some(a))?;
    let rec_b = store.get_record(id, Some(b))?;

    let bytes_a = store.verify_object(&rec_a.content_sha256, rec_a.content_size)?;
    let bytes_b = store.verify_object(&rec_b.content_sha256, rec_b.content_size)?;

    let text_a = String::from_utf8(bytes_a).map_err(|_| {
        format!("DIFF_NON_UTF8: record '{id}@v{a}' content is not valid UTF-8")
    })?;
    let text_b = String::from_utf8(bytes_b).map_err(|_| {
        format!("DIFF_NON_UTF8: record '{id}@v{b}' content is not valid UTF-8")
    })?;

    Ok(unified_diff(
        &format!("{id}@v{a}"),
        &format!("{id}@v{b}"),
        &text_a,
        &text_b,
        3,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::CreateRecordRequest;
    use crate::types::RecordKind;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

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
            let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("yylo-ledger-revs-{tag}-{pid}-{nanos}-{seq}"));
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn full_revision_lifecycle_preserves_immutable_blobs() {
        let tmp = TempDirGuard::new("lifecycle");
        let store = LedgerStore::open(&tmp.path, Some(&tmp.path)).expect("open store");

        // 1. Create v1
        let v1 = store
            .create_record(CreateRecordRequest {
                id: Some("doc_rev_test".to_string()),
                kind: RecordKind::Doc,
                profile: "wiki".to_string(),
                title: "Initial Spec".to_string(),
                status: RecordStatus::Todo,
                tags: vec!["v1".to_string()],
                blocked_by: Vec::new(),
                relations: Vec::new(),
                content: b"line 1: alpha\nline 2: beta\nline 3: beta\n".to_vec(),
                media_type: "text/markdown".to_string(),
                provenance: BTreeMap::from([("author".to_string(), "alice".to_string())]),
                message: "create v1".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect("create v1");
        assert_eq!(v1.revision, 1);

        // 2. Edit v2 (content + title + merged provenance)
        let v2 = edit_record(
            &store,
            &v1.id,
            Some(b"line 1: alpha\nline 2: gamma\nline 3: beta\n"),
            EditOptions {
                expected_rev: Some(1),
                title: Some("Updated Spec".to_string()),
                status: Some(RecordStatus::InProgress),
                message: "edit v2".to_string(),
                provenance: BTreeMap::from([("editor".to_string(), "bob".to_string())]),
                check_secrets: true,
                ..Default::default()
            },
        )
        .expect("edit v2");
        assert_eq!(v2.revision, 2);
        assert_eq!(v2.title, "Updated Spec");
        assert!(v2.slug.contains("updated-spec"));
        assert_eq!(v2.status, RecordStatus::InProgress);
        assert_eq!(v2.provenance.get("author").map(String::as_str), Some("alice"));
        assert_eq!(v2.provenance.get("editor").map(String::as_str), Some("bob"));
        assert_ne!(v2.content_sha256, v1.content_sha256);

        // 3. Metadata-only edit v3 (zero-copy blob reuse)
        let v3 = edit_record(
            &store,
            &v1.id,
            None,
            EditOptions {
                expected_rev: Some(2),
                status: Some(RecordStatus::Done),
                message: "mark done".to_string(),
                ..Default::default()
            },
        )
        .expect("metadata-only edit v3");
        assert_eq!(v3.revision, 3);
        assert_eq!(v3.content_sha256, v2.content_sha256);
        assert_eq!(v3.content_size, v2.content_size);
        assert_eq!(v3.status, RecordStatus::Done);

        // 4. CAS conflict rejection
        let cas_err = edit_record(
            &store,
            &v1.id,
            Some(b"stale write\n"),
            EditOptions {
                expected_rev: Some(1),
                message: "stale".to_string(),
                ..Default::default()
            },
        )
        .expect_err("expected CAS conflict");
        assert!(cas_err.contains("REVISION_CONFLICT"), "got: {cas_err}");

        // 5. Patch validation: empty, not found, ambiguous, then valid patch -> v4
        let empty_err = patch_record(
            &store,
            &v1.id,
            "",
            "x",
            false,
            Some(3),
            "empty".to_string(),
            BTreeMap::new(),
        )
        .expect_err("empty snippet must fail");
        assert!(empty_err.contains("PATCH_INVALID"));

        let missing_err = patch_record(
            &store,
            &v1.id,
            "does not exist",
            "x",
            false,
            Some(3),
            "missing".to_string(),
            BTreeMap::new(),
        )
        .expect_err("missing snippet must fail");
        assert!(missing_err.contains("PATCH_NOT_FOUND"));

        let ambig_err = patch_record(
            &store,
            &v1.id,
            "line ",
            "row ",
            false,
            Some(3),
            "ambig".to_string(),
            BTreeMap::new(),
        )
        .expect_err("ambiguous snippet must fail without --all");
        assert!(ambig_err.contains("PATCH_AMBIGUOUS"));

        let v4 = patch_record(
            &store,
            &v1.id,
            "line 3: beta",
            "line 3: delta",
            false,
            Some(3),
            "patch v4".to_string(),
            BTreeMap::new(),
        )
        .expect("patch v4");
        assert_eq!(v4.revision, 4);

        // 6. Diff v1..v4
        let diff_1_4 = diff_revisions(&store, &v1.id, Some(1), Some(4)).expect("diff 1..4");
        assert!(diff_1_4.contains("--- doc_rev_test@v1\n+++ doc_rev_test@v4\n"));
        assert!(diff_1_4.contains("-line 2: beta\n-line 3: beta\n+line 2: gamma\n+line 3: delta\n"));

        // Default diff compares latest-1 (v3) against latest (v4)
        let diff_default = diff_revisions(&store, &v1.id, None, None).expect("default diff");
        assert!(diff_default.contains("--- doc_rev_test@v3\n+++ doc_rev_test@v4\n"));
        assert!(diff_default.contains("-line 3: beta\n+line 3: delta\n"));

        // 7. Rollback to v1 -> appends v5 with zero-copy reference to v1's blob
        let v5 = rollback_record(
            &store,
            &v1.id,
            1,
            Some(4),
            String::new(),
            BTreeMap::new(),
        )
        .expect("rollback to v1");
        assert_eq!(v5.revision, 5);
        assert_eq!(v5.content_sha256, v1.content_sha256);
        assert_eq!(v5.content_size, v1.content_size);
        assert_eq!(v5.title, v1.title);
        assert_eq!(v5.message, "rollback to rev 1");

        // 8. Verify every historical revision's immutable blob is still intact & exact.
        let expected_contents: [(u64, &[u8]); 5] = [
            (1, b"line 1: alpha\nline 2: beta\nline 3: beta\n"),
            (2, b"line 1: alpha\nline 2: gamma\nline 3: beta\n"),
            (3, b"line 1: alpha\nline 2: gamma\nline 3: beta\n"),
            (4, b"line 1: alpha\nline 2: gamma\nline 3: delta\n"),
            (5, b"line 1: alpha\nline 2: beta\nline 3: beta\n"),
        ];
        for (rev_num, expected_bytes) in expected_contents {
            let rec = store.get_record(&v1.id, Some(rev_num)).expect("get rev");
            assert_eq!(rec.revision, rev_num);
            store
                .verify_object(&rec.content_sha256, rec.content_size)
                .expect("verify immutable object");
            let actual = store.read_object(&rec.content_sha256).expect("read object");
            assert_eq!(actual.as_slice(), expected_bytes, "mismatch at rev {rev_num}");
        }
    }

    #[test]
    fn patch_replace_all_and_rollback_cas_conflict() {
        let tmp = TempDirGuard::new("patch-all");
        let store = LedgerStore::open(&tmp.path, Some(&tmp.path)).expect("open store");

        let v1 = store
            .create_record(CreateRecordRequest {
                id: Some("doc_patch_all".to_string()),
                kind: RecordKind::Doc,
                profile: "wiki".to_string(),
                title: "Patch All Test".to_string(),
                status: RecordStatus::Todo,
                tags: Vec::new(),
                blocked_by: Vec::new(),
                relations: Vec::new(),
                content: b"foo one\nfoo two\nfoo three\n".to_vec(),
                media_type: "text/plain".to_string(),
                provenance: BTreeMap::new(),
                message: "init".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect("create v1");

        let v2 = patch_record(
            &store,
            &v1.id,
            "foo",
            "bar",
            true,
            Some(1),
            "replace all".to_string(),
            BTreeMap::new(),
        )
        .expect("patch all");
        assert_eq!(v2.revision, 2);
        let bytes = store.read_object(&v2.content_sha256).expect("read v2");
        assert_eq!(bytes, b"bar one\nbar two\nbar three\n");

        let conflict = rollback_record(
            &store,
            &v1.id,
            1,
            Some(1),
            "stale rollback".to_string(),
            BTreeMap::new(),
        )
        .expect_err("expected CAS conflict on rollback");
        assert!(conflict.contains("REVISION_CONFLICT"), "got: {conflict}");
    }

    #[test]
    fn validates_title_media_type_and_skips_binary_blob_read_on_metadata_edit() {
        let tmp = TempDirGuard::new("validation");
        let store = LedgerStore::open(&tmp.path, Some(&tmp.path)).expect("open store");

        let bin = store
            .create_record(CreateRecordRequest {
                id: Some("artifact_bin01".to_string()),
                kind: RecordKind::Artifact,
                profile: "binary".to_string(),
                title: "Binary Blob".to_string(),
                status: RecordStatus::Todo,
                tags: Vec::new(),
                blocked_by: Vec::new(),
                relations: Vec::new(),
                content: vec![0x00, 0x01, 0xff, 0xfe],
                media_type: "application/octet-stream".to_string(),
                provenance: BTreeMap::new(),
                message: "init binary".to_string(),
                commit_hash: None,
                check_secrets: false,
            })
            .expect("create binary artifact");

        // Blank title rejected
        let blank_title = edit_record(
            &store,
            &bin.id,
            None,
            EditOptions {
                title: Some("   ".to_string()),
                ..Default::default()
            },
        )
        .expect_err("blank title must be rejected");
        assert!(blank_title.contains("title"), "got: {blank_title}");

        // Invalid media_type rejected
        let bad_mt = edit_record(
            &store,
            &bin.id,
            None,
            EditOptions {
                media_type: Some("notamimetype".to_string()),
                ..Default::default()
            },
        )
        .expect_err("invalid media_type must be rejected");
        assert!(bad_mt.contains("media_type"), "got: {bad_mt}");

        // Remove the binary blob temporarily to PROVE metadata-only edit does NOT read it!
        let obj_path = store.object_path(&bin.content_sha256).expect("obj path");
        let saved = fs::read(&obj_path).expect("save blob");
        fs::remove_file(&obj_path).expect("remove blob temporarily");

        let meta_edit = edit_record(
            &store,
            &bin.id,
            None,
            EditOptions {
                title: Some("  Trimmed Binary Title  ".to_string()),
                status: Some(RecordStatus::Done),
                message: "metadata only".to_string(),
                ..Default::default()
            },
        )
        .expect("metadata-only edit on binary record must not read blob");
        assert_eq!(meta_edit.revision, 2);
        assert_eq!(meta_edit.title, "Trimmed Binary Title");
        assert_eq!(meta_edit.status, RecordStatus::Done);

        // Restore blob
        fs::write(&obj_path, saved).expect("restore blob");
    }

    #[test]
    fn rejects_dependency_cycles_and_noop_patch_or_rollback() {
        let tmp = TempDirGuard::new("cycles-noop");
        let store = LedgerStore::open(&tmp.path, Some(&tmp.path)).expect("open store");

        let mk = |id: &str, blockers: Vec<&str>| CreateRecordRequest {
            id: Some(id.to_string()),
            kind: RecordKind::Task,
            profile: "task".to_string(),
            title: id.to_string(),
            status: RecordStatus::Todo,
            tags: Vec::new(),
            blocked_by: blockers.into_iter().map(str::to_string).collect(),
            relations: Vec::new(),
            content: b"hello world\n".to_vec(),
            media_type: "text/plain".to_string(),
            provenance: BTreeMap::new(),
            message: "init".to_string(),
            commit_hash: None,
            check_secrets: true,
        };

        store.create_record(mk("task_a", vec![])).expect("create a");
        store
            .create_record(mk("task_b", vec!["task_a"]))
            .expect("create b blocked by a");
        store
            .create_record(mk("task_c", vec!["task_b"]))
            .expect("create c blocked by b");

        // Direct 2-node cycle (a -> b -> a) rejected.
        let direct_cycle = edit_record(
            &store,
            "task_a",
            None,
            EditOptions {
                blocked_by: Some(vec!["task_b".to_string()]),
                ..Default::default()
            },
        )
        .expect_err("direct cycle must fail");
        assert!(direct_cycle.contains("DEPENDENCY_CYCLE"), "got: {direct_cycle}");

        // Transitive 3-node cycle (a -> c -> b -> a) rejected.
        let trans_cycle = edit_record(
            &store,
            "task_a",
            None,
            EditOptions {
                blocked_by: Some(vec!["task_c".to_string()]),
                ..Default::default()
            },
        )
        .expect_err("transitive cycle must fail");
        assert!(trans_cycle.contains("DEPENDENCY_CYCLE"), "got: {trans_cycle}");

        // No-op patch (old == new) rejected without creating rev 2.
        let noop_patch = patch_record(
            &store,
            "task_a",
            "hello",
            "hello",
            false,
            Some(1),
            "noop".to_string(),
            BTreeMap::new(),
        )
        .expect_err("noop patch must fail");
        assert!(noop_patch.contains("PATCH_NOOP"), "got: {noop_patch}");
        assert_eq!(store.get_record("task_a", None).unwrap().revision, 1);

        // No-op rollback to current revision rejected without creating rev 2.
        let noop_rb = rollback_record(
            &store,
            "task_a",
            1,
            Some(1),
            "noop".to_string(),
            BTreeMap::new(),
        )
        .expect_err("noop rollback to current rev must fail");
        assert!(noop_rb.contains("ROLLBACK_NOOP"), "got: {noop_rb}");
        assert_eq!(store.get_record("task_a", None).unwrap().revision, 1);
    }

    #[test]
    fn patch_diff_and_edit_reject_corrupt_disk_blobs_and_archived_mutations() {
        let tmp = TempDirGuard::new("corrupt-and-archive");
        let store = LedgerStore::open(&tmp.path, Some(&tmp.path)).expect("open store");

        let v1 = store
            .create_record(CreateRecordRequest {
                id: Some("doc_guard01".to_string()),
                kind: RecordKind::Doc,
                profile: "wiki".to_string(),
                title: "Guard Test".to_string(),
                status: RecordStatus::Todo,
                tags: vec!["core".to_string()],
                blocked_by: vec![],
                relations: vec![],
                content: b"alpha line\nbeta line\n".to_vec(),
                media_type: "text/markdown".to_string(),
                provenance: BTreeMap::new(),
                message: "init".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect("create v1");

        let v2 = edit_record(
            &store,
            &v1.id,
            Some(b"alpha line\ngamma line\n"),
            EditOptions {
                message: "v2".to_string(),
                check_secrets: true,
                ..Default::default()
            },
        )
        .expect("edit v2");

        // 1. Secret in agent_response is blocked when check_secrets is true.
        let secret_resp = edit_record(
            &store,
            &v1.id,
            None,
            EditOptions {
                agent_response: Some("used https://admin:SuperSecretPass99@api.example.com".to_string()),
                check_secrets: true,
                ..Default::default()
            },
        )
        .expect_err("secret in agent_response must be rejected");
        assert!(secret_resp.to_ascii_lowercase().contains("secret"), "got: {secret_resp}");

        // 2. Corrupt v2 blob in-place (same length!) -> patch, diff, and metadata-only text edit MUST fail!
        let obj2_path = store.object_path(&v2.content_sha256).unwrap();
        let saved_v2 = fs::read(&obj2_path).unwrap();
        let corrupt_v2 = b"CORRUPTED!\ngamma line\n";
        assert_eq!(corrupt_v2.len(), saved_v2.len());
        fs::write(&obj2_path, corrupt_v2).unwrap();

        assert!(
            patch_record(
                &store,
                &v1.id,
                "gamma",
                "delta",
                false,
                Some(2),
                "patch corrupt".to_string(),
                BTreeMap::new(),
            )
            .unwrap_err()
            .contains("sha256 mismatch")
        );
        assert!(
            diff_revisions(&store, &v1.id, Some(1), Some(2))
                .unwrap_err()
                .contains("sha256 mismatch")
        );
        assert!(
            edit_record(
                &store,
                &v1.id,
                None,
                EditOptions {
                    title: Some("New Title".to_string()),
                    ..Default::default()
                },
            )
            .unwrap_err()
            .contains("sha256 mismatch")
        );

        // Restore v2 blob, then corrupt v1 blob (same length!) -> rollback to v1 MUST fail!
        fs::write(&obj2_path, &saved_v2).unwrap();
        let obj1_path = store.object_path(&v1.content_sha256).unwrap();
        let saved_v1 = fs::read(&obj1_path).unwrap();
        let corrupt_v1 = b"CORRUPTED!\nbeta line\n";
        assert_eq!(corrupt_v1.len(), saved_v1.len());
        fs::write(&obj1_path, corrupt_v1).unwrap();
        assert!(
            rollback_record(&store, &v1.id, 1, Some(2), "rb".to_string(), BTreeMap::new())
                .unwrap_err()
                .contains("sha256 mismatch")
        );
        fs::write(&obj1_path, &saved_v1).unwrap();

        // 3. Archive the record -> edit (without unarchiving), patch, and rollback MUST fail with RECORD_ARCHIVED!
        let v3 = edit_record(
            &store,
            &v1.id,
            None,
            EditOptions {
                status: Some(RecordStatus::Archive),
                message: "archive".to_string(),
                ..Default::default()
            },
        )
        .expect("archive v3");
        assert_eq!(v3.status, RecordStatus::Archive);

        assert!(
            edit_record(
                &store,
                &v1.id,
                Some(b"should fail"),
                EditOptions::default(),
            )
            .unwrap_err()
            .contains("RECORD_ARCHIVED")
        );
        assert!(
            patch_record(
                &store,
                &v1.id,
                "gamma",
                "delta",
                false,
                Some(3),
                "patch archived".to_string(),
                BTreeMap::new(),
            )
            .unwrap_err()
            .contains("RECORD_ARCHIVED")
        );
        assert!(
            rollback_record(&store, &v1.id, 1, Some(3), "rb archived".to_string(), BTreeMap::new())
                .unwrap_err()
                .contains("RECORD_ARCHIVED")
        );

        // 4. Explicit unarchive (`status: Some(RecordStatus::Todo)`) succeeds cleanly!
        let v4 = edit_record(
            &store,
            &v1.id,
            None,
            EditOptions {
                status: Some(RecordStatus::Todo),
                message: "unarchive".to_string(),
                ..Default::default()
            },
        )
        .expect("explicit unarchive must succeed");
        assert_eq!(v4.revision, 4);
        assert_eq!(v4.status, RecordStatus::Todo);
    }
}
