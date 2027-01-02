//! Files made from a paper's text or PDF: the Docling text, the structure
//! sidecar and the paper card. Each records the sha256 of the input it was
//! made from; when the input now has another sha256, the derivative is stale.
//! A derivative is written to a temporary file and renamed into place only
//! after its record is written, so a reader never finds one without it.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::config::Config;
use crate::finding::{Finding, Severity};
use crate::registry::{Extraction, Reference};
use crate::{docling, http, structure};

/// The rule `registry check` reports a stale derivative under.
pub const STALE: &str = "derivative-stale";

/// Per-process monotonic counter ensuring sibling staging files never collide
/// within the same process (even across concurrent threads or overlapping calls).
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// Maximum attempts to find an unused sibling temporary filename if a stale
/// file from a prior process with a reused PID already occupies that name.
const MAX_TEMP_ATTEMPTS: usize = 1024;

/// A derivative staged at a per-process unique sibling temporary path
/// (`<file>.<pid>.<seq>.tmp`) awaiting [`commit`](Self::commit) or
/// [`discard`](Self::discard). Dropping an uncommitted handle removes the
/// temporary file.
#[derive(Debug)]
pub struct StagedFile {
    target: PathBuf,
    temp: PathBuf,
    active: bool,
}

impl StagedFile {
    /// Final destination path this staged file will be renamed to on commit.
    pub fn target(&self) -> &Path {
        &self.target
    }

    /// Unique sibling temporary path where staged bytes live until commit.
    pub fn temp_path(&self) -> &Path {
        &self.temp
    }

    /// Moves the staged temporary file to its target path; the temporary file
    /// is removed when the rename fails.
    pub fn commit(mut self) -> Result<(), String> {
        self.active = false;
        std::fs::rename(&self.temp, &self.target).map_err(|e| {
            let _ = std::fs::remove_file(&self.temp);
            format!("{}: {e}", self.target.display())
        })
    }

    /// Removes the staged temporary file without committing it.
    pub fn discard(mut self) {
        self.active = false;
        let _ = std::fs::remove_file(&self.temp);
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if self.active {
            let _ = std::fs::remove_file(&self.temp);
        }
    }
}

fn temp_path_with_seq(path: &Path, seq: u64) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{seq}.tmp", std::process::id()));
    path.with_file_name(name)
}

#[cfg(test)]
thread_local! {
    static TEST_SEQ_OVERRIDE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn next_temp_seq() -> u64 {
    #[cfg(test)]
    if let Some(seq) = TEST_SEQ_OVERRIDE.with(|cell| {
        let cur = cell.get()?;
        cell.set(Some(cur + 1));
        Some(cur)
    }) {
        return seq;
    }
    NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
}

fn next_temp_path(path: &Path) -> PathBuf {
    temp_path_with_seq(path, next_temp_seq())
}

#[cfg(test)]
pub(crate) fn temp_path_for_seq(path: &Path, seq: u64) -> PathBuf {
    temp_path_with_seq(path, seq)
}

#[cfg(test)]
pub(crate) fn with_test_seq_start<T>(start: u64, f: impl FnOnce() -> T) -> (T, u64) {
    struct Reset(Option<u64>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_SEQ_OVERRIDE.with(|cell| cell.set(self.0));
        }
    }
    let prev = TEST_SEQ_OVERRIDE.with(|cell| cell.replace(Some(start)));
    let _reset = Reset(prev);
    let out = f();
    let end = TEST_SEQ_OVERRIDE.with(|cell| cell.get().unwrap_or(start));
    (out, end)
}

/// Allocates a per-process unique sibling temporary path
/// (`<file>.<pid>.<seq>.tmp`) for an external writer (such as Docling) without
/// creating the file yet.
pub fn reserve(path: &Path) -> StagedFile {
    let mut temp = next_temp_path(path);
    for _ in 1..MAX_TEMP_ATTEMPTS {
        if !temp.exists() {
            break;
        }
        temp = next_temp_path(path);
    }
    StagedFile {
        target: path.to_path_buf(),
        temp,
        active: true,
    }
}

