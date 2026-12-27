use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::git;
use crate::git_sync;
use crate::index::LedgerIndex;
use crate::json::{escape_str, revision_to_json};
use crate::legacy_import::import_legacy_juno_task;
use crate::revisions::{diff_revisions, edit_record, patch_record, rollback_record, EditOptions};
use crate::store::{CreateRecordRequest, LedgerStore};
use crate::types::{
    validate_media_type, validate_record_id, OutputFormat, RecordKind, RecordRevision,
    RecordStatus, Relation, SearchFilter, SearchHit, VERSION,
};

const INLINE_UTF8_LIMIT_BYTES: usize = 64 * 1024;
const MAX_CONTENT_BYTES_CAP: usize = 16 * 1024 * 1024;
const MAX_INPUT_BYTES: usize = 64 * 1024 * 1024;
const MAX_SNIPPET_FILE_BYTES: usize = 16 * 1024 * 1024;
const MAX_TARGET_IDENTITY_LEN: usize = 160;

const ALLOWED_PROVENANCE_KEYS: &[&str] = &[
    "actor",
    "agent",
    "model",
    "session",
    "run",
    "invocation",
    "task",
    "workflow",
];
const ALLOWED_PROVENANCE_KEYS_STR: &str =
    "actor, agent, model, session, run, invocation, task, workflow";
const ALLOWED_KINDS_STR: &str = "task, artifact, doc";
const ALLOWED_STATUSES_STR: &str = "backlog, todo, in_progress, done, archive";
const ALLOWED_FORMATS_STR: &str = "json, ndjson, table, raw";
const ALLOWED_SCOPES_STR: &str = "hot, archive, all";
const ALLOWED_PROJECTIONS_STR: &str = "summary, metadata, full";
const LEGACY_DOCTOR_HINT: &str =
    "hint: legacy .juno_task store detected; import read-only with: yylo-ledger import-legacy --from .juno_task --apply";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GlobalOpts {
    pub dir: Option<PathBuf>,
    pub format: Option<OutputFormat>,
    pub quiet: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Hot,
    Archive,
    All,
}

impl Scope {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "hot" => Some(Self::Hot),
            "archive" | "archived" | "cold" => Some(Self::Archive),
            "all" => Some(Self::All),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Projection {
    Summary,
    Metadata,
    Full,
}

impl Projection {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "summary" => Some(Self::Summary),
            "metadata" => Some(Self::Metadata),
            "full" => Some(Self::Full),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodySource {
    None,
    Text(String),
    File(PathBuf),
    Stdin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateArgs {
    pub kind: RecordKind,
    pub profile: Option<String>,
    pub title: Option<String>,
    pub body: BodySource,
    pub positional_body: Vec<String>,
    pub status: Option<RecordStatus>,
    pub tags: Vec<String>,
    pub blocked_by: Vec<String>,
    pub relations: Vec<Relation>,
    pub media_type: Option<String>,
    pub provenance: BTreeMap<String, String>,
    pub commit_hash: Option<String>,
    pub message: Option<String>,
    pub id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetArgs {
    pub id: String,
    pub rev: Option<u64>,
    pub content: bool,
    pub max_content_bytes: Option<usize>,
    pub out: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditArgs {
    pub id: String,
    pub body: BodySource,
    pub expected_revision: Option<u64>,
    pub title: Option<String>,
    pub status: Option<RecordStatus>,
    pub tags: Option<Vec<String>>,
    pub blocked_by: Option<Vec<String>>,
    pub media_type: Option<String>,
    pub commit_hash: Option<String>,
    pub response: Option<String>,
    pub response_file: Option<PathBuf>,
    pub message: Option<String>,
    pub provenance: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchArgs {
    pub id: String,
    pub old_text: Option<String>,
    pub old_file: Option<PathBuf>,
    pub new_text: Option<String>,
    pub new_file: Option<PathBuf>,
    pub replace_all: bool,
    pub expected_revision: Option<u64>,
    pub message: Option<String>,
    pub provenance: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryArgs {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffArgs {
    pub id: String,
    pub rev_a: Option<u64>,
    pub rev_b: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackArgs {
    pub id: String,
    pub to_rev: u64,
    pub expected_revision: Option<u64>,
    pub message: Option<String>,
    pub provenance: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListArgs {
    pub kind: Option<RecordKind>,
    pub status: Option<RecordStatus>,
    pub tag: Option<String>,
    pub profile: Option<String>,
    pub limit: usize,
    pub scope: Scope,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchArgs {
    pub query: Option<String>,
    pub kind: Option<RecordKind>,
    pub status: Option<RecordStatus>,
    pub tag: Option<String>,
    pub profile: Option<String>,
    pub limit: usize,
    pub projection: Projection,
    pub scope: Scope,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadyArgs {
    pub tag: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepsArgs {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveArgs {
    pub id: String,
    pub expected_revision: Option<u64>,
    pub message: Option<String>,
    pub provenance: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportLegacyArgs {
    pub from: PathBuf,
    pub apply: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitSyncAction {
    Status,
    Commit { message: Option<String> },
    Log { limit: usize },
    Fetch { remote: String },
    Push { remote: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCli {
    pub global: GlobalOpts,
    pub command: Command,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Create(CreateArgs),
    Get(GetArgs),
    Edit(EditArgs),
    Patch(PatchArgs),
    History(HistoryArgs),
    Diff(DiffArgs),
    Rollback(RollbackArgs),
    List(ListArgs),
    Search(SearchArgs),
    Ready(ReadyArgs),
    Deps(DepsArgs),
    Archive(ArchiveArgs),
    ImportLegacy(ImportLegacyArgs),
    GitSync(GitSyncAction),
    WikiPath,
    Doctor,
    Version,
    Help(Option<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Namespace {
    Root,
    Artifact,
    Wiki,
    Record,
    Task,
}

enum SubParse<T> {
    Parsed(T),
    Help,
}

pub fn run(args: &[String]) -> Result<u8, String> {
    let mut stdout = io::stdout().lock();
    run_to_writer(args, &mut stdout)
}

fn run_to_writer(args: &[String], out: &mut dyn Write) -> Result<u8, String> {
    let parsed = parse_args(args)?;
    let code = dispatch(parsed, out)?;
    out.flush()
        .map_err(|e| format!("failed to flush stdout: {e}"))?;
    Ok(code)
}

fn usage_err(msg: impl Into<String>) -> String {
    format!("usage: {}", msg.into())
}

/// Validate a record target identity (either a canonical record ID or a slug up to 160 chars).
/// Rejects path traversal (`/`, `\`, `..`), NUL, and ASCII control characters.
fn validate_target_identity(target: &str) -> Result<(), String> {
    if target.len() < 2 || target.len() > MAX_TARGET_IDENTITY_LEN {
        return Err(format!("invalid record target length: '{target}'"));
    }
    if target.starts_with('-') || target.starts_with('.') || target.contains("..") {
        return Err(format!("invalid record target: '{target}'"));
    }
    if target
        .bytes()
        .any(|b| b == b'/' || b == b'\\' || b == 0 || b < 0x20 || b == 0x7f)
    {
        return Err(format!("unsafe characters in record target: '{target}'"));
    }
    if !target
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(format!("invalid characters in record target: '{target}'"));
    }
    Ok(())
}

/// Parse `<id-or-slug>` or `<id-or-slug>@<rev>` shorthand.
fn parse_target_and_rev(input: &str) -> Result<(String, Option<u64>), String> {
    if let Some((target_part, rev_part)) = input.rsplit_once('@') {
        validate_target_identity(target_part)?;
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
        Ok((target_part.to_string(), Some(rev)))
    } else {
        validate_target_identity(input)?;
        Ok((input.to_string(), None))
    }
}

fn split_flag(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with("--") {
        if let Some((k, v)) = arg.split_once('=') {
            return (k, Some(v));
        }
    }
    (arg, None)
}

fn next_val<'a>(
    flag: &str,
    inline: Option<&'a str>,
    args: &'a [String],
    idx: &mut usize,
) -> Result<&'a str, String> {
    if let Some(v) = inline {
        return Ok(v);
    }
    if *idx + 1 < args.len() {
        *idx += 1;
        Ok(args[*idx].as_str())
    } else {
        Err(usage_err(format!("missing value for {flag}")))
    }
}

fn try_consume_global_flag(
    arg: &str,
    args: &[String],
    idx: &mut usize,
    global: &mut GlobalOpts,
    allow_short_q_quiet: bool,
) -> Result<bool, String> {
    let (flag, inline) = split_flag(arg);
    match flag {
        "-d" | "--dir" => {
            let v = next_val(flag, inline, args, idx)?;
            if v.is_empty() {
                return Err(usage_err("--dir path cannot be empty"));
            }
            global.dir = Some(PathBuf::from(v));
            Ok(true)
        }
        "-f" | "--format" => {
            let v = next_val(flag, inline, args, idx)?;
            let fmt = OutputFormat::parse(v).ok_or_else(|| {
                usage_err(format!(
                    "invalid format '{v}' (allowed values: {ALLOWED_FORMATS_STR})"
                ))
            })?;
            global.format = Some(fmt);
            Ok(true)
        }
        "--json" => {
            global.format = Some(OutputFormat::Json);
            Ok(true)
        }
        "--raw" => {
            global.format = Some(OutputFormat::Raw);
            Ok(true)
        }
        "--quiet" => {
            global.quiet = true;
            Ok(true)
        }
        "-q" if allow_short_q_quiet => {
            global.quiet = true;
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn push_csv_items(raw: &str, out: &mut Vec<String>) {
    for part in raw.split(',') {
        let trimmed = part.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
}

fn push_csv_record_ids(raw: &str, out: &mut Vec<String>) -> Result<(), String> {
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        validate_record_id(trimmed).map_err(usage_err)?;
        if !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    Ok(())
}

fn parse_provenance_kv(raw: &str, map: &mut BTreeMap<String, String>) -> Result<(), String> {
    let (k, v) = raw.split_once('=').ok_or_else(|| {
        usage_err(format!(
            "PROVENANCE_INVALID: --provenance expects KEY=VAL, got '{raw}' (allowed keys: {ALLOWED_PROVENANCE_KEYS_STR})"
        ))
    })?;
    let raw_key = k.trim();
    if raw_key.is_empty() {
        return Err(usage_err(format!(
            "PROVENANCE_INVALID: --provenance key cannot be empty in '{raw}' (allowed keys: {ALLOWED_PROVENANCE_KEYS_STR})"
        )));
    }
    let key = raw_key.to_ascii_lowercase();
    if !ALLOWED_PROVENANCE_KEYS.contains(&key.as_str()) {
        return Err(usage_err(format!(
            "PROVENANCE_INVALID: unknown provenance key '{raw_key}' (allowed keys: {ALLOWED_PROVENANCE_KEYS_STR})"
        )));
    }
    if v.trim().is_empty() {
        return Err(usage_err(format!(
            "PROVENANCE_INVALID: provenance value for '{key}' cannot be empty (allowed keys: {ALLOWED_PROVENANCE_KEYS_STR})"
        )));
    }
    map.insert(key, v.to_string());
    Ok(())
}

fn parse_rev_num(raw: &str, flag_name: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    let without_at = trimmed.strip_prefix('@').unwrap_or(trimmed);
    let stripped = without_at.strip_prefix('v').unwrap_or(without_at);
    if stripped.is_empty() || !stripped.bytes().all(|b| b.is_ascii_digit()) {
        return Err(usage_err(format!("invalid revision '{raw}' for {flag_name}")));
    }
    let n: u64 = stripped
        .parse()
        .map_err(|_| usage_err(format!("invalid revision '{raw}' for {flag_name}")))?;
    if n == 0 {
        return Err(usage_err(format!("revision must be >= 1 for {flag_name}")));
    }
    Ok(n)
}

fn parse_usize(raw: &str, flag_name: &str) -> Result<usize, String> {
    raw.trim()
        .parse::<usize>()
        .map_err(|_| usage_err(format!("invalid integer '{raw}' for {flag_name}")))
}

pub fn parse_args(args: &[String]) -> Result<ParsedCli, String> {
    let mut global = GlobalOpts::default();
    let mut idx = 0usize;

    // Consume leading global flags before the subcommand.
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "-V" || arg == "--version" {
            idx += 1;
            while idx < args.len() {
                let tail = args[idx].as_str();
                if try_consume_global_flag(tail, args, &mut idx, &mut global, true)? {
                    idx += 1;
                    continue;
                }
                return Err(usage_err(format!("unexpected argument '{tail}' after --version")));
            }
            return Ok(ParsedCli {
                global,
                command: Command::Version,
            });
        }
        if arg == "-h" || arg == "--help" {
            return Ok(ParsedCli {
                global,
                command: Command::Help(None),
            });
        }
        if try_consume_global_flag(arg, args, &mut idx, &mut global, true)? {
            idx += 1;
            continue;
        }
        break;
    }

    if idx >= args.len() {
        return Ok(ParsedCli {
            global,
            command: Command::Help(None),
        });
    }

    let first = args[idx].as_str();
    idx += 1;

    match first {
        "version" => {
            while idx < args.len() {
                let tail = args[idx].as_str();
                if tail == "-h" || tail == "--help" {
                    return Ok(ParsedCli {
                        global,
                        command: Command::Help(Some("version".to_string())),
                    });
                }
                if try_consume_global_flag(tail, args, &mut idx, &mut global, true)? {
                    idx += 1;
                    continue;
                }
                return Err(usage_err(format!("unexpected argument '{tail}' for version")));
            }
            Ok(ParsedCli {
                global,
                command: Command::Version,
            })
        }
        "help" => {
            let topic = args.get(idx).cloned();
            Ok(ParsedCli {
                global,
                command: Command::Help(topic),
            })
        }
        "artifact" => parse_namespaced(Namespace::Artifact, &args[idx..], global),
        "wiki" => parse_namespaced(Namespace::Wiki, &args[idx..], global),
        "record" => parse_namespaced(Namespace::Record, &args[idx..], global),
        "task" => parse_namespaced(Namespace::Task, &args[idx..], global),
        subcmd => parse_subcommand(Namespace::Root, subcmd, &args[idx..], global),
    }
}

fn parse_namespaced(
    ns: Namespace,
    rest: &[String],
    mut global: GlobalOpts,
) -> Result<ParsedCli, String> {
    let ns_name = match ns {
        Namespace::Artifact => "artifact",
        Namespace::Wiki => "wiki",
        Namespace::Record => "record",
        Namespace::Task => "task",
        Namespace::Root => "",
    };

    let mut idx = 0usize;
    while idx < rest.len() {
        let arg = rest[idx].as_str();
        if arg == "-h" || arg == "--help" {
            return Ok(ParsedCli {
                global,
                command: Command::Help(Some(ns_name.to_string())),
            });
        }
        if arg == "-V" || arg == "--version" {
            return Ok(ParsedCli {
                global,
                command: Command::Version,
            });
        }
        if try_consume_global_flag(arg, rest, &mut idx, &mut global, true)? {
            idx += 1;
            continue;
        }
        break;
    }

    if idx >= rest.len() {
        return Ok(ParsedCli {
            global,
            command: Command::Help(Some(ns_name.to_string())),
        });
    }

    let subcmd = rest[idx].as_str();
    idx += 1;

    if subcmd == "help" {
        let topic = rest
            .get(idx)
            .cloned()
            .unwrap_or_else(|| ns_name.to_string());
        return Ok(ParsedCli {
            global,
            command: Command::Help(Some(topic)),
        });
    }

    if ns == Namespace::Wiki && (subcmd == "--path" || subcmd == "path") {
        let command = match parse_wiki_path(&rest[idx..], &mut global)? {
            SubParse::Parsed(()) => Command::WikiPath,
            SubParse::Help => Command::Help(Some("wiki".to_string())),
        };
        return Ok(ParsedCli { global, command });
    }

    if ns == Namespace::Record {
        match subcmd {
            "get" | "search" | "history" | "list" | "ls" | "diff" => {}
            other => {
                return Err(usage_err(format!(
                    "unknown subcommand 'record {other}' (allowed subcommands: get, search, history, list, diff)"
                )));
            }
        }
    }

    parse_subcommand(ns, subcmd, &rest[idx..], global)
}

fn parse_wiki_path(args: &[String], global: &mut GlobalOpts) -> Result<SubParse<()>, String> {
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "-h" || arg == "--help" {
            return Ok(SubParse::Help);
        }
        if try_consume_global_flag(arg, args, &mut idx, global, true)? {
            idx += 1;
            continue;
        }
        return Err(usage_err(format!(
            "unknown argument '{arg}' for wiki path (run 'yylo-ledger wiki --help' for usage)"
        )));
    }
    Ok(SubParse::Parsed(()))
}

fn parse_subcommand(
    ns: Namespace,
    subcmd: &str,
    rest: &[String],
    mut global: GlobalOpts,
) -> Result<ParsedCli, String> {
    let command = match subcmd {
        "create" | "add" => match parse_create(ns, rest, &mut global)? {
            SubParse::Parsed(a) => Command::Create(a),
            SubParse::Help => Command::Help(Some(subcmd.to_string())),
        },
        "get" => match parse_get(rest, &mut global)? {
            SubParse::Parsed(a) => Command::Get(a),
            SubParse::Help => Command::Help(Some(subcmd.to_string())),
        },
        "edit" | "revise" | "update" => match parse_edit(rest, &mut global)? {
            SubParse::Parsed(a) => Command::Edit(a),
            SubParse::Help => Command::Help(Some(subcmd.to_string())),
        },
        "mark" => match parse_mark(rest, &mut global)? {
            SubParse::Parsed(a) => Command::Edit(a),
            SubParse::Help => Command::Help(Some(subcmd.to_string())),
        },
        "patch" => match parse_patch(rest, &mut global)? {
            SubParse::Parsed(a) => Command::Patch(a),
            SubParse::Help => Command::Help(Some(subcmd.to_string())),
        },
        "history" => match parse_history(rest, &mut global)? {
            SubParse::Parsed(a) => Command::History(a),
            SubParse::Help => Command::Help(Some(subcmd.to_string())),
        },
        "diff" => match parse_diff(rest, &mut global)? {
            SubParse::Parsed(a) => Command::Diff(a),
            SubParse::Help => Command::Help(Some(subcmd.to_string())),
        },
        "rollback" => match parse_rollback(rest, &mut global)? {
            SubParse::Parsed(a) => Command::Rollback(a),
            SubParse::Help => Command::Help(Some(subcmd.to_string())),
        },
        "list" | "ls" => match parse_list(ns, rest, &mut global)? {
            SubParse::Parsed(a) => Command::List(a),
            SubParse::Help => Command::Help(Some(subcmd.to_string())),
        },
        "search" => match parse_search(ns, rest, &mut global)? {
            SubParse::Parsed(a) => Command::Search(a),
            SubParse::Help => Command::Help(Some(subcmd.to_string())),
        },
        "ready" => match parse_ready(rest, &mut global)? {
            SubParse::Parsed(a) => Command::Ready(a),
            SubParse::Help => Command::Help(Some(subcmd.to_string())),
        },
        "deps" => match parse_deps(rest, &mut global)? {
            SubParse::Parsed(a) => Command::Deps(a),
            SubParse::Help => Command::Help(Some(subcmd.to_string())),
        },
        "archive" => match parse_archive(rest, &mut global)? {
            SubParse::Parsed(a) => Command::Archive(a),
            SubParse::Help => Command::Help(Some(subcmd.to_string())),
        },
        "import-legacy" => match parse_import_legacy(rest, &mut global)? {
            SubParse::Parsed(a) => Command::ImportLegacy(a),
            SubParse::Help => Command::Help(Some(subcmd.to_string())),
        },
        "git-sync" => match parse_git_sync(rest, &mut global)? {
            SubParse::Parsed(a) => Command::GitSync(a),
            SubParse::Help => Command::Help(Some(subcmd.to_string())),
        },
        "doctor" => match parse_doctor(rest, &mut global)? {
            SubParse::Parsed(()) => Command::Doctor,
            SubParse::Help => Command::Help(Some(subcmd.to_string())),
        },
        other => {
            return Err(usage_err(format!(
                "unknown command '{other}' (run 'yylo-ledger --help' for usage)"
            )));
        }
    };

    Ok(ParsedCli { global, command })
}

fn parse_create(
    ns: Namespace,
    args: &[String],
    global: &mut GlobalOpts,
) -> Result<SubParse<CreateArgs>, String> {
    let (default_kind, default_profile, default_media) = match ns {
        Namespace::Artifact => (
            RecordKind::Artifact,
            Some("report".to_string()),
            Some("text/markdown".to_string()),
        ),
        Namespace::Wiki => (
            RecordKind::Doc,
            Some("wiki".to_string()),
            Some("text/markdown".to_string()),
        ),
        Namespace::Task | Namespace::Root | Namespace::Record => (RecordKind::Task, None, None),
    };

    let mut out = CreateArgs {
        kind: default_kind,
        profile: default_profile,
        title: None,
        body: BodySource::None,
        positional_body: Vec::new(),
        status: None,
        tags: Vec::new(),
        blocked_by: Vec::new(),
        relations: Vec::new(),
        media_type: default_media,
        provenance: BTreeMap::new(),
        commit_hash: None,
        message: None,
        id: None,
    };

    let mut idx = 0usize;
    let mut after_double_dash = false;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }
        if !after_double_dash && (arg == "-h" || arg == "--help") {
            return Ok(SubParse::Help);
        }
        if !after_double_dash && try_consume_global_flag(arg, args, &mut idx, global, true)? {
            idx += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--kind" | "-k" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    out.kind = RecordKind::parse(v).ok_or_else(|| {
                        usage_err(format!(
                            "invalid --kind '{v}' (allowed values: {ALLOWED_KINDS_STR})"
                        ))
                    })?;
                }
                "--profile" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    if v.trim().is_empty() {
                        return Err(usage_err(
                            "invalid --profile '' (profile cannot be empty; common profiles: task, report, wiki, pdr, workflow, note, evidence, benchmark)",
                        ));
                    }
                    out.profile = Some(v.to_string());
                }
                "--title" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    if v.trim().is_empty() {
                        return Err(usage_err("--title cannot be empty"));
                    }
                    out.title = Some(v.to_string());
                }
                "--body" => {
                    if out.body != BodySource::None {
                        return Err(usage_err(
                            "cannot specify multiple body sources (--body/--file/--stdin)",
                        ));
                    }
                    out.body = BodySource::Text(next_val(flag, inline, args, &mut idx)?.to_string());
                }
                "--body-file" | "--file" => {
                    if out.body != BodySource::None {
                        return Err(usage_err(
                            "cannot specify multiple body sources (--body/--file/--stdin)",
                        ));
                    }
                    let v = next_val(flag, inline, args, &mut idx)?;
                    if v.is_empty() {
                        return Err(usage_err(format!("{flag} path cannot be empty")));
                    }
                    if v == "-" {
                        out.body = BodySource::Stdin;
                    } else {
                        out.body = BodySource::File(PathBuf::from(v));
                    }
                }
                "--stdin" => {
                    if out.body != BodySource::None {
                        return Err(usage_err(
                            "cannot specify multiple body sources (--body/--file/--stdin)",
                        ));
                    }
                    out.body = BodySource::Stdin;
                }
                "--status" | "-s" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    out.status = Some(RecordStatus::parse(v).ok_or_else(|| {
                        usage_err(format!(
                            "invalid --status '{v}' (allowed values: {ALLOWED_STATUSES_STR})"
                        ))
                    })?);
                }
                "--tags" | "--tag" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    push_csv_items(v, &mut out.tags);
                }
                "--blocked-by" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    push_csv_record_ids(v, &mut out.blocked_by)?;
                }
                "--related-tasks" | "--related" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    let mut ids = Vec::new();
                    push_csv_record_ids(v, &mut ids)?;
                    for target_id in ids {
                        out.relations.push(Relation {
                            rel_type: "related".to_string(),
                            target_id,
                        });
                    }
                }
                "--predecessor-id" => {
                    let v = next_val(flag, inline, args, &mut idx)?.trim();
                    validate_record_id(v).map_err(usage_err)?;
                    out.relations.push(Relation {
                        rel_type: "supersedes".to_string(),
                        target_id: v.to_string(),
                    });
                }
                "--media-type" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    let valid = validate_media_type(v).map_err(usage_err)?;
                    out.media_type = Some(valid);
                }
                "--provenance" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    parse_provenance_kv(v, &mut out.provenance)?;
                }
                "--commit" => {
                    let v = next_val(flag, inline, args, &mut idx)?.trim();
                    if v.is_empty() {
                        return Err(usage_err("--commit cannot be empty"));
                    }
                    out.commit_hash = Some(v.to_string());
                }
                "-m" | "--message" => {
                    out.message = Some(next_val(flag, inline, args, &mut idx)?.to_string());
                }
                "--id" => {
                    let v = next_val(flag, inline, args, &mut idx)?.trim();
                    validate_record_id(v).map_err(usage_err)?;
                    if let Some(ref existing) = out.id {
                        return Err(usage_err(format!(
                            "duplicate --id specified: '{existing}' and '{v}'"
                        )));
                    }
                    out.id = Some(v.to_string());
                }
                "--mode" => {
                    let _ignored = next_val(flag, inline, args, &mut idx)?;
                }
                "--retention" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    if v.trim().is_empty() {
                        return Err(usage_err("--retention value cannot be empty"));
                    }
                    out.provenance
                        .insert("retention".to_string(), v.to_string());
                }
                other => {
                    return Err(usage_err(format!(
                        "unknown flag '{other}' for create (run 'yylo-ledger create --help' for supported flags)"
                    )));
                }
            }
        } else {
            out.positional_body.push(arg.to_string());
        }
        idx += 1;
    }

    if out.body != BodySource::None && !out.positional_body.is_empty() {
        return Err(usage_err(format!(
            "unexpected positional argument '{}' when body is already provided via --body/--file/--stdin",
            out.positional_body[0]
        )));
    }

    Ok(SubParse::Parsed(out))
}

fn parse_get(args: &[String], global: &mut GlobalOpts) -> Result<SubParse<GetArgs>, String> {
    let mut id_raw: Option<String> = None;
    let mut rev_flag: Option<u64> = None;
    let mut content = false;
    let mut max_content_bytes: Option<usize> = None;
    let mut out_path: Option<PathBuf> = None;

    let mut idx = 0usize;
    let mut after_double_dash = false;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }
        if !after_double_dash && (arg == "-h" || arg == "--help") {
            return Ok(SubParse::Help);
        }
        if !after_double_dash && try_consume_global_flag(arg, args, &mut idx, global, true)? {
            idx += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--rev" | "--revision" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    rev_flag = Some(parse_rev_num(v, flag)?);
                }
                "--content" => {
                    content = true;
                }
                "--max-content-bytes" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    let n = parse_usize(v, flag)?;
                    if n == 0 || n > MAX_CONTENT_BYTES_CAP {
                        return Err(usage_err(format!(
                            "--max-content-bytes must be between 1 and {MAX_CONTENT_BYTES_CAP}"
                        )));
                    }
                    max_content_bytes = Some(n);
                }
                "--out" | "-o" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    if v.is_empty() {
                        return Err(usage_err(format!("{flag} path cannot be empty")));
                    }
                    out_path = Some(PathBuf::from(v));
                }
                other => {
                    return Err(usage_err(format!(
                        "unknown flag '{other}' for get (run 'yylo-ledger get --help' for supported flags)"
                    )));
                }
            }
        } else if id_raw.is_none() {
            id_raw = Some(arg.to_string());
        } else {
            return Err(usage_err(format!("unexpected extra argument '{arg}' for get")));
        }
        idx += 1;
    }

    let raw = id_raw.ok_or_else(|| usage_err("get requires <id[@rev]>"))?;
    let (id, rev_inline) = parse_target_and_rev(&raw).map_err(usage_err)?;
    let rev = match (rev_inline, rev_flag) {
        (Some(a), Some(b)) if a != b => {
            return Err(usage_err(format!(
                "conflicting revisions: @{a} and --rev {b}"
            )));
        }
        (Some(a), _) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    Ok(SubParse::Parsed(GetArgs {
        id,
        rev,
        content,
        max_content_bytes,
        out: out_path,
    }))
}

