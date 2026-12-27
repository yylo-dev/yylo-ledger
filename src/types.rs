use std::collections::BTreeMap;
use std::path::PathBuf;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecordKind {
    Task,
    Artifact,
    Doc,
}

impl RecordKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "task" | "tasks" => Some(Self::Task),
            "artifact" | "artifacts" => Some(Self::Artifact),
            "doc" | "docs" | "document" | "wiki" | "pdr" | "workflow" => Some(Self::Doc),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Artifact => "artifact",
            Self::Doc => "doc",
        }
    }

    pub fn id_prefix(self) -> &'static str {
        match self {
            Self::Task => "task_",
            Self::Artifact => "artifact_",
            Self::Doc => "doc_",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordStatus {
    Backlog,
    Todo,
    InProgress,
    Done,
    Archive,
}

impl RecordStatus {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "backlog" => Some(Self::Backlog),
            "todo" | "open" | "active" => Some(Self::Todo),
            "in_progress" | "in-progress" | "working" => Some(Self::InProgress),
            "done" | "closed" | "completed" => Some(Self::Done),
            "archive" | "archived" => Some(Self::Archive),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Backlog => "backlog",
            Self::Todo => "todo",
            Self::InProgress => "in_progress",
            Self::Done => "done",
            Self::Archive => "archive",
        }
    }

    pub fn rank(self) -> i64 {
        match self {
            Self::InProgress => 0,
            Self::Todo => 1,
            Self::Backlog => 2,
            Self::Done => 3,
            Self::Archive => 4,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relation {
    pub rel_type: String,
    pub target_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordRevision {
    pub id: String,
    pub kind: RecordKind,
    pub profile: String,
    pub title: String,
    pub slug: String,
    pub status: RecordStatus,
    pub tags: Vec<String>,
    pub blocked_by: Vec<String>,
    pub relations: Vec<Relation>,
    pub revision: u64,
    pub content_sha256: String,
    pub content_size: u64,
    pub media_type: String,
    pub created_at: String,
    pub updated_at: String,
    pub git_head: Option<String>,
    pub git_ref: Option<String>,
    pub provenance: BTreeMap<String, String>,
    pub message: String,
    pub commit_hash: Option<String>,
    pub agent_response: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitProvenance {
    pub repo_root: Option<PathBuf>,
    pub git_dir: Option<PathBuf>,
    pub common_dir: Option<PathBuf>,
    pub head_sha: Option<String>,
    pub head_ref: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Json,
    Ndjson,
    Table,
    Raw,
}

impl OutputFormat {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "json" => Some(Self::Json),
            "ndjson" | "jsonl" => Some(Self::Ndjson),
            "table" | "text" | "human" => Some(Self::Table),
            "raw" => Some(Self::Raw),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchFilter {
    pub query: Option<String>,
    pub kind: Option<RecordKind>,
    pub profile: Option<String>,
    pub status: Option<RecordStatus>,
    pub include_archived: bool,
    pub tag: Option<String>,
    pub limit: usize,
}

impl Default for SearchFilter {
    fn default() -> Self {
        Self {
            query: None,
            kind: None,
            profile: None,
            status: None,
            include_archived: false,
            tag: None,
            limit: 50,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub id: String,
    pub kind: RecordKind,
    pub profile: String,
    pub title: String,
    pub slug: String,
    pub status: RecordStatus,
    pub revision: u64,
    pub content_sha256: String,
    pub content_size: u64,
    pub updated_at: String,
    pub tags: Vec<String>,
    pub blocked_by: Vec<String>,
}

/// Validate a record ID (alphanumeric, `_`, `-`, 2..=64 chars, no path traversal).
pub fn validate_record_id(id: &str) -> Result<(), String> {
    if id.len() < 2 || id.len() > 64 {
        return Err(format!("invalid record id length: '{id}'"));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(format!("invalid characters in record id: '{id}'"));
    }
    if id.starts_with('-') || id.starts_with('.') {
        return Err(format!("invalid leading character in record id: '{id}'"));
    }
    Ok(())
}

/// Validate a media type (`<type>/<subtype>`, no leading/trailing slash, no control chars).
pub fn validate_media_type(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed.contains('/')
        || trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed
            .bytes()
            .any(|b| b < 0x20 || b == 0x7f || b == b' ' || b == b'\t')
    {
        return Err(format!(
            "invalid media_type '{raw}': expected non-empty '<type>/<subtype>'"
        ));
    }
    let main = trimmed.split(';').next().unwrap_or("");
    let Some((t, sub)) = main.split_once('/') else {
        return Err(format!(
            "invalid media_type '{raw}': expected non-empty '<type>/<subtype>'"
        ));
    };
    if t.is_empty() || sub.is_empty() || sub.contains('/') {
        return Err(format!(
            "invalid media_type '{raw}': expected non-empty '<type>/<subtype>'"
        ));
    }
    Ok(trimmed.to_string())
}

/// Build a canonical slug `<id>-<kebab-title>` strictly bounded to `<= 128` bytes
/// (well within CLI `MAX_TARGET_IDENTITY_LEN = 160` so every generated slug is addressable).
pub fn make_slug(id: &str, title: &str) -> String {
    const MAX_SLUG_LEN: usize = 128;
    const MAX_TITLE_ALNUM: usize = 64;
    let mut slug = String::with_capacity((id.len() + 64).min(MAX_SLUG_LEN));
    slug.push_str(id);
    let mut dash_pending = true;
    let mut added = 0usize;
    for ch in title.chars() {
        if added >= MAX_TITLE_ALNUM {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            let needed = if dash_pending { 2 } else { 1 };
            if slug.len() + needed > MAX_SLUG_LEN {
                break;
            }
            if dash_pending {
                slug.push('-');
                dash_pending = false;
            }
            slug.push(ch.to_ascii_lowercase());
            added += 1;
        } else if added > 0 {
            dash_pending = true;
        }
    }
    slug
}

/// Parse `<id>` or `<id>@<rev>` shorthand.
pub fn parse_id_and_rev(input: &str) -> Result<(String, Option<u64>), String> {
    if let Some((id_part, rev_part)) = input.rsplit_once('@') {
        validate_record_id(id_part)?;
        let rev_str = rev_part.strip_prefix('v').unwrap_or(rev_part);
        if rev_str.is_empty() || !rev_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("invalid revision specifier '@{rev_part}' in '{input}'"));
        }
        let rev: u64 = rev_str
            .parse()
            .map_err(|_| format!("invalid revision specifier '@{rev_part}' in '{input}'"))?;
        if rev == 0 {
            return Err("revision must be >= 1".into());
        }
        Ok((id_part.to_string(), Some(rev)))
    } else {
        validate_record_id(input)?;
        Ok((input.to_string(), None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn make_slug_stays_within_target_identity_limit_for_max_id_and_wordy_title() {
        let max_id = "a".repeat(64);
        let wordy_title = "a b ".repeat(64);
        let slug = make_slug(&max_id, &wordy_title);
        assert!(
            slug.len() <= 128,
            "slug exceeded 128 bytes: len={} ({slug})",
            slug.len()
        );
        assert!(!slug.ends_with('-'), "slug must not end with '-': {slug}");
        assert!(slug.starts_with(&max_id));
    }

    #[test]
    fn parse_id_and_rev_rejects_plus_sign_zero_and_non_digits() {
        assert_eq!(
            parse_id_and_rev("task_01@2").unwrap(),
            ("task_01".to_string(), Some(2))
        );
        assert_eq!(
            parse_id_and_rev("task_01@v3").unwrap(),
            ("task_01".to_string(), Some(3))
        );
        assert!(parse_id_and_rev("task_01@+1").is_err());
        assert!(parse_id_and_rev("task_01@v+1").is_err());
        assert!(parse_id_and_rev("task_01@0").is_err());
        assert!(parse_id_and_rev("task_01@-1").is_err());
        assert!(parse_id_and_rev("task_01@abc").is_err());
    }
}
