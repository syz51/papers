//! `papers next`: reserve and print the next free numeric catalogue reference
//! number across this checkout, the default branch, and every other checkout in
//! `git worktree list`.
//!
//! Two linked worktrees that append new references concurrently would otherwise
//! pick the same number, because neither sees the other's uncommitted edits.
//! Reserved numbers are recorded in the main checkout's ignored state directory
//! (`<state_dir>/papers/reserved-keys.json`) under an exclusive file lock, so
//! concurrent callers get distinct consecutive numbers even before anything is
//! written to the catalogue or registry.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::catalogue;
use crate::config::Config;
use crate::file_lock::FileLock;
use crate::registry::{self, Reference};
use crate::worktree::{self, Location};

const SCHEMA: &str = "rf.papers-reserved/1";
const RESERVED_FILE: &str = "reserved-keys.json";

#[derive(Debug, Default, Serialize, Deserialize)]
struct Reserved {
    schema: String,
    /// Largest reserved number per project-relative registry path.
    #[serde(default)]
    registries: BTreeMap<String, u64>,
}

/// Result of [`next_numbers`].
#[derive(Debug)]
pub struct NextResult {
    /// Consecutive free numbers to print (length == `count`).
    pub numbers: Vec<u64>,
    /// Human-readable notices for skipped worktrees or unparseable refs.
    pub notices: Vec<String>,
}

fn max_numeric_key(records: &[Reference]) -> u64 {
    records
        .iter()
        .filter_map(|r| r.key.parse::<u64>().ok())
        .max()
        .unwrap_or(0)
}

fn max_catalogue_key(text: &str, source: &str) -> u64 {
    let parsed = catalogue::parse(text, source);
    max_numeric_key(&parsed.records)
}

fn read_optional_string(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Path to the shared reservation file: in the main checkout's state directory
/// when in a linked worktree and `config.state` is inside `config.root`, else
/// in `config.state`.
fn reservation_path(config: &Config, notices: &mut Vec<String>) -> Result<PathBuf, String> {
    let local = config.state.join(RESERVED_FILE);
    let Ok(rel_state) = config.state.strip_prefix(&config.root) else {
        return Ok(local);
    };
    match worktree::locate(&config.root)? {
        Location::NotLinked => Ok(local),
        Location::Linked { main } => Ok(main.join(rel_state).join(RESERVED_FILE)),
        Location::Bare => {
            notices.push(
                "linked worktree of a bare repository has no main checkout; \
                 reserving in this worktree only"
                    .to_owned(),
            );
            Ok(local)
        }
    }
}

fn acquire_lock(path: &Path) -> Result<FileLock, String> {
    let lock_path = {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(".lock");
        path.with_file_name(name)
    };
    if let Some(dir) = lock_path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;
    FileLock::lock(file).map_err(|e| format!("{}: {e}", lock_path.display()))
}

fn load_reserved(path: &Path) -> Result<Reserved, String> {
    let Some(text) = read_optional_string(path)? else {
        return Ok(Reserved {
            schema: SCHEMA.to_owned(),
            registries: BTreeMap::new(),
        });
    };
    // A corrupt or foreign-version reservation file is ignored cleanly; the
    // scanned keys across checkouts still bound the next number from below.
    Ok(serde_json::from_str::<Reserved>(&text)
        .ok()
        .filter(|r| r.schema == SCHEMA)
        .unwrap_or_else(|| Reserved {
            schema: SCHEMA.to_owned(),
            registries: BTreeMap::new(),
        }))
}

fn save_reserved(path: &Path, reserved: &Reserved) -> Result<(), String> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let body = format!(
        "{}\n",
        serde_json::to_string_pretty(reserved).expect("reserved state serializes")
    );
    crate::derivative::write_synced(path, body.as_bytes())
}