fn parse_edit(args: &[String], global: &mut GlobalOpts) -> Result<SubParse<EditArgs>, String> {
    let mut id: Option<String> = None;
    let mut body = BodySource::None;
    let mut expected_revision = None;
    let mut title = None;
    let mut status = None;
    let mut tags: Option<Vec<String>> = None;
    let mut blocked_by: Option<Vec<String>> = None;
    let mut media_type = None;
    let mut commit_hash = None;
    let mut response = None;
    let mut response_file = None;
    let mut message = None;
    let mut provenance = BTreeMap::new();

    let mut idx = 0usize;
    let mut after_double_dash = false;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }
        if !after_double_dash && (arg == "-h" || arg == "--help") {
            return Ok(SubParse::Help);
        }
        if !after_double_dash && try_consume_global_flag(arg, args, &mut idx, global, true)? {
            idx += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--file" | "--body-file" => {
                    if body != BodySource::None {
                        return Err(usage_err(
                            "cannot specify multiple body sources (--body/--file/--stdin)",
                        ));
                    }
                    let v = next_val(flag, inline, args, &mut idx)?;
                    if v.is_empty() {
                        return Err(usage_err(format!("{flag} path cannot be empty")));
                    }
                    if v == "-" {
                        body = BodySource::Stdin;
                    } else {
                        body = BodySource::File(PathBuf::from(v));
                    }
                }
                "--stdin" => {
                    if body != BodySource::None {
                        return Err(usage_err(
                            "cannot specify multiple body sources (--body/--file/--stdin)",
                        ));
                    }
                    body = BodySource::Stdin;
                }
                "--body" => {
                    if body != BodySource::None {
                        return Err(usage_err(
                            "cannot specify multiple body sources (--body/--file/--stdin)",
                        ));
                    }
                    body = BodySource::Text(next_val(flag, inline, args, &mut idx)?.to_string());
                }
                "--rev" | "--expected-revision" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    expected_revision = Some(parse_rev_num(v, flag)?);
                }
                "--title" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    if v.trim().is_empty() {
                        return Err(usage_err("--title cannot be empty"));
                    }
                    title = Some(v.to_string());
                }
                "--status" | "-s" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    status = Some(RecordStatus::parse(v).ok_or_else(|| {
                        usage_err(format!(
                            "invalid --status '{v}' (allowed values: {ALLOWED_STATUSES_STR})"
                        ))
                    })?);
                }
                "--tags" | "--tag" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    let list = tags.get_or_insert_with(Vec::new);
                    push_csv_items(v, list);
                }
                "--blocked-by" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    let list = blocked_by.get_or_insert_with(Vec::new);
                    push_csv_record_ids(v, list)?;
                }
                "--media-type" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    let valid = validate_media_type(v).map_err(usage_err)?;
                    media_type = Some(valid);
                }
                "--commit" => {
                    let v = next_val(flag, inline, args, &mut idx)?.trim();
                    if v.is_empty() {
                        return Err(usage_err("--commit cannot be empty"));
                    }
                    commit_hash = Some(v.to_string());
                }
                "--response" => {
                    response = Some(next_val(flag, inline, args, &mut idx)?.to_string());
                }
                "--response-file" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    if v.is_empty() {
                        return Err(usage_err("--response-file path cannot be empty"));
                    }
                    response_file = Some(PathBuf::from(v));
                }
                "-m" | "--message" => {
                    message = Some(next_val(flag, inline, args, &mut idx)?.to_string());
                }
                "--provenance" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    parse_provenance_kv(v, &mut provenance)?;
                }
                "--id" => {
                    let v = next_val(flag, inline, args, &mut idx)?.trim();
                    validate_target_identity(v).map_err(usage_err)?;
                    if let Some(ref existing) = id {
                        return Err(usage_err(format!(
                            "duplicate record id specified: '{existing}' and --id '{v}'"
                        )));
                    }
                    id = Some(v.to_string());
                }
                other => {
                    return Err(usage_err(format!(
                        "unknown flag '{other}' for edit (run 'yylo-ledger edit --help' for supported flags)"
                    )));
                }
            }
        } else if id.is_none() {
            validate_target_identity(arg).map_err(usage_err)?;
            id = Some(arg.to_string());
        } else {
            return Err(usage_err(format!(
                "unexpected extra argument '{arg}' for edit"
            )));
        }
        idx += 1;
    }

    if response.is_some() && response_file.is_some() {
        return Err(usage_err(
            "cannot specify both --response and --response-file",
        ));
    }
    let id = id.ok_or_else(|| usage_err("edit requires <id>"))?;
    Ok(SubParse::Parsed(EditArgs {
        id,
        body,
        expected_revision,
        title,
        status,
        tags,
        blocked_by,
        media_type,
        commit_hash,
        response,
        response_file,
        message,
        provenance,
    }))
}

fn parse_mark(args: &[String], global: &mut GlobalOpts) -> Result<SubParse<EditArgs>, String> {
    let mut positionals: Vec<String> = Vec::new();
    let mut id_flag: Option<String> = None;
    let mut expected_revision = None;
    let mut commit_hash = None;
    let mut response = None;
    let mut response_file = None;
    let mut message = None;
    let mut provenance = BTreeMap::new();

    let mut idx = 0usize;
    let mut after_double_dash = false;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }
        if !after_double_dash && (arg == "-h" || arg == "--help") {
            return Ok(SubParse::Help);
        }
        if !after_double_dash && try_consume_global_flag(arg, args, &mut idx, global, true)? {
            idx += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--id" => {
                    let v = next_val(flag, inline, args, &mut idx)?.trim();
                    validate_target_identity(v).map_err(usage_err)?;
                    if let Some(ref existing) = id_flag {
                        return Err(usage_err(format!(
                            "duplicate --id specified: '{existing}' and '{v}'"
                        )));
                    }
                    id_flag = Some(v.to_string());
                }
                "--rev" | "--expected-revision" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    expected_revision = Some(parse_rev_num(v, flag)?);
                }
                "--commit" => {
                    let v = next_val(flag, inline, args, &mut idx)?.trim();
                    if v.is_empty() {
                        return Err(usage_err("--commit cannot be empty"));
                    }
                    commit_hash = Some(v.to_string());
                }
                "--response" => {
                    response = Some(next_val(flag, inline, args, &mut idx)?.to_string());
                }
                "--response-file" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    if v.is_empty() {
                        return Err(usage_err("--response-file path cannot be empty"));
                    }
                    response_file = Some(PathBuf::from(v));
                }
                "-m" | "--message" => {
                    message = Some(next_val(flag, inline, args, &mut idx)?.to_string());
                }
                "--provenance" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    parse_provenance_kv(v, &mut provenance)?;
                }
                other => {
                    return Err(usage_err(format!(
                        "unknown flag '{other}' for mark (run 'yylo-ledger mark --help' for supported flags)"
                    )));
                }
            }
        } else {
            positionals.push(arg.to_string());
        }
        idx += 1;
    }

    if response.is_some() && response_file.is_some() {
        return Err(usage_err(
            "cannot specify both --response and --response-file",
        ));
    }

    let (id, status) = match (id_flag, positionals.as_slice()) {
        (Some(id), [st]) => {
            let status = RecordStatus::parse(st).ok_or_else(|| {
                usage_err(format!(
                    "invalid status '{st}' for mark (allowed values: {ALLOWED_STATUSES_STR})"
                ))
            })?;
            (id, status)
        }
        (None, [a, b]) => {
            if let Some(st) = RecordStatus::parse(b) {
                validate_target_identity(a).map_err(usage_err)?;
                (a.clone(), st)
            } else if let Some(st) = RecordStatus::parse(a) {
                validate_target_identity(b).map_err(usage_err)?;
                (b.clone(), st)
            } else {
                return Err(usage_err(format!(
                    "mark expects <id> <status> (got '{a}' '{b}'; allowed statuses: {ALLOWED_STATUSES_STR})"
                )));
            }
        }
        _ => {
            return Err(usage_err(format!(
                "mark requires <id> <status> (or mark <status> --id <id>; allowed statuses: {ALLOWED_STATUSES_STR})"
            )));
        }
    };

    Ok(SubParse::Parsed(EditArgs {
        id,
        body: BodySource::None,
        expected_revision,
        title: None,
        status: Some(status),
        tags: None,
        blocked_by: None,
        media_type: None,
        commit_hash,
        response,
        response_file,
        message: message.or_else(|| Some(format!("mark {}", status.as_str()))),
        provenance,
    }))
}

fn parse_patch(args: &[String], global: &mut GlobalOpts) -> Result<SubParse<PatchArgs>, String> {
    let mut id: Option<String> = None;
    let mut old_text = None;
    let mut old_file = None;
    let mut new_text = None;
    let mut new_file = None;
    let mut replace_all = false;
    let mut expected_revision = None;
    let mut message = None;
    let mut provenance = BTreeMap::new();

    let mut idx = 0usize;
    let mut after_double_dash = false;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }
        if !after_double_dash && (arg == "-h" || arg == "--help") {
            return Ok(SubParse::Help);
        }
        if !after_double_dash && try_consume_global_flag(arg, args, &mut idx, global, true)? {
            idx += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--old" => {
                    old_text = Some(next_val(flag, inline, args, &mut idx)?.to_string());
                }
                "--old-file" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    if v.is_empty() {
                        return Err(usage_err("--old-file path cannot be empty"));
                    }
                    old_file = Some(PathBuf::from(v));
                }
                "--new" => {
                    new_text = Some(next_val(flag, inline, args, &mut idx)?.to_string());
                }
                "--new-file" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    if v.is_empty() {
                        return Err(usage_err("--new-file path cannot be empty"));
                    }
                    new_file = Some(PathBuf::from(v));
                }
                "--all" => {
                    replace_all = true;
                }
                "--rev" | "--expected-revision" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    expected_revision = Some(parse_rev_num(v, flag)?);
                }
                "-m" | "--message" => {
                    message = Some(next_val(flag, inline, args, &mut idx)?.to_string());
                }
                "--provenance" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    parse_provenance_kv(v, &mut provenance)?;
                }
                other => {
                    return Err(usage_err(format!(
                        "unknown flag '{other}' for patch (run 'yylo-ledger patch --help' for supported flags)"
                    )));
                }
            }
        } else if id.is_none() {
            validate_target_identity(arg).map_err(usage_err)?;
            id = Some(arg.to_string());
        } else {
            return Err(usage_err(format!(
                "unexpected extra argument '{arg}' for patch"
            )));
        }
        idx += 1;
    }

    let id = id.ok_or_else(|| usage_err("patch requires <id>"))?;
    if old_text.is_some() && old_file.is_some() {
        return Err(usage_err("cannot specify both --old and --old-file"));
    }
    if new_text.is_some() && new_file.is_some() {
        return Err(usage_err("cannot specify both --new and --new-file"));
    }
    if old_text.is_none() && old_file.is_none() {
        return Err(usage_err("patch requires --old <text> or --old-file <path>"));
    }
    if new_text.is_none() && new_file.is_none() {
        return Err(usage_err("patch requires --new <text> or --new-file <path>"));
    }

    Ok(SubParse::Parsed(PatchArgs {
        id,
        old_text,
        old_file,
        new_text,
        new_file,
        replace_all,
        expected_revision,
        message,
        provenance,
    }))
}

fn parse_history(args: &[String], global: &mut GlobalOpts) -> Result<SubParse<HistoryArgs>, String> {
    let mut id: Option<String> = None;
    let mut idx = 0usize;
    let mut after_double_dash = false;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }
        if !after_double_dash && (arg == "-h" || arg == "--help") {
            return Ok(SubParse::Help);
        }
        if !after_double_dash && try_consume_global_flag(arg, args, &mut idx, global, true)? {
            idx += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            return Err(usage_err(format!(
                "unknown flag '{arg}' for history (run 'yylo-ledger history --help' for supported flags)"
            )));
        }
        if id.is_none() {
            validate_target_identity(arg).map_err(usage_err)?;
            id = Some(arg.to_string());
        } else {
            return Err(usage_err(format!(
                "unexpected extra argument '{arg}' for history"
            )));
        }
        idx += 1;
    }

    let id = id.ok_or_else(|| usage_err("history requires <id>"))?;
    Ok(SubParse::Parsed(HistoryArgs { id }))
}

fn parse_diff(args: &[String], global: &mut GlobalOpts) -> Result<SubParse<DiffArgs>, String> {
    let mut positionals: Vec<String> = Vec::new();
    let mut rev_a: Option<u64> = None;
    let mut rev_b: Option<u64> = None;

    let mut idx = 0usize;
    let mut after_double_dash = false;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }
        if !after_double_dash && (arg == "-h" || arg == "--help") {
            return Ok(SubParse::Help);
        }
        if !after_double_dash && try_consume_global_flag(arg, args, &mut idx, global, true)? {
            idx += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--from" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    rev_a = Some(parse_rev_num(v, flag)?);
                }
                "--to" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    rev_b = Some(parse_rev_num(v, flag)?);
                }
                other => {
                    return Err(usage_err(format!(
                        "unknown flag '{other}' for diff (run 'yylo-ledger diff --help' for supported flags)"
                    )));
                }
            }
        } else {
            positionals.push(arg.to_string());
        }
        idx += 1;
    }

    if positionals.is_empty() || positionals.len() > 3 {
        return Err(usage_err("diff requires <id> [rev_a] [rev_b]"));
    }
    validate_target_identity(&positionals[0]).map_err(usage_err)?;
    let id = positionals[0].clone();
    if let Some(a) = positionals.get(1) {
        if rev_a.is_some() {
            return Err(usage_err(
                "cannot specify both --from and positional rev_a",
            ));
        }
        rev_a = Some(parse_rev_num(a, "rev_a")?);
    }
    if let Some(b) = positionals.get(2) {
        if rev_b.is_some() {
            return Err(usage_err("cannot specify both --to and positional rev_b"));
        }
        rev_b = Some(parse_rev_num(b, "rev_b")?);
    }

    Ok(SubParse::Parsed(DiffArgs { id, rev_a, rev_b }))
}

