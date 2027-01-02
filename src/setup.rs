//! `papers setup`: configure Git merge rules for the reference registry and
//! search log (`.gitattributes` + the `papers-registry` custom merge driver).

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::Config;
use crate::derivative;

pub const DRIVER_NAME: &str = "papers-registry";
pub const DRIVER_DESC: &str = "papers rf.reference/1 by-key registry merge";
pub const DRIVER_CMD: &str = "papers registry merge %O %A %B";

/// Result of updating `.gitattributes` text in memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitattributesUpdate {
    pub content: String,
    pub changed: bool,
}

/// Ensures `rules` (`(pattern, merge_attr)` pairs, e.g. `("research/references.jsonl",
/// "merge=papers-registry")`) are present in `.gitattributes`, preserving all
/// unrelated lines and attributes.
pub fn apply_gitattributes(existing: &str, rules: &[(&str, &str)]) -> GitattributesUpdate {
    let mut lines: Vec<String> = existing
        .lines()
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
        .collect();
    let mut changed = false;

    for &(pattern, attr) in rules {
        let canonical = pattern.trim_start_matches('/');
        let mut found = false;
        for line in &mut lines {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let mut tokens = trimmed.split_whitespace();
            let Some(first) = tokens.next() else {
                continue;
            };
            if first.trim_start_matches('/') != canonical {
                continue;
            }
            found = true;
            let rest: Vec<&str> = tokens.collect();
            if rest.contains(&attr) {
                break;
            }
            let mut updated_tokens = Vec::with_capacity(rest.len() + 2);
            updated_tokens.push(first);
            let mut replaced_merge = false;
            for tok in rest {
                if tok.starts_with("merge=") || tok == "merge" || tok == "-merge" {
                    if !replaced_merge {
                        updated_tokens.push(attr);
                        replaced_merge = true;
                    }
                } else {
                    updated_tokens.push(tok);
                }
            }
            if !replaced_merge {
                updated_tokens.push(attr);
            }
            *line = updated_tokens.join(" ");
            changed = true;
            break;
        }
        if !found {
            lines.push(format!("{pattern} {attr}"));
            changed = true;
        }
    }

    let mut content = lines.join("\n");
    if !content.is_empty() {
        content.push('\n');
    }
    if content != existing {
        changed = true;
    }
    GitattributesUpdate { content, changed }
}

/// Formats a repo-relative path for `.gitattributes`, anchoring root-level
/// single-segment names with a leading `/` so they do not match fixtures in
/// subdirectories.
fn gitattributes_pattern(rel: &Path) -> Result<String, String> {
    let mut parts = Vec::new();
    for c in rel.components() {
        let s = c.as_os_str().to_str().ok_or_else(|| {
            format!(
                "non-UTF-8 path cannot be written to .gitattributes: {}",
                rel.display()
            )
        })?;
        parts.push(s);
    }
    if parts.is_empty() {
        return Err("empty path cannot be written to .gitattributes".to_owned());
    }
    let joined = parts.join("/");
    if joined.chars().any(char::is_whitespace) {
        return Err(format!(
            "{joined:?}: paths with whitespace cannot be matched in .gitattributes"
        ));
    }
    if parts.len() == 1 {
        Ok(format!("/{joined}"))
    } else {
        Ok(joined)
    }
}

/// Resolves `path` (which may not exist yet) relative to canonical `git_root`.
fn repo_relative(path: &Path, project_root: &Path, git_root: &Path) -> Result<PathBuf, String> {
    let canon_git =
        std::fs::canonicalize(git_root).map_err(|e| format!("{}: {e}", git_root.display()))?;
    if let Ok(rel_in_project) = path.strip_prefix(project_root) {
        let canon_project = std::fs::canonicalize(project_root)
            .map_err(|e| format!("{}: {e}", project_root.display()))?;
        if let Ok(project_rel) = canon_project.strip_prefix(&canon_git) {
            return Ok(project_rel.join(rel_in_project));
        }
    }
    // Fall back to canonicalizing the deepest existing ancestor of `path`.
    let mut suffix = Vec::new();
    let mut cur = path;
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            break;
        };
        suffix.push(name.to_owned());
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent;
    }
    let mut resolved =
        std::fs::canonicalize(cur).map_err(|e| format!("{}: {e}", path.display()))?;
    for part in suffix.into_iter().rev() {
        resolved.push(part);
    }
    resolved
        .strip_prefix(&canon_git)
        .map(Path::to_owned)
        .map_err(|_| {
            format!(
                "{} is outside the Git repository {}",
                path.display(),
                git_root.display()
            )
        })
}

