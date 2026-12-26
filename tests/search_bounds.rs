//! End-to-end checks for `--cache-dir` / `PAPERS_CACHE_DIR` and `--max-wait`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("papers-bounds-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn papers(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_papers"));
    cmd.args(args)
        .current_dir(dir)
        .env_remove("PAPERS_CACHE_DIR");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("run papers")
}

fn repo_entries(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn cache_dir_env_and_flag_override_config_and_reject_empty() {
    let repo = temp_dir("cfg-repo");
    let env_cache = temp_dir("cfg-env-cache");
    let flag_cache = temp_dir("cfg-flag-cache");
    std::fs::write(
        repo.join("research.toml"),
        "[papers]\ncache_dir = \".research/papers/cache\"\n",
    )
    .unwrap();

    let parse_cache_dir = |out: &Output| -> String {
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("valid config --json");
        v["cache_dir"].as_str().unwrap().to_owned()
    };

    // Default comes from research.toml.
    let out = papers(&repo, &["config", "--json"], &[]);
    assert_eq!(parse_cache_dir(&out), ".research/papers/cache");

    // PAPERS_CACHE_DIR overrides research.toml.
    let env_str = env_cache.to_str().unwrap();
    let out = papers(
        &repo,
        &["config", "--json"],
        &[("PAPERS_CACHE_DIR", env_str)],
    );
    assert_eq!(parse_cache_dir(&out), env_str);

    // --cache-dir overrides both PAPERS_CACHE_DIR and research.toml.
    let flag_str = flag_cache.to_str().unwrap();
    let out = papers(
        &repo,
        &["--cache-dir", flag_str, "config", "--json"],
        &[("PAPERS_CACHE_DIR", env_str)],
    );
    assert_eq!(parse_cache_dir(&out), flag_str);

    // Empty --cache-dir is rejected with exit 2.
    let out = papers(&repo, &["--cache-dir", "", "config"], &[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--cache-dir"));

    std::fs::remove_dir_all(&repo).unwrap();
    std::fs::remove_dir_all(&env_cache).unwrap();
    std::fs::remove_dir_all(&flag_cache).unwrap();
}

#[test]
fn search_no_log_with_cache_dir_and_rate_limit_exits_nonzero_and_writes_nothing_in_repo() {
    let repo = temp_dir("search-repo");
    let cache = temp_dir("search-cache");
    let locks = temp_dir("search-locks");
    std::fs::write(
        repo.join("research.toml"),
        "[papers]\ncache_dir = \".research/papers/cache\"\n",
    )
    .unwrap();

    // Seed a 30s cooldown (normally waited out because <= 60s) for export.arxiv.org
    // inside our isolated PAPERS_LOCK_DIR; `--max-wait 1` must fail immediately
    // without sleeping or touching the network or writing inside `repo`.
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    std::fs::write(
        locks.join("export.arxiv.org.cooldown"),
        format!(r#"{{"until_ms":{},"strikes":1}}"#, now_ms + 30_000),
    )
    .unwrap();

    let lock_str = locks.to_str().unwrap();
    let cache_str = cache.to_str().unwrap();

    // Case 1: PAPERS_CACHE_DIR + --no-log + --max-wait 1
    let start = Instant::now();
    let out = papers(
        &repo,
        &["search", "--no-log", "--max-wait", "1", "synthetic widgets"],
        &[
            ("PAPERS_LOCK_DIR", lock_str),
            ("PAPERS_CACHE_DIR", cache_str),
        ],
    );
    let elapsed = start.elapsed();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
    assert_eq!(out.status.code(), Some(2), "stderr: {stderr}");
    assert!(
        stderr.contains("is rate-limiting papers (HTTP 429"),
        "{stderr}"
    );
    assert!(stderr.contains("rate-limited, re-run later"), "{stderr}");
    assert!(stderr.contains("--max-wait"), "{stderr}");
    assert_eq!(repo_entries(&repo), vec!["research.toml"]);

    // Case 2: --cache-dir + --no-log + --max-wait 1
    let start = Instant::now();
    let out = papers(
        &repo,
        &[
            "search",
            "--no-log",
            "--cache-dir",
            cache_str,
            "--max-wait",
            "1",
            "synthetic widgets",
        ],
        &[("PAPERS_LOCK_DIR", lock_str)],
    );
    let elapsed = start.elapsed();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
    assert_eq!(out.status.code(), Some(2), "stderr: {stderr}");
    assert!(stderr.contains("rate-limited, re-run later"), "{stderr}");
    assert_eq!(repo_entries(&repo), vec!["research.toml"]);

    std::fs::remove_dir_all(&repo).unwrap();
    std::fs::remove_dir_all(&cache).unwrap();
    std::fs::remove_dir_all(&locks).unwrap();
}