fn parse_rollback(
    args: &[String],
    global: &mut GlobalOpts,
) -> Result<SubParse<RollbackArgs>, String> {
    let mut id_raw: Option<String> = None;
    let mut to_rev: Option<u64> = None;
    let mut expected_revision = None;
    let mut message = None;
    let mut provenance = BTreeMap::new();

    let mut idx = 0usize;
    let mut after_double_dash = false;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }
        if !after_double_dash && (arg == "-h" || arg == "--help") {
            return Ok(SubParse::Help);
        }
        if !after_double_dash && try_consume_global_flag(arg, args, &mut idx, global, true)? {
            idx += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--to" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    to_rev = Some(parse_rev_num(v, flag)?);
                }
                "--rev" | "--expected-revision" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    expected_revision = Some(parse_rev_num(v, flag)?);
                }
                "-m" | "--message" => {
                    message = Some(next_val(flag, inline, args, &mut idx)?.to_string());
                }
                "--provenance" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    parse_provenance_kv(v, &mut provenance)?;
                }
                other => {
                    return Err(usage_err(format!(
                        "unknown flag '{other}' for rollback (run 'yylo-ledger rollback --help' for supported flags)"
                    )));
                }
            }
        } else if id_raw.is_none() {
            id_raw = Some(arg.to_string());
        } else {
            return Err(usage_err(format!(
                "unexpected extra argument '{arg}' for rollback"
            )));
        }
        idx += 1;
    }

    let raw = id_raw.ok_or_else(|| usage_err("rollback requires <id> --to <rev>"))?;
    let (id, rev_inline) = parse_target_and_rev(&raw).map_err(usage_err)?;
    let target = match (rev_inline, to_rev) {
        (Some(a), Some(b)) if a != b => {
            return Err(usage_err(format!(
                "conflicting target revisions: @{a} and --to {b}"
            )));
        }
        (Some(a), _) => a,
        (None, Some(b)) => b,
        (None, None) => {
            return Err(usage_err("rollback requires --to <rev> (or <id>@<rev>)"));
        }
    };

    Ok(SubParse::Parsed(RollbackArgs {
        id,
        to_rev: target,
        expected_revision,
        message,
        provenance,
    }))
}

fn parse_list(
    ns: Namespace,
    args: &[String],
    global: &mut GlobalOpts,
) -> Result<SubParse<ListArgs>, String> {
    let (default_kind, default_profile) = match ns {
        Namespace::Artifact => (Some(RecordKind::Artifact), None),
        Namespace::Wiki => (Some(RecordKind::Doc), Some("wiki".to_string())),
        Namespace::Task => (Some(RecordKind::Task), None),
        Namespace::Root | Namespace::Record => (None, None),
    };

    let mut out = ListArgs {
        kind: default_kind,
        status: None,
        tag: None,
        profile: default_profile,
        limit: 50,
        scope: Scope::Hot,
    };

    let mut idx = 0usize;
    let mut after_double_dash = false;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }
        if !after_double_dash && (arg == "-h" || arg == "--help") {
            return Ok(SubParse::Help);
        }
        if !after_double_dash && try_consume_global_flag(arg, args, &mut idx, global, true)? {
            idx += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--kind" | "-k" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    out.kind = Some(RecordKind::parse(v).ok_or_else(|| {
                        usage_err(format!(
                            "invalid --kind '{v}' (allowed values: {ALLOWED_KINDS_STR})"
                        ))
                    })?);
                }
                "--status" | "-s" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    out.status = Some(RecordStatus::parse(v).ok_or_else(|| {
                        usage_err(format!(
                            "invalid --status '{v}' (allowed values: {ALLOWED_STATUSES_STR})"
                        ))
                    })?);
                }
                "--tag" => {
                    out.tag = Some(next_val(flag, inline, args, &mut idx)?.to_string());
                }
                "--profile" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    if v.trim().is_empty() {
                        return Err(usage_err(
                            "invalid --profile '' (profile cannot be empty; common profiles: task, report, wiki, pdr, workflow, note, evidence, benchmark)",
                        ));
                    }
                    out.profile = Some(v.to_string());
                }
                "--limit" | "-n" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    out.limit = parse_usize(v, flag)?;
                }
                "--all" => {
                    out.scope = Scope::All;
                }
                "--scope" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    out.scope = Scope::parse(v).ok_or_else(|| {
                        usage_err(format!(
                            "invalid --scope '{v}' (allowed values: {ALLOWED_SCOPES_STR})"
                        ))
                    })?;
                }
                other => {
                    return Err(usage_err(format!(
                        "unknown flag '{other}' for list (run 'yylo-ledger list --help' for supported flags)"
                    )));
                }
            }
        } else {
            return Err(usage_err(format!("unexpected argument '{arg}' for list")));
        }
        idx += 1;
    }

    if out.scope == Scope::Archive
        && matches!(out.status, Some(s) if s != RecordStatus::Archive)
    {
        return Err(usage_err(format!(
            "conflicting filters: --scope archive cannot be combined with --status {}",
            out.status.unwrap().as_str()
        )));
    }

    Ok(SubParse::Parsed(out))
}

fn parse_search(
    ns: Namespace,
    args: &[String],
    global: &mut GlobalOpts,
) -> Result<SubParse<SearchArgs>, String> {
    let (default_kind, default_profile) = match ns {
        Namespace::Artifact => (Some(RecordKind::Artifact), None),
        Namespace::Wiki => (Some(RecordKind::Doc), Some("wiki".to_string())),
        Namespace::Task => (Some(RecordKind::Task), None),
        Namespace::Root | Namespace::Record => (None, None),
    };

    let mut out = SearchArgs {
        query: None,
        kind: default_kind,
        status: None,
        tag: None,
        profile: default_profile,
        limit: 50,
        projection: Projection::Summary,
        scope: Scope::Hot,
    };

    let mut positional_terms: Vec<String> = Vec::new();
    let mut idx = 0usize;
    let mut after_double_dash = false;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }
        if !after_double_dash && (arg == "-h" || arg == "--help") {
            return Ok(SubParse::Help);
        }
        // In search, `-q <query>` (or `-q=<query>`) takes a query value rather than acting as `--quiet`,
        // unless `-q` is at the end with no following value (or followed by another flag).
        if !after_double_dash {
            if let Some(inline_q) = arg.strip_prefix("-q=") {
                out.query = Some(inline_q.to_string());
                idx += 1;
                continue;
            }
            if arg == "-q" {
                if idx + 1 < args.len() && !args[idx + 1].starts_with('-') {
                    idx += 1;
                    out.query = Some(args[idx].clone());
                } else {
                    global.quiet = true;
                }
                idx += 1;
                continue;
            }
        }
        if !after_double_dash && try_consume_global_flag(arg, args, &mut idx, global, false)? {
            idx += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--query" | "--text" | "--body" => {
                    out.query = Some(next_val(flag, inline, args, &mut idx)?.to_string());
                }
                "--kind" | "-k" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    out.kind = Some(RecordKind::parse(v).ok_or_else(|| {
                        usage_err(format!(
                            "invalid --kind '{v}' (allowed values: {ALLOWED_KINDS_STR})"
                        ))
                    })?);
                }
                "--status" | "-s" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    out.status = Some(RecordStatus::parse(v).ok_or_else(|| {
                        usage_err(format!(
                            "invalid --status '{v}' (allowed values: {ALLOWED_STATUSES_STR})"
                        ))
                    })?);
                }
                "--tag" => {
                    out.tag = Some(next_val(flag, inline, args, &mut idx)?.to_string());
                }
                "--profile" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    if v.trim().is_empty() {
                        return Err(usage_err(
                            "invalid --profile '' (profile cannot be empty; common profiles: task, report, wiki, pdr, workflow, note, evidence, benchmark)",
                        ));
                    }
                    out.profile = Some(v.to_string());
                }
                "--limit" | "-n" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    out.limit = parse_usize(v, flag)?;
                }
                "--projection" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    out.projection = Projection::parse(v).ok_or_else(|| {
                        usage_err(format!(
                            "invalid --projection '{v}' (allowed values: {ALLOWED_PROJECTIONS_STR})"
                        ))
                    })?;
                }
                "--all" => {
                    out.scope = Scope::All;
                }
                "--scope" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    out.scope = Scope::parse(v).ok_or_else(|| {
                        usage_err(format!(
                            "invalid --scope '{v}' (allowed values: {ALLOWED_SCOPES_STR})"
                        ))
                    })?;
                }
                other => {
                    return Err(usage_err(format!(
                        "unknown flag '{other}' for search (run 'yylo-ledger search --help' for supported flags)"
                    )));
                }
            }
        } else {
            positional_terms.push(arg.to_string());
        }
        idx += 1;
    }

    if out.scope == Scope::Archive
        && matches!(out.status, Some(s) if s != RecordStatus::Archive)
    {
        return Err(usage_err(format!(
            "conflicting filters: --scope archive cannot be combined with --status {}",
            out.status.unwrap().as_str()
        )));
    }

    if out.query.is_some() && !positional_terms.is_empty() {
        return Err(usage_err(format!(
            "unexpected positional argument '{}' when --query/-q is already specified (quote multi-word queries, e.g. --query \"foo bar\")",
            positional_terms[0]
        )));
    }
    if out.query.is_none() && !positional_terms.is_empty() {
        out.query = Some(positional_terms.join(" "));
    }

    Ok(SubParse::Parsed(out))
}

fn parse_ready(args: &[String], global: &mut GlobalOpts) -> Result<SubParse<ReadyArgs>, String> {
    let mut tag = None;
    let mut limit = 50usize;
    let mut idx = 0usize;
    let mut after_double_dash = false;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }
        if !after_double_dash && (arg == "-h" || arg == "--help") {
            return Ok(SubParse::Help);
        }
        if !after_double_dash && try_consume_global_flag(arg, args, &mut idx, global, true)? {
            idx += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--tag" => {
                    tag = Some(next_val(flag, inline, args, &mut idx)?.to_string());
                }
                "--limit" | "-n" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    limit = parse_usize(v, flag)?;
                }
                other => {
                    return Err(usage_err(format!(
                        "unknown flag '{other}' for ready (run 'yylo-ledger ready --help' for supported flags)"
                    )));
                }
            }
        } else {
            return Err(usage_err(format!("unexpected argument '{arg}' for ready")));
        }
        idx += 1;
    }
    Ok(SubParse::Parsed(ReadyArgs { tag, limit }))
}

fn parse_deps(args: &[String], global: &mut GlobalOpts) -> Result<SubParse<DepsArgs>, String> {
    let mut id: Option<String> = None;
    let mut idx = 0usize;
    let mut after_double_dash = false;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }
        if !after_double_dash && (arg == "-h" || arg == "--help") {
            return Ok(SubParse::Help);
        }
        if !after_double_dash && try_consume_global_flag(arg, args, &mut idx, global, true)? {
            idx += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            return Err(usage_err(format!(
                "unknown flag '{arg}' for deps (run 'yylo-ledger deps --help' for supported flags)"
            )));
        }
        if id.is_none() {
            validate_target_identity(arg).map_err(usage_err)?;
            id = Some(arg.to_string());
        } else {
            return Err(usage_err(format!(
                "unexpected extra argument '{arg}' for deps"
            )));
        }
        idx += 1;
    }
    let id = id.ok_or_else(|| usage_err("deps requires <id>"))?;
    Ok(SubParse::Parsed(DepsArgs { id }))
}

fn parse_archive(args: &[String], global: &mut GlobalOpts) -> Result<SubParse<ArchiveArgs>, String> {
    let mut id: Option<String> = None;
    let mut expected_revision = None;
    let mut message = None;
    let mut provenance = BTreeMap::new();

    let mut idx = 0usize;
    let mut after_double_dash = false;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }
        if !after_double_dash && (arg == "-h" || arg == "--help") {
            return Ok(SubParse::Help);
        }
        if !after_double_dash && try_consume_global_flag(arg, args, &mut idx, global, true)? {
            idx += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--rev" | "--expected-revision" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    expected_revision = Some(parse_rev_num(v, flag)?);
                }
                "-m" | "--message" => {
                    message = Some(next_val(flag, inline, args, &mut idx)?.to_string());
                }
                "--provenance" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    parse_provenance_kv(v, &mut provenance)?;
                }
                other => {
                    return Err(usage_err(format!(
                        "unknown flag '{other}' for archive (run 'yylo-ledger archive --help' for supported flags)"
                    )));
                }
            }
        } else if id.is_none() {
            validate_target_identity(arg).map_err(usage_err)?;
            id = Some(arg.to_string());
        } else {
            return Err(usage_err(format!(
                "unexpected extra argument '{arg}' for archive"
            )));
        }
        idx += 1;
    }

    let id = id.ok_or_else(|| usage_err("archive requires <id>"))?;
    Ok(SubParse::Parsed(ArchiveArgs {
        id,
        expected_revision,
        message,
        provenance,
    }))
}

fn parse_import_legacy(
    args: &[String],
    global: &mut GlobalOpts,
) -> Result<SubParse<ImportLegacyArgs>, String> {
    let mut from = PathBuf::from(".juno_task");
    let mut apply = false;
    let mut saw_dry_run = false;
    let mut saw_apply = false;

    let mut idx = 0usize;
    let mut after_double_dash = false;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }
        if !after_double_dash && (arg == "-h" || arg == "--help") {
            return Ok(SubParse::Help);
        }
        if !after_double_dash && try_consume_global_flag(arg, args, &mut idx, global, true)? {
            idx += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            match flag {
                "--from" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    if v.is_empty() {
                        return Err(usage_err("--from path cannot be empty"));
                    }
                    from = PathBuf::from(v);
                }
                "--dry-run" => {
                    saw_dry_run = true;
                    apply = false;
                }
                "--apply" => {
                    saw_apply = true;
                    apply = true;
                }
                other => {
                    return Err(usage_err(format!(
                        "unknown flag '{other}' for import-legacy (run 'yylo-ledger import-legacy --help' for supported flags)"
                    )));
                }
            }
        } else {
            return Err(usage_err(format!(
                "unexpected argument '{arg}' for import-legacy"
            )));
        }
        idx += 1;
    }

    if saw_dry_run && saw_apply {
        return Err(usage_err("cannot combine --dry-run and --apply"));
    }

    Ok(SubParse::Parsed(ImportLegacyArgs { from, apply }))
}

fn parse_git_sync(
    args: &[String],
    global: &mut GlobalOpts,
) -> Result<SubParse<GitSyncAction>, String> {
    let mut mode: Option<&'static str> = None;
    let mut limit = 20usize;
    let mut remote = String::new();
    let mut message: Option<String> = None;

    let mut idx = 0usize;
    let mut after_double_dash = false;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }
        if !after_double_dash && (arg == "-h" || arg == "--help") {
            return Ok(SubParse::Help);
        }
        if !after_double_dash && try_consume_global_flag(arg, args, &mut idx, global, true)? {
            idx += 1;
            continue;
        }
        if !after_double_dash && arg.starts_with('-') {
            let (flag, inline) = split_flag(arg);
            let mut set_mode = |next_mode: &'static str| -> Result<(), String> {
                if let Some(prev) = mode {
                    if prev != next_mode {
                        return Err(usage_err(format!(
                            "conflicting git-sync modes: --{prev} and --{next_mode}"
                        )));
                    }
                }
                mode = Some(next_mode);
                Ok(())
            };
            match flag {
                "--status" => {
                    set_mode("status")?;
                }
                "--commit" => {
                    set_mode("commit")?;
                }
                "--log" => {
                    set_mode("log")?;
                }
                "--limit" | "-n" => {
                    let v = next_val(flag, inline, args, &mut idx)?;
                    limit = parse_usize(v, flag)?;
                }
                "--fetch" => {
                    set_mode("fetch")?;
                    let v = next_val(flag, inline, args, &mut idx)?;
                    remote = git_sync::validate_remote_name(v)
                        .map_err(usage_err)?
                        .to_string();
                }
                "--push" => {
                    set_mode("push")?;
                    let v = next_val(flag, inline, args, &mut idx)?;
                    remote = git_sync::validate_remote_name(v)
                        .map_err(usage_err)?
                        .to_string();
                }
                "-m" | "--message" => {
                    message = Some(next_val(flag, inline, args, &mut idx)?.to_string());
                }
                other => {
                    return Err(usage_err(format!(
                        "unknown flag '{other}' for git-sync (run 'yylo-ledger git-sync --help' for supported flags)"
                    )));
                }
            }
        } else {
            return Err(usage_err(format!(
                "unexpected argument '{arg}' for git-sync"
            )));
        }
        idx += 1;
    }

    Ok(SubParse::Parsed(match mode.unwrap_or("status") {
        "commit" => GitSyncAction::Commit { message },
        "log" => GitSyncAction::Log { limit },
        "fetch" => GitSyncAction::Fetch { remote },
        "push" => GitSyncAction::Push { remote },
        _ => GitSyncAction::Status,
    }))
}

fn parse_doctor(args: &[String], global: &mut GlobalOpts) -> Result<SubParse<()>, String> {
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "-h" || arg == "--help" {
            return Ok(SubParse::Help);
        }
        if try_consume_global_flag(arg, args, &mut idx, global, true)? {
            idx += 1;
            continue;
        }
        return Err(usage_err(format!(
            "unknown argument '{arg}' for doctor (run 'yylo-ledger doctor --help' for usage)"
        )));
    }
    Ok(SubParse::Parsed(()))
}

// =============================================================================
// Command Dispatcher
// =============================================================================

fn open_store(global: &GlobalOpts) -> Result<LedgerStore, String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    LedgerStore::open(&cwd, global.dir.as_deref())
}

fn read_bounded_from_reader<R: Read>(
    reader: R,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let cap = (max_bytes as u64).saturating_add(1);
    reader
        .take(cap)
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read {label}: {e}"))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "PAYLOAD_TOO_LARGE: {label} exceeds maximum size of {max_bytes} bytes"
        ));
    }
    Ok(buf)
}

fn read_bounded_file(path: &Path, max_bytes: usize, label: &str) -> Result<Vec<u8>, String> {
    let file = fs::File::open(path)
        .map_err(|e| format!("failed to open {label} '{}': {e}", path.display()))?;
    if let Ok(meta) = file.metadata() {
        if meta.is_file() && meta.len() > max_bytes as u64 {
            return Err(format!(
                "PAYLOAD_TOO_LARGE: {label} '{}' ({} bytes) exceeds maximum size of {max_bytes} bytes",
                path.display(),
                meta.len()
            ));
        }
    }
    read_bounded_from_reader(file, max_bytes, &format!("{label} '{}'", path.display()))
}

fn read_bounded_utf8_file(path: &Path, max_bytes: usize, label: &str) -> Result<String, String> {
    let bytes = read_bounded_file(path, max_bytes, label)?;
    String::from_utf8(bytes)
        .map_err(|e| format!("{label} '{}' is not valid UTF-8: {e}", path.display()))
}

fn read_stdin_bytes() -> Result<Vec<u8>, String> {
    read_bounded_from_reader(io::stdin(), MAX_INPUT_BYTES, "stdin")
}

fn read_body_bytes(source: &BodySource, positional: &[String]) -> Result<Option<Vec<u8>>, String> {
    match source {
        BodySource::Text(s) => {
            if s.len() > MAX_INPUT_BYTES {
                return Err(format!(
                    "PAYLOAD_TOO_LARGE: inline body exceeds maximum size of {MAX_INPUT_BYTES} bytes"
                ));
            }
            Ok(Some(s.as_bytes().to_vec()))
        }
        BodySource::File(p) => Ok(Some(read_bounded_file(p, MAX_INPUT_BYTES, "file")?)),
        BodySource::Stdin => Ok(Some(read_stdin_bytes()?)),
        BodySource::None => {
            if !positional.is_empty() {
                let joined = positional.join(" ");
                if joined.len() > MAX_INPUT_BYTES {
                    return Err(format!(
                        "PAYLOAD_TOO_LARGE: positional body exceeds maximum size of {MAX_INPUT_BYTES} bytes"
                    ));
                }
                Ok(Some(joined.into_bytes()))
            } else {
                Ok(None)
            }
        }
    }
}

fn derive_title(explicit: Option<&str>, body: &[u8], source: &BodySource) -> String {
    if let Some(t) = explicit {
        let trimmed = t.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(text) = std::str::from_utf8(body) {
        for line in text.lines() {
            let trimmed = line.trim().trim_start_matches('#').trim();
            if !trimmed.is_empty() {
                return truncate_chars(trimmed, 80);
            }
        }
    }
    if let BodySource::File(p) = source {
        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
            if !name.is_empty() {
                return truncate_chars(name, 80);
            }
        }
    }
    "Untitled".to_string()
}

fn write_line(out: &mut dyn Write, line: &str) -> Result<(), String> {
    writeln!(out, "{line}").map_err(|e| format!("failed to write output: {e}"))
}

