//! Git worktree discovery and cross-worktree reading of registries and
//! catalogues.
//!
//! Parallel worktrees of a research archive can append entries to their own
//! uncommitted catalogues and registries before merging. `papers next`,
//! `papers seen`, and `papers registry check` use this module to inspect the
//! default branch and every other checkout listed by `git worktree list`.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::config::Config;
use crate::registry::{self, Reference};

/// Prefix of temporary replay worktrees created by `lab check --at`, which
/// hold historical commits and should not be treated as active sibling work.
const REPLAY_WORKTREE_PREFIX: &str = "lab-replay-";

/// Where a directory sits relative to git worktrees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    /// Main checkout, outside git, or git is not installed.
    NotLinked,
    /// Linked worktree of a bare repository (no main checkout).
    Bare,
    /// Linked worktree; `main` is the same project directory in the main checkout.
    Linked { main: PathBuf },
}

/// Another checkout of the same git repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherWorktree {
    /// Directory corresponding to the current project root inside this worktree.
    pub dir: PathBuf,
    /// Branch name (without `refs/heads/`), or `detached@<short>` / `detached`.
    pub branch: String,
}

/// A parsed registry loaded from another worktree.
#[derive(Debug, Clone)]
pub struct OtherRegistry {
    pub branch: String,
    pub path: PathBuf,
    pub records: Vec<Reference>,
}

/// Result of reading registries across all other worktrees.
#[derive(Debug, Default)]
pub struct OtherRegistries {
    pub registries: Vec<OtherRegistry>,
    /// Human-readable notices for worktrees whose registry was missing or unreadable.
    pub notices: Vec<String>,
}

struct WorktreeBlock<'a> {
    worktree: &'a str,
    head: Option<&'a str>,
    branch: Option<&'a str>,
    detached: bool,
    bare: bool,
    prunable: bool,
}

impl WorktreeBlock<'_> {
    fn branch_label(&self) -> String {
        if let Some(branch) = self.branch {
            return branch
                .strip_prefix("refs/heads/")
                .unwrap_or(branch)
                .to_owned();
        }
        if self.detached {
            if let Some(head) = self.head
                && !head.is_empty()
                && !head.bytes().all(|b| b == b'0')
            {
                return format!("detached@{}", &head[..head.len().min(7)]);
            }
            return "detached".to_owned();
        }
        "HEAD".to_owned()
    }
}

/// Parses `git worktree list --porcelain` into structured blocks.
fn parse_porcelain(text: &str) -> Vec<WorktreeBlock<'_>> {
    let mut blocks = Vec::new();
    let mut cur: Option<WorktreeBlock<'_>> = None;
    for raw_line in text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            if let Some(block) = cur.take() {
                blocks.push(block);
            }
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(block) = cur.take() {
                blocks.push(block);
            }
            cur = Some(WorktreeBlock {
                worktree: path,
                head: None,
                branch: None,
                detached: false,
                bare: false,
                prunable: false,
            });
            continue;
        }
        let Some(block) = cur.as_mut() else {
            continue;
        };
        if let Some(head) = line.strip_prefix("HEAD ") {
            block.head = Some(head);
        } else if let Some(branch) = line.strip_prefix("branch ") {
            block.branch = Some(branch);
        } else if line == "detached" {
            block.detached = true;
        } else if line == "bare" {
            block.bare = true;
        } else if line == "prunable" || line.starts_with("prunable ") {
            block.prunable = true;
        }
    }
    if let Some(block) = cur {
        blocks.push(block);
    }
    blocks
}

/// Runs git in `dir` with a stable locale. Returns `Ok(None)` when git is not
/// installed or `dir` is not inside a git repository.
fn git(dir: &Path, args: &[&str]) -> Result<Option<String>, String> {
    let out = match Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("LC_ALL", "C")
        .output()
    {
        Ok(out) => out,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("git: {e}")),
    };
    let err = String::from_utf8_lossy(&out.stderr);
    if out.status.success() {
        Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()))
    } else if err.contains("not a git repository") {
        Ok(None)
    } else {
        Err(format!("git {}: {}", args.join(" "), err.trim()))
    }
}