fn git_root(dir: &Path) -> Result<PathBuf, String> {
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(dir)
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("{} is not inside a Git repository", dir.display())
        } else {
            stderr
        });
    }
    let root = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if root.is_empty() {
        return Err(format!("{} is not inside a Git repository", dir.display()));
    }
    Ok(PathBuf::from(root))
}

fn git_config_get(dir: Option<&Path>, scope: &str, key: &str) -> Result<Option<String>, String> {
    let mut cmd = Command::new("git");
    cmd.args(["config", scope, "--get", key]);
    if let Some(dir) = dir {
        cmd.current_dir(dir);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    match out.status.code() {
        Some(0) => Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())),
        Some(1) => Ok(None),
        _ => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            Err(format!("git config {scope} --get {key}: {stderr}"))
        }
    }
}

fn git_config_set(dir: Option<&Path>, scope: &str, key: &str, value: &str) -> Result<(), String> {
    let mut cmd = Command::new("git");
    cmd.args(["config", scope, key, value]);
    if let Some(dir) = dir {
        cmd.current_dir(dir);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("failed to run git: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(format!("git config {scope} {key}: {stderr}"));
    }
    Ok(())
}

fn configure_driver(dir: Option<&Path>, scope: &str, dry_run: bool) -> Result<bool, String> {
    let name_key = format!("merge.{DRIVER_NAME}.name");
    let driver_key = format!("merge.{DRIVER_NAME}.driver");
    let current_name = git_config_get(dir, scope, &name_key)?;
    let current_driver = git_config_get(dir, scope, &driver_key)?;
    let needs_name = current_name.as_deref() != Some(DRIVER_DESC);
    let needs_driver = current_driver.as_deref() != Some(DRIVER_CMD);
    if !dry_run {
        if needs_name {
            git_config_set(dir, scope, &name_key, DRIVER_DESC)?;
        }
        if needs_driver {
            git_config_set(dir, scope, &driver_key, DRIVER_CMD)?;
        }
    }
    Ok(needs_name || needs_driver)
}

/// Registers the `papers-registry` merge driver in the user's global Git config.
pub fn run_global(dry_run: bool) -> Result<bool, String> {
    let changed = configure_driver(None, "--global", dry_run)?;
    let action = match (dry_run, changed) {
        (true, true) => "would configure",
        (true, false) => "already configured",
        (false, true) => "configured",
        (false, false) => "unchanged",
    };
    println!("git config --global merge.{DRIVER_NAME}: {action} ({DRIVER_CMD})");
    Ok(true)
}

/// Configures `.gitattributes` and the local Git merge driver for the project.
pub fn run_repo(config: &Config, dry_run: bool) -> Result<bool, String> {
    let root = git_root(&config.root)?;
    let reg_rel = repo_relative(&config.registry, &config.root, &root)?;
    let log_rel = repo_relative(&config.search_log, &config.root, &root)?;
    let reg_pattern = gitattributes_pattern(&reg_rel)?;
    let log_pattern = gitattributes_pattern(&log_rel)?;

    let gitattributes_path = root.join(".gitattributes");
    let existing = match std::fs::read_to_string(&gitattributes_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", gitattributes_path.display())),
    };
    let reg_attr = format!("merge={DRIVER_NAME}");
    let rules = [
        (reg_pattern.as_str(), reg_attr.as_str()),
        (log_pattern.as_str(), "merge=union"),
    ];
    let update = apply_gitattributes(&existing, &rules);
    if update.changed && !dry_run {
        derivative::write(&gitattributes_path, update.content.as_bytes())?;
    }

    let driver_changed = configure_driver(Some(&root), "--local", dry_run)?;

    let attr_action = match (dry_run, update.changed) {
        (true, true) => "would update",
        (true, false) => "already configured",
        (false, true) => "updated",
        (false, false) => "unchanged",
    };
    let driver_action = match (dry_run, driver_changed) {
        (true, true) => "would configure",
        (true, false) => "already configured",
        (false, true) => "configured",
        (false, false) => "unchanged",
    };
    println!(".gitattributes: {attr_action}");
    println!("  {reg_pattern} {reg_attr}");
    println!("  {log_pattern} merge=union");
    println!("git config --local merge.{DRIVER_NAME}: {driver_action} ({DRIVER_CMD})");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_gitattributes_adds_rules_and_is_idempotent() {
        let rules = [
            ("research/references.jsonl", "merge=papers-registry"),
            (".research/papers/search.jsonl", "merge=union"),
        ];
        let first = apply_gitattributes("", &rules);
        assert!(first.changed);
        assert_eq!(
            first.content,
            "research/references.jsonl merge=papers-registry\n\
             .research/papers/search.jsonl merge=union\n"
        );
        let second = apply_gitattributes(&first.content, &rules);
        assert!(!second.changed);
        assert_eq!(second.content, first.content);
    }

    #[test]
    fn apply_gitattributes_preserves_other_lines_and_updates_existing_entries() {
        let existing = "\
# project attributes
*.pdf binary
references.jsonl text merge=union
.research/papers/search.jsonl text
";
        let rules = [
            ("/references.jsonl", "merge=papers-registry"),
            (".research/papers/search.jsonl", "merge=union"),
        ];
        let updated = apply_gitattributes(existing, &rules);
        assert!(updated.changed);
        assert_eq!(
            updated.content,
            "\
# project attributes
*.pdf binary
references.jsonl text merge=papers-registry
.research/papers/search.jsonl text merge=union
"
        );
        // Running again recognizes unprefixed `references.jsonl` as matching `/references.jsonl`.
        let again = apply_gitattributes(&updated.content, &rules);
        assert!(!again.changed);
    }

    #[test]
    fn anchors_root_level_patterns_only() {
        assert_eq!(
            gitattributes_pattern(Path::new("references.jsonl")).unwrap(),
            "/references.jsonl"
        );
        assert_eq!(
            gitattributes_pattern(Path::new("research/references.jsonl")).unwrap(),
            "research/references.jsonl"
        );
        assert_eq!(
            gitattributes_pattern(Path::new(".research/papers/search.jsonl")).unwrap(),
            ".research/papers/search.jsonl"
        );
        assert!(gitattributes_pattern(Path::new("my refs/references.jsonl")).is_err());
    }

    fn tmp_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                name.ends_with(".tmp").then_some(name)
            })
            .collect()
    }

    #[test]
    fn run_repo_writes_gitattributes_atomically_and_preserves_existing_on_error() {
        let dir = std::env::temp_dir().join(format!("papers-setup-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let init = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status()
            .expect("run git init");
        assert!(init.success());
        std::fs::write(
            dir.join("research.toml"),
            "[papers]\nregistry = \"references.jsonl\"\nsearch_log = \"search.jsonl\"\n",
        )
        .unwrap();
        let config = Config::load(None, &dir).unwrap();
        let gitattributes = dir.join(".gitattributes");

        // Atomic create and overwrite with zero .tmp leftovers.
        let initial = "*.pdf binary\n";
        std::fs::write(&gitattributes, initial).unwrap();
        assert_eq!(run_repo(&config, false), Ok(true));
        let expected = "\
*.pdf binary
/references.jsonl merge=papers-registry
/search.jsonl merge=union
";
        assert_eq!(std::fs::read_to_string(&gitattributes).unwrap(), expected);
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));

        // Overwrite an existing rule atomically with zero .tmp leftovers.
        let stale = "*.pdf binary\nreferences.jsonl merge=union\n";
        std::fs::write(&gitattributes, stale).unwrap();
        assert_eq!(run_repo(&config, false), Ok(true));
        assert_eq!(
            std::fs::read_to_string(&gitattributes).unwrap(),
            "*.pdf binary\nreferences.jsonl merge=papers-registry\n/search.jsonl merge=union\n"
        );
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));

        // Staging error in a read-only repo root preserves existing .gitattributes
        // and leaves zero .tmp files.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            std::fs::write(&gitattributes, initial).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let ro_enforced = std::fs::write(dir.join(".probe"), b"").is_err();
            let outcome = if ro_enforced {
                Some(run_repo(&config, false))
            } else {
                let _ = std::fs::remove_file(dir.join(".probe"));
                None
            };
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            if let Some(res) = outcome {
                let err = res.unwrap_err();
                assert!(err.contains(".gitattributes"), "{err}");
                assert_eq!(std::fs::read_to_string(&gitattributes).unwrap(), initial);
                assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));
            }
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
