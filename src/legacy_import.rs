//! Read-only importer from legacy Python `yylo-ledger` `.juno_task/` directories into `LedgerStore`.
//!
//! Strictly read-only on `juno_task_dir`: never creates, modifies, or deletes files inside `.juno_task/`.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::index::LedgerIndex;
use crate::json::{self, JsonValue};
use crate::store::{BulkImportWriter, LedgerStore};
use crate::types::{
    make_slug, validate_media_type, validate_record_id, RecordKind, RecordRevision, RecordStatus,
    Relation,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub tasks_found: usize,
    pub docs_found: usize,
    pub artifacts_found: usize,
    pub imported: usize,
    pub skipped_existing: usize,
    pub errors: Vec<String>,
}

/// Inspect (when `apply == false`) or import (when `apply == true`) legacy tasks, multi-revision
/// documents, and multi-revision artifacts from a `.juno_task/` directory into `store`.
pub fn import_legacy_juno_task(
    store: &LedgerStore,
    juno_task_dir: &Path,
    apply: bool,
) -> Result<ImportReport, String> {
    if !juno_task_dir.is_dir() {
        return Err(format!(
            "legacy .juno_task directory not found: '{}'",
            juno_task_dir.display()
        ));
    }

    let canon_legacy_root = fs::canonicalize(juno_task_dir).map_err(|e| {
        format!(
            "failed to canonicalize legacy root '{}': {e}",
            juno_task_dir.display()
        )
    })?;

    let lock = if apply {
        store.ensure_layout()?;
        Some(store.acquire_write_lock()?)
    } else {
        None
    };

    // Pre-scan all existing record IDs once (O(N) total instead of O(N^2) per-record shard scans).
    let mut existing_ids = store.scan_existing_record_ids()?;
    let mut bulk_writer = lock.as_ref().map(|g| store.bulk_import_writer(g));
    let mut report = ImportReport::default();

    import_tasks(
        store,
        juno_task_dir,
        &canon_legacy_root,
        apply,
        &mut existing_ids,
        &mut bulk_writer,
        &mut report,
    );
    import_documents(
        store,
        juno_task_dir,
        &canon_legacy_root,
        apply,
        &mut existing_ids,
        &mut bulk_writer,
        &mut report,
    );
    import_artifacts(
        store,
        juno_task_dir,
        &canon_legacy_root,
        apply,
        &mut existing_ids,
        &mut bulk_writer,
        &mut report,
    );

    let wal_written = match bulk_writer {
        Some(writer) => writer.finish()?,
        None => false,
    };

    if apply && wal_written {
        let index = LedgerIndex::open(store)?;
        index.sync_from_wal(store)?;
    }

    Ok(report)
}

enum ExistingCheck {
    NotFound,
    ExactMatch,
    CaseCollision(String),
}

fn check_existing_or_case_collision(
    existing_ids: &HashMap<String, String>,
    id: &str,
) -> ExistingCheck {
    let lower = id.to_ascii_lowercase();
    match existing_ids.get(&lower) {
        Some(existing_id) if existing_id == id => ExistingCheck::ExactMatch,
        Some(existing_id) => ExistingCheck::CaseCollision(existing_id.clone()),
        None => ExistingCheck::NotFound,
    }
}

