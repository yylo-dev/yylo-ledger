"""
YYLO Ledger

A Git-native, shell-friendly task manager. The Python package remains named
``kanban`` for backward compatibility.

Main features:
- One safe Markdown/YAML current-state file per task
- Configurable status workflows
- Feature tag system
- Disposable SQLite query cache and typed custom-field search
- LLM-optimized CLI interface
- Atomic file operations

Author: JUNO AI INC.
License: MIT
"""

from .identity import migrate_environment
migrate_environment()

__version__ = "0.4.0"
__author__ = "JUNO AI INC."

# Keep the public Python API without importing YAML, SQLite, the search
# engine and every command just to answer the launcher's version handshake.
_EXPORTS = {
    "Task": "models",
    "Record": "records",
    "RecordError": "records",
    "Relation": "records",
    "RevisionProvenance": "records",
    "exact_replace": "records",
    "task_record_projection": "records",
    "ArtifactPolicy": "artifacts",
    "ArtifactStore": "artifacts",
    "validate_retention": "artifacts",
    "ContentObjectStore": "content_objects",
    "IndexedRecord": "record_search",
    "RecordSearchIndex": "record_search",
    "RecordSearchPage": "record_search",
    "RecordSearchPolicy": "record_search",
    "RecordSearchQuery": "record_search",
    "DocumentStore": "documents",
    "create_document": "documents",
    "exact_update_document": "documents",
    "extract_record_links": "documents",
    "validate_document": "documents",
    "validate_record_links": "documents",
    "emit_wiki_frontmatter": "frontmatter",
    "import_wiki_frontmatter": "frontmatter",
    "parse_wiki_frontmatter": "frontmatter",
    "ProfileRegistry": "profiles",
    "RecordProfile": "profiles",
    "WIKI_PROFILE": "profiles",
    "WORKFLOW_PROFILE": "profiles",
    "WORKFLOW_SCHEMA_V1": "profiles",
    "default_profile_registry": "profiles",
    "emit_workflow_yaml": "workflow_yaml",
    "normalize_workflow_yaml": "workflow_yaml",
    "parse_workflow_yaml": "workflow_yaml",
    "Config": "config",
    "TaskValidator": "validators",
    "ValidationError": "validators",
    "TaskStorage": "storage",
    "TaskSearch": "search",
    "DependencyGraph": "graph",
    "cli_main": "cli",
}

__all__ = list(_EXPORTS)


def __getattr__(name):
    from importlib import import_module
    if name not in _EXPORTS:
        raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
    module = import_module("." + _EXPORTS[name], __name__)
    value = getattr(module, "main" if name == "cli_main" else name)
    globals()[name] = value
    return value


def console_main():
    import sys
    if sys.argv[1:] == ["--version"]:
        print(f"yylo-ledger {__version__}")
        return 0
    from .cli import main
    return main()
