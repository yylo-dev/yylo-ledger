#!/usr/bin/env python3
"""Head-to-head benchmark: YYLO Ledger v1 (Rust) vs Python yylo-ledger 0.4.2 & yy ledger,
plus 10,000-record corpus, real .juno_task import, and YYLO CLI v0.3 end-to-end integration."""
import json
import os
import shutil
import subprocess
import tempfile
import time

V1_BIN_DIR = "/Users/mahdiyar/.local/state/yylo/task-worktrees/ledger-v1/yylo-ledger-rs/bin"
V3_CLI_BIN_DIR = "/Users/mahdiyar/.local/state/yylo/task-worktrees/v0.3/yylo-cli/bin"
YL = os.path.join(V1_BIN_DIR, "yylo-ledger")
CTRL_DIR = "/Users/mahdiyar/Code/CA_JUNOAI/playground/juno-mono-002-controller-2.1"
CTRL_JUNO = os.path.join(CTRL_DIR, ".juno_task")


def bench(label, cmd, n=7, env=None, cwd=None):
    times = []
    rc = 0
    for _ in range(n):
        t0 = time.perf_counter()
        r = subprocess.run(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env, cwd=cwd)
        times.append((time.perf_counter() - t0) * 1000.0)
        rc = r.returncode
    times.sort()
    p50 = times[len(times) // 2]
    print(f"{label:48s} min={times[0]:7.2f}ms  med={p50:7.2f}ms  max={times[-1]:7.2f}ms  rc={rc}")
    return p50, rc


def main():
    print("=== 1. REAL .juno_task (~2,544 records) HEAD-TO-HEAD ===")
    with tempfile.TemporaryDirectory(prefix="yylo-ledger-bench-") as tmp:
        real_store = os.path.join(tmp, "real_v1")
        t0 = time.perf_counter()
        imp = subprocess.run(
            [YL, "--dir", real_store, "-f", "json", "import-legacy", "--from", CTRL_JUNO, "--apply"],
            capture_output=True, text=True, check=True,
        )
        imp_ms = (time.perf_counter() - t0) * 1000.0
        print(f"Imported live .juno_task (read-only) in {imp_ms:.1f} ms: {imp.stdout.strip()}")

        # Pick a known artifact ID from the imported store
        py_ver, _ = bench("Python yylo-ledger 0.4.2 --version", ["yylo-ledger", "--version"], 5, cwd=CTRL_DIR)
        v1_ver, _ = bench("Rust   yylo-ledger v1    --version", [YL, "--version"], 10)
        print(f"  -> startup speedup vs Python: {py_ver / max(v1_ver, 0.01):.1f}x")

        py_get, _ = bench("Python yylo-ledger 0.4.2 get artifact_3cJmbn", ["yylo-ledger", "get", "artifact_3cJmbn"], 5, cwd=CTRL_DIR)
        yy_get, _ = bench("v0.2   yy ledger         get artifact_3cJmbn", ["yy", "ledger", "get", "artifact_3cJmbn"], 3, cwd=CTRL_DIR)
        v1_get, _ = bench("Rust   yylo-ledger v1    get artifact_3cJmbn", [YL, "--dir", real_store, "get", "artifact_3cJmbn"], 10)
        print(f"  -> get speedup: {py_get / max(v1_get, 0.01):.1f}x vs Python, {yy_get / max(v1_get, 0.01):.1f}x vs yy v0.2")

        py_srch, _ = bench("Python yylo-ledger 0.4.2 record search (20)", ["yylo-ledger", "record", "search", "--projection", "summary", "--limit", "20"], 5, cwd=CTRL_DIR)
        v1_srch, _ = bench("Rust   yylo-ledger v1    search 'v0.3' (20)", [YL, "--dir", real_store, "search", "v0.3", "--limit", "20"], 10)
        v1_list, _ = bench("Rust   yylo-ledger v1    list --limit 20", [YL, "--dir", real_store, "list", "--limit", "20"], 10)
        print(f"  -> search speedup vs Python: {py_srch / max(v1_srch, 0.01):.1f}x")

        print("\n=== 2. 10,000-RECORD SYNTHETIC CORPUS BENCHMARK ===")
        big_store = os.path.join(tmp, "tenk_v1")
        os.makedirs(os.path.join(big_store, "records"), exist_ok=True)
        os.makedirs(os.path.join(big_store, "objects", "sha256"), exist_ok=True)
        # Seed 10,000 canonical records + WAL directly, then let v1 index them once
        wal_path = os.path.join(big_store, "wal.jsonl")
        import hashlib
        with open(wal_path, "w") as wal:
            for i in range(10_000):
                rid = f"task_{i:06d}"
                kind = "artifact" if i % 5 == 0 else "task"
                if kind == "artifact":
                    rid = f"artifact_{i:06d}"
                body = f"Synthetic record {i} about distributed latency optimization needle_{i % 97}\n".encode()
                sha = hashlib.sha256(body).hexdigest()
                obj_dir = os.path.join(big_store, "objects", "sha256", sha[:2])
                os.makedirs(obj_dir, exist_ok=True)
                obj_p = os.path.join(obj_dir, sha)
                if not os.path.exists(obj_p):
                    with open(obj_p, "wb") as of:
                        of.write(body)
                rec = {
                    "id": rid,
                    "kind": kind,
                    "profile": "report" if kind == "artifact" else "task",
                    "title": f"Record {i} latency benchmark target_{i % 97}",
                    "slug": f"{rid}-record-{i}",
                    "status": "done" if i % 3 == 0 else "todo",
                    "tags": ["bench10k", f"mod{i % 10}"],
                    "blocked_by": [],
                    "relations": [],
                    "revision": 1,
                    "content_sha256": sha,
                    "content_size": len(body),
                    "media_type": "text/markdown",
                    "created_at": "2026-12-25T23:00:00.000Z",
                    "updated_at": "2026-12-25T23:00:00.000Z",
                    "git_head": None,
                    "git_ref": None,
                    "provenance": {},
                    "message": "seed",
                    "commit_hash": None,
                    "agent_response": None,
                }
                line = json.dumps(rec, separators=(",", ":")) + "\n"
                rdir = os.path.join(big_store, "records", rid[:2].lower())
                os.makedirs(rdir, exist_ok=True)
                with open(os.path.join(rdir, f"{rid}.jsonl"), "w") as rf:
                    rf.write(line)
                wal.write(line)

        t0 = time.perf_counter()
        subprocess.run([YL, "--dir", big_store, "list", "--limit", "1"], stdout=subprocess.DEVNULL, check=True)
        print(f"Initial 10,000-record cold WAL->FTS5 index build: {(time.perf_counter()-t0)*1000:.1f} ms")

        bench("10k corpus: get artifact_005000", [YL, "--dir", big_store, "get", "artifact_005000"], 10)
        bench("10k corpus: FTS5 search 'target_42' (limit 20)", [YL, "--dir", big_store, "search", "target_42", "--limit", "20"], 10)
        bench("10k corpus: list --tag mod7 --limit 20", [YL, "--dir", big_store, "list", "--tag", "mod7", "--limit", "20"], 10)
        bench("10k corpus: create new task (incremental WAL+FTS5)", [YL, "--dir", big_store, "create", "--title", "Fresh task", "Quick add test"], 10)
        bench("10k corpus: edit artifact_005000 (new revision)", [YL, "--dir", big_store, "edit", "artifact_005000", "--body", "Updated body rev N\n", "-m", "bench edit"], 10)
        bench("10k corpus: history artifact_005000", [YL, "--dir", big_store, "history", "artifact_005000"], 10)

        print("\n=== 3. END-TO-END YYLO CLI v0.3 + YYLO LEDGER v1 INTEGRATION ===")
        if os.path.exists(os.path.join(V3_CLI_BIN_DIR, "yy")):
            env = os.environ.copy()
            env["PATH"] = f"{V3_CLI_BIN_DIR}:{V1_BIN_DIR}:{env.get('PATH', '')}"
            env["YYLO_LEDGER_DIR"] = real_store
            bench("v0.3 yy ledger get artifact_3cJmbn", ["yy", "ledger", "get", "artifact_3cJmbn"], 10, env=env)
            bench("v0.3 yy ledger search 'v0.3' --limit 20", ["yy", "ledger", "search", "v0.3", "--limit", "20"], 10, env=env)
            bench("v0.3 yy kanban list --limit 20", ["yy", "kanban", "list", "--limit", "20"], 10, env=env)
            bench("v0.3 yy wiki list --limit 10", ["yy", "wiki", "list", "--limit", "10"], 10, env=env)
            # Verify actual JSON output through v0.3 yy
            out = subprocess.check_output(["yy", "ledger", "-f", "json", "get", "artifact_3cJmbn"], env=env, text=True)
            obj = json.loads(out)
            print(f"Verified v0.3 `yy ledger get`: id={obj['id']} rev={obj['revision']} sha256={obj['content_sha256'][:12]}...")
        else:
            print("v0.3 yy binary not found; skipped v0.3 CLI integration.")


if __name__ == "__main__":
    main()