/// Writes `bytes` to a per-process unique sibling temporary file
/// (`<file>.<pid>.<seq>.tmp`) for `path`, cleaning up the temporary file if
/// writing fails.
pub fn stage(path: &Path, bytes: &[u8]) -> Result<StagedFile, String> {
    stage_with_seq(path, bytes, false, next_temp_seq)
}

fn stage_with_seq(
    path: &Path,
    bytes: &[u8],
    sync: bool,
    mut next_seq: impl FnMut() -> u64,
) -> Result<StagedFile, String> {
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let temp = temp_path_with_seq(path, next_seq());
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(mut file) => {
                let staged = StagedFile {
                    target: path.to_path_buf(),
                    temp,
                    active: true,
                };
                let write_res = file
                    .write_all(bytes)
                    .and_then(|()| if sync { file.sync_all() } else { Ok(()) });
                if let Err(e) = write_res {
                    let msg = format!("{}: {e}", staged.temp.display());
                    drop(file);
                    staged.discard();
                    return Err(msg);
                }
                drop(file);
                return Ok(staged);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("{}: {e}", temp.display())),
        }
    }
    Err(format!(
        "{}: could not allocate a unique temporary file after {MAX_TEMP_ATTEMPTS} attempts",
        path.display()
    ))
}

/// A derivative that holds its own record (a structure sidecar or a card):
/// written whole to a per-process unique sibling temporary file, then renamed.
pub fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    stage(path, bytes)?.commit()
}

/// Durable variant of [`write`]: writes `bytes` to a per-process unique
/// sibling temporary file created with `create_new(true)`, calls `sync_all()`
/// before closing the handle, and atomically renames it into place.
pub fn write_synced(path: &Path, bytes: &[u8]) -> Result<(), String> {
    stage_with_seq(path, bytes, true, next_temp_seq)?.commit()
}

fn sha256_of(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|b| http::sha256_hex(&b))
}

/// The input a derivative JSON file records, at `text.path` and
/// `text.sha256`.
pub fn recorded_input(path: &Path) -> Option<(String, String)> {
    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let text = json.get("text")?;
    let field = |name: &str| text.get(name)?.as_str().map(str::to_owned);
    Some((field("path")?, field("sha256")?))
}

/// A stale derivative; `evidence` is the file and field that record `was`.
fn stale(
    key: &str,
    derivative: &Path,
    input: &Path,
    was: &str,
    now: &str,
    fix: String,
    evidence: (String, &str),
) -> Finding {
    Finding::new(
        STALE,
        Severity::Warn,
        key.to_owned(),
        format!(
            "{} was made from {} with sha256 {}, which now has {}; {fix}",
            derivative.display(),
            input.display(),
            &was[..was.len().min(12)],
            &now[..now.len().min(12)],
        ),
    )
    .evidence(&evidence.0, evidence.1.to_owned())
}