/// Runs git in `dir`; returns `Ok(None)` when git exits non-zero (such as a
/// missing ref or blob) or is not installed.
fn git_maybe(dir: &Path, args: &[&str]) -> Result<Option<Vec<u8>>, String> {
    match Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("LC_ALL", "C")
        .stderr(Stdio::null())
        .output()
    {
        Ok(out) if out.status.success() => Ok(Some(out.stdout)),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("git: {e}")),
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Where `dir` sits relative to git worktrees.
pub fn locate(dir: &Path) -> Result<Location, String> {
    let Some(dirs) = git(
        dir,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-dir",
            "--git-common-dir",
            "--show-prefix",
        ],
    )?
    else {
        return Ok(Location::NotLinked);
    };
    let mut lines = dirs.lines();
    let (Some(git_dir), Some(common)) = (lines.next(), lines.next()) else {
        return Err(format!("git rev-parse printed too little: {dirs:?}"));
    };
    if same_path(Path::new(git_dir), Path::new(common)) {
        return Ok(Location::NotLinked);
    }
    let prefix = lines.next().unwrap_or("");
    let list = git(dir, &["worktree", "list", "--porcelain"])?.unwrap_or_default();
    let blocks = parse_porcelain(&list);
    match blocks.first() {
        Some(main) if !main.bare => Ok(Location::Linked {
            main: Path::new(main.worktree).join(prefix),
        }),
        _ => Ok(Location::Bare),
    }
}

/// Every other checkout of the repository containing `dir` (the main checkout
/// and other linked worktrees), excluding bare, prunable, and replay worktrees.
/// Empty outside a git repository or when git is not installed.
pub fn others(dir: &Path) -> Result<Vec<OtherWorktree>, String> {
    let Some(here) = git(dir, &["rev-parse", "--show-toplevel", "--show-prefix"])? else {
        return Ok(Vec::new());
    };
    let mut lines = here.lines();
    let (Some(top), prefix) = (lines.next(), lines.next().unwrap_or("")) else {
        return Ok(Vec::new());
    };
    let top_path = Path::new(top);
    let list = git(dir, &["worktree", "list", "--porcelain"])?.unwrap_or_default();
    Ok(parse_porcelain(&list)
        .into_iter()
        .filter(|b| !b.bare && !b.prunable)
        .filter(|b| {
            let p = Path::new(b.worktree);
            !same_path(p, top_path)
                && !p
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with(REPLAY_WORKTREE_PREFIX))
        })
        .map(|b| OtherWorktree {
            dir: Path::new(b.worktree).join(prefix),
            branch: b.branch_label(),
        })
        .collect())
}

/// The default branch of the repository containing `dir`: `origin/HEAD`, else
/// the first of `main`, `master`, `origin/main`, `origin/master` that exists.
/// `None` outside git or when none exists.
pub fn default_branch(dir: &Path) -> Result<Option<String>, String> {
    if let Some(bytes) = git_maybe(
        dir,
        &["symbolic-ref", "-q", "--short", "refs/remotes/origin/HEAD"],
    )? {
        let b = String::from_utf8_lossy(&bytes).trim().to_owned();
        if !b.is_empty() {
            return Ok(Some(b));
        }
    }
    for (name, full) in [
        ("main", "refs/heads/main"),
        ("master", "refs/heads/master"),
        ("origin/main", "refs/remotes/origin/main"),
        ("origin/master", "refs/remotes/origin/master"),
    ] {
        if git_maybe(dir, &["rev-parse", "--verify", "-q", full])?.is_some() {
            return Ok(Some(name.to_owned()));
        }
    }
    Ok(None)
}