fn dispatch(parsed: ParsedCli, out: &mut dyn Write) -> Result<u8, String> {
    let global = parsed.global;
    match parsed.command {
        Command::Version => {
            if global.format == Some(OutputFormat::Json) {
                write_line(
                    out,
                    &format!(r#"{{"name":"yylo-ledger","version":{}}}"#, escape_str(VERSION)),
                )?;
            } else {
                write_line(out, &format!("yylo-ledger {VERSION}"))?;
            }
            Ok(0)
        }
        Command::Help(topic) => {
            print_help(topic.as_deref(), out)?;
            Ok(0)
        }
        Command::Create(args) => cmd_create(&global, args, out),
        Command::Get(args) => cmd_get(&global, args, out),
        Command::Edit(args) => cmd_edit(&global, args, out),
        Command::Patch(args) => cmd_patch(&global, args, out),
        Command::History(args) => cmd_history(&global, args, out),
        Command::Diff(args) => cmd_diff(&global, args, out),
        Command::Rollback(args) => cmd_rollback(&global, args, out),
        Command::List(args) => cmd_list(&global, args, out),
        Command::Search(args) => cmd_search(&global, args, out),
        Command::Ready(args) => cmd_ready(&global, args, out),
        Command::Deps(args) => cmd_deps(&global, args, out),
        Command::Archive(args) => cmd_archive(&global, args, out),
        Command::ImportLegacy(args) => cmd_import_legacy(&global, args, out),
        Command::GitSync(action) => cmd_git_sync(&global, action, out),
        Command::WikiPath => cmd_wiki_path(&global, out),
        Command::Doctor => cmd_doctor(&global, out),
    }
}

fn cmd_create(global: &GlobalOpts, args: CreateArgs, out: &mut dyn Write) -> Result<u8, String> {
    let store = open_store(global)?;
    let content = read_body_bytes(&args.body, &args.positional_body)?.unwrap_or_default();
    let title = derive_title(args.title.as_deref(), &content, &args.body);

    let profile = args.profile.unwrap_or_else(|| match args.kind {
        RecordKind::Task => "task".to_string(),
        RecordKind::Artifact => "report".to_string(),
        RecordKind::Doc => "wiki".to_string(),
    });
    let status = args.status.unwrap_or(match args.kind {
        RecordKind::Task => RecordStatus::Backlog,
        RecordKind::Artifact | RecordKind::Doc => RecordStatus::Todo,
    });
    let media_type = args
        .media_type
        .unwrap_or_else(|| "text/markdown".to_string());
    let message = args
        .message
        .unwrap_or_else(|| "initial revision".to_string());

    let req = CreateRecordRequest {
        id: args.id,
        kind: args.kind,
        profile,
        title,
        status,
        tags: args.tags,
        blocked_by: args.blocked_by,
        relations: args.relations,
        content,
        media_type,
        provenance: args.provenance,
        message: message.clone(),
        commit_hash: args.commit_hash,
        check_secrets: true,
    };

    let rev = store.create_record(req)?;
    git_sync::spawn_auto_flush(&store, &format!("create {}: {message}", rev.id));

    print_mutation_result(global, &rev, "created", out)?;
    Ok(0)
}

fn cmd_get(global: &GlobalOpts, args: GetArgs, out: &mut dyn Write) -> Result<u8, String> {
    let store = open_store(global)?;
    let resolved_id = store.resolve_identity(&args.id)?;
    let rev = store.get_record(&resolved_id, args.rev)?;

    if let Some(out_path) = args.out {
        if let Some(limit) = args.max_content_bytes {
            if rev.content_size > limit as u64 {
                return Err(format!(
                    "content size {} exceeds limit {} bytes",
                    rev.content_size, limit
                ));
            }
        }
        let verified = store.verify_object(&rev.content_sha256, rev.content_size)?;
        if let Some(limit) = args.max_content_bytes {
            if verified.len() > limit {
                return Err(format!(
                    "content size {} exceeds limit {} bytes",
                    verified.len(),
                    limit
                ));
            }
        }
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    format!("failed to create directory '{}': {e}", parent.display())
                })?;
            }
        }
        fs::write(&out_path, &verified)
            .map_err(|e| format!("failed to write '{}': {e}", out_path.display()))?;
        if !global.quiet {
            match global.format.unwrap_or(OutputFormat::Table) {
                OutputFormat::Json | OutputFormat::Ndjson => {
                    write_line(
                        out,
                        &format!(
                            r#"{{"id":{},"revision":{},"sha256":{},"size":{},"out":{}}}"#,
                            escape_str(&rev.id),
                            rev.revision,
                            escape_str(&rev.content_sha256),
                            verified.len(),
                            escape_str(&out_path.to_string_lossy())
                        ),
                    )?;
                }
                OutputFormat::Raw => {
                    write_line(out, &out_path.display().to_string())?;
                }
                OutputFormat::Table => {
                    write_line(
                        out,
                        &format!(
                            "Wrote {}@v{} ({} bytes, sha256={}) to {}",
                            rev.id,
                            rev.revision,
                            verified.len(),
                            short_sha(&rev.content_sha256),
                            out_path.display()
                        ),
                    )?;
                }
            }
        }
        return Ok(0);
    }

    if args.content {
        let limit = args.max_content_bytes.unwrap_or(MAX_CONTENT_BYTES_CAP);
        if rev.content_size > limit as u64 {
            return Err(format!(
                "content size {} exceeds limit {} bytes",
                rev.content_size, limit
            ));
        }
        let bytes = store.verify_object(&rev.content_sha256, rev.content_size)?;
        if bytes.len() > limit {
            return Err(format!(
                "content size {} exceeds limit {} bytes",
                bytes.len(),
                limit
            ));
        }
        out.write_all(&bytes)
            .map_err(|e| format!("failed to write content to stdout: {e}"))?;
        return Ok(0);
    }

    match global.format.unwrap_or(OutputFormat::Table) {
        OutputFormat::Raw => {
            if let Some(limit) = args.max_content_bytes {
                if rev.content_size > limit as u64 {
                    return Err(format!(
                        "content size {} exceeds limit {} bytes",
                        rev.content_size, limit
                    ));
                }
            }
            let verified = store.verify_object(&rev.content_sha256, rev.content_size)?;
            if let Some(limit) = args.max_content_bytes {
                if verified.len() > limit {
                    return Err(format!(
                        "content size {} exceeds limit {} bytes",
                        verified.len(),
                        limit
                    ));
                }
            }
            out.write_all(&verified)
                .map_err(|e| format!("failed to write raw output: {e}"))?;
        }
        OutputFormat::Json | OutputFormat::Ndjson => {
            let bytes = store.verify_object(&rev.content_sha256, rev.content_size)?;
            write_line(out, &revision_with_content_json(&rev, &bytes))?;
        }
        OutputFormat::Table => {
            let bytes = store.verify_object(&rev.content_sha256, rev.content_size)?;
            print_record_detail_table(&rev, &bytes, out)?;
        }
    }

    Ok(0)
}

fn cmd_edit(global: &GlobalOpts, args: EditArgs, out: &mut dyn Write) -> Result<u8, String> {
    let store = open_store(global)?;
    let resolved_id = store.resolve_identity(&args.id)?;
    let new_content = read_body_bytes(&args.body, &[])?;

    let agent_response = match (args.response, args.response_file) {
        (Some(r), _) => Some(r),
        (None, Some(path)) => Some(read_bounded_utf8_file(
            &path,
            MAX_SNIPPET_FILE_BYTES,
            "response file",
        )?),
        (None, None) => None,
    };

    let msg = args.message.unwrap_or_default();
    let opts = EditOptions {
        expected_rev: args.expected_revision,
        title: args.title,
        status: args.status,
        tags: args.tags,
        blocked_by: args.blocked_by,
        media_type: args.media_type,
        message: msg.clone(),
        provenance: args.provenance,
        commit_hash: args.commit_hash,
        agent_response,
        check_secrets: true,
    };

    let rev = edit_record(&store, &resolved_id, new_content.as_deref(), opts)?;
    git_sync::spawn_auto_flush(&store, &format!("edit {}@v{}: {msg}", rev.id, rev.revision));

    print_mutation_result(global, &rev, "updated", out)?;
    Ok(0)
}

fn cmd_patch(global: &GlobalOpts, args: PatchArgs, out: &mut dyn Write) -> Result<u8, String> {
    let store = open_store(global)?;
    let resolved_id = store.resolve_identity(&args.id)?;
    let old_str = match (args.old_text, args.old_file) {
        (Some(s), _) => s,
        (None, Some(p)) => read_bounded_utf8_file(&p, MAX_SNIPPET_FILE_BYTES, "--old-file")?,
        (None, None) => return Err(usage_err("patch requires --old or --old-file")),
    };
    let new_str = match (args.new_text, args.new_file) {
        (Some(s), _) => s,
        (None, Some(p)) => read_bounded_utf8_file(&p, MAX_SNIPPET_FILE_BYTES, "--new-file")?,
        (None, None) => return Err(usage_err("patch requires --new or --new-file")),
    };

    let msg = args.message.unwrap_or_else(|| "patch content".to_string());
    let rev = patch_record(
        &store,
        &resolved_id,
        &old_str,
        &new_str,
        args.replace_all,
        args.expected_revision,
        msg.clone(),
        args.provenance,
    )?;
    git_sync::spawn_auto_flush(&store, &format!("patch {}@v{}: {msg}", rev.id, rev.revision));

    print_mutation_result(global, &rev, "patched", out)?;
    Ok(0)
}

fn cmd_history(global: &GlobalOpts, args: HistoryArgs, out: &mut dyn Write) -> Result<u8, String> {
    let store = open_store(global)?;
    let resolved_id = store.resolve_identity(&args.id)?;
    let revisions = store.get_history(&resolved_id)?;

    match global.format.unwrap_or(OutputFormat::Table) {
        OutputFormat::Json => {
            let items: Vec<String> = revisions.iter().map(revision_to_json).collect();
            write_line(
                out,
                &format!(
                    r#"{{"id":{},"count":{},"revisions":[{}]}}"#,
                    escape_str(&resolved_id),
                    items.len(),
                    items.join(",")
                ),
            )?;
        }
        OutputFormat::Ndjson => {
            for rev in &revisions {
                write_line(out, &revision_to_json(rev))?;
            }
        }
        OutputFormat::Raw => {
            for rev in &revisions {
                write_line(out, &format!("v{}\t{}", rev.revision, rev.content_sha256))?;
            }
        }
        OutputFormat::Table => {
            if revisions.is_empty() {
                write_line(out, &format!("(no revisions for {resolved_id})"))?;
                return Ok(0);
            }
            let headers = ["REV", "SHA256", "SIZE", "TIMESTAMP", "ACTOR", "MESSAGE"];
            let mut rows: Vec<[String; 6]> = Vec::with_capacity(revisions.len());
            for rev in &revisions {
                let actor = rev
                    .provenance
                    .get("actor")
                    .or_else(|| rev.provenance.get("agent"))
                    .map(String::as_str)
                    .unwrap_or("-");
                rows.push([
                    format!("v{}", rev.revision),
                    short_sha(&rev.content_sha256).to_string(),
                    format_size(rev.content_size),
                    rev.updated_at.clone(),
                    truncate_chars(actor, 20),
                    truncate_chars(&rev.message, 48),
                ]);
            }
            print_table(&headers, &rows, out)?;
        }
    }
    Ok(0)
}

fn cmd_diff(global: &GlobalOpts, args: DiffArgs, out: &mut dyn Write) -> Result<u8, String> {
    let store = open_store(global)?;
    let resolved_id = store.resolve_identity(&args.id)?;
    let latest = store.get_record(&resolved_id, None)?;
    let (rev_a, rev_b) = match (args.rev_a, args.rev_b) {
        (Some(a), Some(b)) => (a, b),
        (Some(a), None) => (a, latest.revision),
        (None, Some(b)) => (b.saturating_sub(1).max(1), b),
        (None, None) => (latest.revision.saturating_sub(1).max(1), latest.revision),
    };

    let diff_text = diff_revisions(&store, &resolved_id, Some(rev_a), Some(rev_b))?;

    match global.format.unwrap_or(OutputFormat::Table) {
        OutputFormat::Json | OutputFormat::Ndjson => {
            write_line(
                out,
                &format!(
                    r#"{{"id":{},"from_revision":{},"to_revision":{},"diff":{}}}"#,
                    escape_str(&resolved_id),
                    rev_a,
                    rev_b,
                    escape_str(&diff_text)
                ),
            )?;
        }
        OutputFormat::Table | OutputFormat::Raw => {
            write!(out, "{diff_text}").map_err(|e| format!("failed to write diff: {e}"))?;
            if !diff_text.is_empty() && !diff_text.ends_with('\n') {
                write_line(out, "")?;
            }
        }
    }
    Ok(0)
}

fn cmd_rollback(
    global: &GlobalOpts,
    args: RollbackArgs,
    out: &mut dyn Write,
) -> Result<u8, String> {
    let store = open_store(global)?;
    let resolved_id = store.resolve_identity(&args.id)?;
    let msg = args
        .message
        .unwrap_or_else(|| format!("rollback to rev {}", args.to_rev));

    let rev = rollback_record(
        &store,
        &resolved_id,
        args.to_rev,
        args.expected_revision,
        msg.clone(),
        args.provenance,
    )?;
    git_sync::spawn_auto_flush(
        &store,
        &format!("rollback {}@v{}: {msg}", rev.id, rev.revision),
    );

    print_mutation_result(global, &rev, &format!("rolled back to v{}", args.to_rev), out)?;
    Ok(0)
}

fn cmd_list(global: &GlobalOpts, args: ListArgs, out: &mut dyn Write) -> Result<u8, String> {
    let store = open_store(global)?;
    let index = LedgerIndex::open(&store)?;

    let (status, include_archived) = match args.scope {
        Scope::Hot => (args.status, args.status == Some(RecordStatus::Archive)),
        Scope::Archive => (Some(RecordStatus::Archive), true),
        Scope::All => (args.status, true),
    };

    let filter = SearchFilter {
        query: None,
        kind: args.kind,
        profile: args.profile,
        status,
        include_archived,
        tag: args.tag,
        limit: args.limit,
    };

    let hits = index.search(&store, &filter)?;
    print_hits(global, &store, &hits, Projection::Summary, out)?;
    Ok(0)
}

fn cmd_search(global: &GlobalOpts, args: SearchArgs, out: &mut dyn Write) -> Result<u8, String> {
    let store = open_store(global)?;
    let index = LedgerIndex::open(&store)?;

    let (status, include_archived) = match args.scope {
        Scope::Hot => (args.status, args.status == Some(RecordStatus::Archive)),
        Scope::Archive => (Some(RecordStatus::Archive), true),
        Scope::All => (args.status, true),
    };

    let filter = SearchFilter {
        query: args.query,
        kind: args.kind,
        profile: args.profile,
        status,
        include_archived,
        tag: args.tag,
        limit: args.limit,
    };

    let hits = index.search(&store, &filter)?;
    print_hits(global, &store, &hits, args.projection, out)?;
    Ok(0)
}

fn cmd_ready(global: &GlobalOpts, args: ReadyArgs, out: &mut dyn Write) -> Result<u8, String> {
    let store = open_store(global)?;
    let index = LedgerIndex::open(&store)?;

    let hits = index.list_ready_tasks(&store, args.tag.as_deref(), args.limit)?;
    print_hits(global, &store, &hits, Projection::Summary, out)?;
    Ok(0)
}

fn cmd_deps(global: &GlobalOpts, args: DepsArgs, out: &mut dyn Write) -> Result<u8, String> {
    let store = open_store(global)?;
    let resolved_id = store.resolve_identity(&args.id)?;
    let target = store.get_record(&resolved_id, None)?;

    let mut upstream: Vec<(String, String, String)> = Vec::new();
    for blocker_id in &target.blocked_by {
        match store.get_record(blocker_id, None) {
            Ok(b) => upstream.push((b.id, b.status.as_str().to_string(), b.title)),
            Err(_) => upstream.push((
                blocker_id.clone(),
                "missing".to_string(),
                "(record not found)".to_string(),
            )),
        }
    }

    let index = LedgerIndex::open(&store)?;
    let downstream_hits = index.list_dependents(&store, &target.id)?;
    let downstream: Vec<(String, String, String)> = downstream_hits
        .into_iter()
        .map(|h| (h.id, h.status.as_str().to_string(), h.title))
        .collect();

    match global.format.unwrap_or(OutputFormat::Table) {
        OutputFormat::Json | OutputFormat::Ndjson => {
            let up_json: Vec<String> = upstream
                .iter()
                .map(|(id, st, title)| {
                    format!(
                        r#"{{"id":{},"status":{},"title":{}}}"#,
                        escape_str(id),
                        escape_str(st),
                        escape_str(title)
                    )
                })
                .collect();
            let down_json: Vec<String> = downstream
                .iter()
                .map(|(id, st, title)| {
                    format!(
                        r#"{{"id":{},"status":{},"title":{}}}"#,
                        escape_str(id),
                        escape_str(st),
                        escape_str(title)
                    )
                })
                .collect();
            write_line(
                out,
                &format!(
                    r#"{{"id":{},"status":"{}","title":{},"blocked_by":[{}],"blocks":[{}]}}"#,
                    escape_str(&target.id),
                    target.status.as_str(),
                    escape_str(&target.title),
                    up_json.join(","),
                    down_json.join(",")
                ),
            )?;
        }
        OutputFormat::Raw => {
            for (id, st, _) in &upstream {
                write_line(out, &format!("blocked_by\t{id}\t{st}"))?;
            }
            for (id, st, _) in &downstream {
                write_line(out, &format!("blocks\t{id}\t{st}"))?;
            }
        }
        OutputFormat::Table => {
            write_line(
                out,
                &format!("{} [{}] {}", target.id, target.status.as_str(), target.title),
            )?;
            write_line(out, &format!("\nBlocked by ({}):", upstream.len()))?;
            if upstream.is_empty() {
                write_line(out, "  (none)")?;
            } else {
                for (id, st, title) in &upstream {
                    write_line(
                        out,
                        &format!("  {id:<20} [{st:<11}] {}", truncate_chars(title, 60)),
                    )?;
                }
            }
            write_line(out, &format!("\nBlocks ({}):", downstream.len()))?;
            if downstream.is_empty() {
                write_line(out, "  (none)")?;
            } else {
                for (id, st, title) in &downstream {
                    write_line(
                        out,
                        &format!("  {id:<20} [{st:<11}] {}", truncate_chars(title, 60)),
                    )?;
                }
            }
        }
    }
    Ok(0)
}

fn cmd_archive(global: &GlobalOpts, args: ArchiveArgs, out: &mut dyn Write) -> Result<u8, String> {
    let store = open_store(global)?;
    let resolved_id = store.resolve_identity(&args.id)?;
    let msg = args
        .message
        .unwrap_or_else(|| "archive record".to_string());
    let opts = EditOptions {
        expected_rev: args.expected_revision,
        status: Some(RecordStatus::Archive),
        message: msg.clone(),
        provenance: args.provenance,
        check_secrets: true,
        ..EditOptions::default()
    };

    let rev = edit_record(&store, &resolved_id, None, opts)?;
    git_sync::spawn_auto_flush(
        &store,
        &format!("archive {}@v{}: {msg}", rev.id, rev.revision),
    );

    print_mutation_result(global, &rev, "archived", out)?;
    Ok(0)
}

fn cmd_import_legacy(
    global: &GlobalOpts,
    args: ImportLegacyArgs,
    out: &mut dyn Write,
) -> Result<u8, String> {
    let store = open_store(global)?;
    let report = import_legacy_juno_task(&store, &args.from, args.apply)?;

    if args.apply {
        git_sync::spawn_auto_flush(
            &store,
            &format!("import-legacy ({} records)", report.imported),
        );
    }

    match global.format.unwrap_or(OutputFormat::Table) {
        OutputFormat::Json | OutputFormat::Ndjson => {
            let errs: Vec<String> = report.errors.iter().map(|e| escape_str(e)).collect();
            write_line(
                out,
                &format!(
                    r#"{{"dry_run":{},"from":{},"tasks_found":{},"docs_found":{},"artifacts_found":{},"imported":{},"skipped_existing":{},"error_count":{},"errors":[{}]}}"#,
                    !args.apply,
                    escape_str(&args.from.to_string_lossy()),
                    report.tasks_found,
                    report.docs_found,
                    report.artifacts_found,
                    report.imported,
                    report.skipped_existing,
                    report.errors.len(),
                    errs.join(",")
                ),
            )?;
        }
        OutputFormat::Raw => {
            write_line(
                out,
                &format!(
                    "{}\t{}\t{}",
                    report.imported,
                    report.skipped_existing,
                    report.errors.len()
                ),
            )?;
        }
        OutputFormat::Table => {
            let mode = if args.apply { "apply" } else { "dry-run" };
            write_line(
                out,
                &format!("Legacy import ({mode}) from {}", args.from.display()),
            )?;
            write_line(out, &format!("  tasks found:      {}", report.tasks_found))?;
            write_line(out, &format!("  docs found:       {}", report.docs_found))?;
            write_line(
                out,
                &format!("  artifacts found:  {}", report.artifacts_found),
            )?;
            write_line(out, &format!("  imported:         {}", report.imported))?;
            write_line(
                out,
                &format!("  skipped existing: {}", report.skipped_existing),
            )?;
            write_line(out, &format!("  errors:           {}", report.errors.len()))?;
            for err in &report.errors {
                write_line(out, &format!("  ! {err}"))?;
            }
        }
    }

    if !report.errors.is_empty() {
        Ok(1)
    } else {
        Ok(0)
    }
}

