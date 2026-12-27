//! Incremental SQLite WAL + FTS5 trigram index (`index.sqlite`) for YYLO Ledger v1.
//!
//! Designed for sub-millisecond reads:
//! - Freshness check is a single `stat(wal.jsonl)` comparing file length to `meta.wal_offset`
//!   (zero directory scans on the read path).
//! - Incremental sync seeks directly to `wal_offset`, parses only newly appended lines,
//!   and commits all updates in a single `BEGIN IMMEDIATE ... COMMIT` transaction.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};

use crate::json::{self, revision_from_json, JsonValue};
use crate::sqlite::{escape_fts5_query, SqlParam, SqlRow, SqliteDb};
use crate::store::LedgerStore;
use crate::types::{RecordKind, RecordRevision, RecordStatus, SearchFilter, SearchHit};

const SCHEMA_VERSION: &str = "1";

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS records (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    profile TEXT NOT NULL,
    title TEXT NOT NULL,
    slug TEXT NOT NULL,
    status TEXT NOT NULL,
    status_rank INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    content_sha256 TEXT NOT NULL,
    content_size INTEGER NOT NULL,
    updated_at TEXT NOT NULL,
    tags_json TEXT NOT NULL,
    blocked_by_json TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS record_tags (
    record_id TEXT NOT NULL,
    tag TEXT NOT NULL,
    PRIMARY KEY(record_id, tag)
);

CREATE TABLE IF NOT EXISTS record_deps (
    record_id TEXT NOT NULL,
    blocker_id TEXT NOT NULL,
    PRIMARY KEY(record_id, blocker_id)
);

CREATE VIRTUAL TABLE IF NOT EXISTS record_fts USING fts5(
    record_id UNINDEXED,
    title,
    body,
    tags,
    tokenize='trigram case_sensitive 0'
);

CREATE INDEX IF NOT EXISTS idx_records_kind_rank_updated
    ON records(kind, status_rank, updated_at DESC);

CREATE INDEX IF NOT EXISTS idx_records_slug
    ON records(slug);

CREATE INDEX IF NOT EXISTS idx_record_tags_tag
    ON record_tags(tag, record_id);

CREATE INDEX IF NOT EXISTS idx_record_deps_blocker
    ON record_deps(blocker_id, record_id);
";

const SELECT_HIT_COLS: &str = "
    r.id, r.kind, r.profile, r.title, r.slug, r.status,
    r.revision, r.content_sha256, r.content_size, r.updated_at,
    r.tags_json, r.blocked_by_json
";

pub struct LedgerIndex {
    db: SqliteDb,
}

impl LedgerIndex {
    /// Open (or initialize) `<store.root>/index.sqlite` and verify schema metadata.
    ///
    /// Fast path: when `index.sqlite` already exists and `meta.schema_version == "1"`,
    /// skips all `CREATE TABLE/INDEX IF NOT EXISTS` DDL statements.
    /// Auto-recovers if the disposable derived `index.sqlite` file is corrupted on disk.
    pub fn open(store: &LedgerStore) -> Result<Self, String> {
        let index_path = store.index_path();
        let existed = index_path.exists();
        match Self::open_or_init(&index_path, existed) {
            Ok(idx) => Ok(idx),
            Err(err) if existed && is_sqlite_corruption_error(&err) => {
                remove_index_files(&index_path);
                Self::open_or_init(&index_path, false)
            }
            Err(err) => Err(err),
        }
    }

    fn open_or_init(index_path: &std::path::Path, existed: bool) -> Result<Self, String> {
        let db = SqliteDb::open(index_path)?;
        let idx = Self { db };

        if existed {
            if let Ok(Some(ver)) = idx.get_meta("schema_version") {
                if ver == SCHEMA_VERSION {
                    return Ok(idx);
                }
            }
        }

        idx.db.exec_batch(SCHEMA_SQL)?;
        idx.ensure_meta_defaults()?;
        Ok(idx)
    }

    fn ensure_meta_defaults(&self) -> Result<(), String> {
        let existing_version = self.get_meta("schema_version")?;
        match existing_version.as_deref() {
            Some(v) if v == SCHEMA_VERSION => {}
            Some(_) => {
                // Schema version mismatch: reset derived tables so next sync rebuilds cleanly.
                self.with_tx(|| {
                    self.clear_all_tables_in_tx()?;
                    self.set_meta_in_tx("schema_version", SCHEMA_VERSION)?;
                    self.set_meta_in_tx("wal_offset", "0")?;
                    Ok(())
                })?;
                return Ok(());
            }
            None => {
                self.db.execute(
                    "INSERT OR IGNORE INTO meta(key, value) VALUES ('schema_version', ?1)",
                    &[SqlParam::Text(SCHEMA_VERSION)],
                )?;
            }
        }

        self.db.execute(
            "INSERT OR IGNORE INTO meta(key, value) VALUES ('wal_offset', '0')",
            &[],
        )?;
        Ok(())
    }

    fn get_meta(&self, key: &str) -> Result<Option<String>, String> {
        let rows = self.db.query_rows(
            "SELECT value FROM meta WHERE key = ?1 LIMIT 1",
            &[SqlParam::Text(key)],
            |row| Ok(row.get_text(0)),
        )?;
        Ok(rows.into_iter().flatten().next())
    }

    fn set_meta_in_tx(&self, key: &str, value: &str) -> Result<(), String> {
        self.db.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            &[SqlParam::Text(key), SqlParam::Text(value)],
        )?;
        Ok(())
    }

    fn current_wal_inode(&self) -> Option<String> {
        self.get_meta("wal_inode")
            .ok()
            .flatten()
            .filter(|s| !s.is_empty())
    }

    /// Return the currently recorded `meta.wal_offset` (0 if unset or unparseable).
    pub(crate) fn current_wal_offset(&self) -> u64 {
        self.get_meta("wal_offset")
            .ok()
            .flatten()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
    }

    fn with_tx<T, F>(&self, f: F) -> Result<T, String>
    where
        F: FnOnce() -> Result<T, String>,
    {
        self.db.exec_batch("BEGIN IMMEDIATE;")?;
        match f() {
            Ok(val) => {
                if let Err(commit_err) = self.db.exec_batch("COMMIT;") {
                    let _ = self.db.exec_batch("ROLLBACK;");
                    return Err(commit_err);
                }
                Ok(val)
            }
            Err(err) => {
                let _ = self.db.exec_batch("ROLLBACK;");
                Err(err)
            }
        }
    }

    fn clear_all_tables_in_tx(&self) -> Result<(), String> {
        self.db.exec_batch(
            "DELETE FROM record_tags;
             DELETE FROM record_deps;
             DELETE FROM record_fts;
             DELETE FROM records;",
        )
    }

    fn upsert_revision_in_tx(&self, rev: &RecordRevision, body_text: &str) -> Result<(), String> {
        self.upsert_revision_in_tx_mode(rev, body_text, false)
    }

    fn upsert_revision_in_tx_mode(
        &self,
        rev: &RecordRevision,
        body_text: &str,
        known_new: bool,
    ) -> Result<(), String> {
        let is_update = if known_new {
            false
        } else {
            // Never allow a stale/older revision to overwrite newer indexed state.
            let existing_rev = self
                .db
                .query_rows(
                    "SELECT revision FROM records WHERE id = ?1 LIMIT 1",
                    &[SqlParam::Text(&rev.id)],
                    |row| Ok(row.get_u64(0)),
                )?
                .into_iter()
                .next();
            if let Some(cur_rev) = existing_rev {
                if cur_rev > rev.revision {
                    return Ok(());
                }
                true
            } else {
                false
            }
        };

        let tags_json = encode_str_array_json(&rev.tags);
        let blocked_by_json = encode_str_array_json(&rev.blocked_by);
        let revision_i64 = i64::try_from(rev.revision).unwrap_or(i64::MAX);
        let content_size_i64 = i64::try_from(rev.content_size).unwrap_or(i64::MAX);

        self.db.execute(
            "INSERT INTO records(
                id, kind, profile, title, slug, status, status_rank,
                revision, content_sha256, content_size, updated_at,
                tags_json, blocked_by_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(id) DO UPDATE SET
                kind = excluded.kind,
                profile = excluded.profile,
                title = excluded.title,
                slug = excluded.slug,
                status = excluded.status,
                status_rank = excluded.status_rank,
                revision = excluded.revision,
                content_sha256 = excluded.content_sha256,
                content_size = excluded.content_size,
                updated_at = excluded.updated_at,
                tags_json = excluded.tags_json,
                blocked_by_json = excluded.blocked_by_json",
            &[
                SqlParam::Text(&rev.id),
                SqlParam::Text(rev.kind.as_str()),
                SqlParam::Text(&rev.profile),
                SqlParam::Text(&rev.title),
                SqlParam::Text(&rev.slug),
                SqlParam::Text(rev.status.as_str()),
                SqlParam::Int(rev.status.rank()),
                SqlParam::Int(revision_i64),
                SqlParam::Text(&rev.content_sha256),
                SqlParam::Int(content_size_i64),
                SqlParam::Text(&rev.updated_at),
                SqlParam::Text(&tags_json),
                SqlParam::Text(&blocked_by_json),
            ],
        )?;

        if is_update {
            self.db.execute(
                "DELETE FROM record_tags WHERE record_id = ?1",
                &[SqlParam::Text(&rev.id)],
            )?;
        }
        let unique_tags: BTreeSet<&str> = rev
            .tags
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        for tag in &unique_tags {
            self.db.execute(
                "INSERT OR IGNORE INTO record_tags(record_id, tag) VALUES (?1, ?2)",
                &[SqlParam::Text(&rev.id), SqlParam::Text(tag)],
            )?;
        }

        if is_update {
            self.db.execute(
                "DELETE FROM record_deps WHERE record_id = ?1",
                &[SqlParam::Text(&rev.id)],
            )?;
        }
        let unique_blockers: BTreeSet<&str> = rev
            .blocked_by
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        for blocker in &unique_blockers {
            self.db.execute(
                "INSERT OR IGNORE INTO record_deps(record_id, blocker_id) VALUES (?1, ?2)",
                &[SqlParam::Text(&rev.id), SqlParam::Text(blocker)],
            )?;
        }

        if is_update {
            self.db.execute(
                "DELETE FROM record_fts WHERE record_id = ?1",
                &[SqlParam::Text(&rev.id)],
            )?;
        }
        let mut fts_meta = String::with_capacity(rev.id.len() + rev.slug.len() + 32);
        fts_meta.push_str(&rev.id);
        fts_meta.push(' ');
        fts_meta.push_str(&rev.slug);
        for tag in unique_tags {
            fts_meta.push(' ');
            fts_meta.push_str(tag);
        }
        self.db.execute(
            "INSERT INTO record_fts(record_id, title, body, tags) VALUES (?1, ?2, ?3, ?4)",
            &[
                SqlParam::Text(&rev.id),
                SqlParam::Text(&rev.title),
                SqlParam::Text(body_text),
                SqlParam::Text(&fts_meta),
            ],
        )?;

        Ok(())
    }

    /// Incrementally synchronize `index.sqlite` against `wal.jsonl`.
    ///
    /// Performs a single `stat(wal.jsonl)` check when already up to date (zero directory scans).
    /// Returns the number of WAL revision lines applied.
    pub fn sync_from_wal(&self, store: &LedgerStore) -> Result<usize, String> {
        let wal_path = store.wal_path();
        const MAX_SYNC_RETRIES: usize = 4;

        for _attempt in 0..MAX_SYNC_RETRIES {
            let wal_meta = fs::metadata(&wal_path).ok();
            let wal_size = wal_meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let live_wal_inode = wal_meta.as_ref().and_then(metadata_inode_tag);
            let current_offset = self.current_wal_offset();
            let recorded_inode = self.current_wal_inode();

            let inode_changed = match (live_wal_inode.as_deref(), recorded_inode.as_deref()) {
                (Some(live), Some(rec)) => live != rec,
                _ => false,
            };

            if wal_size == current_offset && !inode_changed {
                return Ok(0);
            }

            let (start_offset, needs_reset) = if wal_size < current_offset || inode_changed {
                (0u64, true)
            } else {
                (current_offset, false)
            };

            if wal_size == 0 {
                if needs_reset {
                    let committed = self.with_tx(|| {
                        let live_offset = self.current_wal_offset();
                        if live_offset != current_offset {
                            return Ok(false);
                        }
                        self.clear_all_tables_in_tx()?;
                        self.set_meta_in_tx("wal_offset", "0")?;
                        self.set_meta_in_tx(
                            "wal_inode",
                            live_wal_inode.as_deref().unwrap_or(""),
                        )?;
                        Ok(true)
                    })?;
                    if !committed {
                        continue;
                    }
                }
                return Ok(0);
            }

            let mut file = File::open(&wal_path)
                .map_err(|e| format!("failed to open WAL '{}': {e}", wal_path.display()))?;
            if start_offset > 0 {
                file.seek(SeekFrom::Start(start_offset))
                    .map_err(|e| format!("failed to seek WAL to {start_offset}: {e}"))?;
            }

            let mut reader = BufReader::new(file);
            let mut pos = start_offset;
            let mut applied_lines = 0usize;
            let mut latest_by_id: BTreeMap<String, RecordRevision> = BTreeMap::new();
            let mut raw_buf: Vec<u8> = Vec::new();

            loop {
                raw_buf.clear();
                let bytes_read = reader
                    .read_until(b'\n', &mut raw_buf)
                    .map_err(|e| format!("failed to read WAL '{}': {e}", wal_path.display()))?;
                if bytes_read == 0 {
                    break;
                }
                // Partial write recovery: stop before UTF-8 decoding if trailing line has no '\n'.
                if !raw_buf.ends_with(b"\n") {
                    break;
                }
                let line_str = std::str::from_utf8(&raw_buf).map_err(|e| {
                    format!(
                        "non-UTF-8 WAL line at byte offset {pos} in '{}': {e}",
                        wal_path.display()
                    )
                })?;
                let trimmed = line_str.trim();
                if trimmed.is_empty() {
                    pos = pos.saturating_add(bytes_read as u64);
                    continue;
                }
                let rev = revision_from_json(trimmed).map_err(|err| {
                    format!(
                        "corrupt WAL line at byte offset {pos} in '{}': {err}",
                        wal_path.display()
                    )
                })?;
                pos = pos.saturating_add(bytes_read as u64);
                applied_lines += 1;
                let should_insert = match latest_by_id.get(&rev.id) {
                    Some(existing) => rev.revision >= existing.revision,
                    None => true,
                };
                if should_insert {
                    latest_by_id.insert(rev.id.clone(), rev);
                }
            }

            if !needs_reset && pos == start_offset {
                return Ok(0);
            }

            if latest_by_id.len() >= 64 {
                // Use a larger page cache and in-memory temp storage during bulk WAL sync
                // so FTS5 trigram indexing does not thrash SQLite's default 2 MiB cache.
                let _ = self
                    .db
                    .exec_batch("PRAGMA cache_size = -65536; PRAGMA temp_store = MEMORY;");
            }

            let offset_str = pos.to_string();
            let outcome = self.with_tx(|| {
                // Re-check live offset under BEGIN IMMEDIATE write lock: if another writer
                // concurrently synced or reset the index, do NOT overwrite/rewind its state —
                // retry cleanly against the new live offset!
                let live_offset = self.current_wal_offset();
                if live_offset != current_offset {
                    return Ok(None);
                }
                if needs_reset {
                    self.clear_all_tables_in_tx()?;
                }
                let table_empty = needs_reset
                    || self
                        .db
                        .query_rows("SELECT 1 FROM records LIMIT 1", &[], |_| Ok(()))?
                        .is_empty();
                for rev in latest_by_id.values() {
                    let body_text = store
                        .read_body_text_preview(&rev.content_sha256, &rev.media_type)
                        .unwrap_or_default();
                    self.upsert_revision_in_tx_mode(rev, &body_text, table_empty)?;
                }
                self.set_meta_in_tx("wal_offset", &offset_str)?;
                if let Some(ref ino) = live_wal_inode {
                    self.set_meta_in_tx("wal_inode", ino)?;
                }
                Ok(Some(applied_lines))
            })?;

            if let Some(committed_lines) = outcome {
                return Ok(committed_lines);
            }
        }

        Ok(0)
    }

    /// Upsert a single revision and advance `meta.wal_offset` in one SQLite transaction.
    pub fn upsert_revision(
        &self,
        rev: &RecordRevision,
        body_text: &str,
        wal_offset: u64,
    ) -> Result<(), String> {
        let offset_str = wal_offset.to_string();
        self.with_tx(|| {
            self.upsert_revision_in_tx(rev, body_text)?;
            self.set_meta_in_tx("wal_offset", &offset_str)?;
            Ok(())
        })
    }

    /// Contiguity-checked fast-path upsert: verifies `meta.wal_offset == wal_before` and
    /// `wal_after > wal_before` inside `BEGIN IMMEDIATE` before upserting and advancing
    /// `wal_offset = wal_after`. If the WAL is non-contiguous (e.g. another writer appended
    /// first or the index was rebuilt), commits nothing and falls back to `sync_from_wal`.
    pub fn upsert_revision_checked(
        &self,
        store: &LedgerStore,
        rev: &RecordRevision,
        body_text: &str,
        wal_before: u64,
        wal_after: u64,
    ) -> Result<(), String> {
        let offset_str = wal_after.to_string();
        let live_wal_inode = fs::metadata(store.wal_path())
            .ok()
            .as_ref()
            .and_then(metadata_inode_tag);
        let fast_applied = self.with_tx(|| {
            let live_offset = self.current_wal_offset();
            let recorded_inode = self.current_wal_inode();
            let inode_ok = match (live_wal_inode.as_deref(), recorded_inode.as_deref()) {
                (Some(live), Some(rec)) => live == rec,
                _ => true,
            };
            if live_offset == wal_before && wal_after > wal_before && inode_ok {
                self.upsert_revision_in_tx(rev, body_text)?;
                self.set_meta_in_tx("wal_offset", &offset_str)?;
                if let Some(ref ino) = live_wal_inode {
                    self.set_meta_in_tx("wal_inode", ino)?;
                }
                Ok(true)
            } else {
                Ok(false)
            }
        })?;

        if !fast_applied {
            self.sync_from_wal(store)?;
        }
        Ok(())
    }

    /// Search records using FTS5 trigram matching (with transparent `LIKE` fallback for
    /// 1-2 char tokens), structured filters, and canonical ordering (`status_rank ASC, updated_at DESC`).
    pub fn search(
        &self,
        store: &LedgerStore,
        filter: &SearchFilter,
    ) -> Result<Vec<SearchHit>, String> {
        self.sync_from_wal(store)?;

        if filter.limit == 0 {
            return Ok(Vec::new());
        }

        let mut clauses: Vec<String> = Vec::new();
        let mut param_kinds: Vec<OwnedParam> = Vec::new();

        if let Some(kind) = filter.kind {
            param_kinds.push(OwnedParam::Text(kind.as_str().to_string()));
            clauses.push(format!("r.kind = ?{}", param_kinds.len()));
        }
        if let Some(ref profile) = filter.profile {
            let trimmed = profile.trim();
            if !trimmed.is_empty() {
                param_kinds.push(OwnedParam::Text(trimmed.to_string()));
                clauses.push(format!("r.profile = ?{}", param_kinds.len()));
            }
        }
        if let Some(status) = filter.status {
            param_kinds.push(OwnedParam::Text(status.as_str().to_string()));
            clauses.push(format!("r.status = ?{}", param_kinds.len()));
        } else if !filter.include_archived {
            clauses.push("r.status != 'archive'".to_string());
        }
        if let Some(ref tag) = filter.tag {
            let trimmed = tag.trim();
            if !trimmed.is_empty() {
                param_kinds.push(OwnedParam::Text(trimmed.to_string()));
                clauses.push(format!(
                    "EXISTS (SELECT 1 FROM record_tags rt WHERE rt.record_id = r.id AND rt.tag = ?{})",
                    param_kinds.len()
                ));
            }
        }

        if let Some(ref raw_query) = filter.query {
            let had_non_ws = !raw_query.trim().is_empty();
            // Strip embedded NUL bytes BEFORE measuring token lengths so a NUL-padded
            // 1-2 char token (e.g. "p0\0") routes to LIKE fallback instead of FTS5 trigram.
            let cleaned_query: std::borrow::Cow<'_, str> = if raw_query.contains('\0') {
                std::borrow::Cow::Owned(raw_query.replace('\0', ""))
            } else {
                std::borrow::Cow::Borrowed(raw_query.as_str())
            };
            let tokens: Vec<&str> = cleaned_query
                .split_whitespace()
                .filter(|t| !t.is_empty())
                .collect();
            if had_non_ws && tokens.is_empty() {
                return Ok(Vec::new());
            }
            if !tokens.is_empty() {
                // Split into trigram-eligible (>= 3 chars) tokens that use the fast FTS5
                // trigram index AND short (1-2 char) tokens filtered via full-Unicode
                // `INSTR(yylo_lower(...), ?) > 0` (immune to LIKE metacharacters & ASCII-only LOWER).
                let mut trigram_tokens: Vec<&str> = Vec::new();
                let mut short_tokens: Vec<&str> = Vec::new();
                for tok in tokens {
                    if tok.chars().count() >= 3 {
                        trigram_tokens.push(tok);
                    } else {
                        short_tokens.push(tok);
                    }
                }
                if !trigram_tokens.is_empty() {
                    let fts_expr = escape_fts5_query(&trigram_tokens.join(" "));
                    if !fts_expr.is_empty() {
                        param_kinds.push(OwnedParam::Text(fts_expr));
                        let fts_idx = param_kinds.len();
                        clauses.push(format!(
                            "r.id IN (SELECT record_id FROM record_fts WHERE record_fts MATCH ?{fts_idx})"
                        ));
                    }
                }
                for tok in short_tokens {
                    let needle = tok.to_lowercase();
                    param_kinds.push(OwnedParam::Text(needle));
                    let idx = param_kinds.len();
                    clauses.push(format!(
                        "(INSTR(yylo_lower(r.title), ?{idx}) > 0 \
                          OR INSTR(yylo_lower(r.slug), ?{idx}) > 0 \
                          OR INSTR(yylo_lower(r.id), ?{idx}) > 0 \
                          OR EXISTS (SELECT 1 FROM record_tags rt WHERE rt.record_id = r.id AND INSTR(yylo_lower(rt.tag), ?{idx}) > 0) \
                          OR EXISTS (SELECT 1 FROM record_fts f WHERE f.record_id = r.id AND INSTR(yylo_lower(f.body), ?{idx}) > 0))"
                    ));
                }
            }
        }

        let limit_i64 = i64::try_from(filter.limit).unwrap_or(i64::MAX);
        param_kinds.push(OwnedParam::Int(limit_i64));
        let limit_idx = param_kinds.len();

        let mut sql = format!("SELECT {SELECT_HIT_COLS} FROM records r");
        if !clauses.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&clauses.join(" AND "));
        }
        sql.push_str(&format!(
            " ORDER BY r.status_rank ASC, r.updated_at DESC, r.id ASC LIMIT ?{limit_idx}"
        ));

        // Borrow into SqlParam slice.
        let params: Vec<SqlParam<'_>> = param_kinds
            .iter()
            .map(|p| match p {
                OwnedParam::Int(n) => SqlParam::Int(*n),
                OwnedParam::Text(s) => SqlParam::Text(s.as_str()),
            })
            .collect();

        self.db.query_rows(&sql, &params, row_to_search_hit)
    }

    /// List tasks in `backlog` or `todo` that have no open (non-`done`, non-`archive`) blockers.
    pub fn list_ready_tasks(
        &self,
        store: &LedgerStore,
        tag: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SearchHit>, String> {
        self.sync_from_wal(store)?;

        if limit == 0 {
            return Ok(Vec::new());
        }
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);

        if let Some(t) = tag.map(str::trim).filter(|s| !s.is_empty()) {
            let sql = format!(
                "SELECT {SELECT_HIT_COLS}
                 FROM records r
                 WHERE r.kind = 'task'
                   AND r.status IN ('backlog', 'todo')
                   AND EXISTS (SELECT 1 FROM record_tags rt WHERE rt.record_id = r.id AND rt.tag = ?1)
                   AND NOT EXISTS (
                       SELECT 1 FROM record_deps d
                       LEFT JOIN records b ON b.id = d.blocker_id
                       WHERE d.record_id = r.id
                         AND (b.id IS NULL OR b.status NOT IN ('done', 'archive'))
                   )
                 ORDER BY r.status_rank ASC, r.updated_at DESC, r.id ASC
                 LIMIT ?2"
            );
            self.db.query_rows(
                &sql,
                &[SqlParam::Text(t), SqlParam::Int(limit_i64)],
                row_to_search_hit,
            )
        } else {
            let sql = format!(
                "SELECT {SELECT_HIT_COLS}
                 FROM records r
                 WHERE r.kind = 'task'
                   AND r.status IN ('backlog', 'todo')
                   AND NOT EXISTS (
                       SELECT 1 FROM record_deps d
                       LEFT JOIN records b ON b.id = d.blocker_id
                       WHERE d.record_id = r.id
                         AND (b.id IS NULL OR b.status NOT IN ('done', 'archive'))
                   )
                 ORDER BY r.status_rank ASC, r.updated_at DESC, r.id ASC
                 LIMIT ?1"
            );
            self.db
                .query_rows(&sql, &[SqlParam::Int(limit_i64)], row_to_search_hit)
        }
    }

    /// Resolve a slug (or exact ID) to its canonical record ID via the SQLite index.
    pub fn find_id_by_slug(
        &self,
        store: &LedgerStore,
        slug: &str,
    ) -> Result<Option<String>, String> {
        self.sync_from_wal(store)?;
        let rows = self.db.query_rows(
            "SELECT id FROM records WHERE slug = ?1 OR id = ?1 LIMIT 1",
            &[SqlParam::Text(slug)],
            |row| Ok(row.get_text(0)),
        )?;
        Ok(rows.into_iter().flatten().next())
    }

    /// List all records whose `blocked_by` includes `blocker_id`.
    pub fn list_dependents(
        &self,
        store: &LedgerStore,
        blocker_id: &str,
    ) -> Result<Vec<SearchHit>, String> {
        self.sync_from_wal(store)?;
        let sql = format!(
            "SELECT {SELECT_HIT_COLS}
             FROM records r
             INNER JOIN record_deps d ON d.record_id = r.id
             WHERE d.blocker_id = ?1
             ORDER BY r.status_rank ASC, r.updated_at DESC, r.id ASC"
        );
        self.db
            .query_rows(&sql, &[SqlParam::Text(blocker_id)], row_to_search_hit)
    }

    /// Count records grouped by status, optionally filtered by `RecordKind`.
    pub fn status_counts(
        &self,
        store: &LedgerStore,
        kind: Option<RecordKind>,
    ) -> Result<BTreeMap<String, i64>, String> {
        self.sync_from_wal(store)?;
        let rows = match kind {
            Some(k) => self.db.query_rows(
                "SELECT status, COUNT(*) FROM records WHERE kind = ?1 GROUP BY status",
                &[SqlParam::Text(k.as_str())],
                |row| Ok((row.get_text(0).unwrap_or_default(), row.get_i64(1))),
            )?,
            None => self.db.query_rows(
                "SELECT status, COUNT(*) FROM records GROUP BY status",
                &[],
                |row| Ok((row.get_text(0).unwrap_or_default(), row.get_i64(1))),
            )?,
        };
        let mut counts = BTreeMap::new();
        for (status, count) in rows {
            if !status.is_empty() {
                counts.insert(status, count);
            }
        }
        Ok(counts)
    }
}

