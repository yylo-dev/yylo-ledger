# YYLO Ledger (`yylo-ledger 1.0.5`)

**Sub-millisecond, zero-crate native Rust + SQLite FTS5 system of record for AI agents and developers.**

- **Tasks, Docs & Immutable Artifacts:** Content-addressed SHA-256 blobs + append-only revisioned JSONL history (`create`, `get <id>@<rev>`, `edit --rev`, `patch`, `history`, `diff`, `rollback --to N`).
- **Instant Full-Text Search:** Incremental SQLite FTS5 trigram index (`list`, `search`, `ready`, `deps`).
- **Deterministic Safety:** Built-in secret-scan guard rejects leaked credentials before storage; strict 8-key provenance schema.
- **Automatic Git Persistence:** Every mutating command automatically snapshots canonical files to orphan Git ref `refs/yylo/ledger` in the background (working tree & code branches stay 100% clean; opt out via `YYLO_LEDGER_GIT_AUTO=0`).
- **Zero-Impact Legacy Import:** `yylo-ledger import-legacy --from .juno_task --dry-run|--apply` migrates legacy v2 `.juno_task/` stores read-only.

> **Legacy Python v0.4.x (`pip install yylo-ledger`) is deprecated** and preserved on branch `legacy-python-v0.4` (tag `v0.4.2`).

## Build & Test
```bash
RUSTFLAGS="-D warnings" cargo test --all-targets
RUSTFLAGS="-D warnings" cargo build --release
./target/release/yylo-ledger --version
```
