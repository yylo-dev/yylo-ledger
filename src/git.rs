//! Pure-syscall Git provenance reader (zero `git` subprocesses).

use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::types::GitProvenance;

const MAX_SYMREF_DEPTH: usize = 8;

/// Lexically normalize `.` and `..` path components without resolving symlinks.
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    None | Some(Component::RootDir) | Some(Component::Prefix(_)) | Some(Component::ParentDir)
                ) {
                    out.pop();
                } else if out.as_os_str().is_empty()
                    || matches!(out.components().next_back(), Some(Component::ParentDir))
                {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn read_text_lossy(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn is_valid_git_sha(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_safe_ref_relpath(refname: &str) -> bool {
    if refname.is_empty() || refname.starts_with('/') || refname.starts_with('\\') {
        return false;
    }
    let p = Path::new(refname);
    for comp in p.components() {
        match comp {
            Component::Normal(_) => {}
            _ => return false,
        }
    }
    true
}

fn parse_gitdir_file(dot_git_file: &Path, worktree_root: &Path) -> Option<PathBuf> {
    let text = read_text_lossy(dot_git_file)?;
    let first_line = text.lines().next()?.trim();
    let raw = first_line.strip_prefix("gitdir:")?.trim();
    if raw.is_empty() {
        return None;
    }
    let candidate = Path::new(raw);
    let resolved = if candidate.is_absolute() {
        normalize_path(candidate)
    } else {
        normalize_path(&worktree_root.join(candidate))
    };
    if resolved.is_dir() {
        Some(resolved)
    } else {
        None
    }
}

fn resolve_common_dir(git_dir: &Path) -> PathBuf {
    let commondir_file = git_dir.join("commondir");
    if let Some(text) = read_text_lossy(&commondir_file) {
        let raw = text.lines().next().unwrap_or("").trim();
        if !raw.is_empty() {
            let p = Path::new(raw);
            return if p.is_absolute() {
                normalize_path(p)
            } else {
                normalize_path(&git_dir.join(p))
            };
        }
    }
    git_dir.to_path_buf()
}

fn lookup_packed_ref(packed_refs_path: &Path, refname: &str) -> Option<String> {
    let text = read_text_lossy(packed_refs_path)?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('^') {
            continue;
        }
        if let Some((sha, name)) = trimmed.split_once(|c: char| c.is_ascii_whitespace()) {
            if name.trim() == refname && is_valid_git_sha(sha) {
                return Some(sha.to_ascii_lowercase());
            }
        }
    }
    None
}

fn resolve_ref_sha(git_dir: &Path, common_dir: &Path, refname: &str, depth: usize) -> Option<String> {
    if depth >= MAX_SYMREF_DEPTH || !is_safe_ref_relpath(refname) {
        return None;
    }

    // 1. Loose ref under <git_dir>/<refname>
    let loose_git = git_dir.join(refname);
    if let Some(sha) = read_loose_ref(&loose_git, git_dir, common_dir, depth) {
        return Some(sha);
    }

    // 2. Loose ref under <common_dir>/<refname> (when linked worktree)
    if common_dir != git_dir {
        let loose_common = common_dir.join(refname);
        if let Some(sha) = read_loose_ref(&loose_common, git_dir, common_dir, depth) {
            return Some(sha);
        }
    }

    // 3. Packed refs under <common_dir>/packed-refs (and <git_dir>/packed-refs if distinct)
    if let Some(sha) = lookup_packed_ref(&common_dir.join("packed-refs"), refname) {
        return Some(sha);
    }
    if common_dir != git_dir {
        if let Some(sha) = lookup_packed_ref(&git_dir.join("packed-refs"), refname) {
            return Some(sha);
        }
    }

    None
}

fn read_loose_ref(
    ref_path: &Path,
    git_dir: &Path,
    common_dir: &Path,
    depth: usize,
) -> Option<String> {
    let text = read_text_lossy(ref_path)?;
    let trimmed = text.lines().next()?.trim();
    if let Some(target) = trimmed.strip_prefix("ref:") {
        let target_ref = target.trim();
        return resolve_ref_sha(git_dir, common_dir, target_ref, depth + 1);
    }
    if is_valid_git_sha(trimmed) {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

fn resolve_head(git_dir: &Path, common_dir: &Path) -> (Option<String>, Option<String>) {
    let head_text = match read_text_lossy(&git_dir.join("HEAD")) {
        Some(t) => t,
        None => return (None, None),
    };
    let trimmed = match head_text.lines().next() {
        Some(l) => l.trim(),
        None => return (None, None),
    };
    if let Some(rest) = trimmed.strip_prefix("ref:") {
        let refname = rest.trim();
        if refname.is_empty() {
            return (None, None);
        }
        let sha = resolve_ref_sha(git_dir, common_dir, refname, 0);
        (sha, Some(refname.to_string()))
    } else if is_valid_git_sha(trimmed) {
        (Some(trimmed.to_ascii_lowercase()), None)
    } else {
        (None, None)
    }
}

/// Walk upward from `cwd` to locate `.git` (directory or worktree `gitdir:` file), resolve
/// `commondir`, and read `HEAD` + commit SHA purely via filesystem syscalls.
pub fn read_git_provenance(cwd: &Path) -> GitProvenance {
    let start = if cwd.is_absolute() {
        normalize_path(cwd)
    } else if let Ok(cur) = std::env::current_dir() {
        normalize_path(&cur.join(cwd))
    } else {
        normalize_path(cwd)
    };

    for ancestor in start.ancestors() {
        let dot_git = ancestor.join(".git");
        let git_dir = if dot_git.is_dir() {
            dot_git
        } else if dot_git.is_file() {
            match parse_gitdir_file(&dot_git, ancestor) {
                Some(dir) => dir,
                None => continue,
            }
        } else {
            continue;
        };

        let common_dir = resolve_common_dir(&git_dir);
        let (head_sha, head_ref) = resolve_head(&git_dir, &common_dir);
        return GitProvenance {
            repo_root: Some(ancestor.to_path_buf()),
            git_dir: Some(git_dir),
            common_dir: Some(common_dir),
            head_sha,
            head_ref,
        };
    }

    GitProvenance {
        repo_root: None,
        git_dir: None,
        common_dir: None,
        head_sha: None,
        head_ref: None,
    }
}

fn resolve_ledger_dir_with_env(
    cwd: &Path,
    explicit: Option<&Path>,
    env_override: Option<&OsStr>,
) -> PathBuf {
    if let Some(path) = explicit {
        if !path.as_os_str().is_empty() {
            return path.to_path_buf();
        }
    }
    if let Some(val) = env_override {
        if !val.to_string_lossy().trim().is_empty() {
            return PathBuf::from(val);
        }
    }
    let prov = read_git_provenance(cwd);
    if let Some(common_dir) = prov.common_dir {
        return common_dir.join("yylo-ledger");
    }
    cwd.join(".yylo").join("ledger")
}

/// Resolve the active YYLO Ledger storage directory.
///
/// Precedence:
/// 1. `explicit` (if `Some` and non-empty)
/// 2. `YYLO_LEDGER_DIR` environment variable (if set and non-empty)
/// 3. `<common_dir>/yylo-ledger` (if inside a Git repository or linked worktree)
/// 4. `<cwd>/.yylo/ledger` (non-Git fallback)
pub fn resolve_ledger_dir(cwd: &Path, explicit: Option<&Path>) -> PathBuf {
    let env_val = std::env::var_os("YYLO_LEDGER_DIR");
    resolve_ledger_dir_with_env(cwd, explicit, env_val.as_deref())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    pub(crate) static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let pid = std::process::id();
            let path = std::env::temp_dir().join(format!("yylo_git_test_{label}_{pid}_{nanos}"));
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn normal_git_repo_and_nested_subdir() {
        let tmp = TempDir::new("normal");
        let repo = tmp.path().join("repo");
        let git_dir = repo.join(".git");
        let sub = repo.join("a/b/c");
        fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
        fs::create_dir_all(&sub).unwrap();

        let sha = "0123456789abcdef0123456789abcdef01234567";
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(git_dir.join("refs/heads/main"), format!("{sha}\n")).unwrap();

        let prov = read_git_provenance(&sub);
        assert_eq!(prov.repo_root.as_deref(), Some(repo.as_path()));
        assert_eq!(prov.git_dir.as_deref(), Some(git_dir.as_path()));
        assert_eq!(prov.common_dir.as_deref(), Some(git_dir.as_path()));
        assert_eq!(prov.head_ref.as_deref(), Some("refs/heads/main"));
        assert_eq!(prov.head_sha.as_deref(), Some(sha));

        let ledger = resolve_ledger_dir_with_env(&sub, None, None);
        assert_eq!(ledger, git_dir.join("yylo-ledger"));
    }

    #[test]
    fn linked_worktree_gitdir_and_commondir() {
        let tmp = TempDir::new("worktree");
        let main_git = tmp.path().join("main-repo/.git");
        let wt_git = main_git.join("worktrees/feat-1");
        let wt_root = tmp.path().join("worktrees/feat-1");
        let wt_sub = wt_root.join("src");

        fs::create_dir_all(main_git.join("refs/heads")).unwrap();
        fs::create_dir_all(&wt_git).unwrap();
        fs::create_dir_all(&wt_sub).unwrap();

        let sha = "abcdef0123456789abcdef0123456789abcdef01";
        fs::write(main_git.join("refs/heads/feature"), format!("{sha}\n")).unwrap();
        fs::write(wt_git.join("HEAD"), "ref: refs/heads/feature\n").unwrap();
        fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        fs::write(
            wt_root.join(".git"),
            format!("gitdir: {}\n", wt_git.display()),
        )
        .unwrap();

        let prov = read_git_provenance(&wt_sub);
        assert_eq!(prov.repo_root.as_deref(), Some(wt_root.as_path()));
        assert_eq!(prov.git_dir.as_deref(), Some(wt_git.as_path()));
        assert_eq!(prov.common_dir.as_deref(), Some(main_git.as_path()));
        assert_eq!(prov.head_ref.as_deref(), Some("refs/heads/feature"));
        assert_eq!(prov.head_sha.as_deref(), Some(sha));

        // Ledger directory must resolve to shared <common_dir>/yylo-ledger.
        let ledger = resolve_ledger_dir_with_env(&wt_sub, None, None);
        assert_eq!(ledger, main_git.join("yylo-ledger"));
    }

    #[test]
    fn packed_refs_resolution() {
        let tmp = TempDir::new("packed");
        let repo = tmp.path().join("repo");
        let git_dir = repo.join(".git");
        fs::create_dir_all(&git_dir).unwrap();

        let sha = "fedcba9876543210fedcba9876543210fedcba98";
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/release/v1\n").unwrap();
        fs::write(
            git_dir.join("packed-refs"),
            format!(
                "# pack-refs with: peeled fully-peeled sorted\n\
                 1111111111111111111111111111111111111111 refs/tags/v0.1\n\
                 ^2222222222222222222222222222222222222222\n\
                 {sha} refs/heads/release/v1\n"
            ),
        )
        .unwrap();

        let prov = read_git_provenance(&repo);
        assert_eq!(prov.head_ref.as_deref(), Some("refs/heads/release/v1"));
        assert_eq!(prov.head_sha.as_deref(), Some(sha));
    }

    #[test]
    fn detached_head_resolution() {
        let tmp = TempDir::new("detached");
        let repo = tmp.path().join("repo");
        let git_dir = repo.join(".git");
        fs::create_dir_all(&git_dir).unwrap();

        let sha_upper = "AABBCCDDEEFF00112233445566778899AABBCCDD";
        fs::write(git_dir.join("HEAD"), format!("{sha_upper}\n")).unwrap();

        let prov = read_git_provenance(&repo);
        assert_eq!(prov.head_ref, None);
        assert_eq!(
            prov.head_sha.as_deref(),
            Some("aabbccddeeff00112233445566778899aabbccdd")
        );
    }

    #[test]
    fn non_git_directory_fallback() {
        let tmp = TempDir::new("nongit");
        let dir = tmp.path().join("plain/workspace");
        fs::create_dir_all(&dir).unwrap();

        let prov = read_git_provenance(&dir);
        assert_eq!(prov.repo_root, None);
        assert_eq!(prov.git_dir, None);
        assert_eq!(prov.common_dir, None);
        assert_eq!(prov.head_sha, None);
        assert_eq!(prov.head_ref, None);

        let ledger = resolve_ledger_dir_with_env(&dir, None, None);
        assert_eq!(ledger, dir.join(".yylo").join("ledger"));
    }

    #[test]
    fn yylo_ledger_dir_env_and_explicit_precedence() {
        let _guard = ENV_LOCK.lock().unwrap();
        let tmp = TempDir::new("precedence");
        let repo = tmp.path().join("repo");
        let git_dir = repo.join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();

        let prev = std::env::var_os("YYLO_LEDGER_DIR");

        let env_path = tmp.path().join("custom-env-ledger");
        std::env::set_var("YYLO_LEDGER_DIR", &env_path);
        assert_eq!(resolve_ledger_dir(&repo, None), env_path);

        // Explicit argument wins over YYLO_LEDGER_DIR.
        let explicit_path = tmp.path().join("explicit-ledger");
        assert_eq!(
            resolve_ledger_dir(&repo, Some(&explicit_path)),
            explicit_path
        );

        // Empty YYLO_LEDGER_DIR falls through to <common_dir>/yylo-ledger.
        std::env::set_var("YYLO_LEDGER_DIR", "   ");
        assert_eq!(resolve_ledger_dir(&repo, None), git_dir.join("yylo-ledger"));

        match prev {
            Some(v) => std::env::set_var("YYLO_LEDGER_DIR", v),
            None => std::env::remove_var("YYLO_LEDGER_DIR"),
        }
    }

    #[test]
    fn stale_nonexistent_gitdir_file_falls_back_cleanly() {
        let tmp = TempDir::new("stale_gitdir");
        let broken = tmp.path().join("broken-wt");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join(".git"), "gitdir: /nonexistent/path/to/gitdir\n").unwrap();

        let prov = read_git_provenance(&broken);
        assert_eq!(prov.git_dir, None);
        assert_eq!(prov.common_dir, None);
        let ledger = resolve_ledger_dir_with_env(&broken, None, None);
        assert_eq!(ledger, broken.join(".yylo").join("ledger"));
    }
}