fn is_sqlite_corruption_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("not a database")
        || lower.contains("malformed")
        || lower.contains("corrupt")
        || lower.contains("encrypted")
}

fn remove_index_files(index_path: &std::path::Path) {
    let _ = fs::remove_file(index_path);
    let mut wal = index_path.as_os_str().to_os_string();
    wal.push("-wal");
    let _ = fs::remove_file(std::path::PathBuf::from(wal));
    let mut shm = index_path.as_os_str().to_os_string();
    shm.push("-shm");
    let _ = fs::remove_file(std::path::PathBuf::from(shm));
}

enum OwnedParam {
    Int(i64),
    Text(String),
}

fn encode_str_array_json(items: &[String]) -> String {
    JsonValue::Array(items.iter().cloned().map(JsonValue::Str).collect()).to_json_string()
}

fn decode_str_array_json(raw: &str) -> Vec<String> {
    match json::parse(raw) {
        Ok(JsonValue::Array(items)) => items
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

fn metadata_inode_tag(meta: &fs::Metadata) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(format!("{}:{}", meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

fn row_to_search_hit(row: &SqlRow<'_>) -> Result<SearchHit, String> {
    let id = row.get_text(0).unwrap_or_default();
    let kind_raw = row.get_text(1).unwrap_or_default();
    let kind = RecordKind::parse(&kind_raw)
        .ok_or_else(|| format!("unknown kind '{kind_raw}' in index for '{id}'"))?;
    let profile = row.get_text(2).unwrap_or_default();
    let title = row.get_text(3).unwrap_or_default();
    let slug = row.get_text(4).unwrap_or_default();
    let status_raw = row.get_text(5).unwrap_or_default();
    let status = RecordStatus::parse(&status_raw)
        .ok_or_else(|| format!("unknown status '{status_raw}' in index for '{id}'"))?;
    let revision = row.get_u64(6);
    let content_sha256 = row.get_text(7).unwrap_or_default();
    let content_size = row.get_u64(8);
    let updated_at = row.get_text(9).unwrap_or_default();
    let tags_json = row.get_text(10).unwrap_or_default();
    let blocked_by_json = row.get_text(11).unwrap_or_default();

    Ok(SearchHit {
        id,
        kind,
        profile,
        title,
        slug,
        status,
        revision,
        content_sha256,
        content_size,
        updated_at,
        tags: decode_str_array_json(&tags_json),
        blocked_by: decode_str_array_json(&blocked_by_json),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::CreateRecordRequest;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static IDX_TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

    fn make_temp_store(label: &str) -> (PathBuf, LedgerStore) {
        let seq = IDX_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("yylo_ledger_idx_test_{label}_{pid}_{seq}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        let ledger_dir = dir.join(".yylo-ledger");
        let store = LedgerStore::open(&dir, Some(&ledger_dir)).expect("open store");
        store.ensure_layout().expect("ensure layout");
        (dir, store)
    }

    fn req_task(
        id: Option<&str>,
        title: &str,
        status: RecordStatus,
        tags: &[&str],
        blocked_by: &[&str],
        body: &str,
    ) -> CreateRecordRequest {
        CreateRecordRequest {
            id: id.map(str::to_string),
            kind: RecordKind::Task,
            profile: "task".to_string(),
            title: title.to_string(),
            status,
            tags: tags.iter().map(|s| s.to_string()).collect(),
            blocked_by: blocked_by.iter().map(|s| s.to_string()).collect(),
            relations: vec![],
            content: body.as_bytes().to_vec(),
            media_type: "text/markdown".to_string(),
            provenance: BTreeMap::new(),
            message: "test".to_string(),
            commit_hash: None,
            check_secrets: true,
        }
    }

    #[test]
    fn incremental_wal_sync_fts5_short_queries_and_filters() {
        let (dir, store) = make_temp_store("search");

        let t1 = store
            .create_record(req_task(
                Some("task_alpha1"),
                "Build SQLite FTS5 Trigram Engine",
                RecordStatus::InProgress,
                &["p0", "rust"],
                &[],
                "Sub-millisecond search using trigram tokenizer.",
            ))
            .expect("create t1");

        let t2 = store
            .create_record(req_task(
                Some("task_beta02"),
                "Archive Old Pipeline",
                RecordStatus::Archive,
                &["legacy"],
                &[],
                "Historical cleanup notes.",
            ))
            .expect("create t2");

        let d1 = store
            .create_record(CreateRecordRequest {
                id: Some("doc_wiki01".to_string()),
                kind: RecordKind::Doc,
                profile: "wiki".to_string(),
                title: "Architecture Guide".to_string(),
                status: RecordStatus::Todo,
                tags: vec!["q9".to_string(), "docs".to_string()],
                blocked_by: vec![],
                relations: vec![],
                content: b"Detailed notes on atomic object storage.".to_vec(),
                media_type: "text/markdown".to_string(),
                provenance: BTreeMap::new(),
                message: "init".to_string(),
                commit_hash: None,
                check_secrets: true,
            })
            .expect("create d1");

        let index = LedgerIndex::open(&store).expect("open index");
        // Freshness check returns 0 when already caught up.
        assert_eq!(index.sync_from_wal(&store).expect("noop sync"), 0);

        // Trigram FTS5 search matches substring inside body.
        let hits = index
            .search(
                &store,
                &SearchFilter {
                    query: Some("trigram".to_string()),
                    ..Default::default()
                },
            )
            .expect("fts search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, t1.id);

        // Search by exact or partial record ID also matches (even though record_id is UNINDEXED in FTS).
        let id_hits = index
            .search(
                &store,
                &SearchFilter {
                    query: Some("task_alpha1".to_string()),
                    ..Default::default()
                },
            )
            .expect("search by id");
        assert_eq!(id_hits.len(), 1);
        assert_eq!(id_hits[0].id, t1.id);

        let partial_id_hits = index
            .search(
                &store,
                &SearchFilter {
                    query: Some("alpha1".to_string()),
                    ..Default::default()
                },
            )
            .expect("search by partial id");
        assert_eq!(partial_id_hits.len(), 1);
        assert_eq!(partial_id_hits[0].id, t1.id);

        // Short 2-char query ("p0" and "ui") uses LIKE fallback cleanly!
        let short_hits = index
            .search(
                &store,
                &SearchFilter {
                    query: Some("p0".to_string()),
                    ..Default::default()
                },
            )
            .expect("short search");
        assert_eq!(short_hits.len(), 1);
        assert_eq!(short_hits[0].id, t1.id);

        let short_q9 = index
            .search(
                &store,
                &SearchFilter {
                    query: Some("q9".to_string()),
                    ..Default::default()
                },
            )
            .expect("short q9 search");
        assert_eq!(short_q9.len(), 1);
        assert_eq!(short_q9[0].id, d1.id);

        // Archived excluded by default, included with include_archived=true.
        let active_all = index
            .search(&store, &SearchFilter::default())
            .expect("active");
        assert_eq!(active_all.len(), 2);

        let with_archived = index
            .search(
                &store,
                &SearchFilter {
                    include_archived: true,
                    ..Default::default()
                },
            )
            .expect("with archived");
        assert_eq!(with_archived.len(), 3);
        assert!(with_archived.iter().any(|h| h.id == t2.id));

        // Status counts.
        let task_counts = index
            .status_counts(&store, Some(RecordKind::Task))
            .expect("task counts");
        assert_eq!(task_counts.get("in_progress"), Some(&1));
        assert_eq!(task_counts.get("archive"), Some(&1));

        // Delete index.sqlite and verify full rebuild from wal.jsonl in one sync!
        drop(index);
        fs::remove_file(store.index_path()).expect("remove index.sqlite");
        let rebuilt = LedgerIndex::open(&store).expect("reopen index");
        let applied = rebuilt.sync_from_wal(&store).expect("rebuild from wal");
        assert_eq!(applied, 3);
        assert_eq!(
            rebuilt
                .find_id_by_slug(&store, &d1.slug)
                .expect("find slug"),
            Some(d1.id.clone())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ready_tasks_and_dependents_graph() {
        let (dir, store) = make_temp_store("deps");

        let blocker = store
            .create_record(req_task(
                Some("task_block1"),
                "Foundational Task",
                RecordStatus::Todo,
                &["core"],
                &[],
                "Must finish first.",
            ))
            .expect("blocker");

        let blocked = store
            .create_record(req_task(
                Some("task_child1"),
                "Dependent Task",
                RecordStatus::Todo,
                &["core"],
                &["task_block1"],
                "Waits on blocker.",
            ))
            .expect("blocked");

        let index = LedgerIndex::open(&store).expect("open index");

        // Initially only blocker is ready.
        let ready1 = index
            .list_ready_tasks(&store, Some("core"), 20)
            .expect("ready 1");
        assert_eq!(ready1.len(), 1);
        assert_eq!(ready1[0].id, blocker.id);

        // Dependents lookup finds blocked child.
        let deps = index
            .list_dependents(&store, &blocker.id)
            .expect("dependents");
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].id, blocked.id);

        // Mark blocker done -> child becomes ready!
        let mut done_rev = blocker.clone();
        done_rev.revision = 2;
        done_rev.status = RecordStatus::Done;
        done_rev.updated_at = LedgerStore::now_iso8601();
        store
            .append_revision(&done_rev, "Must finish first.")
            .expect("mark done");

        let ready2 = index
            .list_ready_tasks(&store, None, 20)
            .expect("ready 2");
        assert_eq!(ready2.len(), 1);
        assert_eq!(ready2[0].id, blocked.id);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_wal_tail_is_ignored_until_newline_completes() {
        use std::io::Write;
        let (dir, store) = make_temp_store("partial_wal");

        let t1 = store
            .create_record(req_task(
                Some("task_part01"),
                "Complete Record",
                RecordStatus::Todo,
                &[],
                &[],
                "ok",
            ))
            .expect("create t1");

        // Append an incomplete non-newline-terminated (and non-UTF-8!) partial write to WAL.
        let wal_before_partial = fs::metadata(store.wal_path()).unwrap().len();
        {
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(store.wal_path())
                .expect("open wal");
            f.write_all(b"{\"id\":\"partial_broken_\xff").expect("write partial");
        }

        // Sync must not error and must not advance wal_offset past the complete line!
        let index = LedgerIndex::open(&store).expect("reopen fast path");
        assert_eq!(index.sync_from_wal(&store).expect("partial sync"), 0);
        assert_eq!(index.current_wal_offset(), wal_before_partial);
        assert_eq!(
            index.find_id_by_slug(&store, &t1.slug).expect("find"),
            Some(t1.id)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_index_auto_recovers_and_search_avoids_nul_and_json_syntax_bugs() {
        let (dir, store) = make_temp_store("corrupt_and_search");

        let t1 = store
            .create_record(req_task(
                Some("task_idx01"),
                "Alpha Engine",
                RecordStatus::Todo,
                &["p0", "rust"],
                &[],
                "unique_alpha_payload_token",
            ))
            .expect("create t1");

        // 1. Corrupt index.sqlite with garbage bytes; LedgerIndex::open must auto-recover & rebuild!
        fs::write(store.index_path(), b"NOT A VALID SQLITE DATABASE FILE!!!").expect("corrupt db");
        let index = LedgerIndex::open(&store).expect("auto-recover corrupt index.sqlite");
        let hits = index
            .search(
                &store,
                &SearchFilter {
                    query: Some("unique_alpha".to_string()),
                    ..Default::default()
                },
            )
            .expect("search after recovery");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, t1.id);

        // 2. NUL-padded 2-char token ("p0\0") must route to LIKE fallback and match tag "p0".
        let nul_short = index
            .search(
                &store,
                &SearchFilter {
                    query: Some("p0\0".to_string()),
                    ..Default::default()
                },
            )
            .expect("search p0+nul");
        assert_eq!(nul_short.len(), 1);
        assert_eq!(nul_short[0].id, t1.id);

        // 3. Pure NUL query ("\0\0\0") must return 0 hits (NOT silently return all records!).
        let pure_nul = index
            .search(
                &store,
                &SearchFilter {
                    query: Some("\0\0\0".to_string()),
                    ..Default::default()
                },
            )
            .expect("search pure nul");
        assert!(pure_nul.is_empty(), "pure NUL query must not match all records");

        // 4. Searching JSON punctuation like "[" or "]" must NOT match tags_json syntax!
        let bracket_hits = index
            .search(
                &store,
                &SearchFilter {
                    query: Some("[".to_string()),
                    ..Default::default()
                },
            )
            .expect("search bracket");
        assert!(
            bracket_hits.is_empty(),
            "searching '[' must not match tags_json JSON syntax"
        );

        // 5. Updating revision from "unique_alpha_payload_token" to "unique_beta_payload_token"
        // must evict stale FTS5 rows so searching "unique_alpha" returns 0 hits!
        let mut rev2 = t1.clone();
        rev2.revision = 2;
        let (sha2, size2) = store.put_object(b"unique_beta_payload_token", true).unwrap();
        rev2.content_sha256 = sha2;
        rev2.content_size = size2;
        rev2.title = "Beta Engine".to_string();
        rev2.updated_at = LedgerStore::now_iso8601();
        store
            .append_revision(&rev2, "unique_beta_payload_token")
            .expect("append rev2");

        let stale_hits = index
            .search(
                &store,
                &SearchFilter {
                    query: Some("unique_alpha".to_string()),
                    ..Default::default()
                },
            )
            .expect("search stale alpha");
        assert!(
            stale_hits.is_empty(),
            "stale FTS5 content from rev 1 must not match after rev 2 update"
        );
        let new_hits = index
            .search(
                &store,
                &SearchFilter {
                    query: Some("unique_beta".to_string()),
                    ..Default::default()
                },
            )
            .expect("search beta");
        assert_eq!(new_hits.len(), 1);
        assert_eq!(new_hits[0].id, t1.id);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_unicode_case_folding_mixed_short_and_long_queries_and_like_metachars() {
        let (dir, store) = make_temp_store("unicode_mixed");

        let t1 = store
            .create_record(req_task(
                Some("task_uni01"),
                "Über v3 Engine 50% _fast_ \\path",
                RecordStatus::Todo,
                &["io", "café"],
                &[],
                "Handles v3 io pipelines and résumé parsing.",
            ))
            .expect("create t1");

        let index = LedgerIndex::open(&store).expect("open index");

        // Mixed long Unicode + short token ("über v3" and "ÜBER IO").
        for q in ["über v3", "ÜBER IO", "v3 io", "üb", "ÜB", "É", "50%", "_", "\\"] {
            let hits = index
                .search(
                    &store,
                    &SearchFilter {
                        query: Some(q.to_string()),
                        ..Default::default()
                    },
                )
                .unwrap_or_else(|e| panic!("search failed for {q:?}: {e}"));
            assert_eq!(hits.len(), 1, "expected 1 hit for query {q:?}, got {hits:?}");
            assert_eq!(hits[0].id, t1.id);
        }

        // Literal `%` / `_` must NOT act as SQL LIKE wildcards matching unrelated records.
        let _t2 = store
            .create_record(req_task(
                Some("task_plain2"),
                "Plain ASCII Record",
                RecordStatus::Todo,
                &[],
                &[],
                "No special characters here.",
            ))
            .expect("create t2");

        let pct_hits = index
            .search(
                &store,
                &SearchFilter {
                    query: Some("%".to_string()),
                    ..Default::default()
                },
            )
            .expect("search literal %");
        assert_eq!(pct_hits.len(), 1);
        assert_eq!(pct_hits[0].id, t1.id);

        // --limit 0 returns 0 hits cleanly.
        let zero = index
            .search(
                &store,
                &SearchFilter {
                    limit: 0,
                    ..Default::default()
                },
            )
            .expect("limit 0");
        assert!(zero.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn secondary_index_evicts_stale_tags_deps_slug_and_rejects_mid_wal_corruption_and_stale_rev() {
        let (dir, store) = make_temp_store("secondary_consistency");

        let blocker = store
            .create_record(req_task(
                Some("task_blk01"),
                "Blocker One",
                RecordStatus::Todo,
                &[],
                &[],
                "blocker",
            ))
            .expect("create blocker");

        let child = store
            .create_record(req_task(
                Some("task_chd01"),
                "Old Slug Title",
                RecordStatus::Todo,
                &["oldtag", "shared"],
                &["task_blk01"],
                "ghost_body_alpha",
            ))
            .expect("create child");
        let old_slug = child.slug.clone();

        // Update child to rev 2: remove "oldtag", remove blocker, change title/slug and body.
        let (sha2, size2) = store.put_object(b"fresh_body_omega", true).unwrap();
        let mut rev2 = child.clone();
        rev2.revision = 2;
        rev2.title = "New Slug Title".to_string();
        rev2.slug = crate::types::make_slug(&rev2.id, &rev2.title);
        rev2.tags = vec!["newtag".to_string()];
        rev2.blocked_by = vec![];
        rev2.content_sha256 = sha2;
        rev2.content_size = size2;
        rev2.updated_at = LedgerStore::now_iso8601();
        store
            .append_revision(&rev2, "fresh_body_omega")
            .expect("append rev2");

        let index = LedgerIndex::open(&store).expect("open index");

        // 1. Removed tag must NOT match `list --tag oldtag` or FTS search "oldtag".
        assert!(index
            .search(
                &store,
                &SearchFilter {
                    tag: Some("oldtag".to_string()),
                    ..Default::default()
                }
            )
            .unwrap()
            .is_empty());
        assert!(index
            .search(
                &store,
                &SearchFilter {
                    query: Some("oldtag".to_string()),
                    ..Default::default()
                }
            )
            .unwrap()
            .is_empty());

        // 2. Removed blocker must NOT show child in dependents AND child MUST now be ready!
        assert!(index.list_dependents(&store, &blocker.id).unwrap().is_empty());
        let ready_ids: Vec<String> = index
            .list_ready_tasks(&store, None, 20)
            .unwrap()
            .into_iter()
            .map(|h| h.id)
            .collect();
        assert!(ready_ids.contains(&child.id));

        // 3. Old slug must NOT resolve, new slug MUST resolve.
        assert_eq!(index.find_id_by_slug(&store, &old_slug).unwrap(), None);
        assert_eq!(
            index.find_id_by_slug(&store, &rev2.slug).unwrap(),
            Some(child.id.clone())
        );

        // 4. Stale rev 1 passed to upsert_revision must NOT regress rev 2!
        let wal_len = fs::metadata(store.wal_path()).unwrap().len();
        index
            .upsert_revision(&child, "ghost_body_alpha", wal_len)
            .expect("stale upsert should be ignored");
        assert!(index
            .search(
                &store,
                &SearchFilter {
                    query: Some("ghost_body_alpha".to_string()),
                    ..Default::default()
                }
            )
            .unwrap()
            .is_empty());

        // 5. Mid-WAL corrupt JSON line (newline-terminated) MUST fail loudly in sync_from_wal!
        {
            use std::io::Write;
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(store.wal_path())
                .unwrap();
            f.write_all(b"{not valid json}\n").unwrap();
        }
        let corrupt_err = index
            .sync_from_wal(&store)
            .expect_err("corrupt WAL line must fail loudly");
        assert!(corrupt_err.contains("corrupt WAL line"), "got: {corrupt_err}");

        // 6. Atomically replacing wal.jsonl with a brand-new file of the SAME byte size
        // (different inode) MUST trigger index reset & sync on Unix!
        #[cfg(unix)]
        {
            let clean_line = format!("{}\n", crate::json::revision_to_json(&blocker));
            let replaced_line = format!("{}\n", crate::json::revision_to_json(&rev2));
            let target_len = clean_line.len().max(replaced_line.len());
            let padded_a = format!(
                "{}{}\n",
                clean_line.trim_end_matches('\n'),
                " ".repeat(target_len - clean_line.len())
            );
            let padded_b = format!(
                "{}{}\n",
                replaced_line.trim_end_matches('\n'),
                " ".repeat(target_len - replaced_line.len())
            );
            assert_eq!(padded_a.len(), padded_b.len());

            let tmp_a = store.root.join("tmp_wal_a");
            fs::write(&tmp_a, &padded_a).unwrap();
            fs::rename(&tmp_a, store.wal_path()).unwrap();
            index.sync_from_wal(&store).expect("sync wal a");
            let hits_a = index.search(&store, &SearchFilter::default()).unwrap();
            assert_eq!(hits_a.len(), 1);
            assert_eq!(hits_a[0].id, blocker.id);

            let tmp_b = store.root.join("tmp_wal_b");
            fs::write(&tmp_b, &padded_b).unwrap();
            fs::rename(&tmp_b, store.wal_path()).unwrap();
            index.sync_from_wal(&store).expect("sync same-size replaced wal b");
            let hits_b = index.search(&store, &SearchFilter::default()).unwrap();
            assert_eq!(hits_b.len(), 1);
            assert_eq!(hits_b[0].id, rev2.id);
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