fn sanitize_legacy_blocked_by(record_id: &str, raw: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for item in raw {
        let trimmed = item.trim();
        if trimmed.is_empty() || trimmed == record_id {
            continue;
        }
        if validate_record_id(trimmed).is_ok() && !out.iter().any(|x| x == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn sanitize_legacy_media_type(raw: &str, default_mt: &str) -> String {
    validate_media_type(raw).unwrap_or_else(|_| default_mt.to_string())
}

fn import_tasks(
    store: &LedgerStore,
    juno_task_dir: &Path,
    canon_legacy_root: &Path,
    apply: bool,
    existing_ids: &mut HashMap<String, String>,
    bulk_writer: &mut Option<BulkImportWriter<'_>>,
    report: &mut ImportReport,
) {
    let tasks_dir = juno_task_dir.join("tasks");
    if !tasks_dir.is_dir() {
        return;
    }

    let mut task_files = collect_files_two_levels(&tasks_dir, "md");
    task_files.sort();

    for path in task_files {
        report.tasks_found += 1;
        match parse_legacy_task(&path, canon_legacy_root) {
            Ok(parsed) => {
                if let Err(e) = validate_record_id(&parsed.id) {
                    report
                        .errors
                        .push(format!("{}: invalid task id: {e}", path.display()));
                    continue;
                }
                match check_existing_or_case_collision(existing_ids, &parsed.id) {
                    ExistingCheck::ExactMatch => {
                        report.skipped_existing += 1;
                        continue;
                    }
                    ExistingCheck::CaseCollision(existing_id) => {
                        report.errors.push(format!(
                            "{}: RECORD_EXISTS: task id '{}' collides case-insensitively with existing record '{}'",
                            path.display(),
                            parsed.id,
                            existing_id
                        ));
                        continue;
                    }
                    ExistingCheck::NotFound => {}
                }

                if !apply {
                    continue;
                }

                let (content_sha256, content_size) =
                    match store.put_object_bulk(parsed.body.as_bytes(), false) {
                        Ok(res) => res,
                        Err(e) => {
                            report
                                .errors
                                .push(format!("{}: failed to store content: {e}", path.display()));
                            continue;
                        }
                    };

                let mut provenance = BTreeMap::new();
                provenance.insert(
                    "legacy_source".to_string(),
                    "juno_task/tasks".to_string(),
                );
                if let Some(rel) = path.strip_prefix(juno_task_dir).ok() {
                    provenance.insert("legacy_path".to_string(), rel.to_string_lossy().into_owned());
                }

                let blocked_by = sanitize_legacy_blocked_by(&parsed.id, parsed.blocked_by);
                let rev = RecordRevision {
                    id: parsed.id.clone(),
                    kind: RecordKind::Task,
                    profile: "task".to_string(),
                    title: parsed.title.clone(),
                    slug: make_slug(&parsed.id, &parsed.title),
                    status: parsed.status,
                    tags: parsed.tags,
                    blocked_by,
                    relations: parsed.relations,
                    revision: 1,
                    content_sha256,
                    content_size,
                    media_type: "text/markdown".to_string(),
                    created_at: parsed.created_at,
                    updated_at: parsed.updated_at,
                    git_head: None,
                    git_ref: None,
                    provenance,
                    message: "imported from legacy .juno_task/tasks".to_string(),
                    commit_hash: parsed.commit_hash,
                    agent_response: parsed.agent_response,
                };

                if let Some(writer) = bulk_writer.as_mut() {
                    match writer.write_record_revisions(&[rev]) {
                        Ok(()) => {
                            existing_ids.insert(parsed.id.to_ascii_lowercase(), parsed.id);
                            report.imported += 1;
                        }
                        Err(e) => report
                            .errors
                            .push(format!("{}: failed to append task revision: {e}", path.display())),
                    }
                }
            }
            Err(e) => {
                report.errors.push(format!("{}: {e}", path.display()));
            }
        }
    }
}

struct MultiRevSpec {
    subdir: &'static str,
    kind: RecordKind,
    label: &'static str,
    legacy_source: &'static str,
    default_media_type: &'static str,
}

fn import_documents(
    store: &LedgerStore,
    juno_task_dir: &Path,
    canon_legacy_root: &Path,
    apply: bool,
    existing_ids: &mut HashMap<String, String>,
    bulk_writer: &mut Option<BulkImportWriter<'_>>,
    report: &mut ImportReport,
) {
    import_multi_rev_json_records(
        store,
        juno_task_dir,
        canon_legacy_root,
        apply,
        existing_ids,
        bulk_writer,
        report,
        MultiRevSpec {
            subdir: "documents",
            kind: RecordKind::Doc,
            label: "doc",
            legacy_source: "juno_task/documents",
            default_media_type: "text/markdown",
        },
    );
}

fn import_artifacts(
    store: &LedgerStore,
    juno_task_dir: &Path,
    canon_legacy_root: &Path,
    apply: bool,
    existing_ids: &mut HashMap<String, String>,
    bulk_writer: &mut Option<BulkImportWriter<'_>>,
    report: &mut ImportReport,
) {
    import_multi_rev_json_records(
        store,
        juno_task_dir,
        canon_legacy_root,
        apply,
        existing_ids,
        bulk_writer,
        report,
        MultiRevSpec {
            subdir: "artifacts",
            kind: RecordKind::Artifact,
            label: "artifact",
            legacy_source: "juno_task/artifacts",
            default_media_type: "application/octet-stream",
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn import_multi_rev_json_records(
    store: &LedgerStore,
    juno_task_dir: &Path,
    canon_legacy_root: &Path,
    apply: bool,
    existing_ids: &mut HashMap<String, String>,
    bulk_writer: &mut Option<BulkImportWriter<'_>>,
    report: &mut ImportReport,
    spec: MultiRevSpec,
) {
    let base_dir = juno_task_dir.join(spec.subdir);
    if !base_dir.is_dir() {
        return;
    }

    let record_dirs = collect_record_dirs_two_levels(&base_dir);
    for rec_dir in record_dirs {
        let rev_files = collect_sorted_json_revisions(&rec_dir);
        if rev_files.is_empty() {
            continue;
        }
        match spec.kind {
            RecordKind::Doc => report.docs_found += 1,
            RecordKind::Artifact => report.artifacts_found += 1,
            RecordKind::Task => report.tasks_found += 1,
        }

        let dir_id = rec_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();

        let mut parsed_revs = Vec::with_capacity(rev_files.len());
        let mut had_error = false;
        for rev_path in &rev_files {
            match parse_legacy_json_record(
                rev_path,
                juno_task_dir,
                canon_legacy_root,
                spec.kind,
                &dir_id,
            ) {
                Ok(parsed) => parsed_revs.push(parsed),
                Err(e) => {
                    report.errors.push(format!("{}: {e}", rev_path.display()));
                    had_error = true;
                    break;
                }
            }
        }
        if had_error || parsed_revs.is_empty() {
            continue;
        }

        let record_id = parsed_revs[0].id.clone();
        if let Err(e) = validate_record_id(&record_id) {
            report.errors.push(format!(
                "{}: invalid {} id: {e}",
                rec_dir.display(),
                spec.label
            ));
            continue;
        }
        if let Some(bad) = parsed_revs.iter().find(|r| r.id != record_id) {
            report.errors.push(format!(
                "{}: inconsistent {} id '{}' (expected '{}')",
                rec_dir.display(),
                spec.label,
                bad.id,
                record_id
            ));
            continue;
        }
        match check_existing_or_case_collision(existing_ids, &record_id) {
            ExistingCheck::ExactMatch => {
                report.skipped_existing += 1;
                continue;
            }
            ExistingCheck::CaseCollision(existing_id) => {
                report.errors.push(format!(
                    "{}: RECORD_EXISTS: {} id '{}' collides case-insensitively with existing record '{}'",
                    rec_dir.display(),
                    spec.label,
                    record_id,
                    existing_id
                ));
                continue;
            }
            ExistingCheck::NotFound => {}
        }

        if !apply {
            continue;
        }

        // Stage all immutable blobs BEFORE writing any revisions so a payload error
        // on a later revision never leaves a half-imported record in the store.
        let mut staged: Vec<RecordRevision> = Vec::with_capacity(parsed_revs.len());
        let mut stage_ok = true;
        let mut last_rev_num = 0u64;
        for (idx, parsed) in parsed_revs.into_iter().enumerate() {
            let (content_sha256, content_size) =
                match store.put_object_bulk(&parsed.content, false) {
                    Ok(res) => res,
                    Err(e) => {
                        report.errors.push(format!(
                            "{}: rev {} failed to store {} payload: {e}",
                            rec_dir.display(),
                            idx + 1,
                            spec.label
                        ));
                        stage_ok = false;
                        break;
                    }
                };

            let rev_num = if parsed.legacy_revision > last_rev_num {
                parsed.legacy_revision
            } else {
                last_rev_num + 1
            };
            last_rev_num = rev_num;

            let mut provenance = parsed.provenance;
            provenance.insert("legacy_source".to_string(), spec.legacy_source.to_string());

            staged.push(RecordRevision {
                id: record_id.clone(),
                kind: spec.kind,
                profile: parsed.profile,
                title: parsed.title,
                slug: parsed.slug,
                status: parsed.status,
                tags: parsed.tags,
                blocked_by: Vec::new(),
                relations: parsed.relations,
                revision: rev_num,
                content_sha256,
                content_size,
                media_type: sanitize_legacy_media_type(&parsed.media_type, spec.default_media_type),
                created_at: parsed.created_at,
                updated_at: parsed.updated_at,
                git_head: parsed.git_head,
                git_ref: parsed.git_ref,
                provenance,
                message: format!(
                    "imported rev {rev_num} from legacy .juno_task/{}",
                    spec.subdir
                ),
                commit_hash: None,
                agent_response: None,
            });
        }

        if !stage_ok {
            continue;
        }

        if let Some(writer) = bulk_writer.as_mut() {
            match writer.write_record_revisions(&staged) {
                Ok(()) => {
                    existing_ids.insert(record_id.to_ascii_lowercase(), record_id);
                    report.imported += 1;
                }
                Err(e) => {
                    report.errors.push(format!(
                        "{}: failed to append {} revisions: {e}",
                        rec_dir.display(),
                        spec.label
                    ));
                }
            }
        }
    }
}

struct ParsedLegacyTask {
    id: String,
    title: String,
    status: RecordStatus,
    tags: Vec<String>,
    blocked_by: Vec<String>,
    relations: Vec<Relation>,
    created_at: String,
    updated_at: String,
    commit_hash: Option<String>,
    body: String,
    agent_response: Option<String>,
}

fn parse_legacy_task(path: &Path, canon_legacy_root: &Path) -> Result<ParsedLegacyTask, String> {
    let raw_bytes = read_contained_legacy_file(canon_legacy_root, path)?;
    let raw = String::from_utf8(raw_bytes)
        .map_err(|e| format!("task file is not valid UTF-8: {e}"))?;
    let (frontmatter, rest) = split_yaml_frontmatter(&raw);

    let fallback_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();

    let id = frontmatter
        .scalars
        .get("id")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or(fallback_id);

    let status = frontmatter
        .scalars
        .get("status")
        .and_then(|s| RecordStatus::parse(s))
        .unwrap_or(RecordStatus::Backlog);

    let now = LedgerStore::now_iso8601();
    let created_at = frontmatter
        .scalars
        .get("created_date")
        .or_else(|| frontmatter.scalars.get("created_at"))
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| now.clone());
    let updated_at = frontmatter
        .scalars
        .get("last_modified")
        .or_else(|| frontmatter.scalars.get("updated_at"))
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| created_at.clone());

    let commit_hash = frontmatter
        .scalars
        .get("commit_hash")
        .filter(|s| !s.is_empty())
        .cloned();

    let mut tags = Vec::new();
    if let Some(ft) = frontmatter.lists.get("feature_tags") {
        tags.extend(ft.iter().cloned());
    }
    if let Some(t) = frontmatter.lists.get("tags") {
        for item in t {
            if !tags.contains(item) {
                tags.push(item.clone());
            }
        }
    }

    let blocked_by = frontmatter
        .lists
        .get("blocked_by")
        .cloned()
        .unwrap_or_default();

    let mut relations = Vec::new();
    if let Some(rel_tasks) = frontmatter.lists.get("related_tasks") {
        for target_id in rel_tasks {
            relations.push(Relation {
                rel_type: "related".to_string(),
                target_id: target_id.clone(),
            });
        }
    }

    let body = extract_marker_block(rest, "<!-- juno:body:start -->", "<!-- juno:body:end -->")
        .unwrap_or_else(|| rest.trim().to_string());
    let agent_response = extract_marker_block(
        rest,
        "<!-- juno:response:start -->",
        "<!-- juno:response:end -->",
    )
    .filter(|s| !s.trim().is_empty());

    let title = frontmatter
        .scalars
        .get("title")
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .or_else(|| infer_title_from_markdown(&body))
        .unwrap_or_else(|| id.clone());

    Ok(ParsedLegacyTask {
        id,
        title,
        status,
        tags,
        blocked_by,
        relations,
        created_at,
        updated_at,
        commit_hash,
        body,
        agent_response,
    })
}

#[derive(Default)]
struct Frontmatter {
    scalars: BTreeMap<String, String>,
    lists: BTreeMap<String, Vec<String>>,
}

fn split_yaml_frontmatter(raw: &str) -> (Frontmatter, &str) {
    let mut fm = Frontmatter::default();
    let trimmed_start = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let Some(after_open) = trimmed_start
        .strip_prefix("---\n")
        .or_else(|| trimmed_start.strip_prefix("---\r\n"))
    else {
        return (fm, trimmed_start);
    };

    let mut offset = 0usize;
    let mut closing_start = None;
    let mut body_start = 0usize;
    for line in after_open.split_inclusive('\n') {
        let stripped = line.trim();
        if stripped == "---" {
            closing_start = Some(offset);
            body_start = offset + line.len();
            break;
        }
        offset += line.len();
    }

    let Some(fm_end) = closing_start else {
        return (fm, trimmed_start);
    };

    let fm_text = &after_open[..fm_end];
    let rest = &after_open[body_start..];
    parse_simple_yaml(fm_text, &mut fm);
    (fm, rest)
}

fn parse_simple_yaml(yaml: &str, fm: &mut Frontmatter) {
    let mut current_list_key: Option<String> = None;

    for raw_line in yaml.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        if let Some(item_raw) = trimmed.strip_prefix("- ") {
            if let Some(ref key) = current_list_key {
                let item = unquote_yaml_scalar(item_raw);
                if !item.is_empty() {
                    fm.lists.entry(key.clone()).or_default().push(item);
                }
            }
            continue;
        }

        // Only process top-level `key: value` lines (no leading indentation).
        if raw_line.starts_with(' ') || raw_line.starts_with('\t') {
            continue;
        }

        if let Some((key_raw, val_raw)) = raw_line.split_once(':') {
            let key = key_raw.trim().to_string();
            let val = val_raw.trim();
            if val.is_empty() {
                current_list_key = Some(key);
            } else if val == "[]" {
                fm.lists.entry(key).or_default();
                current_list_key = None;
            } else if val.starts_with('[') && val.ends_with(']') {
                let inner = &val[1..val.len() - 1];
                let items: Vec<String> = inner
                    .split(',')
                    .map(unquote_yaml_scalar)
                    .filter(|s| !s.is_empty())
                    .collect();
                fm.lists.insert(key, items);
                current_list_key = None;
            } else if val == "{}" {
                current_list_key = None;
            } else {
                let cleaned = unquote_yaml_scalar(val);
                if !cleaned.is_empty() {
                    fm.scalars.insert(key, cleaned);
                }
                current_list_key = None;
            }
        }
    }
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("null") || s == "~" {
        return String::new();
    }
    if s.len() >= 2
        && ((s.starts_with('\'') && s.ends_with('\''))
            || (s.starts_with('"') && s.ends_with('"')))
    {
        return s[1..s.len() - 1].to_string();
    }
    s.to_string()
}

fn extract_marker_block(text: &str, start_marker: &str, end_marker: &str) -> Option<String> {
    let start_idx = text.find(start_marker)?;
    let content_start = start_idx + start_marker.len();
    let tail = &text[content_start..];
    let end_rel = tail.find(end_marker)?;
    Some(tail[..end_rel].trim().to_string())
}

fn infer_title_from_markdown(body: &str) -> Option<String> {
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cleaned = if let Some(rest) = trimmed.strip_prefix("title:") {
            rest.trim()
        } else {
            trimmed.trim_start_matches('#').trim()
        };
        if !cleaned.is_empty() {
            return Some(cleaned.chars().take(160).collect());
        }
    }
    None
}

struct ParsedLegacyJsonRecord {
    id: String,
    profile: String,
    title: String,
    slug: String,
    status: RecordStatus,
    tags: Vec<String>,
    relations: Vec<Relation>,
    legacy_revision: u64,
    media_type: String,
    created_at: String,
    updated_at: String,
    git_head: Option<String>,
    git_ref: Option<String>,
    provenance: BTreeMap<String, String>,
    content: Vec<u8>,
}

fn parse_legacy_json_record(
    json_path: &Path,
    juno_task_dir: &Path,
    canon_legacy_root: &Path,
    kind: RecordKind,
    fallback_id: &str,
) -> Result<ParsedLegacyJsonRecord, String> {
    let raw_bytes = read_contained_legacy_file(canon_legacy_root, json_path)?;
    let raw = String::from_utf8(raw_bytes)
        .map_err(|e| format!("legacy JSON is not valid UTF-8: {e}"))?;
    let val = json::parse(&raw).map_err(|e| format!("invalid JSON: {e}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| "legacy record JSON must be an object".to_string())?;

    let id = obj
        .get("id")
        .and_then(JsonValue::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| fallback_id.to_string());

    let default_profile = match kind {
        RecordKind::Doc => "doc",
        RecordKind::Artifact => "artifact",
        RecordKind::Task => "task",
    };
    let profile = obj
        .get("profile")
        .and_then(JsonValue::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_profile)
        .to_string();

    let title = obj
        .get("title")
        .and_then(JsonValue::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| id.clone());

    let slug = obj
        .get("slug")
        .and_then(JsonValue::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| make_slug(&id, &title));

    let status_raw = obj
        .get("status")
        .and_then(JsonValue::as_str)
        .or_else(|| obj.get("lifecycle").and_then(JsonValue::as_str))
        .unwrap_or("active");
    let status = RecordStatus::parse(status_raw).unwrap_or(RecordStatus::Todo);

    let legacy_revision = obj
        .get("revision")
        .and_then(JsonValue::as_u64)
        .filter(|&r| r >= 1)
        .unwrap_or(1);

    let now = LedgerStore::now_iso8601();
    let created_at = obj
        .get("created_date")
        .or_else(|| obj.get("created_at"))
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| now.clone());
    let updated_at = obj
        .get("last_modified")
        .or_else(|| obj.get("updated_at"))
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| created_at.clone());

    let media_type = obj
        .get("media_type")
        .and_then(JsonValue::as_str)
        .or_else(|| {
            obj.get("payload")
                .and_then(|p| p.get("media_type"))
                .and_then(JsonValue::as_str)
        })
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(if kind == RecordKind::Doc {
            "text/markdown"
        } else {
            "application/octet-stream"
        })
        .to_string();

    let mut tags = Vec::new();
    for key in ["tags", "feature_tags", "aliases"] {
        if let Some(arr) = obj.get(key).and_then(JsonValue::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() && !tags.iter().any(|t| t == trimmed) {
                        tags.push(trimmed.to_string());
                    }
                }
            }
        }
    }

    let mut relations = Vec::new();
    if let Some(arr) = obj.get("relations").and_then(JsonValue::as_array) {
        for item in arr {
            if let Some(robj) = item.as_object() {
                let rel_type = robj
                    .get("rel_type")
                    .or_else(|| robj.get("type"))
                    .or_else(|| robj.get("relation"))
                    .and_then(JsonValue::as_str)
                    .unwrap_or("related")
                    .to_string();
                if let Some(target_id) = robj
                    .get("target_id")
                    .or_else(|| robj.get("target"))
                    .or_else(|| robj.get("id"))
                    .and_then(JsonValue::as_str)
                {
                    if !target_id.trim().is_empty() {
                        relations.push(Relation {
                            rel_type,
                            target_id: target_id.to_string(),
                        });
                    }
                }
            } else if let Some(target_id) = item.as_str() {
                if !target_id.trim().is_empty() {
                    relations.push(Relation {
                        rel_type: "related".to_string(),
                        target_id: target_id.to_string(),
                    });
                }
            }
        }
    }

    let (git_head, git_ref) = extract_legacy_git(obj);
    let provenance = extract_legacy_provenance(obj);
    let content = extract_legacy_payload_bytes(obj, juno_task_dir, canon_legacy_root)?;

    Ok(ParsedLegacyJsonRecord {
        id,
        profile,
        title,
        slug,
        status,
        tags,
        relations,
        legacy_revision,
        media_type,
        created_at,
        updated_at,
        git_head,
        git_ref,
        provenance,
        content,
    })
}