/// Largest numeric key across this checkout, the default branch, and every
/// other checkout in `git worktree list`.
fn scan_max(config: &Config, notices: &mut Vec<String>) -> Result<u64, String> {
    let mut max = 0u64;

    // 1. Current checkout: registry and catalogue.
    if let Some(records) = registry::load(&config.registry)? {
        max = max.max(max_numeric_key(&records));
    }
    if let Some(cat_path) = &config.catalogue
        && let Some(text) = read_optional_string(cat_path)?
    {
        max = max.max(max_catalogue_key(&text, &config.display(cat_path)));
    }

    // 2. Default branch (and its origin/local counterpart when distinct).
    let commits = worktree::default_branch_commits(&config.root)?;
    if !commits.is_empty() {
        let reg_git = worktree::git_rel_path(&config.root, &config.registry)?;
        let cat_git = match &config.catalogue {
            Some(p) => worktree::git_rel_path(&config.root, p)?,
            None => None,
        };
        for (branch_name, sha) in &commits {
            if let Some(rel) = reg_git.as_deref() {
                match worktree::read_blob_at(&config.root, sha, rel) {
                    Ok(Some(text)) => match registry::parse(&text, &format!("{branch_name}:{rel}"))
                    {
                        Ok(records) => max = max.max(max_numeric_key(&records)),
                        Err(e) => notices.push(format!(
                            "skipping registry on {branch_name}: cannot parse {rel}: {e}"
                        )),
                    },
                    Ok(None) => {}
                    Err(e) => notices.push(format!("skipping registry on {branch_name}: {e}")),
                }
            }
            if let Some(rel) = cat_git.as_deref() {
                match worktree::read_blob_at(&config.root, sha, rel) {
                    Ok(Some(text)) => {
                        max = max.max(max_catalogue_key(&text, &format!("{branch_name}:{rel}")));
                    }
                    Ok(None) => {}
                    Err(e) => notices.push(format!("skipping catalogue on {branch_name}: {e}")),
                }
            }
        }
    }

    // 3. Every other checkout in `git worktree list`.
    let rel_reg = config.registry.strip_prefix(&config.root).ok();
    let rel_cat = config
        .catalogue
        .as_deref()
        .and_then(|p| p.strip_prefix(&config.root).ok());
    if rel_reg.is_some() || rel_cat.is_some() {
        for wt in worktree::others(&config.root)? {
            if let Some(rel) = rel_reg {
                let reg_path = wt.dir.join(rel);
                match worktree::load_other_registry(&wt, &reg_path) {
                    Ok(records) => max = max.max(max_numeric_key(&records)),
                    Err(notice) => notices.push(notice),
                }
            }
            if let Some(rel) = rel_cat {
                let cat_path = wt.dir.join(rel);
                match std::fs::read_to_string(&cat_path) {
                    Ok(text) => {
                        max = max.max(max_catalogue_key(&text, &cat_path.display().to_string()));
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => notices.push(format!(
                        "skipping catalogue in worktree {} ({}): cannot read {}: {e}",
                        wt.branch,
                        wt.dir.display(),
                        cat_path.display()
                    )),
                }
            }
        }
    }

    Ok(max)
}

/// Computes the next `count` free catalogue reference numbers, reserving them
/// in the main checkout's state directory unless `peek` is true.
pub fn next_numbers(config: &Config, count: u64, peek: bool) -> Result<NextResult, String> {
    if count == 0 {
        return Err("count must be at least 1".to_owned());
    }
    let mut notices = Vec::new();
    let res_path = reservation_path(config, &mut notices)?;
    let _lock = if peek {
        None
    } else {
        Some(acquire_lock(&res_path)?)
    };
    let scanned_max = scan_max(config, &mut notices)?;
    let mut reserved = load_reserved(&res_path)?;
    let key = config.display(&config.registry);
    let prev_reserved = reserved.registries.get(&key).copied().unwrap_or(0);
    let base = scanned_max.max(prev_reserved);
    let first = base
        .checked_add(1)
        .ok_or_else(|| "reference number overflow".to_owned())?;
    let last = base
        .checked_add(count)
        .ok_or_else(|| "reference number overflow".to_owned())?;
    if !peek {
        reserved.registries.insert(key, last);
        save_reserved(&res_path, &reserved)?;
    }
    let numbers = (first..=last).collect();
    Ok(NextResult { numbers, notices })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                (name.ends_with(".tmp") || name.contains(".tmp-")).then_some(name)
            })
            .collect()
    }

    fn sample_reserved(registry: &str, max_key: u64) -> Reserved {
        let mut registries = BTreeMap::new();
        registries.insert(registry.to_owned(), max_key);
        Reserved {
            schema: SCHEMA.to_owned(),
            registries,
        }
    }

    #[test]
    fn save_reserved_uses_unique_synced_staging_and_preserves_sentinels_and_target_on_error() {
        let dir = std::env::temp_dir().join(format!(
            "papers-next-save-reserved-atomic-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let nested_dir = dir.join("state/papers");
        let path = nested_dir.join(RESERVED_FILE);

        // Preserves parent create_dir_all, writes trailing-newline JSON, and leaves zero .tmp leftovers.
        let initial = sample_reserved("references.jsonl", 42);
        save_reserved(&path, &initial).unwrap();
        let initial_bytes = std::fs::read(&path).unwrap();
        assert!(initial_bytes.ends_with(b"\n"));
        let loaded = load_reserved(&path).unwrap();
        assert_eq!(loaded.schema, SCHEMA);
        assert_eq!(loaded.registries.get("references.jsonl"), Some(&42));
        assert!(
            tmp_files(&nested_dir).is_empty(),
            "{:?}",
            tmp_files(&nested_dir)
        );

        // Collision retry + sentinel preservation (both unique and legacy temp names) + atomic overwrite.
        let seq_sentinel = crate::derivative::temp_path_for_seq(&path, 0);
        let legacy_sentinel = path.with_extension(format!("json.tmp-{}", std::process::id()));
        std::fs::write(&seq_sentinel, b"seq-sentinel").unwrap();
        std::fs::write(&legacy_sentinel, b"legacy-sentinel").unwrap();
        #[cfg(unix)]
        let mut original_handle = std::fs::File::open(&path).unwrap();

        let updated = sample_reserved("references.jsonl", 99);
        let (res, end_seq) =
            crate::derivative::with_test_seq_start(0, || save_reserved(&path, &updated));
        res.unwrap();
        assert_eq!(
            end_seq, 2,
            "seq 0 must collide via create_new and retry at seq 1"
        );
        let loaded = load_reserved(&path).unwrap();
        assert_eq!(loaded.registries.get("references.jsonl"), Some(&99));
        assert_eq!(std::fs::read(&seq_sentinel).unwrap(), b"seq-sentinel");
        assert_eq!(std::fs::read(&legacy_sentinel).unwrap(), b"legacy-sentinel");
        #[cfg(unix)]
        {
            use std::io::Read;

            let mut from_old_inode = Vec::new();
            original_handle.read_to_end(&mut from_old_inode).unwrap();
            assert_eq!(
                from_old_inode, initial_bytes,
                "original inode must stay intact across atomic rename"
            );
        }
        std::fs::remove_file(&seq_sentinel).unwrap();
        std::fs::remove_file(&legacy_sentinel).unwrap();
        assert!(
            tmp_files(&nested_dir).is_empty(),
            "{:?}",
            tmp_files(&nested_dir)
        );

        // Rename error (target is a non-empty directory) preserves existing files and colliding sentinel.
        let taken = dir.join("taken.json");
        std::fs::create_dir_all(&taken).unwrap();
        std::fs::write(taken.join("keep"), b"keep-dir").unwrap();
        let taken_sentinel = crate::derivative::temp_path_for_seq(&taken, 0);
        std::fs::write(&taken_sentinel, b"taken-sentinel").unwrap();
        let (res, end_seq) =
            crate::derivative::with_test_seq_start(0, || save_reserved(&taken, &updated));
        let err = res.unwrap_err();
        assert!(err.contains("taken.json"), "{err}");
        assert_eq!(end_seq, 2);
        assert_eq!(std::fs::read(taken.join("keep")).unwrap(), b"keep-dir");
        assert_eq!(std::fs::read(&taken_sentinel).unwrap(), b"taken-sentinel");
        std::fs::remove_file(&taken_sentinel).unwrap();
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));

        // Staging error in a read-only directory preserves existing reserved-keys.json with zero .tmp files.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let ro_dir = dir.join("readonly");
            std::fs::create_dir_all(&ro_dir).unwrap();
            let ro_path = ro_dir.join(RESERVED_FILE);
            save_reserved(&ro_path, &initial).unwrap();
            let before = std::fs::read(&ro_path).unwrap();
            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let ro_enforced = std::fs::write(ro_dir.join(".probe"), b"").is_err();
            let outcome = if ro_enforced {
                Some(save_reserved(&ro_path, &updated))
            } else {
                let _ = std::fs::remove_file(ro_dir.join(".probe"));
                None
            };
            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            if let Some(res) = outcome {
                let err = res.unwrap_err();
                assert!(err.contains(RESERVED_FILE), "{err}");
                assert_eq!(std::fs::read(&ro_path).unwrap(), before);
                assert!(tmp_files(&ro_dir).is_empty(), "{:?}", tmp_files(&ro_dir));
            }
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