fn cmd_git_sync(
    global: &GlobalOpts,
    action: GitSyncAction,
    out: &mut dyn Write,
) -> Result<u8, String> {
    let store = open_store(global)?;

    match action {
        GitSyncAction::Status => {
            let st = git_sync::status(&store)?;
            match global.format.unwrap_or(OutputFormat::Table) {
                OutputFormat::Json | OutputFormat::Ndjson => {
                    write_line(
                        out,
                        &format!(
                            r#"{{"in_git_repo":{},"auto_enabled":{},"ref_name":{},"ref_sha":{},"ledger_files":{}}}"#,
                            st.in_git_repo,
                            st.auto_enabled,
                            escape_str(&st.ref_name),
                            opt_json_str(st.ref_sha.as_deref()),
                            st.ledger_files
                        ),
                    )?;
                }
                OutputFormat::Raw => {
                    write_line(
                        out,
                        &format!(
                            "{}\t{}\t{}",
                            st.ref_name,
                            st.ref_sha.as_deref().unwrap_or("-"),
                            st.ledger_files
                        ),
                    )?;
                }
                OutputFormat::Table => {
                    write_line(
                        out,
                        &format!(
                            "in git repo:     {}",
                            if st.in_git_repo { "yes" } else { "no" }
                        ),
                    )?;
                    write_line(out, &format!("git-sync ref:    {}", st.ref_name))?;
                    write_line(
                        out,
                        &format!(
                            "git-sync head:   {}",
                            st.ref_sha.as_deref().unwrap_or("(none)")
                        ),
                    )?;
                    write_line(out, &format!("ledger files:    {}", st.ledger_files))?;
                    write_line(
                        out,
                        &format!(
                            "auto-flush:      {}",
                            if st.auto_enabled {
                                "enabled"
                            } else {
                                "disabled"
                            }
                        ),
                    )?;
                }
            }
        }
        GitSyncAction::Commit { message } => {
            let msg = message.as_deref().unwrap_or("yylo-ledger snapshot");
            let c = git_sync::commit_snapshot(&store, msg)?;
            match global.format.unwrap_or(OutputFormat::Table) {
                OutputFormat::Json | OutputFormat::Ndjson => {
                    write_line(
                        out,
                        &format!(
                            r#"{{"committed":true,"changed":{},"ref_name":{},"commit_sha":{},"tree_sha":{},"files_staged":{}}}"#,
                            c.changed,
                            escape_str(&c.ref_name),
                            escape_str(&c.commit_sha),
                            escape_str(&c.tree_sha),
                            c.files_staged
                        ),
                    )?;
                }
                OutputFormat::Raw => write_line(out, &c.commit_sha)?,
                OutputFormat::Table => {
                    if c.changed {
                        write_line(
                            out,
                            &format!(
                                "Committed ledger snapshot {} to {} ({} files)",
                                short_sha(&c.commit_sha),
                                c.ref_name,
                                c.files_staged
                            ),
                        )?;
                    } else {
                        write_line(
                            out,
                            &format!(
                                "Ledger snapshot unchanged at {} ({})",
                                short_sha(&c.commit_sha),
                                c.ref_name
                            ),
                        )?;
                    }
                }
            }
        }
        GitSyncAction::Log { limit } => {
            let entries = git_sync::log(&store, limit)?;
            match global.format.unwrap_or(OutputFormat::Table) {
                OutputFormat::Json => {
                    let items: Vec<String> = entries
                        .iter()
                        .map(|e| {
                            format!(
                                r#"{{"sha":{},"timestamp":{},"subject":{}}}"#,
                                escape_str(&e.sha),
                                escape_str(&e.timestamp),
                                escape_str(&e.subject)
                            )
                        })
                        .collect();
                    write_line(
                        out,
                        &format!(r#"{{"count":{},"entries":[{}]}}"#, items.len(), items.join(",")),
                    )?;
                }
                OutputFormat::Ndjson => {
                    for e in &entries {
                        write_line(
                            out,
                            &format!(
                                r#"{{"sha":{},"timestamp":{},"subject":{}}}"#,
                                escape_str(&e.sha),
                                escape_str(&e.timestamp),
                                escape_str(&e.subject)
                            ),
                        )?;
                    }
                }
                OutputFormat::Raw => {
                    for e in &entries {
                        write_line(out, &format!("{}\t{}\t{}", e.sha, e.timestamp, e.subject))?;
                    }
                }
                OutputFormat::Table => {
                    if entries.is_empty() {
                        write_line(out, "(no git-sync snapshots)")?;
                    } else {
                        let headers = ["COMMIT", "TIMESTAMP", "SUBJECT"];
                        let rows: Vec<[String; 3]> = entries
                            .iter()
                            .map(|e| {
                                [
                                    short_sha(&e.sha).to_string(),
                                    e.timestamp.clone(),
                                    truncate_chars(&e.subject, 60),
                                ]
                            })
                            .collect();
                        print_table(&headers, &rows, out)?;
                    }
                }
            }
        }
        GitSyncAction::Fetch { remote } => {
            let msg_out = git_sync::fetch_remote(&store, &remote)?;
            if !global.quiet {
                match global.format.unwrap_or(OutputFormat::Table) {
                    OutputFormat::Json | OutputFormat::Ndjson => {
                        write_line(
                            out,
                            &format!(
                                r#"{{"fetched":true,"remote":{},"output":{}}}"#,
                                escape_str(&remote),
                                escape_str(&msg_out)
                            ),
                        )?;
                    }
                    _ => write_line(out, &format!("Fetched ledger ref from '{remote}': {msg_out}"))?,
                }
            }
        }
        GitSyncAction::Push { remote } => {
            let msg_out = git_sync::push_remote(&store, &remote)?;
            if !global.quiet {
                match global.format.unwrap_or(OutputFormat::Table) {
                    OutputFormat::Json | OutputFormat::Ndjson => {
                        write_line(
                            out,
                            &format!(
                                r#"{{"pushed":true,"remote":{},"output":{}}}"#,
                                escape_str(&remote),
                                escape_str(&msg_out)
                            ),
                        )?;
                    }
                    _ => write_line(out, &format!("Pushed ledger ref to '{remote}': {msg_out}"))?,
                }
            }
        }
    }

    Ok(0)
}

fn resolve_wiki_path(cwd: &Path, store_root: &Path) -> PathBuf {
    let prov = git::read_git_provenance(cwd);
    let project_root = prov.repo_root.as_deref().unwrap_or(cwd);

    let juno_wiki = project_root.join(".juno_task").join("wiki");
    if juno_wiki.exists() {
        return juno_wiki;
    }
    if cwd != project_root {
        let cwd_juno_wiki = cwd.join(".juno_task").join("wiki");
        if cwd_juno_wiki.exists() {
            return cwd_juno_wiki;
        }
    }

    let yylo_wiki = project_root.join(".yylo").join("wiki");
    if yylo_wiki.exists() {
        return yylo_wiki;
    }
    if cwd != project_root {
        let cwd_yylo_wiki = cwd.join(".yylo").join("wiki");
        if cwd_yylo_wiki.exists() {
            return cwd_yylo_wiki;
        }
    }

    store_root.join("wiki")
}

fn cmd_wiki_path(global: &GlobalOpts, out: &mut dyn Write) -> Result<u8, String> {
    let store = open_store(global)?;
    let wiki_path = resolve_wiki_path(&store.cwd, &store.root);
    let path_str = wiki_path.display().to_string();

    match global.format.unwrap_or(OutputFormat::Table) {
        OutputFormat::Json | OutputFormat::Ndjson => {
            write_line(out, &format!(r#"{{"path":{}}}"#, escape_str(&path_str)))?;
        }
        OutputFormat::Table | OutputFormat::Raw => {
            write_line(out, &path_str)?;
        }
    }
    Ok(0)
}

fn dir_has_files_bounded(dir: &Path, max_depth: usize) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_file() {
            return true;
        }
        if meta.is_dir() && max_depth > 0 && dir_has_files_bounded(&path, max_depth - 1) {
            return true;
        }
    }
    false
}

fn detect_legacy_hint(store: &LedgerStore, records_checked: usize) -> Option<&'static str> {
    if records_checked > 0 {
        return None;
    }
    let prov = git::read_git_provenance(&store.cwd);
    let mut roots = vec![store.cwd.as_path()];
    if let Some(repo_root) = prov.repo_root.as_deref() {
        if repo_root != store.cwd.as_path() {
            roots.push(repo_root);
        }
    }
    for root in roots {
        let juno = root.join(".juno_task");
        if dir_has_files_bounded(&juno.join("ledger"), 5)
            || dir_has_files_bounded(&juno.join("tasks"), 5)
        {
            return Some(LEGACY_DOCTOR_HINT);
        }
    }
    None
}

fn cmd_doctor(global: &GlobalOpts, out: &mut dyn Write) -> Result<u8, String> {
    let store = open_store(global)?;
    let report = store.doctor()?;
    let ok = report.errors.is_empty();
    let legacy_hint = detect_legacy_hint(&store, report.records_checked);

    match global.format.unwrap_or(OutputFormat::Table) {
        OutputFormat::Json | OutputFormat::Ndjson => {
            let errs: Vec<String> = report.errors.iter().map(|e| escape_str(e)).collect();
            write_line(
                out,
                &format!(
                    r#"{{"ok":{},"records_checked":{},"revisions_checked":{},"objects_verified":{},"wal_bytes":{},"index_wal_offset":{},"errors":[{}],"legacy_hint":{}}}"#,
                    ok,
                    report.records_checked,
                    report.revisions_checked,
                    report.objects_verified,
                    report.wal_bytes,
                    report.index_wal_offset,
                    errs.join(","),
                    opt_json_str(legacy_hint)
                ),
            )?;
        }
        OutputFormat::Raw => {
            write_line(
                out,
                &format!(
                    "{}\t{}\t{}\t{}\t{}",
                    if ok { "OK" } else { "ERROR" },
                    report.records_checked,
                    report.revisions_checked,
                    report.objects_verified,
                    report.errors.len()
                ),
            )?;
        }
        OutputFormat::Table => {
            write_line(
                out,
                &format!("Ledger doctor: {}", if ok { "OK" } else { "ISSUES FOUND" }),
            )?;
            write_line(out, &format!("  store:            {}", store.root.display()))?;
            write_line(
                out,
                &format!("  records checked:  {}", report.records_checked),
            )?;
            write_line(
                out,
                &format!("  revisions:        {}", report.revisions_checked),
            )?;
            write_line(
                out,
                &format!("  objects verified: {}", report.objects_verified),
            )?;
            write_line(out, &format!("  wal bytes:        {}", report.wal_bytes))?;
            write_line(
                out,
                &format!("  index wal offset: {}", report.index_wal_offset),
            )?;
            write_line(out, &format!("  errors:           {}", report.errors.len()))?;
            for err in &report.errors {
                write_line(out, &format!("  ! {err}"))?;
            }
            if let Some(hint) = legacy_hint {
                write_line(out, hint)?;
            }
        }
    }

    Ok(if ok { 0 } else { 1 })
}

// =============================================================================
// Output Formatters
// =============================================================================