/// Default-branch refs to inspect for committed entries: [`default_branch`]
/// plus its local or `origin/` counterpart when both exist and point to
/// different commits, deduplicated by commit SHA.
pub fn default_branch_commits(dir: &Path) -> Result<Vec<(String, String)>, String> {
    let Some(primary) = default_branch(dir)? else {
        return Ok(Vec::new());
    };
    let mut candidates = vec![primary.clone()];
    if let Some(local) = primary.strip_prefix("origin/") {
        candidates.push(local.to_owned());
    } else {
        candidates.push(format!("origin/{primary}"));
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for name in candidates {
        let rev = format!("{name}^{{commit}}");
        let Some(bytes) = git_maybe(dir, &["rev-parse", "--verify", "-q", &rev])? else {
            continue;
        };
        let sha = String::from_utf8_lossy(&bytes).trim().to_owned();
        if !sha.is_empty() && seen.insert(sha.clone()) {
            out.push((name, sha));
        }
    }
    Ok(out)
}

/// Git repo-relative `/`-separated path for `path` under `root`, or `None`
/// outside a git repo or when `path` lies outside the repo.
pub fn git_rel_path(root: &Path, path: &Path) -> Result<Option<String>, String> {
    let Some(here) = git(root, &["rev-parse", "--show-toplevel", "--show-prefix"])? else {
        return Ok(None);
    };
    let mut lines = here.lines();
    let (Some(top), prefix) = (lines.next(), lines.next().unwrap_or("")) else {
        return Ok(None);
    };
    let rel_buf = if let Ok(rel) = path.strip_prefix(root) {
        if prefix.is_empty() {
            rel.to_path_buf()
        } else {
            Path::new(prefix).join(rel)
        }
    } else if let (Ok(canon_path), Ok(canon_top)) =
        (path.canonicalize(), Path::new(top).canonicalize())
        && let Ok(rel) = canon_path.strip_prefix(&canon_top)
    {
        rel.to_path_buf()
    } else {
        return Ok(None);
    };
    let mut parts = Vec::new();
    for c in rel_buf.components() {
        let Some(s) = c.as_os_str().to_str() else {
            return Ok(None);
        };
        if s == "." {
            continue;
        }
        parts.push(s);
    }
    if parts.is_empty() {
        Ok(None)
    } else {
        Ok(Some(parts.join("/")))
    }
}

/// Reads the UTF-8 contents of blob `rev:git_rel` in `dir`. Returns `Ok(None)`
/// when the ref or path does not exist (or is not a blob), and `Err` when the
/// blob is not valid UTF-8.
pub fn read_blob_at(dir: &Path, rev: &str, git_rel: &str) -> Result<Option<String>, String> {
    let spec = format!("{rev}:{git_rel}");
    let Some(kind) = git_maybe(dir, &["cat-file", "-t", &spec])? else {
        return Ok(None);
    };
    if String::from_utf8_lossy(&kind).trim() != "blob" {
        return Ok(None);
    }
    let Some(bytes) = git_maybe(dir, &["cat-file", "blob", &spec])? else {
        return Ok(None);
    };
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|e| format!("{spec}: invalid UTF-8: {e}"))
}

/// Loads the registry file from every other worktree of `config.root`.
/// Worktrees whose registry file is missing or unreadable (or fails to parse)
/// are skipped with a notice rather than failing.
pub fn other_registries(config: &Config) -> Result<OtherRegistries, String> {
    let Ok(rel_registry) = config.registry.strip_prefix(&config.root) else {
        return Ok(OtherRegistries::default());
    };
    let mut out = OtherRegistries::default();
    for wt in others(&config.root)? {
        let reg_path = wt.dir.join(rel_registry);
        match load_other_registry(&wt, &reg_path) {
            Ok(records) => out.registries.push(OtherRegistry {
                branch: wt.branch,
                path: reg_path,
                records,
            }),
            Err(notice) => out.notices.push(notice),
        }
    }
    Ok(out)
}

/// Loads a single other worktree's registry, returning a human-readable skip
/// notice on missing, unreadable, or unparseable files.
pub fn load_other_registry(wt: &OtherWorktree, reg_path: &Path) -> Result<Vec<Reference>, String> {
    let text = match std::fs::read_to_string(reg_path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(format!(
                "skipping worktree {} ({}): registry {} not found",
                wt.branch,
                wt.dir.display(),
                reg_path.display()
            ));
        }
        Err(e) => {
            return Err(format!(
                "skipping worktree {} ({}): cannot read {}: {e}",
                wt.branch,
                wt.dir.display(),
                reg_path.display()
            ));
        }
    };
    registry::parse(&text, &reg_path.display().to_string()).map_err(|e| {
        format!(
            "skipping worktree {} ({}): cannot parse registry: {e}",
            wt.branch,
            wt.dir.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_porcelain_branches_detached_bare_and_prunable() {
        let text = "\
worktree /repo/main
HEAD 1111111111111111111111111111111111111111
branch refs/heads/main

worktree /repo/wt-a
HEAD 2222222222222222222222222222222222222222
branch refs/heads/task/rf-597

worktree /repo/wt-det
HEAD 3333333333333333333333333333333333333333
detached

worktree /repo/wt-gone
HEAD 4444444444444444444444444444444444444444
branch refs/heads/old
prunable gitdir file points to non-existent location
";
        let blocks = parse_porcelain(text);
        assert_eq!(blocks.len(), 4);
        assert_eq!(blocks[0].branch_label(), "main");
        assert_eq!(blocks[1].branch_label(), "task/rf-597");
        assert_eq!(blocks[2].branch_label(), "detached@3333333");
        assert!(blocks[3].prunable);
    }
}
