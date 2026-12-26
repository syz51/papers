//! End-to-end CLI checks for `papers refs` and `papers cited-by` exiting 0 on
//! an OpenAlex true zero when Semantic Scholar cannot run (no DOI or arXiv id),
//! while still exiting 2 when the work is not found in OpenAlex.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::Digest as _;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("papers-graph-zero-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sha256_hex(bytes: &[u8]) -> String {
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn seed_openalex_cache(cache_root: &Path, url: &str, status: u16, body: &str) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let dir = cache_root.join("http").join("api.openalex.org");
    std::fs::create_dir_all(&dir).unwrap();
    let entry = serde_json::json!({
        "url": url,
        "fetched": now,
        "status": status,
        "content_type": "application/json",
        "final_url": url,
        "body": body,
    });
    std::fs::write(
        dir.join(format!("{}.json", sha256_hex(url.as_bytes()))),
        entry.to_string(),
    )
    .unwrap();
}

fn run_papers(dir: &Path, cache_dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_papers"))
        .arg("--cache-dir")
        .arg(cache_dir)
        .args(args)
        .current_dir(dir)
        .env_remove("PAPERS_CACHE_DIR")
        .env_remove("OPENALEX_API_KEY")
        .env_remove("S2_API_KEY")
        .output()
        .expect("run papers")
}

#[test]
fn refs_and_cited_by_cli_exit_zero_on_true_zero_and_two_when_missing() {
    let repo = temp_dir("repo");
    let cache = temp_dir("cache");
    std::fs::write(repo.join("research.toml"), "[papers]\n").unwrap();

    let oa_zero_no_doi = r#"{"id":"https://openalex.org/W2345273518","doi":null,"title":"Chen 2012","publication_year":2012,"cited_by_count":0,"referenced_works":[]}"#;
    seed_openalex_cache(
        &cache,
        "https://api.openalex.org/works/W2345273518",
        200,
        oa_zero_no_doi,
    );
    seed_openalex_cache(
        &cache,
        "https://api.openalex.org/works?filter=cites:W2345273518&per_page=50&page=1",
        200,
        r#"{"meta":{"count":0},"results":[]}"#,
    );
    seed_openalex_cache(&cache, "https://api.openalex.org/works/W999999999", 404, "");

    // `papers refs W2345273518`: exits 0, empty stdout, names skipped Semantic Scholar on stderr.
    let refs_out = run_papers(&repo, &cache, &["refs", "--no-log", "W2345273518"]);
    let refs_stderr = String::from_utf8_lossy(&refs_out.stderr);
    assert_eq!(refs_out.status.code(), Some(0), "stderr: {refs_stderr}");
    assert!(refs_out.stdout.is_empty());
    assert!(
        refs_stderr.contains("0 references of 0 for W2345273518 from openalex")
            && refs_stderr.contains("Semantic Scholar not tried: no DOI or arXiv id"),
        "stderr: {refs_stderr}"
    );
    assert!(
        !refs_stderr.contains("trying Semantic Scholar"),
        "stderr should not claim to try Semantic Scholar: {refs_stderr}"
    );

    // `papers cited-by W2345273518 --max 50`: exits 0, empty stdout, names skipped Semantic Scholar.
    let cited_out = run_papers(
        &repo,
        &cache,
        &["cited-by", "--no-log", "--max", "50", "W2345273518"],
    );
    let cited_stderr = String::from_utf8_lossy(&cited_out.stderr);
    assert_eq!(cited_out.status.code(), Some(0), "stderr: {cited_stderr}");
    assert!(cited_out.stdout.is_empty());
    assert!(
        cited_stderr.contains("0 citing works of 0 for W2345273518 from openalex")
            && cited_stderr.contains("Semantic Scholar not tried: no DOI or arXiv id"),
        "stderr: {cited_stderr}"
    );
    assert!(
        !cited_stderr.contains("trying Semantic Scholar"),
        "stderr should not claim to try Semantic Scholar: {cited_stderr}"
    );

    // Missing work (OpenAlex 404, no DOI) still exits 2 for both commands.
    for sub in ["refs", "cited-by"] {
        let out = run_papers(&repo, &cache, &[sub, "--no-log", "W999999999"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{sub} missing work stderr: {stderr}"
        );
        assert!(
            stderr.contains("OpenAlex has no record of this work"),
            "{sub} stderr: {stderr}"
        );
    }

    std::fs::remove_dir_all(&repo).unwrap();
    std::fs::remove_dir_all(&cache).unwrap();
}
