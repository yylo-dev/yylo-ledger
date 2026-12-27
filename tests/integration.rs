use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(1);

fn temp_dir(prefix: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("yylo-ledger-it-{prefix}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_yylo-ledger")
}

fn run_yl(cwd: &Path, dir: Option<&Path>, args: &[&str]) -> (i32, String, String) {
    let mut cmd = Command::new(bin_path());
    cmd.current_dir(cwd);
    cmd.env_remove("YYLO_LEDGER_DIR");
    cmd.env_remove("YYLO_LEDGER_GIT_AUTO");
    if let Some(d) = dir {
        cmd.arg("--dir").arg(d);
    }
    cmd.args(args);
    let out = cmd.output().expect("spawn yylo-ledger");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[test]
fn end_to_end_artifact_revisions_patch_diff_rollback_and_secrets() {
    let work = temp_dir("revisions");
    let store = work.join("store");
    let v1_file = work.join("spec_v1.md");
    let v2_file = work.join("spec_v2.md");
    fs::write(&v1_file, "# Spec\n\nLine A\nTarget: old_value\nLine C\n").unwrap();
    fs::write(&v2_file, "# Spec\n\nLine A updated\nTarget: old_value\nLine C\n").unwrap();

    // 1. Create artifact rev 1
    let (code, out, err) = run_yl(
        &work,
        Some(&store),
        &[
            "-f", "json", "artifact", "create",
            "--title", "Architecture Spec",
            "--profile", "report",
            "--file", v1_file.to_str().unwrap(),
            "--provenance", "actor=agent",
            "--provenance", "agent=codex",
            "-m", "initial draft",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let parsed = yylo_ledger::json::parse(&out).expect("valid json");
    let id = parsed.get("id").unwrap().as_str().unwrap().to_string();
    assert!(id.starts_with("artifact_"));
    assert_eq!(parsed.get("revision").unwrap().as_u64(), Some(1));
    let sha1 = parsed.get("content_sha256").unwrap().as_str().unwrap().to_string();

    // 2. Edit artifact -> rev 2 on SAME ID
    let (code, out, err) = run_yl(
        &work,
        Some(&store),
        &[
            "-f", "json", "edit", &id,
            "--file", v2_file.to_str().unwrap(),
            "--rev", "1",
            "-m", "update line A",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let rev2 = yylo_ledger::json::parse(&out).unwrap();
    assert_eq!(rev2.get("id").unwrap().as_str(), Some(id.as_str()));
    assert_eq!(rev2.get("revision").unwrap().as_u64(), Some(2));

    // 3. Stale CAS --rev 1 MUST fail
    let (code, _out, err) = run_yl(
        &work,
        Some(&store),
        &["edit", &id, "--body", "stale overwrite", "--rev", "1"],
    );
    assert_ne!(code, 0);
    assert!(err.contains("REVISION_CONFLICT"), "unexpected stderr: {err}");

    // 4. Surgical patch -> rev 3 on SAME ID
    let (code, out, err) = run_yl(
        &work,
        Some(&store),
        &[
            "-f", "json", "patch", &id,
            "--old", "Target: old_value",
            "--new", "Target: new_value",
            "--rev", "2",
            "-m", "swap target value",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let rev3 = yylo_ledger::json::parse(&out).unwrap();
    assert_eq!(rev3.get("revision").unwrap().as_u64(), Some(3));

    // 5. Verify exact historical content via <id>@1 and <id>@3
    let (code, c1, err) = run_yl(&work, Some(&store), &["get", &format!("{id}@1"), "--content"]);
    assert_eq!(code, 0, "stderr: {err}");
    assert_eq!(c1, "# Spec\n\nLine A\nTarget: old_value\nLine C\n");

    let (code, c3, err) = run_yl(&work, Some(&store), &["get", &format!("{id}@3"), "--content"]);
    assert_eq!(code, 0, "stderr: {err}");
    assert_eq!(c3, "# Spec\n\nLine A updated\nTarget: new_value\nLine C\n");

    // 6. Diff rev 1 vs rev 3
    let (code, diff_out, err) = run_yl(&work, Some(&store), &["diff", &id, "1", "3"]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(diff_out.contains("-Line A"));
    assert!(diff_out.contains("+Line A updated"));
    assert!(diff_out.contains("-Target: old_value"));
    assert!(diff_out.contains("+Target: new_value"));

    // 7. History has 3 entries
    let (code, hist_out, err) = run_yl(&work, Some(&store), &["-f", "json", "history", &id]);
    assert_eq!(code, 0, "stderr: {err}");
    let hist = yylo_ledger::json::parse(&hist_out).expect("valid history json");
    let revs = hist.get("revisions").expect("revisions key").as_array().expect("revisions array");
    assert_eq!(revs.len(), 3);

    // 8. Zero-copy rollback to rev 1 -> rev 4 with identical sha1
    let (code, rb_out, err) = run_yl(
        &work,
        Some(&store),
        &["-f", "json", "rollback", &id, "--to", "1", "-m", "revert to v1"],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let rev4 = yylo_ledger::json::parse(&rb_out).unwrap();
    assert_eq!(rev4.get("revision").unwrap().as_u64(), Some(4));
    assert_eq!(rev4.get("content_sha256").unwrap().as_str(), Some(sha1.as_str()));

    // 9. Secret scanner blocks secret payload (real 20-char AWS AKIA key)
    let (code, _out, err) = run_yl(
        &work,
        Some(&store),
        &["artifact", "create", "--title", "Bad", "--body", "aws_key=AKIAIOSFODNN7EXAMPLE"],
    );
    assert_ne!(code, 0);
    assert!(err.to_ascii_lowercase().contains("secret"), "stderr: {err}");

    // 10. Doctor passes cleanly
    let (code, _out, err) = run_yl(&work, Some(&store), &["doctor"]);
    assert_eq!(code, 0, "stderr: {err}");

    let _ = fs::remove_dir_all(&work);
}

#[test]
fn end_to_end_tasks_deps_ready_fts5_search_and_git_orphan_sync() {
    let repo = temp_dir("git-sync");
    assert!(Command::new("git").args(["init", "-q"]).current_dir(&repo).status().unwrap().success());
    fs::write(repo.join("README.md"), "hello\n").unwrap();
    assert!(Command::new("git").args(["add", "README.md"]).current_dir(&repo).status().unwrap().success());
    assert!(Command::new("git")
        .args(["-c", "user.name=Test", "-c", "user.email=test@local", "commit", "-q", "-m", "init"])
        .current_dir(&repo)
        .status()
        .unwrap()
        .success());

    // Create task 1 (default store resolves inside .git/yylo-ledger -> zero working-tree dirt!)
    let (code, out1, err) = run_yl(
        &repo,
        None,
        &["-f", "json", "create", "--title", "Build FTS5 engine", "--status", "todo", "--tags", "ledger_v1,p0", "Implement trigram search"],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let t1 = yylo_ledger::json::parse(&out1).unwrap().get("id").unwrap().as_str().unwrap().to_string();

    // Create task 2 blocked by task 1
    let (code, out2, err) = run_yl(
        &repo,
        None,
        &["-f", "json", "create", "--title", "Wire v0.3 CLI", "--status", "todo", "--tags", "ledger_v1", "--blocked-by", &t1, "Hook up yy ledger"],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let t2 = yylo_ledger::json::parse(&out2).unwrap().get("id").unwrap().as_str().unwrap().to_string();

    // Ready must show t1, NOT t2
    let (code, ready1, err) = run_yl(&repo, None, &["-f", "json", "ready", "--tag", "ledger_v1"]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(ready1.contains(&t1));
    assert!(!ready1.contains(&t2));

    // Mark t1 done -> t2 becomes ready!
    let (code, _out, err) = run_yl(&repo, None, &["mark", &t1, "done"]);
    assert_eq!(code, 0, "stderr: {err}");
    let (code, ready2, err) = run_yl(&repo, None, &["-f", "json", "ready", "--tag", "ledger_v1"]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(ready2.contains(&t2));

    // FTS5 trigram search with dots/hyphens
    let (code, srch, err) = run_yl(&repo, None, &["-f", "json", "search", "v0.3"]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(srch.contains(&t2), "search output: {srch}");

    // Git orphan-ref snapshot -> refs/yylo/ledger present (auto-flush may already have committed it),
    // and working tree stays 100% CLEAN!
    let (code, sync_out, err) = run_yl(&repo, None, &["-f", "json", "git-sync", "--commit", "-m", "snapshot 1"]);
    assert_eq!(code, 0, "stderr: {err}");
    let sync_json = yylo_ledger::json::parse(&sync_out).unwrap();
    assert_eq!(sync_json.get("committed").unwrap().as_bool(), Some(true));
    assert!(
        sync_json
            .get("commit_sha")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.len() >= 40),
        "expected valid commit_sha: {sync_out}"
    );

    let git_status = Command::new("git").args(["status", "--porcelain"]).current_dir(&repo).output().unwrap();
    assert!(git_status.stdout.is_empty(), "working tree dirtied: {}", String::from_utf8_lossy(&git_status.stdout));

    let ref_check = Command::new("git").args(["rev-parse", "--verify", "refs/yylo/ledger"]).current_dir(&repo).output().unwrap();
    assert!(ref_check.status.success(), "refs/yylo/ledger missing");

    let _ = fs::remove_dir_all(&repo);
}

fn assert_single_json_object(stdout: &str, context: &str) -> yylo_ledger::json::JsonValue {
    let trimmed = stdout.trim();
    assert!(
        !trimmed.is_empty(),
        "{context}: stdout was empty"
    );
    let non_empty_lines: Vec<&str> = trimmed.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(
        non_empty_lines.len(),
        1,
        "{context}: expected strictly 1 single JSON line on stdout, got {} lines:\n{stdout}",
        non_empty_lines.len()
    );
    let parsed = yylo_ledger::json::parse(trimmed)
        .unwrap_or_else(|e| panic!("{context}: invalid JSON ({e}):\n{stdout}"));
    assert!(
        matches!(parsed, yylo_ledger::json::JsonValue::Object(_)),
        "{context}: expected JSON object, got:\n{stdout}"
    );
    parsed
}

#[test]
fn empirical_dogfood_help_search_wiki_path_errors_doctor_and_strict_json() {
    let work = temp_dir("dogfood");
    let store = work.join("store");

    // 1. Subcommand --help never falls back to root help and documents flags + examples
    let root_marker = "Native zero-crate system of record";
    for (subcmd, must_contain) in [
        ("search", "--query"),
        ("list", "--scope"),
        ("get", "--content"),
        ("artifact", "SUBCOMMANDS:"),
        ("wiki", "--path"),
        ("record", "SUBCOMMANDS:"),
        ("edit", "--expected-revision"),
        ("patch", "--old"),
        ("doctor", "CHECKS:"),
    ] {
        let (code, out, err) = run_yl(&work, None, &[subcmd, "--help"]);
        assert_eq!(code, 0, "{subcmd} --help stderr: {err}");
        assert!(
            !out.contains(root_marker),
            "{subcmd} --help fell back to root help:\n{out}"
        );
        assert!(
            out.contains(must_contain),
            "{subcmd} --help missing '{must_contain}':\n{out}"
        );
        assert!(
            out.contains("EXAMPLES:"),
            "{subcmd} --help missing EXAMPLES:\n{out}"
        );
    }

    // 2. wiki --path / wiki path fallback chain (clean stdout, exit 0)
    // Tier 3: fallback to <store_dir>/wiki
    let (code, out, err) = run_yl(&work, Some(&store), &["wiki", "--path"]);
    assert_eq!(code, 0, "stderr: {err}");
    assert_eq!(PathBuf::from(out.trim()), store.join("wiki"));

    // Tier 2: <project_root>/.yylo/wiki
    let yylo_wiki = work.join(".yylo").join("wiki");
    fs::create_dir_all(&yylo_wiki).unwrap();
    let (code, out, err) = run_yl(&work, Some(&store), &["wiki", "path"]);
    assert_eq!(code, 0, "stderr: {err}");
    assert_eq!(
        fs::canonicalize(out.trim()).unwrap(),
        fs::canonicalize(&yylo_wiki).unwrap()
    );

    // Tier 1: <project_root>/.juno_task/wiki takes priority over .yylo/wiki
    let juno_wiki = work.join(".juno_task").join("wiki");
    fs::create_dir_all(&juno_wiki).unwrap();
    let (code, out, err) = run_yl(&work, Some(&store), &["wiki", "--path"]);
    assert_eq!(code, 0, "stderr: {err}");
    assert_eq!(
        fs::canonicalize(out.trim()).unwrap(),
        fs::canonicalize(&juno_wiki).unwrap()
    );

    // wiki --path -f json emits strictly 1 JSON object
    let (code, out, err) = run_yl(&work, Some(&store), &["-f", "json", "wiki", "--path"]);
    assert_eq!(code, 0, "stderr: {err}");
    let wiki_json = assert_single_json_object(&out, "wiki --path -f json");
    assert_eq!(
        fs::canonicalize(wiki_json.get("path").unwrap().as_str().unwrap()).unwrap(),
        fs::canonicalize(&juno_wiki).unwrap()
    );

    // 3. doctor on empty v1 store WITH legacy .juno_task/tasks files prints hint (table) and legacy_hint (JSON)
    let legacy_tasks = work.join(".juno_task").join("tasks").join("todo");
    fs::create_dir_all(&legacy_tasks).unwrap();
    fs::write(legacy_tasks.join("task_legacy.md"), "# Legacy task\n").unwrap();

    let expected_hint =
        "hint: legacy .juno_task store detected; import read-only with: yylo-ledger import-legacy --from .juno_task --apply";

    let (code, doc_table, err) = run_yl(&work, Some(&store), &["doctor"]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(
        doc_table.contains(expected_hint),
        "doctor table missing legacy hint:\n{doc_table}"
    );

    let (code, doc_json_raw, err) = run_yl(&work, Some(&store), &["-f", "json", "doctor"]);
    assert_eq!(code, 0, "stderr: {err}");
    let doc_json = assert_single_json_object(&doc_json_raw, "doctor -f json (legacy hint)");
    assert_eq!(doc_json.get("ok").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(
        doc_json.get("legacy_hint").and_then(|v| v.as_str()),
        Some(expected_hint)
    );

    // 4. PROVENANCE_INVALID lists allowed keys right in stderr
    let (code, _out, err) = run_yl(
        &work,
        Some(&store),
        &[
            "create",
            "--title",
            "Prov test",
            "--provenance",
            "bogus_key=123",
        ],
    );
    assert_ne!(code, 0);
    assert!(err.contains("PROVENANCE_INVALID"), "stderr: {err}");
    assert!(
        err.contains("allowed keys: actor, agent, model, session, run, invocation, task, workflow"),
        "stderr missing allowed keys: {err}"
    );

    // 5. RECORD_NOT_FOUND includes concise next-step hint
    let (code, _out, err) = run_yl(&work, Some(&store), &["get", "task_does_not_exist"]);
    assert_ne!(code, 0);
    assert!(err.contains("RECORD_NOT_FOUND"), "stderr: {err}");
    assert!(
        err.contains("hint: run 'yylo-ledger search <query>' or 'yylo-ledger list --limit 20'"),
        "stderr missing hint: {err}"
    );

    // 6. Create records and verify search --query / -q across root, record, wiki, artifact + strict JSON
    let (code, c_out, err) = run_yl(
        &work,
        Some(&store),
        &[
            "-f",
            "json",
            "wiki",
            "create",
            "--title",
            "Hydration Guide",
            "--body",
            "Frozen dependency hydration steps",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let created_wiki = assert_single_json_object(&c_out, "wiki create -f json");
    let wiki_id = created_wiki.get("id").unwrap().as_str().unwrap().to_string();

    let (code, s_out, err) = run_yl(
        &work,
        Some(&store),
        &["-f", "json", "search", "--query", "hydration"],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let s_json = assert_single_json_object(&s_out, "search --query -f json");
    assert_eq!(s_json.get("count").and_then(|v| v.as_u64()), Some(1));
    assert!(s_out.contains(&wiki_id));

    let (code, ws_out, err) = run_yl(
        &work,
        Some(&store),
        &["wiki", "search", "--query", "hydration", "--json"],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let ws_json = assert_single_json_object(&ws_out, "wiki search --query --json");
    assert_eq!(ws_json.get("count").and_then(|v| v.as_u64()), Some(1));

    let (code, rs_out, err) = run_yl(
        &work,
        Some(&store),
        &["-f", "json", "record", "search", "-q", "hydration"],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let rs_json = assert_single_json_object(&rs_out, "record search -q -f json");
    assert_eq!(rs_json.get("count").and_then(|v| v.as_u64()), Some(1));

    let (code, a_out, err) = run_yl(
        &work,
        Some(&store),
        &[
            "-f",
            "json",
            "artifact",
            "create",
            "--title",
            "Bench Report",
            "--body",
            "Trigram latency benchmarks",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let _ = assert_single_json_object(&a_out, "artifact create -f json");

    let (code, as_out, err) = run_yl(
        &work,
        Some(&store),
        &["-f", "json", "artifact", "search", "--query", "latency"],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let as_json = assert_single_json_object(&as_out, "artifact search --query -f json");
    assert_eq!(as_json.get("count").and_then(|v| v.as_u64()), Some(1));

    // 7. Once v1 store has >= 1 record, doctor no longer emits legacy_hint
    let (code, doc_after_raw, err) = run_yl(&work, Some(&store), &["-f", "json", "doctor"]);
    assert_eq!(code, 0, "stderr: {err}");
    let doc_after = assert_single_json_object(&doc_after_raw, "doctor -f json (non-empty store)");
    assert_eq!(doc_after.get("records_checked").and_then(|v| v.as_u64()), Some(2));
    assert!(
        matches!(
            doc_after.get("legacy_hint"),
            Some(yylo_ledger::json::JsonValue::Null)
        ),
        "expected legacy_hint to be null when store has records, got: {doc_after_raw}"
    );

    let (code, doc_after_table, err) = run_yl(&work, Some(&store), &["doctor"]);
    assert_eq!(code, 0, "stderr: {err}");
    assert!(
        !doc_after_table.contains("legacy .juno_task store detected"),
        "unexpected legacy hint on non-empty store:\n{doc_after_table}"
    );

    let _ = fs::remove_dir_all(&work);
}

#[test]
fn adversarial_v101_regressions_end_to_end() {
    let work = temp_dir("v101-adversarial");
    let main_repo = work.join("main-repo");
    let decoy_repo = work.join("decoy-repo");
    fs::create_dir_all(&main_repo).unwrap();
    fs::create_dir_all(&decoy_repo).unwrap();

    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(&main_repo)
        .status()
        .unwrap()
        .success());
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(&decoy_repo)
        .status()
        .unwrap()
        .success());

    // 1. Version bumped to 1.0.5
    let (code, ver_out, err) = run_yl(&main_repo, None, &["--version", "--json"]);
    assert_eq!(code, 0, "stderr: {err}");
    let ver = assert_single_json_object(&ver_out, "--version --json");
    assert_eq!(ver.get("version").and_then(|v| v.as_str()), Some("1.0.5"));

    // 2. Create task & verify FTS5 adversarial punctuation/operator queries never crash
    let (code, _, err) = run_yl(
        &main_repo,
        None,
        &[
            "create",
            "--id",
            "task_adv01",
            "--title",
            "Alpha foo-bar a:b",
            "--status",
            "todo",
            "--body",
            "unique_rev1_alpha_body",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");

    for q in [
        "foo-bar",
        "a:b",
        "\"unclosed",
        "*",
        "NOT",
        "OR",
        "AND",
        "NEAR/2",
        "(foo",
        "foo)",
        "a^b",
        "' OR 1=1--",
    ] {
        let (code, _out, err) = run_yl(&main_repo, None, &["-f", "json", "search", q]);
        assert_eq!(code, 0, "search crashed on {q:?}: stderr={err}");
    }

    // 3. Revise record & verify stale FTS5 terms from rev 1 are evicted
    let (code, _, err) = run_yl(
        &main_repo,
        None,
        &[
            "edit",
            "task_adv01",
            "--title",
            "Beta replaced",
            "--body",
            "unique_rev2_beta_body",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let (code, stale_out, err) =
        run_yl(&main_repo, None, &["-f", "json", "search", "unique_rev1_alpha_body"]);
    assert_eq!(code, 0, "stderr: {err}");
    assert_eq!(
        assert_single_json_object(&stale_out, "stale search")
            .get("count")
            .and_then(|v| v.as_u64()),
        Some(0)
    );

    // 4. get --content --out writes exact raw bytes (no trailing newline) to file
    let exported = work.join("exact_export.bin");
    let (code, _, err) = run_yl(
        &main_repo,
        None,
        &[
            "get",
            "task_adv01",
            "--content",
            "--out",
            exported.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    assert_eq!(fs::read(&exported).unwrap(), b"unique_rev2_beta_body");

    // 5. Dependency cycle rejected via CLI with non-zero exit
    let (code, _, err) = run_yl(
        &main_repo,
        None,
        &[
            "create",
            "--id",
            "task_adv02",
            "--title",
            "Child",
            "--blocked-by",
            "task_adv01",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let (code, _, err) = run_yl(
        &main_repo,
        None,
        &["update", "task_adv01", "--blocked-by", "task_adv02"],
    );
    assert_ne!(code, 0);
    assert!(err.contains("DEPENDENCY_CYCLE"), "stderr: {err}");

    // 6. CLI flag traps return exit code 2 (usage error)
    let (code, _, _) = run_yl(&main_repo, None, &["search", "--query", "foo", "bar"]);
    assert_eq!(code, 2, "search --query foo bar must return usage exit code 2");

    // 7. New secret patterns blocked via CLI (JWT, Slack, npm, GitLab, *_TOKEN=)
    let slack_tok = ["xoxb", "-1234567890-abcdef123456"].concat();
    let npm_tok = ["npm_", "1234567890abcdefghij123456"].concat();
    let gitlab_tok = ["glpat-", "1234567890abcdefghij"].concat();
    for secret_body in [
        "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
        slack_tok.as_str(),
        npm_tok.as_str(),
        gitlab_tok.as_str(),
        "GITHUB_TOKEN=super_secret_token_9999",
    ] {
        let (code, _, err) = run_yl(
            &main_repo,
            None,
            &["artifact", "create", "--title", "Leak", "--body", secret_body],
        );
        assert_ne!(code, 0, "secret must be blocked: {secret_body}");
        assert!(err.to_ascii_lowercase().contains("secret"), "stderr: {err}");
    }

    // 8. git-sync --commit ignores leaked GIT_COMMON_DIR and empty GIT_AUTHOR_NAME in subprocess!
    let out = Command::new(bin_path())
        .current_dir(&main_repo)
        .env_remove("YYLO_LEDGER_DIR")
        .env_remove("YYLO_LEDGER_GIT_AUTO")
        .env("GIT_COMMON_DIR", decoy_repo.join(".git"))
        .env("GIT_AUTHOR_NAME", "")
        .env("GIT_COMMITTER_EMAIL", "   ")
        .args(["-f", "json", "git-sync", "--commit", "-m", "hook safe"])
        .output()
        .expect("spawn git-sync");
    assert!(
        out.status.success(),
        "git-sync with leaked GIT_COMMON_DIR & empty GIT_AUTHOR_NAME failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let decoy_ref = Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", "refs/yylo/ledger"])
        .current_dir(&decoy_repo)
        .output()
        .unwrap();
    assert!(
        !decoy_ref.status.success(),
        "leaked GIT_COMMON_DIR must NOT write refs/yylo/ledger into decoy repo"
    );
    let main_ref = Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", "refs/yylo/ledger"])
        .current_dir(&main_repo)
        .output()
        .unwrap();
    assert!(
        main_ref.status.success(),
        "refs/yylo/ledger must be written into main repo"
    );

    let _ = fs::remove_dir_all(&work);
}

#[test]
fn adversarial_v102_round2_regressions_end_to_end() {
    let work = temp_dir("v102-round2");
    let repo = work.join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .status()
        .unwrap()
        .success());

    // 1. Unborn HEAD + empty store git-sync --status and --commit succeed cleanly.
    let (code, st_out, err) = run_yl(&repo, None, &["-f", "json", "git-sync", "--status"]);
    assert_eq!(code, 0, "stderr: {err}");
    let st_json = assert_single_json_object(&st_out, "unborn git-sync --status");
    assert_eq!(st_json.get("in_git_repo").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(st_json.get("ledger_files").and_then(|v| v.as_u64()), Some(0));

    let (code, cm_out, err) = run_yl(&repo, None, &["-f", "json", "git-sync", "--commit", "-m", "empty"]);
    assert_eq!(code, 0, "stderr: {err}");
    let cm_json = assert_single_json_object(&cm_out, "unborn git-sync --commit");
    assert_eq!(cm_json.get("committed").and_then(|v| v.as_bool()), Some(true));

    // 2. git-sync remote option / helper injection returns exit code 2 (usage error).
    for bad_remote in ["--upload-pack=evil", "ext::sh -c evil", "origin evil"] {
        let (code, _, _) = run_yl(&repo, None, &["git-sync", "--fetch", bad_remote]);
        assert_eq!(code, 2, "git-sync --fetch {bad_remote:?} must fail with exit 2");
        let (code, _, _) = run_yl(&repo, None, &["git-sync", "--push", bad_remote]);
        assert_eq!(code, 2, "git-sync --push {bad_remote:?} must fail with exit 2");
    }

    // 3. Create record, reject exact AND case-colliding duplicate ID with RECORD_EXISTS.
    let (code, created_out, err) = run_yl(
        &repo,
        None,
        &[
            "-f", "json", "create",
            "--id", "task_Case01",
            "--title", "Über v3 Engine",
            "--status", "todo",
            "--tags", "io,p0",
            "--body", "Handles v3 io and café pipelines",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");
    let created = assert_single_json_object(&created_out, "create task_Case01");
    let sha = created.get("content_sha256").unwrap().as_str().unwrap().to_string();

    let (code, _, err) = run_yl(&repo, None, &["create", "--id", "task_Case01", "--title", "Dup"]);
    assert_ne!(code, 0);
    assert!(err.contains("RECORD_EXISTS"), "stderr: {err}");

    let (code, _, err) = run_yl(&repo, None, &["create", "--id", "task_case01", "--title", "CaseDup"]);
    assert_ne!(code, 0);
    assert!(err.contains("RECORD_EXISTS"), "stderr: {err}");

    // 4. Mixed Unicode + short-token search ("über v3" and "ÜB") finds the record!
    for q in ["über v3", "ÜB", "v3 io"] {
        let (code, out, err) = run_yl(&repo, None, &["-f", "json", "search", q]);
        assert_eq!(code, 0, "search {q:?} stderr: {err}");
        let j = assert_single_json_object(&out, "unicode mixed search");
        assert_eq!(j.get("count").and_then(|v| v.as_u64()), Some(1), "query={q:?} out={out}");
    }

    // 5. Same-length blob corruption detected by `patch`, `diff`, `search --projection full`, `doctor`!
    let obj_path = repo.join(".git").join("yylo-ledger").join("objects").join("sha256").join(&sha[..2]).join(&sha);
    let orig_bytes = fs::read(&obj_path).unwrap();
    let corrupt_bytes = vec![b'X'; orig_bytes.len()];
    fs::write(&obj_path, &corrupt_bytes).unwrap();

    let (code, _, err) = run_yl(&repo, None, &["patch", "task_Case01", "--old", "v3", "--new", "v4"]);
    assert_ne!(code, 0);
    assert!(err.contains("sha256 mismatch"), "stderr: {err}");

    let (code, _, err) = run_yl(&repo, None, &["-f", "json", "search", "Engine", "--projection", "full"]);
    assert_ne!(code, 0);
    assert!(err.contains("sha256 mismatch"), "stderr: {err}");

    let (code, doc_out, _) = run_yl(&repo, None, &["-f", "json", "doctor"]);
    assert_eq!(code, 1, "doctor must exit 1 on corrupted blob: {doc_out}");

    // Restore blob and verify archive lifecycle guard + explicit unarchive!
    fs::write(&obj_path, &orig_bytes).unwrap();
    let (code, _, err) = run_yl(&repo, None, &["archive", "task_Case01"]);
    assert_eq!(code, 0, "stderr: {err}");

    let (code, _, err) = run_yl(&repo, None, &["patch", "task_Case01", "--old", "v3", "--new", "v4"]);
    assert_ne!(code, 0);
    assert!(err.contains("RECORD_ARCHIVED"), "stderr: {err}");

    let (code, _, err) = run_yl(&repo, None, &["mark", "task_Case01", "todo"]);
    assert_eq!(code, 0, "unarchive via mark failed: {err}");

    // 6. URL credentials blocked by secret scanner via CLI!
    let (code, _, err) = run_yl(
        &repo,
        None,
        &["artifact", "create", "--title", "URL Leak", "--body", "db=https://user:pass@host.internal/db"],
    );
    assert_ne!(code, 0);
    assert!(err.to_ascii_lowercase().contains("secret"), "stderr: {err}");

    // 7. Doctor passes cleanly at the end!
    let (code, _, err) = run_yl(&repo, None, &["doctor"]);
    assert_eq!(code, 0, "stderr: {err}");

    let _ = fs::remove_dir_all(&work);
}

#[test]
fn git_auto_snapshot_is_default_on_and_opt_out_works_e2e() {
    let work = temp_dir("git-auto-default");
    let repo = work.join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .status()
        .unwrap()
        .success());

    // Default (YYLO_LEDGER_GIT_AUTO unset): git-sync --status reports auto_enabled=true
    let (code, status_out, err) = run_yl(&repo, None, &["git-sync", "--status", "--json"]);
    assert_eq!(code, 0, "stderr: {err}");
    let st = assert_single_json_object(&status_out, "git-sync --status default");
    assert_eq!(st.get("auto_enabled").and_then(|v| v.as_bool()), Some(true));

    // Mutating command automatically populates refs/yylo/ledger in the background
    let (code, _, err) = run_yl(
        &repo,
        None,
        &[
            "create",
            "--id",
            "task_auto01",
            "--title",
            "Auto snapshot task",
            "--status",
            "todo",
        ],
    );
    assert_eq!(code, 0, "stderr: {err}");

    let mut landed = false;
    for _ in 0..60 {
        let check = Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", "refs/yylo/ledger"])
            .current_dir(&repo)
            .output()
            .unwrap();
        if check.status.success() {
            landed = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        landed,
        "expected default-ON background auto-snapshot to populate refs/yylo/ledger"
    );

    // Explicit opt-out via YYLO_LEDGER_GIT_AUTO=0 reports auto_enabled=false
    let out_off = Command::new(bin_path())
        .current_dir(&repo)
        .env_remove("YYLO_LEDGER_DIR")
        .env("YYLO_LEDGER_GIT_AUTO", "0")
        .args(["git-sync", "--status", "--json"])
        .output()
        .expect("spawn yylo-ledger");
    assert!(out_off.status.success());
    let st_off = assert_single_json_object(
        &String::from_utf8_lossy(&out_off.stdout),
        "git-sync --status opt-out",
    );
    assert_eq!(
        st_off.get("auto_enabled").and_then(|v| v.as_bool()),
        Some(false)
    );

    let _ = fs::remove_dir_all(&work);
}
