# YYLO Ledger

**A Git-native, vendor-neutral source of truth for tasks, wikis, workflows, and artifacts.**

YYLO Ledger stores your project's current state as reviewable Markdown files alongside append-only, hash-chained history. Use it standalone or with [YYLO CLI](https://github.com/yylo-dev/yylo) and any coding agent — without locking your tasks, specs, or decisions into a single vendor or database.

- **Package:** [`yylo-ledger`](https://pypi.org/project/yylo-ledger/) (`yylo-ledger 0.4.0`)
- **CLI:** `yylo-ledger` (or `yy ledger` via YYLO CLI)
- **Python import:** `yylo_ledger`
- **Source:** [yylo-dev/yylo-ledger](https://github.com/yylo-dev/yylo-ledger)

## Quick start

**Prerequisites:** Python 3.8+.

```bash
python3 -m venv .venv
. .venv/bin/activate
python -m pip install 'yylo-ledger==0.4.0'
yylo-ledger --version
```

Create and inspect your first task:

```bash
mkdir ledger-demo && cd ledger-demo
yylo-ledger create --title "First task" --body "Verify the Ledger quick start" --tags onboarding
yylo-ledger list --limit 5 --format table
yylo-ledger doctor
```

A successful run prints `yylo-ledger 0.4.0`, creates a `task_`-prefixed ID, displays it in the table, and exits cleanly from `doctor`.

## Capabilities

| Need | Commands | Notes |
| --- | --- | --- |
| **Tasks** | `create`, `list`, `search`, `get`, `update`, `mark`, `archive`, `tags` | Archive is a status transition; tasks are never destructively deleted. |
| **Dependencies** | `deps`, `ready`, `order` | Cycles and invalid terminal transitions fail before writes. |
| **Native Records** | `record`, `task`, `wiki`, `workflow`, `artifact` | Typed profiles with revision-safe updates and immutable IDs (`task_`, `doc_`, `artifact_`). |
| **Universal retrieval** | `get ID`, `show ID` | Fetch any task, wiki, workflow, or artifact by ID without guessing its kind. |
| **History & integrity** | `history ID`, `doctor`, `cache rebuild` | Markdown + append-only ledgers are canonical; SQLite cache is disposable. |
| **Cold archives** | `archive-pack plan\|create\|doctor`, `archive-search` | Explicit, immutable cold packs; default queries stay hot-only. |
| **Local read-only host** | `host` | Loopback read-only HTTP projections (`/record/ID`, `/wiki/ID`, `/artifact/ID`). |
| **Cross-project routing** | `project add\|list\|remove`, `--project ALIAS` | Opt-in allowlist in `.juno_task/config.json`. |

Run `yylo-ledger --help` or `yylo-ledger COMMAND --help` for the exact options of your installed version.

## Task workflow

```bash
# Create, inspect, and track progress
yylo-ledger create --body "Implement OAuth callback validation" --status todo --tags backend security
yylo-ledger list --status todo in_progress --format table
yylo-ledger mark in_progress --id TASK_ID --response "Started implementation"

# Manage dependencies and execution order
yylo-ledger deps add --id DEPENDENT_ID --blocked-by BLOCKER_ID
yylo-ledger ready --sort asc
yylo-ledger order --scores

# Complete with commit reference
yylo-ledger mark done --id TASK_ID --response "Implemented and tested" --commit COMMIT_SHA
```

For rich Markdown or shell-sensitive text, use `--body-file` or `--response-file -` (stdin).

Choose output formats for humans or scripts:

```bash
yylo-ledger search --status todo --format table
yylo-ledger search --status todo --format json --raw
yylo-ledger search --status todo --format ndjson
```

## Native Records (wikis, workflows, artifacts)

```bash
yylo-ledger wiki create --title Guide --file guide.md
yylo-ledger workflow create --title Build --file workflow.yaml
yylo-ledger artifact create --title Report --profile report --mode local --media-type text/markdown --file report.md

# Universal retrieval by ID or bounded search
yylo-ledger get RECORD_ID -f json
yylo-ledger get artifact_Ab1Cd2 --content --max-content-bytes 1048576 > report.md
yylo-ledger record search --profile wiki --projection summary --limit 20 --format json
```

Ledger stores and validates workflow definitions; execution belongs to your workflow runner or agent harness.

## Agent skills

Ledger does not bundle skill content. Install the canonical YYLO skills from [yylo-dev/yylo-skills](https://github.com/yylo-dev/yylo-skills):

```bash
yylo-ledger skills install
yylo-ledger skills update
yylo-ledger skills status
```

## Shell completion

```bash
# Bash
source <(yylo-ledger completion bash)

# Zsh
source <(yylo-ledger completion zsh)

# Fish
mkdir -p ~/.config/fish/completions
yylo-ledger completion fish > ~/.config/fish/completions/yylo-ledger.fish
```

## Development

```bash
git clone https://github.com/yylo-dev/yylo-ledger.git
cd yylo-ledger
python3 scripts/hydrate_tests.py
python3 scripts/hydrate_tests.py --check
.venv/bin/python -m pytest -q
```

## Links

- **PyPI:** [yylo-ledger](https://pypi.org/project/yylo-ledger/)
- **Source & issues:** [yylo-dev/yylo-ledger](https://github.com/yylo-dev/yylo-ledger)
- **Storage contract:** [`docs/git-native-storage.md`](docs/git-native-storage.md)
- **YYLO CLI:** [yylo-dev/yylo](https://github.com/yylo-dev/yylo)
- **YYLO Benchmark:** [yylo-dev/yylo-benchmark](https://github.com/yylo-dev/yylo-benchmark)
- **License:** MIT — see [LICENSE](LICENSE)