fn extract_legacy_git(obj: &BTreeMap<String, JsonValue>) -> (Option<String>, Option<String>) {
    let repos = obj
        .get("system_metadata")
        .and_then(|sm| sm.get("creation_context"))
        .and_then(|cc| cc.get("git"))
        .and_then(|g| g.get("repositories"))
        .and_then(JsonValue::as_array);

    if let Some(arr) = repos {
        if let Some(first) = arr.first() {
            let head = first
                .get("head_sha")
                .and_then(JsonValue::as_str)
                .map(str::to_string);
            let gref = first
                .get("ref")
                .and_then(JsonValue::as_str)
                .map(str::to_string);
            return (head, gref);
        }
    }
    (None, None)
}

fn extract_legacy_provenance(obj: &BTreeMap<String, JsonValue>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(prov) = obj
        .get("system_metadata")
        .and_then(|sm| sm.get("provenance"))
        .and_then(JsonValue::as_object)
    {
        for (k, v) in prov {
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), s.to_string());
            }
        }
    }
    if let Some(ns) = obj.get("namespace").and_then(JsonValue::as_str) {
        if !ns.trim().is_empty() {
            out.insert("namespace".to_string(), ns.to_string());
        }
    }
    out
}

fn extract_legacy_payload_bytes(
    obj: &BTreeMap<String, JsonValue>,
    juno_task_dir: &Path,
    canon_legacy_root: &Path,
) -> Result<Vec<u8>, String> {
    let Some(payload) = obj.get("payload").and_then(JsonValue::as_object) else {
        // Fallback: top-level `body` or `text` field.
        if let Some(text) = obj
            .get("body")
            .or_else(|| obj.get("text"))
            .and_then(JsonValue::as_str)
        {
            return Ok(text.as_bytes().to_vec());
        }
        return Ok(Vec::new());
    };

    let backend = payload
        .get("backend")
        .and_then(JsonValue::as_str)
        .unwrap_or("");

    // 1. Inline text.
    if let Some(text) = payload.get("text").and_then(JsonValue::as_str) {
        return Ok(text.as_bytes().to_vec());
    }

    // 2. Inline base64.
    for b64_key in ["base64", "data_base64", "content_base64", "bytes_base64"] {
        if let Some(b64) = payload.get(b64_key).and_then(JsonValue::as_str) {
            return decode_base64(b64);
        }
    }

    // 3. Inline structured JSON data.
    if let Some(data_val) = payload.get("data").or_else(|| payload.get("json")) {
        return match data_val {
            JsonValue::Str(s) => Ok(s.as_bytes().to_vec()),
            other => Ok(other.to_json_string().into_bytes()),
        };
    }

    // 4. Local content-addressed object file under `.juno_task/` (symlink-escape checked).
    if let Some(rel_path) = payload.get("path").and_then(JsonValue::as_str) {
        if !is_safe_relative_path(rel_path) {
            return Err(format!(
                "unsafe legacy payload path outside .juno_task: '{rel_path}'"
            ));
        }
        let candidate = juno_task_dir.join(rel_path);
        if candidate.exists() || fs::symlink_metadata(&candidate).is_ok() {
            return read_contained_legacy_file(canon_legacy_root, &candidate);
        }
    }

    if let Some(sha) = payload.get("sha256").and_then(JsonValue::as_str) {
        let lower = sha.to_ascii_lowercase();
        if lower.len() == 64 && lower.bytes().all(|b| b.is_ascii_hexdigit()) {
            let candidate = juno_task_dir
                .join("objects")
                .join("sha256")
                .join(&lower[..2])
                .join(&lower);
            if candidate.exists() || fs::symlink_metadata(&candidate).is_ok() {
                return read_contained_legacy_file(canon_legacy_root, &candidate);
            }
        }
    }

    if backend == "inline" {
        return Ok(Vec::new());
    }

    Err(format!(
        "unable to resolve legacy payload (backend='{backend}')"
    ))
}