/// Stale derivatives of the registry's texts and the extra derivative files
/// `others` gives for an entry (such as its card), as `(file, its input)`.
/// Files that do not exist here, such as git-ignored texts in a worktree, are
/// skipped.
pub fn check(
    config: &Config,
    records: &[Reference],
    others: impl Fn(&Reference) -> Vec<(PathBuf, String)>,
) -> Vec<Finding> {
    let mut out = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let shown = |p: &Path| PathBuf::from(config.display(p));
    for r in records {
        for t in &r.texts {
            if !seen.insert(&t.path) {
                continue;
            }
            let file = config.root.join(&t.path);
            let Some(now) = sha256_of(&file) else {
                continue;
            };
            let sidecar = structure::sidecar(&file);
            if let Some((_, was)) = recorded_input(&sidecar)
                && was != now
            {
                out.push(stale(
                    &r.key,
                    &shown(&sidecar),
                    &shown(&file),
                    &was,
                    &now,
                    format!("run papers structure {}", t.path),
                    (config.display(&sidecar), "text.sha256"),
                ));
            }
            // A Docling text is made from the PDF saved beside the plain text.
            if t.extraction() == Ok(Some(Extraction::Docling))
                && let Some(was) = t.pdf_sha256()
                && let Some(name) = t.path.strip_suffix(docling::TEXT_SUFFIX)
            {
                let pdf = config.root.join(format!("{name}.pdf"));
                if let Some(pdf_now) = sha256_of(&pdf)
                    && pdf_now != was
                {
                    out.push(stale(
                        &r.key,
                        &shown(&file),
                        &shown(&pdf),
                        was,
                        &pdf_now,
                        format!(
                            "run papers read --key {} --extraction docling --record",
                            r.key
                        ),
                        (config.display(&config.registry), "texts[].pdf_sha256"),
                    ));
                }
            }
        }
        for (derivative, fix) in others(r) {
            let Some((path, was)) = recorded_input(&derivative) else {
                continue;
            };
            let input = config.root.join(path);
            if let Some(now) = sha256_of(&input)
                && now != was
            {
                out.push(stale(
                    &r.key,
                    &shown(&derivative),
                    &shown(&input),
                    &was,
                    &now,
                    fix,
                    (config.display(&derivative), "text.sha256"),
                ));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::thread;

    use super::*;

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
    fn a_failed_commit_leaves_neither_file() {
        let dir = std::env::temp_dir().join(format!("papers-derivative-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("taken")).unwrap();
        // Written and renamed: no temporary file is left.
        write(&dir.join("a.json"), b"{}\n").unwrap();
        assert_eq!(std::fs::read(dir.join("a.json")).unwrap(), b"{}\n");
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));
        // The target is a non-empty directory, so the rename fails.
        std::fs::write(dir.join("taken/x"), b"").unwrap();
        let e = write(&dir.join("taken"), b"{}\n").unwrap_err();
        assert!(e.contains("taken"), "{e}");
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn overlapping_stage_calls_use_distinct_temp_files_without_clobbering() {
        let dir =
            std::env::temp_dir().join(format!("papers-derivative-overlap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("paper.txt");

        let first = stage(&target, b"first payload").unwrap();
        let second = stage(&target, b"second payload").unwrap();

        assert_ne!(first.temp_path(), second.temp_path());
        assert_eq!(first.target(), target.as_path());
        assert_eq!(second.target(), target.as_path());
        let prefix = format!("paper.txt.{}.", std::process::id());
        for staged in [&first, &second] {
            assert_eq!(staged.temp_path().parent(), Some(dir.as_path()));
            let name = staged.temp_path().file_name().unwrap().to_string_lossy();
            assert!(
                name.starts_with(&prefix) && name.ends_with(".tmp"),
                "unexpected staging name: {name}"
            );
        }
        assert_eq!(std::fs::read(first.temp_path()).unwrap(), b"first payload");
        assert_eq!(
            std::fs::read(second.temp_path()).unwrap(),
            b"second payload"
        );

        let first_tmp = first.temp_path().to_path_buf();
        first.discard();
        assert!(!first_tmp.exists());
        assert_eq!(
            std::fs::read(second.temp_path()).unwrap(),
            b"second payload"
        );

        let second_tmp = second.temp_path().to_path_buf();
        second.commit().unwrap();
        assert!(!second_tmp.exists());
        assert_eq!(std::fs::read(&target).unwrap(), b"second payload");
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn concurrent_stage_and_write_calls_do_not_clobber_each_other() {
        let dir = std::env::temp_dir().join(format!(
            "papers-derivative-concurrent-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("shared.json");

        let handles: Vec<_> = (0..8usize)
            .map(|tid| {
                let target = target.clone();
                thread::spawn(move || {
                    let mut seen_temps = Vec::new();
                    for iter in 0..16usize {
                        let stage_body =
                            format!("{{\"tid\":{tid},\"iter\":{iter},\"op\":\"stage\"}}\n");
                        let staged = stage(&target, stage_body.as_bytes()).unwrap();
                        seen_temps.push(staged.temp_path().to_path_buf());
                        // Re-read our staged file before commit/discard to prove
                        // no concurrent writer truncated or overwrote it.
                        assert_eq!(
                            std::fs::read(staged.temp_path()).unwrap(),
                            stage_body.as_bytes()
                        );
                        if iter % 2 == 0 {
                            staged.commit().unwrap();
                        } else {
                            staged.discard();
                        }

                        let write_body =
                            format!("{{\"tid\":{tid},\"iter\":{iter},\"op\":\"write\"}}\n");
                        write(&target, write_body.as_bytes()).unwrap();
                    }
                    seen_temps
                })
            })
            .collect();

        let mut all_temps = BTreeSet::new();
        let mut total = 0usize;
        for handle in handles {
            for temp in handle.join().unwrap() {
                total += 1;
                assert!(
                    all_temps.insert(temp.clone()),
                    "duplicate staging path generated: {}",
                    temp.display()
                );
            }
        }
        assert_eq!(total, 8 * 16);

        let final_bytes = std::fs::read(&target).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_slice(&final_bytes).expect("final file must be valid, untorn JSON");
        assert!(parsed.get("tid").is_some() && parsed.get("iter").is_some());
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn drop_cleans_up_uncommitted_staged_file_and_stage_handles_errors() {
        let dir =
            std::env::temp_dir().join(format!("papers-derivative-drop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("drop.txt");

        let temp_path = {
            let staged = stage(&target, b"abandoned").unwrap();
            let path = staged.temp_path().to_path_buf();
            assert!(path.exists());
            path
        };
        assert!(
            !temp_path.exists(),
            "Drop must remove uncommitted temp file"
        );
        assert!(!target.exists());

        // Missing parent directory fails cleanly without creating any file.
        let missing = dir.join("no-such-dir/file.txt");
        assert!(stage(&missing, b"x").is_err());

        // Even if a pre-existing stale file occupies the next `<pid>.<seq>.tmp`
        // slot, `stage_with_seq` skips it via `create_new` without clobbering it.
        let stale = temp_path_with_seq(&target, 0);
        std::fs::write(&stale, b"stale-do-not-overwrite").unwrap();
        let mut seq = 0u64;
        let staged = stage_with_seq(&target, b"fresh", false, || {
            let s = seq;
            seq += 1;
            s
        })
        .unwrap();
        assert_eq!(staged.temp_path(), temp_path_with_seq(&target, 1).as_path());
        assert_eq!(std::fs::read(&stale).unwrap(), b"stale-do-not-overwrite");
        assert_eq!(std::fs::read(staged.temp_path()).unwrap(), b"fresh");
        staged.commit().unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"fresh");
        assert_eq!(std::fs::read(&stale).unwrap(), b"stale-do-not-overwrite");
        std::fs::remove_file(&stale).unwrap();

        // Overlapping `reserve` calls also yield distinct sibling temp paths.
        let r1 = reserve(&target);
        let r2 = reserve(&target);
        assert_ne!(r1.temp_path(), r2.temp_path());
        r1.discard();
        r2.discard();

        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_synced_retries_collisions_overwrites_atomically_and_preserves_target_on_error() {
        let dir = std::env::temp_dir().join(format!(
            "papers-derivative-write-synced-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("state.json");

        // Initial synced write leaves zero .tmp leftovers.
        write_synced(&target, b"{\"v\":1}\n").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"{\"v\":1}\n");
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));

        // Collision retry + sentinel preservation + atomic overwrite (inode preserved on unix).
        let sentinel = temp_path_for_seq(&target, 0);
        std::fs::write(&sentinel, b"sentinel-do-not-clobber").unwrap();
        #[cfg(unix)]
        let mut original_handle = std::fs::File::open(&target).unwrap();

        let (res, end_seq) = with_test_seq_start(0, || write_synced(&target, b"{\"v\":2}\n"));
        res.unwrap();
        assert_eq!(
            end_seq, 2,
            "seq 0 must collide via create_new and retry at seq 1"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"{\"v\":2}\n");
        assert_eq!(
            std::fs::read(&sentinel).unwrap(),
            b"sentinel-do-not-clobber"
        );
        #[cfg(unix)]
        {
            use std::io::Read;

            let mut from_old_inode = Vec::new();
            original_handle.read_to_end(&mut from_old_inode).unwrap();
            assert_eq!(
                from_old_inode, b"{\"v\":1}\n",
                "original inode must stay intact across atomic rename"
            );
        }
        let sentinel_name = sentinel.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(tmp_files(&dir), vec![sentinel_name]);

        // Exhausting MAX_TEMP_ATTEMPTS fails cleanly without clobbering or deleting the sentinel.
        let err = stage_with_seq(&target, b"blocked", true, || 0).unwrap_err();
        assert!(err.contains(&MAX_TEMP_ATTEMPTS.to_string()), "{err}");
        assert_eq!(
            std::fs::read(&sentinel).unwrap(),
            b"sentinel-do-not-clobber"
        );
        std::fs::remove_file(&sentinel).unwrap();
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));

        // Rename error (target is a non-empty directory) preserves target and colliding sentinel,
        // and cleans up the newly staged temporary file.
        let taken = dir.join("taken");
        std::fs::create_dir_all(&taken).unwrap();
        std::fs::write(taken.join("keep"), b"keep-me").unwrap();
        let taken_sentinel = temp_path_for_seq(&taken, 0);
        std::fs::write(&taken_sentinel, b"taken-sentinel").unwrap();
        let (res, end_seq) = with_test_seq_start(0, || write_synced(&taken, b"new"));
        let err = res.unwrap_err();
        assert!(err.contains("taken"), "{err}");
        assert_eq!(end_seq, 2);
        assert_eq!(std::fs::read(taken.join("keep")).unwrap(), b"keep-me");
        assert_eq!(std::fs::read(&taken_sentinel).unwrap(), b"taken-sentinel");
        let taken_sentinel_name = taken_sentinel
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(tmp_files(&dir), vec![taken_sentinel_name]);
        std::fs::remove_file(&taken_sentinel).unwrap();
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));

        // Missing parent directory fails cleanly without creating any file.
        assert!(write_synced(&dir.join("missing/state.json"), b"x").is_err());

        // Staging error in a read-only directory preserves existing target and leaves zero .tmp files.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let ro_dir = dir.join("readonly");
            std::fs::create_dir_all(&ro_dir).unwrap();
            let ro_target = ro_dir.join("state.json");
            std::fs::write(&ro_target, b"{\"before\":true}\n").unwrap();
            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let ro_enforced = std::fs::write(ro_dir.join(".probe"), b"").is_err();
            let outcome = if ro_enforced {
                Some(write_synced(&ro_target, b"{\"after\":true}\n"))
            } else {
                let _ = std::fs::remove_file(ro_dir.join(".probe"));
                None
            };
            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            if let Some(res) = outcome {
                let err = res.unwrap_err();
                assert!(err.contains("state.json"), "{err}");
                assert_eq!(std::fs::read(&ro_target).unwrap(), b"{\"before\":true}\n");
                assert!(tmp_files(&ro_dir).is_empty(), "{:?}", tmp_files(&ro_dir));
            }
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn concurrent_write_synced_calls_do_not_clobber_each_other() {
        let dir = std::env::temp_dir().join(format!(
            "papers-derivative-write-synced-concurrent-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("shared.json");

        let handles: Vec<_> = (0..4usize)
            .map(|tid| {
                let target = target.clone();
                thread::spawn(move || {
                    for iter in 0..4usize {
                        let body = format!("{{\"tid\":{tid},\"iter\":{iter}}}\n");
                        write_synced(&target, body.as_bytes()).unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }

        let final_bytes = std::fs::read(&target).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_slice(&final_bytes).expect("final file must be valid, untorn JSON");
        assert!(parsed.get("tid").is_some() && parsed.get("iter").is_some());
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