fn short_sha(sha: &str) -> &str {
    let end = sha.len().min(12);
    if sha.is_char_boundary(end) {
        &sha[..end]
    } else {
        sha
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let clean: String = s
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    if clean.chars().count() <= max_chars {
        return clean;
    }
    if max_chars <= 1 {
        return clean.chars().take(max_chars).collect();
    }
    let mut out: String = clean.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes}B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1}K", bytes as f64 / 1024.0)
    } else {
        format!("{:.1}M", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn opt_json_str(val: Option<&str>) -> String {
    match val {
        Some(s) => escape_str(s),
        None => "null".to_string(),
    }
}

fn content_envelope_json(bytes: &[u8]) -> String {
    if bytes.len() > INLINE_UTF8_LIMIT_BYTES {
        return format!(
            r#"{{"status":"omitted","reason":"exceeds_64kib_limit","size":{}}}"#,
            bytes.len()
        );
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => format!(
            r#"{{"status":"included","size":{},"text":{}}}"#,
            bytes.len(),
            escape_str(text)
        ),
        Err(_) => format!(
            r#"{{"status":"omitted","reason":"non_utf8_binary","size":{}}}"#,
            bytes.len()
        ),
    }
}

fn revision_with_content_json(rev: &RecordRevision, bytes: &[u8]) -> String {
    let base = revision_to_json(rev);
    let content_json = content_envelope_json(bytes);
    if let Some(prefix) = base.strip_suffix('}') {
        format!(r#"{prefix},"content":{content_json}}}"#)
    } else {
        base
    }
}

fn search_hit_to_json(hit: &SearchHit) -> String {
    let tags: Vec<String> = hit.tags.iter().map(|t| escape_str(t)).collect();
    let blocked: Vec<String> = hit.blocked_by.iter().map(|b| escape_str(b)).collect();
    format!(
        r#"{{"id":{},"kind":"{}","profile":{},"title":{},"slug":{},"status":"{}","revision":{},"content_sha256":{},"content_size":{},"updated_at":{},"tags":[{}],"blocked_by":[{}]}}"#,
        escape_str(&hit.id),
        hit.kind.as_str(),
        escape_str(&hit.profile),
        escape_str(&hit.title),
        escape_str(&hit.slug),
        hit.status.as_str(),
        hit.revision,
        escape_str(&hit.content_sha256),
        hit.content_size,
        escape_str(&hit.updated_at),
        tags.join(","),
        blocked.join(",")
    )
}

fn print_mutation_result(
    global: &GlobalOpts,
    rev: &RecordRevision,
    verb: &str,
    out: &mut dyn Write,
) -> Result<(), String> {
    if global.quiet {
        return write_line(out, &rev.id);
    }
    match global.format.unwrap_or(OutputFormat::Table) {
        OutputFormat::Json | OutputFormat::Ndjson => write_line(out, &revision_to_json(rev)),
        OutputFormat::Raw => write_line(out, &rev.id),
        OutputFormat::Table => write_line(
            out,
            &format!(
                "{} {} ({}/{}, v{}, status={}, sha256={}, slug={})",
                verb,
                rev.id,
                rev.kind.as_str(),
                rev.profile,
                rev.revision,
                rev.status.as_str(),
                short_sha(&rev.content_sha256),
                rev.slug
            ),
        ),
    }
}

fn print_record_detail_table(
    rev: &RecordRevision,
    bytes: &[u8],
    out: &mut dyn Write,
) -> Result<(), String> {
    write_line(out, &format!("ID:         {}", rev.id))?;
    write_line(
        out,
        &format!("Kind:       {} / {}", rev.kind.as_str(), rev.profile),
    )?;
    write_line(out, &format!("Title:      {}", rev.title))?;
    write_line(out, &format!("Slug:       {}", rev.slug))?;
    write_line(out, &format!("Status:     {}", rev.status.as_str()))?;
    write_line(out, &format!("Revision:   v{}", rev.revision))?;
    write_line(out, &format!("Media-Type: {}", rev.media_type))?;
    write_line(out, &format!("SHA-256:    {}", rev.content_sha256))?;
    write_line(
        out,
        &format!(
            "Size:       {} ({} bytes)",
            format_size(rev.content_size),
            rev.content_size
        ),
    )?;
    write_line(out, &format!("Created:    {}", rev.created_at))?;
    write_line(out, &format!("Updated:    {}", rev.updated_at))?;
    if !rev.tags.is_empty() {
        write_line(out, &format!("Tags:       {}", rev.tags.join(", ")))?;
    }
    if !rev.blocked_by.is_empty() {
        write_line(
            out,
            &format!("Blocked-By: {}", rev.blocked_by.join(", ")),
        )?;
    }
    if !rev.relations.is_empty() {
        let rels: Vec<String> = rev
            .relations
            .iter()
            .map(|r| format!("{}:{}", r.rel_type, r.target_id))
            .collect();
        write_line(out, &format!("Relations:  {}", rels.join(", ")))?;
    }
    if let Some(commit) = &rev.commit_hash {
        write_line(out, &format!("Commit:     {commit}"))?;
    }
    if !rev.message.is_empty() {
        write_line(out, &format!("Message:    {}", rev.message))?;
    }
    if !rev.provenance.is_empty() {
        let pairs: Vec<String> = rev
            .provenance
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        write_line(out, &format!("Provenance: {}", pairs.join(", ")))?;
    }
    if let Some(resp) = &rev.agent_response {
        write_line(out, &format!("Response:   {resp}"))?;
    }
    write_line(out, "---")?;
    if bytes.len() > INLINE_UTF8_LIMIT_BYTES {
        write_line(
            out,
            &format!(
                "[content omitted: {} bytes exceeds 64 KiB inline limit; use --content or --out]",
                bytes.len()
            ),
        )?;
    } else if let Ok(text) = std::str::from_utf8(bytes) {
        write!(out, "{text}").map_err(|e| format!("failed to write body: {e}"))?;
        if !text.is_empty() && !text.ends_with('\n') {
            write_line(out, "")?;
        }
    } else {
        write_line(
            out,
            &format!(
                "[content omitted: non-UTF-8 binary payload ({} bytes); use --content or --out]",
                bytes.len()
            ),
        )?;
    }
    Ok(())
}

fn print_hits(
    global: &GlobalOpts,
    store: &LedgerStore,
    hits: &[SearchHit],
    projection: Projection,
    out: &mut dyn Write,
) -> Result<(), String> {
    match global.format.unwrap_or(OutputFormat::Table) {
        OutputFormat::Json => {
            let mut items = Vec::with_capacity(hits.len());
            for hit in hits {
                items.push(format_hit_json(store, hit, projection)?);
            }
            write_line(
                out,
                &format!(r#"{{"count":{},"records":[{}]}}"#, items.len(), items.join(",")),
            )?;
        }
        OutputFormat::Ndjson => {
            for hit in hits {
                write_line(out, &format_hit_json(store, hit, projection)?)?;
            }
        }
        OutputFormat::Raw => {
            for hit in hits {
                write_line(out, &hit.id)?;
            }
        }
        OutputFormat::Table => {
            if hits.is_empty() {
                if !global.quiet {
                    write_line(out, "(no matching records)")?;
                }
                return Ok(());
            }
            let headers = ["ID", "KIND", "STATUS", "REV", "TITLE", "TAGS", "UPDATED"];
            let rows: Vec<[String; 7]> = hits
                .iter()
                .map(|h| {
                    [
                        h.id.clone(),
                        format!("{}/{}", h.kind.as_str(), h.profile),
                        h.status.as_str().to_string(),
                        format!("v{}", h.revision),
                        truncate_chars(&h.title, 44),
                        truncate_chars(&h.tags.join(","), 20),
                        truncate_chars(&h.updated_at, 19),
                    ]
                })
                .collect();
            print_table(&headers, &rows, out)?;
        }
    }
    Ok(())
}

fn format_hit_json(
    store: &LedgerStore,
    hit: &SearchHit,
    projection: Projection,
) -> Result<String, String> {
    match projection {
        Projection::Summary => Ok(search_hit_to_json(hit)),
        Projection::Metadata => {
            let rev = store.get_record(&hit.id, None)?;
            Ok(revision_to_json(&rev))
        }
        Projection::Full => {
            let rev = store.get_record(&hit.id, None)?;
            if rev.content_size > INLINE_UTF8_LIMIT_BYTES as u64 {
                store.verify_object_streaming(&rev.content_sha256, Some(rev.content_size))?;
                let base = revision_to_json(&rev);
                let omitted = format!(
                    r#"{{"status":"omitted","reason":"exceeds_64kib_limit","size":{}}}"#,
                    rev.content_size
                );
                if let Some(prefix) = base.strip_suffix('}') {
                    Ok(format!(r#"{prefix},"content":{omitted}}}"#))
                } else {
                    Ok(base)
                }
            } else {
                let bytes = store.verify_object(&rev.content_sha256, rev.content_size)?;
                Ok(revision_with_content_json(&rev, &bytes))
            }
        }
    }
}

fn print_table<const N: usize>(
    headers: &[&str; N],
    rows: &[[String; N]],
    out: &mut dyn Write,
) -> Result<(), String> {
    let mut widths = [0usize; N];
    for i in 0..N {
        widths[i] = headers[i].chars().count();
    }
    for row in rows {
        for i in 0..N {
            let w = row[i].chars().count();
            if w > widths[i] {
                widths[i] = w;
            }
        }
    }

    let mut header_line = String::new();
    let mut sep_line = String::new();
    for i in 0..N {
        if i > 0 {
            header_line.push_str("  ");
            sep_line.push_str("  ");
        }
        let h = headers[i];
        header_line.push_str(h);
        let pad = widths[i].saturating_sub(h.chars().count());
        for _ in 0..pad {
            header_line.push(' ');
        }
        for _ in 0..widths[i] {
            sep_line.push('-');
        }
    }
    write_line(out, &header_line)?;
    write_line(out, &sep_line)?;

    for row in rows {
        let mut line = String::new();
        for i in 0..N {
            if i > 0 {
                line.push_str("  ");
            }
            line.push_str(&row[i]);
            if i + 1 < N {
                let pad = widths[i].saturating_sub(row[i].chars().count());
                for _ in 0..pad {
                    line.push(' ');
                }
            }
        }
        write_line(out, &line)?;
    }
    Ok(())
}

fn print_help(topic: Option<&str>, out: &mut dyn Write) -> Result<(), String> {
    let text = match topic {
        Some("create") | Some("add") => {
            format!(
                "yylo-ledger create (alias: add) — Create a new record (task, artifact, or doc)\n\n\
                 USAGE:\n  yylo-ledger create [BODY...] [OPTIONS]\n  yylo-ledger -f json create [OPTIONS]\n\n\
                 OPTIONS:\n  \
                 -k, --kind <kind>             Record kind: {ALLOWED_KINDS_STR} (default: task)\n  \
                 --profile <name>              Record profile (default: task|report|wiki)\n  \
                 --title <text>                Record title (derived from body if omitted)\n  \
                 --body <text>                 Inline content body\n  \
                 --body-file, --file <path>    Read content from file ('-' for stdin)\n  \
                 --stdin                       Read content from stdin\n  \
                 -s, --status <status>         Status: {ALLOWED_STATUSES_STR}\n  \
                 --tags, --tag <a,b>           Tags (repeatable or comma-separated)\n  \
                 --blocked-by <id,...>         Upstream blocker record IDs\n  \
                 --related-tasks, --related <id,...>  Related record IDs\n  \
                 --predecessor-id <id>         Add 'supersedes' relation to predecessor\n  \
                 --media-type <mime>           Media type (default: text/markdown)\n  \
                 --provenance <KEY=VAL>        Provenance metadata (repeatable; keys: {ALLOWED_PROVENANCE_KEYS_STR})\n  \
                 --commit <sha>                Associated git commit hash\n  \
                 -m, --message <msg>           Revision message (default: 'initial revision')\n  \
                 --id <id>                     Explicit record ID\n  \
                 --retention <policy>          Attach retention policy metadata\n  \
                 --mode <mode>                 Compatibility flag (accepted, ignored)\n\n\
                 GLOBAL OPTIONS (before or after command):\n  \
                 -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
                 EXAMPLES:\n  \
                 yylo-ledger -f json create --title \"Fix retry loop\" --status todo --tags cli,p0 \"Add jitter\"\n  \
                 yylo-ledger create --kind artifact --profile report --title \"Audit\" --file audit.md --provenance actor=agent --json\n  \
                 yylo-ledger create --kind doc --profile wiki --title \"Runbook\" --stdin < runbook.md"
            )
        }
        Some("get") => {
            "yylo-ledger get — Retrieve any record by ID or slug (optionally pinned to @rev)\n\n\
             USAGE:\n  yylo-ledger get <id[@rev]> [OPTIONS]\n  yylo-ledger -f json get <id[@rev]>\n\n\
             OPTIONS:\n  \
             --rev, --revision <N>         Fetch specific revision N (or use <id>@N)\n  \
             --content                     Write raw verified payload bytes to stdout\n  \
             --max-content-bytes <N>       Maximum payload bytes for --content (cap: 16 MiB)\n  \
             -o, --out <path>              Write verified payload bytes to file\n\n\
             GLOBAL OPTIONS (before or after command):\n  \
             -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
             EXAMPLES:\n  \
             yylo-ledger -f json get task_abc123\n  \
             yylo-ledger get artifact_01@2 --content\n  \
             yylo-ledger get artifact_01 --rev 1 --out /tmp/report-v1.md --json"
                .to_string()
        }
        Some("edit") | Some("revise") => {
            format!(
                "yylo-ledger edit (alias: revise) — Append a new immutable revision to an existing record\n\n\
                 USAGE:\n  yylo-ledger edit <id> [OPTIONS]\n  yylo-ledger -f json edit <id> [OPTIONS]\n\n\
                 OPTIONS:\n  \
                 --file, --body-file <path>    Replace body from file ('-' for stdin)\n  \
                 --stdin                       Replace body from stdin\n  \
                 --body <text>                 Replace body with inline text\n  \
                 --rev, --expected-revision <N>  Compare-and-swap guard (fail with REVISION_CONFLICT if stale)\n  \
                 --title <text>                Update record title\n  \
                 -s, --status <status>         Update status: {ALLOWED_STATUSES_STR}\n  \
                 --tags, --tag <a,b>           Replace tags (repeatable or comma-separated)\n  \
                 --blocked-by <id,...>         Replace upstream blocker IDs\n  \
                 --media-type <mime>           Update media type (<type>/<subtype>)\n  \
                 --commit <sha>                Attach git commit hash\n  \
                 --response <text>             Attach agent response note\n  \
                 --response-file <path>        Read agent response note from file\n  \
                 -m, --message <msg>           Revision message\n  \
                 --provenance <KEY=VAL>        Merge provenance metadata (keys: {ALLOWED_PROVENANCE_KEYS_STR})\n  \
                 --id <id>                     Specify record ID via flag instead of positional\n\n\
                 GLOBAL OPTIONS (before or after command):\n  \
                 -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
                 EXAMPLES:\n  \
                 yylo-ledger -f json edit artifact_01 --file report-v2.md --rev 1 -m \"Add metrics\"\n  \
                 yylo-ledger edit task_abc123 --status in_progress --tags cli,p0 --json\n  \
                 yylo-ledger revise doc_01 --stdin --rev 2 -m \"Rewrite section\" < doc.md"
            )
        }
        Some("update") => {
            format!(
                "yylo-ledger update — Update a record's metadata or body (alias for edit; creates new revision)\n\n\
                 USAGE:\n  yylo-ledger update <id> [OPTIONS]\n  yylo-ledger -f json update <id> [OPTIONS]\n\n\
                 OPTIONS:\n  \
                 --title <text>                Update record title\n  \
                 -s, --status <status>         Update status: {ALLOWED_STATUSES_STR}\n  \
                 --body <text>                 Replace body with inline text\n  \
                 --file, --body-file <path>    Replace body from file ('-' for stdin)\n  \
                 --stdin                       Replace body from stdin\n  \
                 --tags, --tag <a,b>           Replace tags (repeatable or comma-separated)\n  \
                 --blocked-by <id,...>         Replace upstream blocker IDs\n  \
                 --rev, --expected-revision <N>  Compare-and-swap revision guard\n  \
                 --media-type <mime>           Update media type\n  \
                 --commit <sha>                Attach git commit hash\n  \
                 --response <text>             Attach agent response note\n  \
                 --response-file <path>        Read agent response note from file\n  \
                 -m, --message <msg>           Revision message\n  \
                 --provenance <KEY=VAL>        Merge provenance metadata (keys: {ALLOWED_PROVENANCE_KEYS_STR})\n  \
                 --id <id>                     Specify record ID via flag instead of positional\n\n\
                 GLOBAL OPTIONS (before or after command):\n  \
                 -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
                 EXAMPLES:\n  \
                 yylo-ledger -f json update task_01 --status in_progress -m \"Start implementation\"\n  \
                 yylo-ledger update --id task_01 --tags backend,p1 --blocked-by task_00 --json\n  \
                 yylo-ledger update task_01 --body \"Updated spec\" --rev 1 -m \"Clarify scope\""
            )
        }
        Some("patch") => {
            format!(
                "yylo-ledger patch — Targeted exact-match text replacement producing a new immutable revision\n\n\
                 USAGE:\n  yylo-ledger patch <id> (--old TEXT|--old-file PATH) (--new TEXT|--new-file PATH) [OPTIONS]\n\n\
                 OPTIONS:\n  \
                 --old <text>                  Exact text snippet to replace\n  \
                 --old-file <path>             Read old text snippet from file\n  \
                 --new <text>                  Replacement text\n  \
                 --new-file <path>             Read replacement text from file\n  \
                 --all                         Replace all occurrences (default requires unique match)\n  \
                 --rev, --expected-revision <N>  Compare-and-swap revision guard\n  \
                 -m, --message <msg>           Revision message (default: 'patch content')\n  \
                 --provenance <KEY=VAL>        Merge provenance metadata (keys: {ALLOWED_PROVENANCE_KEYS_STR})\n\n\
                 GLOBAL OPTIONS (before or after command):\n  \
                 -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
                 EXAMPLES:\n  \
                 yylo-ledger -f json patch doc_01 --old \"status: draft\" --new \"status: final\" --rev 1\n  \
                 yylo-ledger patch artifact_01 --old \"TODO\" --new \"DONE\" --all -m \"Resolve TODOs\" --json\n  \
                 yylo-ledger patch doc_01 --old-file old.txt --new-file new.txt -m \"Update table\""
            )
        }
        Some("history") => {
            "yylo-ledger history — List all immutable revisions of a record\n\n\
             USAGE:\n  yylo-ledger history <id> [GLOBAL OPTIONS]\n  yylo-ledger -f json history <id>\n\n\
             ARGUMENTS:\n  \
             <id>                          Record ID or canonical slug\n\n\
             GLOBAL OPTIONS (before or after command):\n  \
             -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
             EXAMPLES:\n  \
             yylo-ledger history artifact_01\n  \
             yylo-ledger -f json history artifact_01\n  \
             yylo-ledger history task_abc123 -f ndjson"
                .to_string()
        }
        Some("diff") => {
            "yylo-ledger diff — Show unified diff between two revisions of a UTF-8 record\n\n\
             USAGE:\n  yylo-ledger diff <id> [rev_a] [rev_b] [OPTIONS]\n  yylo-ledger diff <id> --from <rev_a> --to <rev_b> [OPTIONS]\n\n\
             OPTIONS:\n  \
             --from <rev>                  Base revision number (default: latest - 1)\n  \
             --to <rev>                    Target revision number (default: latest)\n\n\
             GLOBAL OPTIONS (before or after command):\n  \
             -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
             EXAMPLES:\n  \
             yylo-ledger diff artifact_01\n  \
             yylo-ledger diff artifact_01 1 3\n  \
             yylo-ledger -f json diff artifact_01 --from 1 --to 2"
                .to_string()
        }
        Some("rollback") => {
            format!(
                "yylo-ledger rollback — Zero-copy O(1) rollback to an earlier revision (appends a new revision)\n\n\
                 USAGE:\n  yylo-ledger rollback <id> --to <rev> [OPTIONS]\n  yylo-ledger rollback <id>@<rev> [OPTIONS]\n\n\
                 OPTIONS:\n  \
                 --to <rev>                    Target historical revision number to restore\n  \
                 --rev, --expected-revision <N>  Compare-and-swap guard against current revision\n  \
                 -m, --message <msg>           Revision message (default: 'rollback to rev N')\n  \
                 --provenance <KEY=VAL>        Merge provenance metadata (keys: {ALLOWED_PROVENANCE_KEYS_STR})\n\n\
                 GLOBAL OPTIONS (before or after command):\n  \
                 -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
                 EXAMPLES:\n  \
                 yylo-ledger -f json rollback artifact_01 --to 1 -m \"Revert broken edit\"\n  \
                 yylo-ledger rollback artifact_01@2 --rev 4 --json\n  \
                 yylo-ledger rollback doc_01 --to 1 --provenance actor=agent"
            )
        }
        Some("mark") => {
            format!(
                "yylo-ledger mark — Update a record's status (creates a new immutable revision)\n\n\
                 USAGE:\n  yylo-ledger mark <id> <status> [OPTIONS]\n  yylo-ledger mark <status> --id <id> [OPTIONS]\n\n\
                 STATUS VALUES:\n  {ALLOWED_STATUSES_STR}\n\n\
                 OPTIONS:\n  \
                 --id <id>                     Record ID or slug (when using legacy 'mark <status> --id <id>')\n  \
                 --rev, --expected-revision <N>  Compare-and-swap revision guard\n  \
                 --commit <sha>                Attach associated git commit hash\n  \
                 --response <text>             Attach completion or progress response\n  \
                 --response-file <path>        Read response text from file\n  \
                 -m, --message <msg>           Revision message (default: 'mark <status>')\n  \
                 --provenance <KEY=VAL>        Merge provenance metadata (keys: {ALLOWED_PROVENANCE_KEYS_STR})\n\n\
                 GLOBAL OPTIONS (before or after command):\n  \
                 -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
                 EXAMPLES:\n  \
                 yylo-ledger -f json mark task_01 in_progress\n  \
                 yylo-ledger mark task_01 done --commit abc1234 --response \"Tests pass\" --json\n  \
                 yylo-ledger mark done --id task_01 -m \"Completed\""
            )
        }
        Some("list") | Some("ls") => {
            format!(
                "yylo-ledger list (alias: ls) — List records with optional filters\n\n\
                 USAGE:\n  yylo-ledger list [OPTIONS]\n  yylo-ledger -f json list [OPTIONS]\n\n\
                 OPTIONS:\n  \
                 -k, --kind <kind>             Filter by kind: {ALLOWED_KINDS_STR}\n  \
                 -s, --status <status>         Filter by status: {ALLOWED_STATUSES_STR}\n  \
                 --tag <tag>                   Filter by tag\n  \
                 --profile <name>              Filter by profile (e.g. task, report, wiki, pdr)\n  \
                 -n, --limit <N>               Max records to return (default: 50)\n  \
                 --scope <scope>               Record scope: {ALLOWED_SCOPES_STR} (default: hot)\n  \
                 --all                         Shorthand for --scope all (include archived)\n\n\
                 GLOBAL OPTIONS (before or after command):\n  \
                 -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
                 EXAMPLES:\n  \
                 yylo-ledger list --limit 20\n  \
                 yylo-ledger -f json list --kind task --status todo\n  \
                 yylo-ledger ls --kind artifact --all --json"
            )
        }
        Some("search") => {
            format!(
                "yylo-ledger search — Full-text FTS5 trigram search with filters and projections\n\n\
                 USAGE:\n  yylo-ledger search [QUERY...] [OPTIONS]\n  yylo-ledger search --query <text> [OPTIONS]\n  yylo-ledger -f json search <query> [OPTIONS]\n\n\
                 OPTIONS:\n  \
                 -q, --query <text>            Search query (aliases: --text, --body; or pass positionally)\n  \
                 -k, --kind <kind>             Filter by kind: {ALLOWED_KINDS_STR}\n  \
                 -s, --status <status>         Filter by status: {ALLOWED_STATUSES_STR}\n  \
                 --tag <tag>                   Filter by tag\n  \
                 --profile <name>              Filter by profile (e.g. task, report, wiki, pdr)\n  \
                 -n, --limit <N>               Max hits to return (default: 50)\n  \
                 --projection <proj>           JSON detail level: {ALLOWED_PROJECTIONS_STR} (default: summary)\n  \
                 --scope <scope>               Record scope: {ALLOWED_SCOPES_STR} (default: hot)\n  \
                 --all                         Shorthand for --scope all (include archived)\n\n\
                 GLOBAL OPTIONS (before or after command):\n  \
                 -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
                 EXAMPLES:\n  \
                 yylo-ledger search \"oauth token\" --limit 10\n  \
                 yylo-ledger -f json search --query \"migration\" --kind doc --projection metadata\n  \
                 yylo-ledger search -q \"v0.3\" --all --json"
            )
        }
        Some("ready") => {
            "yylo-ledger ready — List unblocked backlog/todo tasks ready for work\n\n\
             USAGE:\n  yylo-ledger ready [OPTIONS]\n  yylo-ledger -f json ready [OPTIONS]\n\n\
             OPTIONS:\n  \
             --tag <tag>                   Filter ready tasks by tag\n  \
             -n, --limit <N>               Max tasks to return (default: 50)\n\n\
             GLOBAL OPTIONS (before or after command):\n  \
             -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
             EXAMPLES:\n  \
             yylo-ledger ready\n  \
             yylo-ledger -f json ready --tag p0 --limit 10\n  \
             yylo-ledger ready --json"
                .to_string()
        }
        Some("deps") => {
            "yylo-ledger deps — Show upstream blockers and downstream dependents for a record\n\n\
             USAGE:\n  yylo-ledger deps <id> [GLOBAL OPTIONS]\n  yylo-ledger -f json deps <id>\n\n\
             ARGUMENTS:\n  \
             <id>                          Record ID or canonical slug\n\n\
             GLOBAL OPTIONS (before or after command):\n  \
             -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
             EXAMPLES:\n  \
             yylo-ledger deps task_01\n  \
             yylo-ledger -f json deps task_01\n  \
             yylo-ledger deps task_01 -f raw"
                .to_string()
        }
        Some("archive") => {
            format!(
                "yylo-ledger archive — Archive a record via a new immutable revision (sets status=archive)\n\n\
                 USAGE:\n  yylo-ledger archive <id> [OPTIONS]\n  yylo-ledger -f json archive <id> [OPTIONS]\n\n\
                 OPTIONS:\n  \
                 --rev, --expected-revision <N>  Compare-and-swap revision guard\n  \
                 -m, --message <msg>           Revision message (default: 'archive record')\n  \
                 --provenance <KEY=VAL>        Merge provenance metadata (keys: {ALLOWED_PROVENANCE_KEYS_STR})\n\n\
                 GLOBAL OPTIONS (before or after command):\n  \
                 -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
                 EXAMPLES:\n  \
                 yylo-ledger archive task_old_01 -m \"Superseded by task_new_02\"\n  \
                 yylo-ledger -f json archive artifact_01 --rev 3\n  \
                 yylo-ledger archive doc_01 --provenance actor=agent --json"
            )
        }
        Some("artifact") => {
            "yylo-ledger artifact — Artifact record operations (defaults: --kind artifact --profile report --media-type text/markdown)\n\n\
             USAGE:\n  yylo-ledger artifact <SUBCOMMAND> [OPTIONS]\n\n\
             SUBCOMMANDS:\n  \
             create, add     Create an immutable artifact record\n  \
             get             Retrieve artifact metadata or verified payload (--content, --out)\n  \
             edit, revise    Append a new immutable revision to the same artifact ID\n  \
             patch           Targeted exact-match text replacement creating a new revision\n  \
             history         List all revisions of an artifact\n  \
             diff            Unified diff between two revisions\n  \
             rollback        Zero-copy rollback to an earlier revision\n  \
             search          Search artifacts (supports positional query or --query/-q)\n  \
             list, ls        List artifacts\n  \
             archive         Archive an artifact via a new revision\n\n\
             GLOBAL OPTIONS (before or after command):\n  \
             -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
             EXAMPLES:\n  \
             yylo-ledger -f json artifact create --title \"Test report\" --profile report --file report.md\n  \
             yylo-ledger artifact edit artifact_01 --file report-v2.md --rev 1 -m \"Add metrics\" --json\n  \
             yylo-ledger artifact search --query \"benchmark\" --json"
                .to_string()
        }
        Some("wiki") => {
            "yylo-ledger wiki — Wiki document operations (defaults: --kind doc --profile wiki --media-type text/markdown)\n\n\
             USAGE:\n  yylo-ledger wiki --path | path [GLOBAL OPTIONS]\n  yylo-ledger wiki <SUBCOMMAND> [OPTIONS]\n\n\
             SUBCOMMANDS:\n  \
             --path, path    Print resolved project wiki directory path and exit 0\n  \
             create, add     Create a wiki document record\n  \
             get             Retrieve a wiki document by ID or slug\n  \
             edit, revise    Append a new immutable revision to a wiki document\n  \
             patch           Targeted exact-match text replacement\n  \
             history         List revision history\n  \
             diff            Unified diff between revisions\n  \
             rollback        Zero-copy rollback to an earlier revision\n  \
             search          Search wiki documents (supports positional query or --query/-q)\n  \
             list, ls        List wiki documents\n  \
             archive         Archive a wiki document\n\n\
             GLOBAL OPTIONS (before or after command):\n  \
             -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
             EXAMPLES:\n  \
             yylo-ledger wiki --path\n  \
             yylo-ledger -f json wiki search --query \"hydration\"\n  \
             yylo-ledger wiki create --title \"Architecture\" --file arch.md --json"
                .to_string()
        }
        Some("record") => {
            "yylo-ledger record — Universal record lookup, search, listing, history, and diff\n\n\
             USAGE:\n  yylo-ledger record <SUBCOMMAND> [OPTIONS]\n\n\
             SUBCOMMANDS:\n  \
             get <id[@rev]>        Retrieve any record by ID or slug\n  \
             search [query]        Full-text search across all record kinds (supports --query/-q)\n  \
             list, ls              List records across all kinds\n  \
             history <id>          Show revision history for any record\n  \
             diff <id> [a] [b]     Unified diff between revisions\n\n\
             GLOBAL OPTIONS (before or after command):\n  \
             -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
             EXAMPLES:\n  \
             yylo-ledger -f json record get doc_01\n  \
             yylo-ledger record search --query \"oauth\" --projection metadata --json\n  \
             yylo-ledger record history artifact_01 --json"
                .to_string()
        }
        Some("task") => {
            "yylo-ledger task — Task record operations (defaults: --kind task)\n\n\
             USAGE:\n  yylo-ledger task <SUBCOMMAND> [OPTIONS]\n\n\
             SUBCOMMANDS:\n  \
             create, add     Create a task record\n  \
             get             Retrieve a task by ID or slug\n  \
             edit, update    Update task metadata or body (creates new revision)\n  \
             mark            Update task status with optional --commit/--response\n  \
             patch           Targeted exact-match text replacement\n  \
             list, ls        List tasks\n  \
             search          Search tasks (supports positional query or --query/-q)\n  \
             ready           List unblocked backlog/todo tasks\n  \
             deps            Show upstream blockers and downstream dependents\n  \
             archive         Archive a task\n\n\
             GLOBAL OPTIONS (before or after command):\n  \
             -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
             EXAMPLES:\n  \
             yylo-ledger -f json task create --title \"Ship v1\" --status todo\n  \
             yylo-ledger task list --status todo --json\n  \
             yylo-ledger task ready --json"
                .to_string()
        }
        Some("import-legacy") => {
            "yylo-ledger import-legacy — Import records read-only from a legacy .juno_task directory\n\n\
             USAGE:\n  yylo-ledger import-legacy [OPTIONS]\n  yylo-ledger -f json import-legacy --from .juno_task --apply\n\n\
             OPTIONS:\n  \
             --from <path>                 Source legacy directory (default: .juno_task)\n  \
             --dry-run                     Inspect and report without writing (default)\n  \
             --apply                       Import discovered records into the v1 store\n\n\
             GLOBAL OPTIONS (before or after command):\n  \
             -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
             EXAMPLES:\n  \
             yylo-ledger import-legacy --from .juno_task --dry-run\n  \
             yylo-ledger -f json import-legacy --from .juno_task --apply\n  \
             yylo-ledger import-legacy --from /path/to/.juno_task --apply --json"
                .to_string()
        }
        Some("git-sync") => {
            "yylo-ledger git-sync — Inspect or sync ledger snapshots on an orphan Git ref (refs/yylo/ledger)\n\n\
             USAGE:\n  yylo-ledger git-sync [MODE] [OPTIONS]\n\n\
             MODES:\n  \
             --status                      Show git-sync status (default)\n  \
             --commit                      Commit current canonical ledger snapshot to orphan ref\n  \
             --log                         Show recent orphan-ref snapshot commits\n  \
             --fetch <remote>              Fetch refs/yylo/ledger from remote\n  \
             --push <remote>               Push refs/yylo/ledger to remote\n\n\
             OPTIONS:\n  \
             -m, --message <msg>           Commit message for --commit\n  \
             -n, --limit <N>               Max entries for --log (default: 20)\n\n\
             AUTO-SNAPSHOT:\n  \
             Enabled by default on every mutating command (non-blocking background snapshot\n  \
             to refs/yylo/ledger). Set YYLO_LEDGER_GIT_AUTO=0 to disable.\n\n\
             GLOBAL OPTIONS (before or after command):\n  \
             -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
             EXAMPLES:\n  \
             yylo-ledger -f json git-sync --status\n  \
             yylo-ledger git-sync --commit -m \"checkpoint\" --json\n  \
             yylo-ledger git-sync --log --limit 10 --json"
                .to_string()
        }
        Some("doctor") => {
            "yylo-ledger doctor — Verify canonical store, objects, WAL, and index integrity\n\n\
             USAGE:\n  yylo-ledger doctor [GLOBAL OPTIONS]\n  yylo-ledger -f json doctor\n\n\
             CHECKS:\n  \
             - Validates every record JSONL file and revision sequence\n  \
             - Verifies SHA-256 integrity of every referenced object blob\n  \
             - Compares WAL byte length against derived SQLite index offset\n  \
             - Surfaces a read-only import hint if store is empty and legacy .juno_task exists\n\n\
             GLOBAL OPTIONS (before or after command):\n  \
             -d, --dir <path>  -f, --format <table|json|ndjson|raw>  --json  --raw  -q, --quiet\n\n\
             EXAMPLES:\n  \
             yylo-ledger doctor\n  \
             yylo-ledger -f json doctor\n  \
             yylo-ledger doctor -d /path/to/store --json"
                .to_string()
        }
        Some("version") => {
            "yylo-ledger version — Print CLI version information\n\n\
             USAGE:\n  yylo-ledger version [GLOBAL OPTIONS]\n  yylo-ledger --version [--json]\n\n\
             EXAMPLES:\n  \
             yylo-ledger version\n  \
             yylo-ledger -f json version\n  \
             yylo-ledger --version --json"
                .to_string()
        }
        _ => {
            format!(
                "yylo-ledger {VERSION} — Native zero-crate system of record\n\n\
                 USAGE:\n  yylo-ledger [GLOBAL OPTIONS] <COMMAND> [ARGS]\n\n\
                 GLOBAL OPTIONS (before or after command):\n  \
                 -d, --dir <path>      Override ledger store directory\n  \
                 -f, --format <fmt>    Output format: table|json|ndjson|raw\n  \
                 --json                Shorthand for -f json\n  \
                 --raw                 Shorthand for -f raw\n  \
                 -q, --quiet           Suppress decorative output\n  \
                 -V, --version         Print version\n  \
                 -h, --help            Print help (use '<command> --help' for command details)\n\n\
                 COMMANDS:\n  \
                 create, add           Create a task, artifact, or doc record\n  \
                 get <id[@rev]>        Retrieve record metadata and content (--content, --out)\n  \
                 edit, revise <id>     Append a new immutable revision (supports CAS --rev)\n  \
                 patch <id>            Targeted find/replace creating a new immutable revision\n  \
                 history <id>          List all immutable revisions of a record\n  \
                 diff <id> [a] [b]     Show unified diff between revisions\n  \
                 rollback <id> --to N  Zero-copy O(1) rollback to an earlier revision\n  \
                 update <id>           Backwards-compatible task update\n  \
                 mark <id> <status>    Update task status with optional --response/--commit\n  \
                 list, ls              List records with filters\n  \
                 search [query]        Full-text FTS5 search with filters and projections\n  \
                 ready                 List unblocked backlog/todo tasks\n  \
                 deps <id>             Show upstream blockers and downstream dependents\n  \
                 archive <id>          Archive a record via a new immutable revision\n  \
                 artifact <cmd> ...    Namespaced artifact commands\n  \
                 wiki <cmd> ...        Namespaced wiki doc commands (including 'wiki --path')\n  \
                 record <cmd> ...      Universal record get/search/history\n  \
                 task <cmd> ...        Namespaced task commands\n  \
                 import-legacy         Import legacy .juno_task records (--dry-run | --apply)\n  \
                 git-sync              Inspect or sync orphan git ref (--status|--commit|--log|--fetch|--push)\n  \
                 doctor                Verify store integrity"
            )
        }
    };
    write_line(out, &text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| x.to_string()).collect()
    }

    fn run_capture(items: &[&str]) -> Result<(u8, String), String> {
        let mut buf = Vec::new();
        let code = run_to_writer(&s(items), &mut buf)?;
        let text = String::from_utf8(buf).map_err(|e| format!("non-utf8 stdout: {e}"))?;
        Ok((code, text))
    }

    fn run_capture_json(items: &[&str]) -> (u8, json::JsonValue) {
        let (code, stdout) = run_capture(items)
            .unwrap_or_else(|e| panic!("command {:?} failed: {e}", items));
        let parsed = json::parse(stdout.trim()).unwrap_or_else(|e| {
            panic!("invalid JSON for {:?}: {e}\nstdout was:\n{stdout}", items)
        });
        (code, parsed)
    }

    #[test]
    fn parse_global_flags_before_and_after_subcommand() {
        let before = parse_args(&s(&[
            "-d",
            "/tmp/ledger",
            "--json",
            "list",
            "--status",
            "todo",
            "--limit",
            "10",
        ]))
        .expect("parse before");
        assert_eq!(before.global.dir, Some(PathBuf::from("/tmp/ledger")));
        assert_eq!(before.global.format, Some(OutputFormat::Json));
        assert_eq!(
            before.command,
            Command::List(ListArgs {
                kind: None,
                status: Some(RecordStatus::Todo),
                tag: None,
                profile: None,
                limit: 10,
                scope: Scope::Hot,
            })
        );

        let after = parse_args(&s(&[
            "list",
            "--status=todo",
            "--limit=10",
            "--dir=/tmp/ledger",
            "-f",
            "json",
        ]))
        .expect("parse after");
        assert_eq!(after, before);
    }

    #[test]
    fn parse_get_id_at_rev_and_content() {
        let parsed = parse_args(&s(&["get", "artifact_01@3", "--content"])).expect("parse get");
        assert_eq!(
            parsed.command,
            Command::Get(GetArgs {
                id: "artifact_01".to_string(),
                rev: Some(3),
                content: true,
                max_content_bytes: None,
                out: None,
            })
        );

        let conflict = parse_args(&s(&["get", "artifact_01@3", "--rev", "4"]));
        assert!(conflict.is_err());
    }

    #[test]
    fn parse_artifact_create_and_edit_compat() {
        let created = parse_args(&s(&[
            "artifact",
            "create",
            "--title",
            "Focused report",
            "--mode",
            "local",
            "--file",
            "report.md",
            "--predecessor-id",
            "artifact_prev",
            "--provenance",
            "actor=agent-1",
            "--tags",
            "bench,v1",
            "--json",
        ]))
        .expect("parse artifact create");
        assert_eq!(created.global.format, Some(OutputFormat::Json));
        match created.command {
            Command::Create(c) => {
                assert_eq!(c.kind, RecordKind::Artifact);
                assert_eq!(c.profile.as_deref(), Some("report"));
                assert_eq!(c.media_type.as_deref(), Some("text/markdown"));
                assert_eq!(c.title.as_deref(), Some("Focused report"));
                assert_eq!(c.body, BodySource::File(PathBuf::from("report.md")));
                assert_eq!(c.tags, vec!["bench", "v1"]);
                assert_eq!(
                    c.relations,
                    vec![Relation {
                        rel_type: "supersedes".to_string(),
                        target_id: "artifact_prev".to_string(),
                    }]
                );
                assert_eq!(
                    c.provenance.get("actor").map(String::as_str),
                    Some("agent-1")
                );
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let edited = parse_args(&s(&[
            "artifact",
            "edit",
            "artifact_01",
            "--file",
            "v2.md",
            "--expected-revision",
            "2",
            "-m",
            "Revise numbers",
        ]))
        .expect("parse artifact edit");
        match edited.command {
            Command::Edit(e) => {
                assert_eq!(e.id, "artifact_01");
                assert_eq!(e.body, BodySource::File(PathBuf::from("v2.md")));
                assert_eq!(e.expected_revision, Some(2));
                assert_eq!(e.message.as_deref(), Some("Revise numbers"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_patch_command_and_non_blind_help_values() {
        let parsed = parse_args(&s(&[
            "patch",
            "doc_01",
            "--old",
            "--help",
            "--new",
            "--usage",
            "--all",
            "--rev",
            "3",
            "-m",
            "-h",
            "--provenance",
            "actor=alice",
        ]))
        .expect("parse patch with flag-like values");
        match parsed.command {
            Command::Patch(p) => {
                assert_eq!(p.id, "doc_01");
                assert_eq!(p.old_text.as_deref(), Some("--help"));
                assert_eq!(p.new_text.as_deref(), Some("--usage"));
                assert!(p.replace_all);
                assert_eq!(p.expected_revision, Some(3));
                assert_eq!(p.message.as_deref(), Some("-h"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let create_dash_h = parse_args(&s(&["create", "--title", "Help note", "--body", "-h"]))
            .expect("create with -h body");
        match create_dash_h.command {
            Command::Create(c) => assert_eq!(c.body, BodySource::Text("-h".to_string())),
            other => panic!("expected Create, got {other:?}"),
        }

        let patch_help = parse_args(&s(&["patch", "--help"])).expect("patch --help");
        assert_eq!(patch_help.command, Command::Help(Some("patch".to_string())));
    }

    #[test]
    fn parse_wiki_and_record_search() {
        let wiki = parse_args(&s(&[
            "wiki",
            "create",
            "--title",
            "Architecture",
            "--file",
            "-",
        ]))
        .expect("parse wiki create");
        match wiki.command {
            Command::Create(c) => {
                assert_eq!(c.kind, RecordKind::Doc);
                assert_eq!(c.profile.as_deref(), Some("wiki"));
                assert_eq!(c.body, BodySource::Stdin);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let rec_search = parse_args(&s(&[
            "record",
            "search",
            "-q",
            "oauth token",
            "--projection",
            "metadata",
            "--scope",
            "all",
            "--limit",
            "25",
            "-f",
            "ndjson",
        ]))
        .expect("parse record search");
        assert_eq!(rec_search.global.format, Some(OutputFormat::Ndjson));
        assert_eq!(
            rec_search.command,
            Command::Search(SearchArgs {
                query: Some("oauth token".to_string()),
                kind: None,
                status: None,
                tag: None,
                profile: None,
                limit: 25,
                projection: Projection::Metadata,
                scope: Scope::All,
            })
        );
    }

    #[test]
    fn parse_version_and_mark_variants() {
        let v1 = parse_args(&s(&["--version"])).expect("parse --version");
        assert_eq!(v1.command, Command::Version);
        let v2 = parse_args(&s(&["-V"])).expect("parse -V");
        assert_eq!(v2.command, Command::Version);
        let v3 = parse_args(&s(&["version"])).expect("parse version");
        assert_eq!(v3.command, Command::Version);

        let mark_v1 = parse_args(&s(&[
            "mark",
            "task_01",
            "done",
            "--response",
            "Shipped",
            "--commit",
            "abc1234",
        ]))
        .expect("parse mark v1");
        let mark_legacy = parse_args(&s(&[
            "mark",
            "done",
            "--id",
            "task_01",
            "--response",
            "Shipped",
            "--commit",
            "abc1234",
        ]))
        .expect("parse mark legacy");
        assert_eq!(mark_v1.command, mark_legacy.command);
    }

    #[test]
    fn parse_rollback_and_diff() {
        let rb = parse_args(&s(&["rollback", "artifact_01", "--to", "2", "--rev", "5"]))
            .expect("parse rollback");
        match rb.command {
            Command::Rollback(r) => {
                assert_eq!(r.id, "artifact_01");
                assert_eq!(r.to_rev, 2);
                assert_eq!(r.expected_revision, Some(5));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let df = parse_args(&s(&["diff", "artifact_01", "v1", "v3"])).expect("parse diff");
        assert_eq!(
            df.command,
            Command::Diff(DiffArgs {
                id: "artifact_01".to_string(),
                rev_a: Some(1),
                rev_b: Some(3),
            })
        );
    }

    #[test]
    fn content_envelope_is_valid_json_for_utf8_binary_and_large() {
        let ok = content_envelope_json(b"hello \"world\"\nline2");
        let parsed = json::parse(&ok).expect("valid utf8 content envelope JSON");
        assert_eq!(parsed.get("status").and_then(|v| v.as_str()), Some("included"));
        assert_eq!(
            parsed.get("text").and_then(|v| v.as_str()),
            Some("hello \"world\"\nline2")
        );

        let bin = content_envelope_json(&[0xff, 0xfe, 0x00]);
        let parsed_bin = json::parse(&bin).expect("valid binary content envelope JSON");
        assert_eq!(
            parsed_bin.get("reason").and_then(|v| v.as_str()),
            Some("non_utf8_binary")
        );

        let big = vec![b'a'; INLINE_UTF8_LIMIT_BYTES + 1];
        let big_json = content_envelope_json(&big);
        let parsed_big = json::parse(&big_json).expect("valid large content envelope JSON");
        assert_eq!(
            parsed_big.get("reason").and_then(|v| v.as_str()),
            Some("exceeds_64kib_limit")
        );
    }

    #[test]
    fn usage_errors_including_path_like_unknown_cmd() {
        let err = run_capture(&["nonexistent-cmd"]).unwrap_err();
        assert!(err.starts_with("usage: "), "expected usage prefix, got: {err}");

        // M7: path-like invalid first arg must NOT be silently stripped as argv[0].
        let err_path = run_capture(&["/invalid/cmd"]).unwrap_err();
        assert!(
            err_path.starts_with("usage: "),
            "expected usage prefix for /invalid/cmd, got: {err_path}"
        );

        let err2 = run_capture(&["get"]).unwrap_err();
        assert!(err2.starts_with("usage: "), "expected usage prefix, got: {err2}");

        let err3 = run_capture(&["patch", "task_01", "--old", "a"]).unwrap_err();
        assert!(err3.starts_with("usage: "), "expected usage prefix, got: {err3}");

        // Traversal in target identity is rejected.
        let err_trav = run_capture(&["get", "../etc/passwd"]).unwrap_err();
        assert!(err_trav.starts_with("usage: "));
    }

    #[test]
    fn all_json_commands_emit_strictly_valid_json_and_support_slugs() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = std::env::temp_dir().join(format!(
            "yylo_ledger_cli_json_test_{}_{}_{}",
            std::process::id(),
            nonce,
            seq
        ));
        let store_dir = tmp.join("store");
        fs::create_dir_all(&store_dir).expect("create temp store dir");
        let dir_str = store_dir.to_string_lossy().to_string();

        // 1. --version --json
        let (code, ver) = run_capture_json(&["--version", "--json"]);
        assert_eq!(code, 0);
        assert_eq!(ver.get("version").and_then(|v| v.as_str()), Some(VERSION));

        // 2. create --json (with a long title so slug > 64 chars!)
        let long_title =
            "Comprehensive Architecture Specification For Immutable Artifact Revisioning Engine";
        let (code, created) = run_capture_json(&[
            "-d",
            &dir_str,
            "artifact",
            "create",
            "--id",
            "artifact_json_e2e_01",
            "--title",
            long_title,
            "--mode",
            "local",
            "--body",
            "line1\nDRAFT status\nline3\n",
            "--tags",
            "qa,v1",
            "--provenance",
            "actor=tester",
            "--json",
        ]);
        assert_eq!(code, 0);
        let slug = created
            .get("slug")
            .and_then(|v| v.as_str())
            .expect("slug present")
            .to_string();
        assert!(
            slug.len() > 64,
            "expected slug > 64 chars to exercise M8 slug resolution, got {} ({})",
            slug.len(),
            slug
        );

        // 3. get --json (using long SLUG!)
        let (code, got) = run_capture_json(&["get", &slug, "--json", "-d", &dir_str]);
        assert_eq!(code, 0);
        assert_eq!(
            got.get("id").and_then(|v| v.as_str()),
            Some("artifact_json_e2e_01")
        );
        assert_eq!(
            got.get("content")
                .and_then(|c| c.get("text"))
                .and_then(|t| t.as_str()),
            Some("line1\nDRAFT status\nline3\n")
        );

        // 4. edit --json (using long SLUG + CAS --rev 1)
        let (code, edited) = run_capture_json(&[
            "artifact",
            "edit",
            &slug,
            "--body",
            "line1\nDRAFT status\nline3\nline4\n",
            "--rev",
            "1",
            "-m",
            "add line4",
            "--json",
            "-d",
            &dir_str,
        ]);
        assert_eq!(code, 0);
        assert_eq!(edited.get("revision").and_then(|v| v.as_u64()), Some(2));

        // 5. patch --json (using long SLUG)
        let (code, patched) = run_capture_json(&[
            "patch",
            &slug,
            "--old",
            "DRAFT status",
            "--new",
            "FINAL status",
            "--rev",
            "2",
            "-m",
            "finalize",
            "--json",
            "-d",
            &dir_str,
        ]);
        assert_eq!(code, 0);
        assert_eq!(patched.get("revision").and_then(|v| v.as_u64()), Some(3));

        // 6. history --json (using long SLUG)
        let (code, hist) = run_capture_json(&["history", &slug, "--json", "-d", &dir_str]);
        assert_eq!(code, 0);
        assert_eq!(hist.get("count").and_then(|v| v.as_u64()), Some(3));

        // 7. diff --json (using long SLUG)
        let (code, diff_json) =
            run_capture_json(&["diff", &slug, "1", "3", "--json", "-d", &dir_str]);
        assert_eq!(code, 0);
        assert!(diff_json
            .get("diff")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .contains("FINAL status"));

        // 8. get --out --json (using long SLUG@1)
        let out_file = tmp.join("rev1.txt");
        let out_str = out_file.to_string_lossy().to_string();
        let slug_at_1 = format!("{slug}@1");
        let (code, out_json) = run_capture_json(&[
            "get",
            &slug_at_1,
            "--out",
            &out_str,
            "--json",
            "-d",
            &dir_str,
        ]);
        assert_eq!(code, 0);
        assert_eq!(out_json.get("revision").and_then(|v| v.as_u64()), Some(1));
        assert_eq!(
            fs::read_to_string(&out_file).expect("read exported rev1"),
            "line1\nDRAFT status\nline3\n"
        );

        // Verify -f raw streams exact bytes.
        let (code, raw_bytes) = run_capture(&["get", &slug_at_1, "-f", "raw", "-d", &dir_str])
            .expect("get -f raw");
        assert_eq!(code, 0);
        assert_eq!(raw_bytes, "line1\nDRAFT status\nline3\n");

        // 9. rollback --json (using long SLUG)
        let (code, rb) = run_capture_json(&[
            "rollback",
            &slug,
            "--to",
            "1",
            "--rev",
            "3",
            "--json",
            "-d",
            &dir_str,
        ]);
        assert_eq!(code, 0);
        assert_eq!(rb.get("revision").and_then(|v| v.as_u64()), Some(4));

        // Create two tasks to test list, search, ready, deps, archive.
        let (code, _) = run_capture_json(&[
            "create",
            "--id",
            "task_base",
            "--title",
            "Base task",
            "--status",
            "todo",
            "--tags",
            "core",
            "--json",
            "-d",
            &dir_str,
        ]);
        assert_eq!(code, 0);
        let (code, _) = run_capture_json(&[
            "create",
            "--id",
            "task_child",
            "--title",
            "Child task",
            "--status",
            "todo",
            "--blocked-by",
            "task_base",
            "--json",
            "-d",
            &dir_str,
        ]);
        assert_eq!(code, 0);

        // 10. list --json
        let (code, listed) = run_capture_json(&["list", "--json", "-d", &dir_str]);
        assert_eq!(code, 0);
        assert_eq!(listed.get("count").and_then(|v| v.as_u64()), Some(3));

        // 11. search --json
        let (code, searched) =
            run_capture_json(&["search", "-q", "Child", "--json", "-d", &dir_str]);
        assert_eq!(code, 0);
        assert_eq!(searched.get("count").and_then(|v| v.as_u64()), Some(1));

        // 12. ready --json
        let (code, ready_json) = run_capture_json(&["ready", "--json", "-d", &dir_str]);
        assert_eq!(code, 0);
        assert_eq!(ready_json.get("count").and_then(|v| v.as_u64()), Some(1));

        // 13. deps --json
        let (code, deps_json) =
            run_capture_json(&["deps", "task_base", "--json", "-d", &dir_str]);
        assert_eq!(code, 0);
        assert_eq!(
            deps_json
                .get("blocks")
                .and_then(|v| v.as_array())
                .map(|a| a.len()),
            Some(1)
        );

        // 14. archive --json
        let (code, arch) =
            run_capture_json(&["archive", "task_child", "--json", "-d", &dir_str]);
        assert_eq!(code, 0);
        assert_eq!(arch.get("status").and_then(|v| v.as_str()), Some("archive"));

        // 15. doctor --json
        let (code, doc) = run_capture_json(&["doctor", "--json", "-d", &dir_str]);
        assert_eq!(code, 0);
        assert_eq!(doc.get("ok").and_then(|v| v.as_bool()), Some(true));

        // 16. import-legacy --json (dry-run on empty legacy dir)
        let legacy_dir = tmp.join("legacy_juno");
        fs::create_dir_all(&legacy_dir).expect("create legacy dir");
        let legacy_str = legacy_dir.to_string_lossy().to_string();
        let (code, imp) = run_capture_json(&[
            "import-legacy",
            "--from",
            &legacy_str,
            "--dry-run",
            "--json",
            "-d",
            &dir_str,
        ]);
        assert_eq!(code, 0);
        assert_eq!(imp.get("error_count").and_then(|v| v.as_u64()), Some(0));
        assert!(imp.get("errors").and_then(|v| v.as_array()).is_some());

        // 17. git-sync --status --json
        let (code, gs) = run_capture_json(&["git-sync", "--status", "--json", "-d", &dir_str]);
        assert_eq!(code, 0);
        assert!(gs.get("ref_name").and_then(|v| v.as_str()).is_some());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn git_sync_commit_and_log_emit_strictly_valid_json() {
        use std::process::Command as ProcCmd;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = std::env::temp_dir().join(format!(
            "yylo_ledger_cli_gitsync_json_{}_{}_{}",
            std::process::id(),
            nonce,
            seq
        ));
        fs::create_dir_all(&tmp).expect("create tmp git dir");

        let init = ProcCmd::new("git")
            .args(["init", "-q"])
            .current_dir(&tmp)
            .status();
        if init.map(|s| s.success()).unwrap_or(false) {
            let _ = ProcCmd::new("git")
                .args(["config", "user.email", "test@example.com"])
                .current_dir(&tmp)
                .status();
            let _ = ProcCmd::new("git")
                .args(["config", "user.name", "Test"])
                .current_dir(&tmp)
                .status();

            let store_dir = tmp.join(".yylo-ledger");
            let dir_str = store_dir.to_string_lossy().to_string();

            let (code, _) = run_capture_json(&[
                "create",
                "--id",
                "task_gs1",
                "--title",
                "Sync test",
                "--json",
                "-d",
                &dir_str,
            ]);
            assert_eq!(code, 0);

            let (code, commit_json) = run_capture_json(&[
                "git-sync",
                "--commit",
                "-m",
                "snapshot \"1\"",
                "--json",
                "-d",
                &dir_str,
            ]);
            assert_eq!(code, 0);
            assert_eq!(commit_json.get("committed").and_then(|v| v.as_bool()), Some(true));

            let (code, log_json) = run_capture_json(&[
                "git-sync",
                "--log",
                "--limit",
                "5",
                "--json",
                "-d",
                &dir_str,
            ]);
            assert_eq!(code, 0);
            assert!(log_json.get("count").and_then(|v| v.as_u64()).unwrap_or(0) >= 1);
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn every_subcommand_help_is_dedicated_and_never_falls_back_to_root() {
        let root_marker = "Native zero-crate system of record";
        let (code, root_help) = run_capture(&["--help"]).expect("root --help");
        assert_eq!(code, 0);
        assert!(root_help.contains(root_marker));

        let subcommands: &[(&str, &str)] = &[
            ("create", "--kind"),
            ("add", "--kind"),
            ("get", "--content"),
            ("edit", "--expected-revision"),
            ("revise", "--expected-revision"),
            ("update", "--status"),
            ("patch", "--old"),
            ("history", "USAGE:"),
            ("diff", "--from"),
            ("rollback", "--to"),
            ("mark", "--response"),
            ("list", "--scope"),
            ("ls", "--scope"),
            ("search", "--query"),
            ("ready", "--tag"),
            ("deps", "USAGE:"),
            ("archive", "--expected-revision"),
            ("artifact", "SUBCOMMANDS:"),
            ("wiki", "--path"),
            ("record", "SUBCOMMANDS:"),
            ("task", "SUBCOMMANDS:"),
            ("import-legacy", "--apply"),
            ("git-sync", "--commit"),
            ("doctor", "CHECKS:"),
            ("version", "--version"),
        ];

        for (cmd, expected_flag) in subcommands {
            for help_flag in ["--help", "-h"] {
                let (code, out) = run_capture(&[cmd, help_flag])
                    .unwrap_or_else(|e| panic!("'{cmd} {help_flag}' failed: {e}"));
                assert_eq!(code, 0, "'{cmd} {help_flag}' non-zero exit");
                assert!(
                    !out.contains(root_marker),
                    "'{cmd} {help_flag}' fell back to root help!\n{out}"
                );
                assert!(
                    out.contains("USAGE:"),
                    "'{cmd} {help_flag}' missing USAGE section:\n{out}"
                );
                assert!(
                    out.contains("EXAMPLES:"),
                    "'{cmd} {help_flag}' missing EXAMPLES section:\n{out}"
                );
                assert!(
                    out.contains(expected_flag),
                    "'{cmd} {help_flag}' missing expected token '{expected_flag}':\n{out}"
                );
                assert!(
                    out.contains("-f json") || out.contains("--json"),
                    "'{cmd} {help_flag}' missing JSON example:\n{out}"
                );
            }
        }

        // Namespaced subcommand --help (e.g. artifact search --help, wiki path --help)
        let (code, out) = run_capture(&["artifact", "search", "--help"]).expect("artifact search --help");
        assert_eq!(code, 0);
        assert!(!out.contains(root_marker));
        assert!(out.contains("--query"));

        let (code, out) = run_capture(&["wiki", "path", "--help"]).expect("wiki path --help");
        assert_eq!(code, 0);
        assert!(!out.contains(root_marker));
        assert!(out.contains("--path"));
    }

    #[test]
    fn search_query_flag_aliases_work_across_namespaces() {
        let cases: &[(&[&str], Option<RecordKind>, Option<&str>, &str)] = &[
            (&["search", "--query", "oauth token"], None, None, "oauth token"),
            (&["search", "--query=oauth token"], None, None, "oauth token"),
            (&["search", "-q", "oauth token"], None, None, "oauth token"),
            (&["search", "-q=oauth token"], None, None, "oauth token"),
            (&["record", "search", "--query", "audit"], None, None, "audit"),
            (&["record", "search", "-q", "audit"], None, None, "audit"),
            (
                &["wiki", "search", "--query", "hydration"],
                Some(RecordKind::Doc),
                Some("wiki"),
                "hydration",
            ),
            (
                &["wiki", "search", "-q", "hydration"],
                Some(RecordKind::Doc),
                Some("wiki"),
                "hydration",
            ),
            (
                &["artifact", "search", "--query", "bench"],
                Some(RecordKind::Artifact),
                None,
                "bench",
            ),
            (
                &["artifact", "search", "-q", "bench"],
                Some(RecordKind::Artifact),
                None,
                "bench",
            ),
        ];

        for (argv, expected_kind, expected_profile, expected_query) in cases {
            let parsed = parse_args(&s(argv))
                .unwrap_or_else(|e| panic!("failed to parse {:?}: {e}", argv));
            match parsed.command {
                Command::Search(sa) => {
                    assert_eq!(sa.query.as_deref(), Some(*expected_query), "argv={argv:?}");
                    assert_eq!(sa.kind, *expected_kind, "argv={argv:?}");
                    assert_eq!(sa.profile.as_deref(), *expected_profile, "argv={argv:?}");
                }
                other => panic!("expected Search for {argv:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn provenance_and_enum_validation_errors_list_allowed_values() {
        let bad_key = parse_args(&s(&[
            "create",
            "--title",
            "Bad prov",
            "--provenance",
            "reviewer=alice",
        ]))
        .unwrap_err();
        assert!(bad_key.contains("PROVENANCE_INVALID"), "got: {bad_key}");
        assert!(
            bad_key.contains("allowed keys: actor, agent, model, session, run, invocation, task, workflow"),
            "missing allowed keys in: {bad_key}"
        );

        let missing_eq = parse_args(&s(&[
            "create",
            "--title",
            "Bad prov",
            "--provenance",
            "actor",
        ]))
        .unwrap_err();
        assert!(missing_eq.contains("PROVENANCE_INVALID"), "got: {missing_eq}");
        assert!(missing_eq.contains("allowed keys:"), "got: {missing_eq}");

        let empty_val = parse_args(&s(&[
            "edit",
            "task_01",
            "--provenance",
            "actor=",
        ]))
        .unwrap_err();
        assert!(empty_val.contains("PROVENANCE_INVALID"), "got: {empty_val}");
        assert!(empty_val.contains("allowed keys:"), "got: {empty_val}");

        // Valid provenance keys are accepted (including case normalization)
        let good = parse_args(&s(&[
            "create",
            "--title",
            "Good prov",
            "--provenance",
            "ACTOR=alice",
            "--provenance",
            "workflow=wf_1",
        ]))
        .expect("valid provenance keys");
        match good.command {
            Command::Create(c) => {
                assert_eq!(c.provenance.get("actor").map(String::as_str), Some("alice"));
                assert_eq!(c.provenance.get("workflow").map(String::as_str), Some("wf_1"));
            }
            other => panic!("expected Create, got {other:?}"),
        }

        // Invalid status, kind, format, scope, projection list allowed values
        let bad_status = parse_args(&s(&["edit", "task_01", "--status", "bogus"])).unwrap_err();
        assert!(bad_status.contains("backlog, todo, in_progress, done, archive"), "got: {bad_status}");

        let bad_kind = parse_args(&s(&["list", "--kind", "bogus"])).unwrap_err();
        assert!(bad_kind.contains("task, artifact, doc"), "got: {bad_kind}");

        let bad_scope = parse_args(&s(&["search", "--scope", "bogus"])).unwrap_err();
        assert!(bad_scope.contains("hot, archive, all"), "got: {bad_scope}");

        let bad_proj = parse_args(&s(&["search", "--projection", "bogus"])).unwrap_err();
        assert!(bad_proj.contains("summary, metadata, full"), "got: {bad_proj}");

        let bad_fmt = parse_args(&s(&["-f", "xml", "list"])).unwrap_err();
        assert!(bad_fmt.contains("json, ndjson, table, raw"), "got: {bad_fmt}");
    }

    #[test]
    fn parse_wiki_path_variants_and_resolution_fallback() {
        let p1 = parse_args(&s(&["wiki", "--path"])).expect("wiki --path");
        assert_eq!(p1.command, Command::WikiPath);
        let p2 = parse_args(&s(&["wiki", "path", "--json"])).expect("wiki path --json");
        assert_eq!(p2.command, Command::WikiPath);
        assert_eq!(p2.global.format, Some(OutputFormat::Json));

        let tmp = std::env::temp_dir().join(format!(
            "yylo_ledger_wiki_path_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let store_root = tmp.join("store");
        fs::create_dir_all(&store_root).unwrap();

        // Tier 3: neither .juno_task/wiki nor .yylo/wiki exists -> <store_dir>/wiki
        assert_eq!(resolve_wiki_path(&tmp, &store_root), store_root.join("wiki"));

        // Tier 2: .yylo/wiki exists -> <project_root>/.yylo/wiki
        let yylo_wiki = tmp.join(".yylo").join("wiki");
        fs::create_dir_all(&yylo_wiki).unwrap();
        assert_eq!(resolve_wiki_path(&tmp, &store_root), yylo_wiki);

        // Tier 1: .juno_task/wiki exists -> <project_root>/.juno_task/wiki takes precedence
        let juno_wiki = tmp.join(".juno_task").join("wiki");
        fs::create_dir_all(&juno_wiki).unwrap();
        assert_eq!(resolve_wiki_path(&tmp, &store_root), juno_wiki);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn cli_rejects_silently_dropped_and_conflicting_flags() {
        // search --query foo bar / search -q foo bar must reject instead of dropping 'bar'
        assert!(parse_args(&s(&["search", "--query", "foo", "bar"])).is_err());
        assert!(parse_args(&s(&["search", "-q", "foo", "bar"])).is_err());

        // -q disambiguation: global -q before search, search -q <query>, search -q <query> --quiet
        let q1 = parse_args(&s(&["-q", "search", "foo"])).expect("-q search foo");
        assert!(q1.global.quiet);
        match q1.command {
            Command::Search(sa) => assert_eq!(sa.query.as_deref(), Some("foo")),
            other => panic!("unexpected: {other:?}"),
        }
        let q2 = parse_args(&s(&["search", "-q", "foo", "--quiet"])).expect("search -q foo --quiet");
        assert!(q2.global.quiet);
        match q2.command {
            Command::Search(sa) => assert_eq!(sa.query.as_deref(), Some("foo")),
            other => panic!("unexpected: {other:?}"),
        }

        // create conflicts & validation
        assert!(parse_args(&s(&["create", "--body", "hello", "world"])).is_err());
        assert!(parse_args(&s(&["create", "--file", "a.md", "extra"])).is_err());
        assert!(parse_args(&s(&["create", "--body", "a", "--stdin"])).is_err());
        assert!(parse_args(&s(&["create", "--title", "   "])).is_err());
        assert!(parse_args(&s(&["create", "--media-type", "invalid"])).is_err());

        // edit / patch / diff / list / search / git-sync / import-legacy conflicts
        assert!(parse_args(&s(&["edit", "task_01", "--id", "task_02"])).is_err());
        assert!(parse_args(&s(&["edit", "task_01", "--response", "a", "--response-file", "b"])).is_err());
        assert!(parse_args(&s(&["patch", "doc_01", "--old", "a", "--old-file", "f", "--new", "b"])).is_err());
        assert!(parse_args(&s(&["diff", "doc_01", "--from", "1", "2"])).is_err());
        assert!(parse_args(&s(&["list", "--scope", "archive", "--status", "todo"])).is_err());
        assert!(parse_args(&s(&["search", "--scope", "archive", "--status", "todo"])).is_err());
        assert!(parse_args(&s(&["git-sync", "--commit", "--status"])).is_err());
        assert!(parse_args(&s(&["import-legacy", "--dry-run", "--apply"])).is_err());
        assert!(parse_args(&s(&["get", "task_01", "--out", ""])).is_err());
        assert!(parse_args(&s(&["get", "task_01@+1"])).is_err());
    }

    #[test]
    fn get_content_with_out_writes_exact_raw_bytes_and_json_get_verifies_sha256() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = std::env::temp_dir().join(format!(
            "yylo_ledger_cli_get_out_{}_{}_{}",
            std::process::id(),
            nonce,
            seq
        ));
        let store_dir = tmp.join("store");
        fs::create_dir_all(&store_dir).unwrap();
        let dir_str = store_dir.to_string_lossy().to_string();

        // Payload with NO trailing newline (exact raw byte preservation check).
        let exact_payload = "no-trailing-newline-bytes";
        let (code, created) = run_capture_json(&[
            "-d",
            &dir_str,
            "create",
            "--id",
            "art_exact01",
            "--kind",
            "artifact",
            "--title",
            "Exact Bytes",
            "--body",
            exact_payload,
            "--json",
        ]);
        assert_eq!(code, 0);
        let sha = created
            .get("content_sha256")
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string();

        // `get <id> --content --out <path>` MUST write exact bytes to <path> without trailing '\n'!
        let out_file = tmp.join("exported.bin");
        let out_str = out_file.to_string_lossy().to_string();
        let (code, stdout) = run_capture(&[
            "-d",
            &dir_str,
            "get",
            "art_exact01",
            "--content",
            "--out",
            &out_str,
        ])
        .expect("get --content --out");
        assert_eq!(code, 0);
        assert!(out_file.exists(), "--out file must be created even when --content is set");
        assert_eq!(
            fs::read(&out_file).expect("read out_file"),
            exact_payload.as_bytes(),
            "exported bytes must be exact with no extra trailing newline"
        );
        assert!(stdout.contains("Wrote art_exact01@v1"));

        // Corrupt the object on disk -> `get --json` MUST fail SHA-256 verification!
        let obj_path = store_dir
            .join("objects")
            .join("sha256")
            .join(&sha[..2])
            .join(&sha);
        fs::write(&obj_path, b"corrupted-same-len-bytes!").unwrap();
        let corrupt_err = run_capture(&["-d", &dir_str, "get", "art_exact01", "--json"])
            .expect_err("corrupted blob must fail verification on get --json");
        assert!(
            corrupt_err.contains("sha256 mismatch"),
            "expected sha256 mismatch error, got: {corrupt_err}"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn bounded_reader_enforces_payload_cap_and_cli_preserves_fields_and_validates_flags() {
        use std::io::Cursor;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        // 1. Bounded reader enforces max size cleanly without OOMing.
        let ok_data = read_bounded_from_reader(Cursor::new(vec![b'a'; 16]), 16, "stdin")
            .expect("exact limit succeeds");
        assert_eq!(ok_data.len(), 16);
        let too_big = read_bounded_from_reader(Cursor::new(vec![b'a'; 17]), 16, "stdin")
            .expect_err("over-limit must fail");
        assert!(too_big.contains("PAYLOAD_TOO_LARGE"), "got: {too_big}");

        // 2. Parse-time validation traps return usage errors.
        for bad_args in [
            vec!["edit", "task_01", "--title", "   "],
            vec!["edit", "task_01", "--media-type", "invalid"],
            vec!["edit", "task_01", "--commit", ""],
            vec!["mark", "task_01", "done", "--commit", "   "],
            vec!["create", "--id", "task_01", "--id", "task_02", "--title", "Dup"],
            vec!["git-sync", "--fetch", "--upload-pack=evil"],
            vec!["git-sync", "--push", "ext::sh -c evil"],
        ] {
            let err = run_capture(&bad_args).expect_err(&format!("expected error for {bad_args:?}"));
            assert!(
                err.starts_with("usage: "),
                "expected usage error for {bad_args:?}, got: {err}"
            );
        }

        // 3. `update <id> --status done` and `mark <id> done` preserve ALL existing fields!
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = std::env::temp_dir().join(format!(
            "yylo_cli_preserve_{}_{}_{}",
            std::process::id(),
            nonce,
            seq
        ));
        let store_dir = tmp.join("store");
        fs::create_dir_all(&store_dir).unwrap();
        let dir_str = store_dir.to_string_lossy().to_string();

        let (code, _) = run_capture_json(&[
            "-d", &dir_str, "create", "--id", "task_blocker01", "--title", "Blocker", "--json",
        ]);
        assert_eq!(code, 0);

        let (code, created) = run_capture_json(&[
            "-d",
            &dir_str,
            "create",
            "--id",
            "task_keep01",
            "--profile",
            "custom_prof",
            "--title",
            "Preserve Everything",
            "--body",
            "original preserved body payload",
            "--tags",
            "alpha,beta",
            "--blocked-by",
            "task_blocker01",
            "--related",
            "task_blocker01",
            "--provenance",
            "actor=alice",
            "--json",
        ]);
        assert_eq!(code, 0);
        let orig_sha = created.get("content_sha256").unwrap().as_str().unwrap().to_string();

        // Update status via `update` -> all other fields MUST remain untouched.
        let (code, upd) = run_capture_json(&[
            "-d", &dir_str, "update", "task_keep01", "--status", "in_progress", "--json",
        ]);
        assert_eq!(code, 0);
        assert_eq!(upd.get("title").and_then(|v| v.as_str()), Some("Preserve Everything"));
        assert_eq!(upd.get("profile").and_then(|v| v.as_str()), Some("custom_prof"));
        assert_eq!(upd.get("content_sha256").and_then(|v| v.as_str()), Some(orig_sha.as_str()));
        assert_eq!(
            upd.get("tags").and_then(|v| v.as_array()).map(|a| a.len()),
            Some(2)
        );
        assert_eq!(
            upd.get("blocked_by").and_then(|v| v.as_array()).map(|a| a.len()),
            Some(1)
        );
        assert_eq!(
            upd.get("relations").and_then(|v| v.as_array()).map(|a| a.len()),
            Some(1)
        );
        assert_eq!(
            upd.get("provenance")
                .and_then(|p| p.get("actor"))
                .and_then(|v| v.as_str()),
            Some("alice")
        );

        // Update status via `mark` -> all other fields MUST remain untouched.
        let (code, mk) = run_capture_json(&[
            "-d", &dir_str, "mark", "task_keep01", "done", "--json",
        ]);
        assert_eq!(code, 0);
        assert_eq!(mk.get("status").and_then(|v| v.as_str()), Some("done"));
        assert_eq!(mk.get("title").and_then(|v| v.as_str()), Some("Preserve Everything"));
        assert_eq!(mk.get("profile").and_then(|v| v.as_str()), Some("custom_prof"));
        assert_eq!(mk.get("content_sha256").and_then(|v| v.as_str()), Some(orig_sha.as_str()));
        assert_eq!(
            mk.get("tags").and_then(|v| v.as_array()).map(|a| a.len()),
            Some(2)
        );
        assert_eq!(
            mk.get("blocked_by").and_then(|v| v.as_array()).map(|a| a.len()),
            Some(1)
        );
        assert_eq!(
            mk.get("relations").and_then(|v| v.as_array()).map(|a| a.len()),
            Some(1)
        );

        // 4. `get -f raw --max-content-bytes 5` MUST enforce size cap!
        let raw_cap_err = run_capture(&[
            "-d", &dir_str, "get", "task_keep01", "-f", "raw", "--max-content-bytes", "5",
        ])
        .expect_err("get -f raw must honor --max-content-bytes");
        assert!(raw_cap_err.contains("exceeds limit"), "got: {raw_cap_err}");

        // 5. `search --projection full` MUST detect corrupted object blobs!
        let obj_path = store_dir
            .join("objects")
            .join("sha256")
            .join(&orig_sha[..2])
            .join(&orig_sha);
        fs::write(&obj_path, b"corrupted preserved body payloa").unwrap();
        let full_err = run_capture(&[
            "-d", &dir_str, "-f", "json", "search", "Preserve", "--projection", "full",
        ])
        .expect_err("search --projection full must fail on corrupted blob");
        assert!(full_err.contains("sha256 mismatch"), "got: {full_err}");

        let _ = fs::remove_dir_all(&tmp);
    }
}