fn read_contained_legacy_file(canon_base: &Path, candidate: &Path) -> Result<Vec<u8>, String> {
    let canon_candidate = fs::canonicalize(candidate).map_err(|e| {
        format!(
            "failed to canonicalize legacy local object '{}': {e}",
            candidate.display()
        )
    })?;
    if !canon_candidate.starts_with(canon_base) {
        return Err(format!(
            "legacy local object '{}' escapes legacy root via symlink",
            candidate.display()
        ));
    }
    if !canon_candidate.is_file() {
        return Err(format!(
            "legacy local object '{}' is not a regular file",
            candidate.display()
        ));
    }
    fs::read(&canon_candidate).map_err(|e| {
        format!(
            "failed to read legacy local object '{}': {e}",
            canon_candidate.display()
        )
    })
}

fn is_safe_relative_path(raw: &str) -> bool {
    if raw.is_empty() || raw.starts_with('/') || raw.starts_with('\\') {
        return false;
    }
    Path::new(raw)
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
}

fn collect_files_two_levels(root: &Path, ext: &str) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(shards) = fs::read_dir(root) else {
        return files;
    };
    for shard in shards.flatten() {
        let shard_path = shard.path();
        if shard_path.is_dir() {
            if let Ok(entries) = fs::read_dir(&shard_path) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_file() && p.extension().and_then(|s| s.to_str()) == Some(ext) {
                        files.push(p);
                    }
                }
            }
        } else if shard_path.is_file()
            && shard_path.extension().and_then(|s| s.to_str()) == Some(ext)
        {
            files.push(shard_path);
        }
    }
    files
}

fn collect_record_dirs_two_levels(root: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let Ok(shards) = fs::read_dir(root) else {
        return dirs;
    };
    let mut shard_paths: Vec<PathBuf> = shards
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    shard_paths.sort();

    for shard_path in shard_paths {
        if let Ok(entries) = fs::read_dir(&shard_path) {
            let mut rec_paths: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            rec_paths.sort();
            dirs.extend(rec_paths);
        }
    }
    dirs
}

fn collect_sorted_json_revisions(rec_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(rec_dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    files.sort_by(|a, b| {
        let na = a
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.parse::<u64>().ok());
        let nb = b
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.parse::<u64>().ok());
        match (na, nb) {
            (Some(x), Some(y)) => x.cmp(&y),
            _ => a.cmp(b),
        }
    });
    files
}

/// Pure-Rust RFC 4648 base64 decoder (supports standard and URL-safe alphabets, ignores whitespace).
fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let mut vals = Vec::with_capacity(input.len());
    let mut pad_seen = false;
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            pad_seen = true;
            continue;
        }
        if pad_seen {
            return Err("invalid base64 data after '=' padding".to_string());
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err(format!("invalid base64 byte 0x{b:02x}")),
        };
        vals.push(v);
    }

    if vals.len() % 4 == 1 {
        return Err("invalid base64 length".to_string());
    }

    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    let mut i = 0usize;
    while i + 4 <= vals.len() {
        let n = ((vals[i] as u32) << 18)
            | ((vals[i + 1] as u32) << 12)
            | ((vals[i + 2] as u32) << 6)
            | (vals[i + 3] as u32);
        out.push(((n >> 16) & 0xFF) as u8);
        out.push(((n >> 8) & 0xFF) as u8);
        out.push((n & 0xFF) as u8);
        i += 4;
    }

    let rem = vals.len() - i;
    if rem == 2 {
        let n = ((vals[i] as u32) << 18) | ((vals[i + 1] as u32) << 12);
        out.push(((n >> 16) & 0xFF) as u8);
    } else if rem == 3 {
        let n = ((vals[i] as u32) << 18)
            | ((vals[i + 1] as u32) << 12)
            | ((vals[i + 2] as u32) << 6);
        out.push(((n >> 16) & 0xFF) as u8);
        out.push(((n >> 8) & 0xFF) as u8);
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sha256;
    use crate::types::SearchFilter;
    use std::sync::atomic::{AtomicU64, Ordering};

    static LEGACY_TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

    fn setup_fixture(label: &str) -> (PathBuf, PathBuf, LedgerStore) {
        let seq = LEGACY_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("yylo_legacy_import_test_{label}_{pid}_{seq}"));
        let _ = fs::remove_dir_all(&root);
        let legacy = root.join(".juno_task");
        let ledger = root.join(".yylo-ledger");

        // 1. Legacy task (.juno_task/tasks/3k/3k1kDe.md)
        let task_dir = legacy.join("tasks").join("3k");
        fs::create_dir_all(&task_dir).expect("mkdir tasks");
        fs::write(
            task_dir.join("3k1kDe.md"),
            "---\n\
             id: 3k1kDe\n\
             status: done\n\
             created_date: '2026-08-12T06:13:37.029Z'\n\
             last_modified: '2026-08-12T17:35:28.878Z'\n\
             commit_hash: f3015bf941420025167df406c6fcd8516b67dbbe\n\
             feature_tags:\n\
             - P0\n\
             - rust\n\
             related_tasks:\n\
             - imhy2u\n\
             blocked_by:\n\
             - d9C1c9\n\
             ---\n\n\
             <!-- juno:body:start -->\n\
             title:Implement Legacy Importer\n\n\
             Body content with password=historical_secret_value_123456\n\
             <!-- juno:body:end -->\n\n\
             <!-- juno:response:start -->\n\
             Completed cleanly.\n\
             <!-- juno:response:end -->\n",
        )
        .expect("write task");

        // 2. Legacy document with 2 revisions -> importer should preserve ALL revisions (rev 1 & rev 2).
        let doc_dir = legacy.join("documents").join("y2").join("y2IGdN");
        fs::create_dir_all(&doc_dir).expect("mkdir docs");
        fs::write(
            doc_dir.join("00000001.json"),
            r#"{"id":"y2IGdN","kind":"document","profile":"wiki","title":"Old Wiki","slug":"y2IGdN-old-wiki","lifecycle":"active","media_type":"text/markdown","revision":1,"created_date":"2026-09-01T00:00:00Z","last_modified":"2026-09-01T00:00:00Z","payload":{"backend":"inline","text":"v1 text"}}"#,
        )
        .expect("write doc rev 1");
        fs::write(
            doc_dir.join("00000002.json"),
            r#"{"id":"y2IGdN","kind":"document","profile":"wiki","title":"Sealed Epochs","slug":"y2IGdN-sealed-epochs","lifecycle":"active","media_type":"text/markdown","revision":2,"created_date":"2026-09-01T00:00:00Z","last_modified":"2026-09-07T23:53:49Z","payload":{"backend":"inline","text":"v2 final wiki content"}}"#,
        )
        .expect("write doc rev 2");

        // 3. Legacy artifact with 2 revisions: rev 1 inline base64, rev 2 local SHA-256 object.
        let art_dir = legacy.join("artifacts").join("5r").join("5rejFE");
        fs::create_dir_all(&art_dir).expect("mkdir artifacts");
        fs::write(
            art_dir.join("00000001.json"),
            r#"{"id":"5rejFE","kind":"artifact","profile":"report","title":"Bench Report","slug":"5rejFE-bench-report","lifecycle":"active","media_type":"text/plain","revision":1,"created_date":"2026-09-20T00:00:00Z","last_modified":"2026-09-20T00:00:00Z","payload":{"backend":"inline","base64":"aGVsbG8gdjE="}}"#,
        )
        .expect("write art rev 1");

        let obj_bytes = b"{\"score\":99,\"version\":2}";
        let obj_sha = sha256::sha256_hex(obj_bytes);
        let obj_path = legacy
            .join("objects")
            .join("sha256")
            .join(&obj_sha[..2])
            .join(&obj_sha);
        fs::create_dir_all(obj_path.parent().unwrap()).expect("mkdir obj shard");
        fs::write(&obj_path, obj_bytes).expect("write local obj");

        let rev2_json = format!(
            r#"{{"id":"5rejFE","kind":"artifact","profile":"report","title":"Bench Report v2","slug":"5rejFE-bench-report","lifecycle":"active","media_type":"application/json","revision":2,"created_date":"2026-09-20T00:00:00Z","last_modified":"2026-09-22T12:13:57Z","payload":{{"backend":"local","path":"objects/sha256/{}/{}","sha256":"{}"}}}}"#,
            &obj_sha[..2],
            obj_sha,
            obj_sha
        );
        fs::write(art_dir.join("00000002.json"), rev2_json).expect("write art rev 2");

        let store = LedgerStore::open(&root, Some(&ledger)).expect("open store");
        (root, legacy, store)
    }

    #[test]
    fn base64_decoder_handles_standard_padding_and_urlsafe() {
        assert_eq!(decode_base64("").unwrap(), b"");
        assert_eq!(decode_base64("Zg==").unwrap(), b"f");
        assert_eq!(decode_base64("Zm8=").unwrap(), b"fo");
        assert_eq!(decode_base64("Zm9v").unwrap(), b"foo");
        assert_eq!(decode_base64("aGVsbG8gdjE=\n").unwrap(), b"hello v1");
        assert!(decode_base64("invalid!@#").is_err());
    }

    #[test]
    fn dry_run_apply_and_idempotent_reimport() {
        let (root, legacy, store) = setup_fixture("e2e");

        // Dry-run counts everything without creating ledger directory.
        let dry = import_legacy_juno_task(&store, &legacy, false).expect("dry run");
        assert_eq!(dry.tasks_found, 1);
        assert_eq!(dry.docs_found, 1);
        assert_eq!(dry.artifacts_found, 1);
        assert_eq!(dry.imported, 0);
        assert_eq!(dry.skipped_existing, 0);
        assert!(dry.errors.is_empty(), "dry errors: {:?}", dry.errors);
        assert!(!store.root.exists());

        // Apply imports all 3 records (including historical secret text without rejection).
        let applied = import_legacy_juno_task(&store, &legacy, true).expect("apply");
        assert_eq!(applied.tasks_found, 1);
        assert_eq!(applied.docs_found, 1);
        assert_eq!(applied.artifacts_found, 1);
        assert_eq!(applied.imported, 3);
        assert_eq!(applied.skipped_existing, 0);
        assert!(applied.errors.is_empty(), "apply errors: {:?}", applied.errors);

        // Verify task fields & agent_response.
        let task = store.get_record("3k1kDe", None).expect("get task");
        assert_eq!(task.kind, RecordKind::Task);
        assert_eq!(task.status, RecordStatus::Done);
        assert_eq!(task.title, "Implement Legacy Importer");
        assert_eq!(task.tags, vec!["P0", "rust"]);
        assert_eq!(task.blocked_by, vec!["d9C1c9"]);
        assert_eq!(task.agent_response.as_deref(), Some("Completed cleanly."));

        // Verify doc preserved ALL revisions (rev 1 & rev 2) and latest is rev 2.
        let doc = store.get_record("y2IGdN", None).expect("get doc");
        assert_eq!(doc.kind, RecordKind::Doc);
        assert_eq!(doc.profile, "wiki");
        assert_eq!(doc.title, "Sealed Epochs");
        assert_eq!(doc.revision, 2);
        let doc_bytes = store.read_object(&doc.content_sha256).expect("doc bytes");
        assert_eq!(doc_bytes, b"v2 final wiki content");
        let doc_hist = store.get_history("y2IGdN").expect("doc history");
        assert_eq!(doc_hist.len(), 2);
        assert_eq!(doc_hist[0].revision, 1);
        assert_eq!(doc_hist[0].title, "Old Wiki");
        assert_eq!(
            store.read_object(&doc_hist[0].content_sha256).unwrap(),
            b"v1 text"
        );
        assert_eq!(doc_hist[1].revision, 2);
        assert_eq!(doc_hist[1].title, "Sealed Epochs");
        assert_eq!(
            store.read_object(&doc_hist[1].content_sha256).unwrap(),
            b"v2 final wiki content"
        );

        // Verify artifact preserved BOTH revisions (base64 rev 1 + local object rev 2).
        let art_hist = store.get_history("5rejFE").expect("art history");
        assert_eq!(art_hist.len(), 2);
        assert_eq!(
            store.read_object(&art_hist[0].content_sha256).unwrap(),
            b"hello v1"
        );
        assert_eq!(
            store.read_object(&art_hist[1].content_sha256).unwrap(),
            b"{\"score\":99,\"version\":2}"
        );

        // Verify index was updated in batch and is searchable.
        let index = LedgerIndex::open(&store).expect("open index");
        let hits = index
            .search(
                &store,
                &SearchFilter {
                    query: Some("Sealed Epochs".to_string()),
                    ..Default::default()
                },
            )
            .expect("search imported doc");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "y2IGdN");

        // Re-running apply skips all 3 existing records idempotently.
        let rerun = import_legacy_juno_task(&store, &legacy, true).expect("rerun");
        assert_eq!(rerun.imported, 0);
        assert_eq!(rerun.skipped_existing, 3);
        assert!(rerun.errors.is_empty());

        // Doctor passes cleanly on imported store (1 task + 2 doc revs + 2 artifact revs = 5).
        let doctor = store.doctor().expect("doctor");
        assert!(doctor.errors.is_empty(), "doctor errors: {:?}", doctor.errors);
        assert_eq!(doctor.records_checked, 3);
        assert_eq!(doctor.revisions_checked, 5);

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn blocks_symlink_escape_outside_juno_task() {
        use std::os::unix::fs::symlink;

        let seq = LEGACY_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("yylo_legacy_symlink_test_{pid}_{seq}"));
        let _ = fs::remove_dir_all(&root);

        let legacy = root.join(".juno_task");
        let ledger = root.join(".yylo-ledger");
        let outside_secret = root.join("outside_secret.txt");
        fs::create_dir_all(&legacy).expect("mkdir legacy");
        fs::write(&outside_secret, b"TOP_SECRET_OUTSIDE_FILE").expect("write outside");

        let fake_sha = sha256::sha256_hex(b"TOP_SECRET_OUTSIDE_FILE");
        let obj_dir = legacy.join("objects").join("sha256").join(&fake_sha[..2]);
        fs::create_dir_all(&obj_dir).expect("mkdir obj shard");
        let symlink_path = obj_dir.join(&fake_sha);
        symlink(&outside_secret, &symlink_path).expect("create symlink");

        let art_dir = legacy.join("artifacts").join("es").join("escArt");
        fs::create_dir_all(&art_dir).expect("mkdir artifact");
        let art_json = format!(
            r#"{{"id":"escArt","kind":"artifact","profile":"report","title":"Symlink Escape","lifecycle":"active","media_type":"text/plain","revision":1,"created_date":"2026-09-20T00:00:00Z","last_modified":"2026-09-20T00:00:00Z","payload":{{"backend":"local","path":"objects/sha256/{}/{}","sha256":"{}"}}}}"#,
            &fake_sha[..2],
            fake_sha,
            fake_sha
        );
        fs::write(art_dir.join("00000001.json"), art_json).expect("write artifact json");

        let store = LedgerStore::open(&root, Some(&ledger)).expect("open store");
        let rep = import_legacy_juno_task(&store, &legacy, true).expect("import run");
        assert_eq!(rep.artifacts_found, 1);
        assert_eq!(rep.imported, 0);
        assert_eq!(rep.errors.len(), 1);
        assert!(
            rep.errors[0].contains("escapes legacy root via symlink"),
            "unexpected error: {}",
            rep.errors[0]
        );
        assert!(store.get_record("escArt", None).is_err());

        // Also block symlink escape on legacy task .md and document .json files themselves!
        let task_shard = legacy.join("tasks").join("ex");
        fs::create_dir_all(&task_shard).expect("mkdir task shard");
        symlink(&outside_secret, task_shard.join("exTask.md")).expect("symlink task");

        let doc_dir = legacy.join("documents").join("ex").join("exDoc1");
        fs::create_dir_all(&doc_dir).expect("mkdir doc dir");
        symlink(&outside_secret, doc_dir.join("00000001.json")).expect("symlink doc");

        let rep2 = import_legacy_juno_task(&store, &legacy, true).expect("import run 2");
        assert_eq!(rep2.imported, 0);
        assert_eq!(rep2.errors.len(), 3, "expected 3 symlink escape errors: {:?}", rep2.errors);
        assert!(store.get_record("exTask", None).is_err());
        assert!(store.get_record("exDoc1", None).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_import_sets_0600_permissions_validates_fields_and_catches_case_collisions() {
        let (root, legacy, store) = setup_fixture("perms_and_sanitize");

        // Add a task with self-blocking & bad blocker ID, plus a doc with invalid media_type.
        let bad_task_dir = legacy.join("tasks").join("tb");
        fs::create_dir_all(&bad_task_dir).unwrap();
        fs::write(
            bad_task_dir.join("tbSan01.md"),
            "---\nid: tbSan01\nstatus: todo\nblocked_by:\n- tbSan01\n- ../escape\n- 3k1kDe\n---\nSanitize me\n",
        )
        .unwrap();

        let bad_doc_dir = legacy.join("documents").join("db").join("dbMt01");
        fs::create_dir_all(&bad_doc_dir).unwrap();
        fs::write(
            bad_doc_dir.join("00000001.json"),
            r#"{"id":"dbMt01","kind":"document","profile":"wiki","title":"Bad MT","lifecycle":"active","media_type":"not-a-mime","revision":1,"payload":{"backend":"inline","text":"hello"}}"#,
        )
        .unwrap();

        let rep1 = import_legacy_juno_task(&store, &legacy, true).expect("apply 1");
        assert!(rep1.errors.is_empty(), "errors: {:?}", rep1.errors);
        assert_eq!(rep1.imported, 5);

        // Verify sanitized fields.
        let san_task = store.get_record("tbSan01", None).unwrap();
        assert_eq!(san_task.blocked_by, vec!["3k1kDe".to_string()]);
        let san_doc = store.get_record("dbMt01", None).unwrap();
        assert_eq!(san_doc.media_type, "text/markdown");

        // Verify imported record files are strictly 0o600 on Unix!
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for id in ["3k1kDe", "y2IGdN", "5rejFE", "tbSan01", "dbMt01"] {
                let p = store.record_path(id).unwrap();
                let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "imported record {} must have 0o600 mode", p.display());
            }
        }

        // Second apply must be 100% idempotent (0 imported, 5 skipped, 0 errors, 0 duplicate revs).
        let rep2 = import_legacy_juno_task(&store, &legacy, true).expect("apply 2");
        assert_eq!(rep2.imported, 0);
        assert_eq!(rep2.skipped_existing, 5);
        assert!(rep2.errors.is_empty());
        assert_eq!(store.get_history("5rejFE").unwrap().len(), 2);

        // Case-colliding legacy task (`3K1KDE` vs existing `3k1kDe`) must be reported as RECORD_EXISTS error!
        let col_dir = legacy.join("tasks").join("3K");
        fs::create_dir_all(&col_dir).unwrap();
        fs::write(
            col_dir.join("3K1KDE_collision.md"),
            "---\nid: 3K1KDE\nstatus: todo\n---\nCollision\n",
        )
        .unwrap();
        let rep3 = import_legacy_juno_task(&store, &legacy, true).expect("apply 3");
        assert!(
            rep3.errors.iter().any(|e| e.contains("RECORD_EXISTS")),
            "expected RECORD_EXISTS on case-colliding legacy ID, got: {:?}",
            rep3.errors
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn multi_revision_document_import_preserves_history_and_skips_atomically_on_later_rev_error() {
        let seq = LEGACY_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("yylo_legacy_multirev_doc_{pid}_{seq}"));
        let _ = fs::remove_dir_all(&root);
        let legacy = root.join(".juno_task");
        let ledger = root.join(".yylo-ledger");

        // 1. Valid 3-revision document preserving metadata, provenance, git info, tags, relations.
        let good_dir = legacy.join("documents").join("hs").join("hS8l1L");
        fs::create_dir_all(&good_dir).unwrap();
        fs::write(
            good_dir.join("00000001.json"),
            r#"{"id":"hS8l1L","kind":"document","profile":"wiki","title":"Guide v1","slug":"hS8l1L-guide","lifecycle":"active","media_type":"text/markdown","namespace":"package:@yylo/cli","tags":["v1","docs"],"relations":[{"rel_type":"references","target_id":"3k1kDe"}],"revision":1,"created_date":"2026-09-01T00:00:00Z","last_modified":"2026-09-01T00:00:00Z","system_metadata":{"creation_context":{"git":{"repositories":[{"head_sha":"1111111111111111111111111111111111111111","ref":"refs/heads/main"}]}},"provenance":{"author":"alice"}},"payload":{"backend":"inline","text":"line 1\ninitial draft\n"}}"#,
        )
        .unwrap();
        fs::write(
            good_dir.join("00000002.json"),
            r#"{"id":"hS8l1L","kind":"document","profile":"wiki","title":"Guide v2","slug":"hS8l1L-guide","lifecycle":"active","media_type":"text/markdown","namespace":"package:@yylo/cli","tags":["v2","docs"],"relations":[{"rel_type":"references","target_id":"3k1kDe"}],"revision":2,"created_date":"2026-09-01T00:00:00Z","last_modified":"2026-09-05T12:00:00Z","system_metadata":{"creation_context":{"git":{"repositories":[{"head_sha":"2222222222222222222222222222222222222222","ref":"refs/heads/main"}]}},"provenance":{"author":"bob"}},"payload":{"backend":"inline","text":"line 1\nsecond draft\n"}}"#,
        )
        .unwrap();
        fs::write(
            good_dir.join("00000003.json"),
            r#"{"id":"hS8l1L","kind":"document","profile":"wiki","title":"Guide v3 Final","slug":"hS8l1L-guide-final","lifecycle":"active","media_type":"text/markdown","namespace":"package:@yylo/cli","tags":["v3","docs"],"relations":[{"rel_type":"supersedes","target_id":"oldDoc"}],"revision":5,"created_date":"2026-09-01T00:00:00Z","last_modified":"2026-09-10T18:30:00Z","system_metadata":{"creation_context":{"git":{"repositories":[{"head_sha":"3333333333333333333333333333333333333333","ref":"refs/heads/release"}]}},"provenance":{"author":"carol"}},"payload":{"backend":"inline","text":"line 1\nfinal published text\n"}}"#,
        )
        .unwrap();

        // 2. Broken multi-revision document: rev 1 & rev 2 valid, rev 3 corrupt JSON -> MUST skip atomically!
        let bad_json_dir = legacy.join("documents").join("bd").join("bdDoc1");
        fs::create_dir_all(&bad_json_dir).unwrap();
        fs::write(
            bad_json_dir.join("00000001.json"),
            r#"{"id":"bdDoc1","kind":"document","profile":"wiki","title":"Bad Doc v1","revision":1,"payload":{"backend":"inline","text":"v1 ok"}}"#,
        )
        .unwrap();
        fs::write(
            bad_json_dir.join("00000002.json"),
            r#"{"id":"bdDoc1","kind":"document","profile":"wiki","title":"Bad Doc v2","revision":2,"payload":{"backend":"inline","text":"v2 ok"}}"#,
        )
        .unwrap();
        fs::write(bad_json_dir.join("00000003.json"), "{corrupt json").unwrap();

        // 3. Broken multi-revision document: rev 1 valid, rev 2 has missing local object payload -> MUST skip atomically!
        let bad_payload_dir = legacy.join("documents").join("bp").join("bpDoc2");
        fs::create_dir_all(&bad_payload_dir).unwrap();
        fs::write(
            bad_payload_dir.join("00000001.json"),
            r#"{"id":"bpDoc2","kind":"document","profile":"wiki","title":"Missing Payload v1","revision":1,"payload":{"backend":"inline","text":"v1 ok"}}"#,
        )
        .unwrap();
        fs::write(
            bad_payload_dir.join("00000002.json"),
            r#"{"id":"bpDoc2","kind":"document","profile":"wiki","title":"Missing Payload v2","revision":2,"payload":{"backend":"local","path":"objects/sha256/aa/does_not_exist"}}"#,
        )
        .unwrap();

        let store = LedgerStore::open(&root, Some(&ledger)).expect("open store");
        let rep = import_legacy_juno_task(&store, &legacy, true).expect("apply import");
        assert_eq!(rep.docs_found, 3);
        assert_eq!(rep.imported, 1);
        assert_eq!(rep.errors.len(), 2, "expected 2 errors, got: {:?}", rep.errors);

        // Broken documents must NOT be half-imported!
        assert!(store.get_record("bdDoc1", None).is_err());
        assert!(store.get_record("bpDoc2", None).is_err());
        assert!(!store.record_path("bdDoc1").unwrap().exists());
        assert!(!store.record_path("bpDoc2").unwrap().exists());

        // Valid multi-revision document preserved all 3 revisions with exact metadata and monotonic rev numbers.
        let hist = store.get_history("hS8l1L").expect("doc history");
        assert_eq!(hist.len(), 3);
        assert_eq!(hist[0].revision, 1);
        assert_eq!(hist[0].title, "Guide v1");
        assert_eq!(hist[0].slug, "hS8l1L-guide");
        assert_eq!(hist[0].tags, vec!["v1", "docs"]);
        assert_eq!(hist[0].relations.len(), 1);
        assert_eq!(hist[0].relations[0].target_id, "3k1kDe");
        assert_eq!(
            hist[0].git_head.as_deref(),
            Some("1111111111111111111111111111111111111111")
        );
        assert_eq!(hist[0].git_ref.as_deref(), Some("refs/heads/main"));
        assert_eq!(hist[0].provenance.get("author").map(String::as_str), Some("alice"));
        assert_eq!(
            hist[0].provenance.get("namespace").map(String::as_str),
            Some("package:@yylo/cli")
        );
        assert_eq!(
            hist[0].provenance.get("legacy_source").map(String::as_str),
            Some("juno_task/documents")
        );
        assert_eq!(
            store.read_object(&hist[0].content_sha256).unwrap(),
            b"line 1\ninitial draft\n"
        );

        assert_eq!(hist[1].revision, 2);
        assert_eq!(hist[1].title, "Guide v2");
        assert_eq!(hist[1].updated_at, "2026-09-05T12:00:00Z");
        assert_eq!(hist[1].provenance.get("author").map(String::as_str), Some("bob"));
        assert_eq!(
            store.read_object(&hist[1].content_sha256).unwrap(),
            b"line 1\nsecond draft\n"
        );

        assert_eq!(hist[2].revision, 5);
        assert_eq!(hist[2].title, "Guide v3 Final");
        assert_eq!(hist[2].slug, "hS8l1L-guide-final");
        assert_eq!(hist[2].created_at, "2026-09-01T00:00:00Z");
        assert_eq!(hist[2].updated_at, "2026-09-10T18:30:00Z");
        assert_eq!(hist[2].git_ref.as_deref(), Some("refs/heads/release"));
        assert_eq!(hist[2].relations[0].rel_type, "supersedes");
        assert_eq!(hist[2].relations[0].target_id, "oldDoc");
        assert_eq!(
            store.read_object(&hist[2].content_sha256).unwrap(),
            b"line 1\nfinal published text\n"
        );

        // Diff between rev 1 and rev 5 works cleanly.
        let diff_out =
            crate::revisions::diff_revisions(&store, "hS8l1L", Some(1), Some(5)).expect("diff 1..5");
        assert!(diff_out.contains("-initial draft"));
        assert!(diff_out.contains("+final published text"));

        let doctor = store.doctor().expect("doctor");
        assert!(doctor.errors.is_empty(), "doctor errors: {:?}", doctor.errors);
        assert_eq!(doctor.records_checked, 1);
        assert_eq!(doctor.revisions_checked, 3);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bulk_import_detects_intra_batch_and_cross_kind_case_collisions() {
        let seq = LEGACY_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let root = std::env::temp_dir().join(format!("yylo_legacy_bulk_casecol_{pid}_{seq}"));
        let _ = fs::remove_dir_all(&root);
        let legacy = root.join(".juno_task");
        let ledger = root.join(".yylo-ledger");

        // Two tasks in the SAME bulk import batch with case-colliding IDs (`abCd12` vs `ABCD12`).
        // Use distinct filenames in the same shard so this works on both case-insensitive APFS and Linux.
        let task_shard = legacy.join("tasks").join("ab");
        fs::create_dir_all(&task_shard).unwrap();
        fs::write(
            task_shard.join("01_first.md"),
            "---\nid: abCd12\nstatus: todo\ntitle: First Task\n---\nFirst task body\n",
        )
        .unwrap();
        fs::write(
            task_shard.join("02_collide.md"),
            "---\nid: ABCD12\nstatus: todo\ntitle: Colliding Task\n---\nColliding task body\n",
        )
        .unwrap();

        // A document whose ID (`Abcd12`) collides case-insensitively with task `abCd12` in the same batch.
        let doc_dir = legacy.join("documents").join("ab").join("Abcd12");
        fs::create_dir_all(&doc_dir).unwrap();
        fs::write(
            doc_dir.join("00000001.json"),
            r#"{"id":"Abcd12","kind":"document","profile":"wiki","title":"Colliding Doc","revision":1,"payload":{"backend":"inline","text":"doc text"}}"#,
        )
        .unwrap();

        // An artifact whose ID (`aBcD12`) collides case-insensitively with task `abCd12` in the same batch.
        let art_dir = legacy.join("artifacts").join("ab").join("aBcD12");
        fs::create_dir_all(&art_dir).unwrap();
        fs::write(
            art_dir.join("00000001.json"),
            r#"{"id":"aBcD12","kind":"artifact","profile":"report","title":"Colliding Art","revision":1,"payload":{"backend":"inline","text":"art text"}}"#,
        )
        .unwrap();

        let store = LedgerStore::open(&root, Some(&ledger)).expect("open store");
        let rep = import_legacy_juno_task(&store, &legacy, true).expect("bulk import");
        assert_eq!(rep.tasks_found, 2);
        assert_eq!(rep.docs_found, 1);
        assert_eq!(rep.artifacts_found, 1);
        assert_eq!(rep.imported, 1);
        assert_eq!(
            rep.errors.len(),
            3,
            "expected 3 RECORD_EXISTS case-collision errors, got: {:?}",
            rep.errors
        );
        for err in &rep.errors {
            assert!(
                err.contains("RECORD_EXISTS") && err.contains("abCd12"),
                "unexpected collision error: {err}"
            );
        }

        // Only the canonical first record (`abCd12`) exists and is untouched.
        let rec = store.get_record("abCd12", None).expect("get canonical task");
        assert_eq!(rec.title, "First Task");
        assert!(store.get_record("ABCD12", None).is_err());

        let doctor = store.doctor().expect("doctor");
        assert!(doctor.errors.is_empty(), "doctor errors: {:?}", doctor.errors);
        assert_eq!(doctor.records_checked, 1);
        assert_eq!(doctor.revisions_checked, 1);

        let _ = fs::remove_dir_all(&root);
    }
}
