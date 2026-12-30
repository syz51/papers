//! End-to-end Git merge tests for `papers setup`, `papers registry merge`,
//! and `.gitattributes` (`merge=papers-registry` and `merge=union`).

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn temp_repo(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("papers-merge-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-q", "-b", "main"]);
    git(&dir, &["config", "user.name", "Test User"]);
    git(&dir, &["config", "user.email", "test@example.com"]);
    dir
}

fn path_with_papers() -> std::ffi::OsString {
    let bin = Path::new(env!("CARGO_BIN_EXE_papers"))
        .parent()
        .expect("papers binary parent dir");
    let mut paths = vec![bin.to_path_buf()];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    std::env::join_paths(paths).expect("join PATH")
}

fn git_out(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("PATH", path_with_papers())
        .output()
        .expect("run git")
}

fn git(dir: &Path, args: &[&str]) {
    let out = git_out(dir, args);
    assert!(
        out.status.success(),
        "git {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn papers(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_papers"))
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run papers")
}

fn papers_ok(dir: &Path, args: &[&str]) -> Output {
    let out = papers(dir, args);
    assert!(
        out.status.success(),
        "papers {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn search_line(at: &str, query: &str) -> String {
    format!(
        r#"{{"schema":"rf.papers-search/1","at":"{at}","source":"arxiv","query":"{query}","params":{{}},"results":[],"seen":[]}}"#
    )
}

fn note_md(id: &str, title: &str, venue: &str, status: &str) -> String {
    format!(
        "---\nid: {id}\ntitle: {title}\nauthors: [Ann Lee]\nyear: 2026\nvenue: {venue}\n\
         url: https://example.org/{id}\nstatus: {status}\n---\n\nNotes on {id}.\n"
    )
}

fn parse_jsonl(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn assert_registry_check_clean(dir: &Path) {
    let check = papers_ok(dir, &["registry", "check", "--format", "jsonl"]);
    let stdout = String::from_utf8_lossy(&check.stdout);
    let stderr = String::from_utf8_lossy(&check.stderr);
    assert!(
        stdout.trim().is_empty(),
        "expected 0 findings from registry check, got:\n{stdout}\n{stderr}"
    );
    assert!(
        stderr.contains("0 findings"),
        "expected '0 findings' in stderr, got:\n{stderr}"
    );
}

#[test]
fn search_log_merges_without_conflict_and_keeps_all_lines() {
    let dir = temp_repo("search-log");
    write_file(
        &dir.join("research.toml"),
        "[papers]\nregistry = \"research/references.jsonl\"\nsearch_log = \".research/papers/search.jsonl\"\n",
    );
    papers_ok(&dir, &["setup"]);
    git(&dir, &["add", "research.toml", ".gitattributes"]);
    git(&dir, &["commit", "-q", "-m", "base setup"]);

    // Add/add conflict on .research/papers/search.jsonl.
    git(&dir, &["checkout", "-q", "-b", "branch-a"]);
    let a1 = search_line("2026-11-20T01:00:00Z", "retrieval evaluation");
    let a2 = search_line("2026-11-20T01:05:00Z", "dense retrieval");
    write_file(
        &dir.join(".research/papers/search.jsonl"),
        &format!("{a1}\n{a2}\n"),
    );
    git(&dir, &["add", ".research/papers/search.jsonl"]);
    git(&dir, &["commit", "-q", "-m", "branch a searches"]);

    git(&dir, &["checkout", "-q", "main"]);
    git(&dir, &["checkout", "-q", "-b", "branch-b"]);
    let b1 = search_line("2026-11-20T02:00:00Z", "classical chinese");
    let b2 = search_line("2026-11-20T02:05:00Z", "text alignment");
    write_file(
        &dir.join(".research/papers/search.jsonl"),
        &format!("{b1}\n{b2}\n"),
    );
    git(&dir, &["add", ".research/papers/search.jsonl"]);
    git(&dir, &["commit", "-q", "-m", "branch b searches"]);

    git(&dir, &["merge", "--no-edit", "branch-a"]);
    let content = std::fs::read_to_string(dir.join(".research/papers/search.jsonl")).unwrap();
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines.len(), 4, "all 4 search lines kept: {content}");
    for expected in [&a1, &a2, &b1, &b2] {
        assert!(
            lines.contains(&expected.as_str()),
            "missing {expected} in {content}"
        );
    }

    // Modify/modify append on top of existing log.
    git(&dir, &["checkout", "-q", "-b", "branch-c"]);
    let c1 = search_line("2026-11-20T03:00:00Z", "query c");
    write_file(
        &dir.join(".research/papers/search.jsonl"),
        &format!("{content}{c1}\n"),
    );
    git(&dir, &["add", ".research/papers/search.jsonl"]);
    git(&dir, &["commit", "-q", "-m", "branch c search"]);

    git(&dir, &["checkout", "-q", "branch-b"]);
    let d1 = search_line("2026-11-20T04:00:00Z", "query d");
    write_file(
        &dir.join(".research/papers/search.jsonl"),
        &format!("{content}{d1}\n"),
    );
    git(&dir, &["add", ".research/papers/search.jsonl"]);
    git(&dir, &["commit", "-q", "-m", "branch b search"]);

    git(&dir, &["merge", "--no-edit", "branch-c"]);
    let merged = std::fs::read_to_string(dir.join(".research/papers/search.jsonl")).unwrap();
    let lines: Vec<&str> = merged.lines().collect();
    assert_eq!(lines.len(), 6, "all 6 search lines kept: {merged}");
    assert!(lines.contains(&c1.as_str()));
    assert!(lines.contains(&d1.as_str()));

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn disjoint_registry_additions_merge_without_conflict_and_keep_texts() {
    let dir = temp_repo("disjoint-registry");
    write_file(
        &dir.join("research.toml"),
        "[papers]\nnotes = \"research/papers\"\nregistry = \"research/references.jsonl\"\n",
    );
    papers_ok(&dir, &["setup"]);
    write_file(
        &dir.join("research/papers/alpha.md"),
        &note_md("alpha", "Alpha Study", "ICML", "read"),
    );
    write_file(&dir.join("sources/text/alpha.txt"), "alpha body text");
    papers_ok(&dir, &["registry", "build"]);
    papers_ok(
        &dir,
        &[
            "registry",
            "attach",
            "--key",
            "alpha",
            "--text",
            "sources/text/alpha.txt",
            "--origin",
            "https://example.org/alpha.pdf",
        ],
    );
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "base with alpha"]);

    // Branch A adds beta + attaches text.
    git(&dir, &["checkout", "-q", "-b", "branch-a"]);
    write_file(
        &dir.join("research/papers/beta.md"),
        &note_md("beta", "Beta Study", "NeurIPS", "read"),
    );
    write_file(&dir.join("sources/text/beta.txt"), "beta body text");
    papers_ok(&dir, &["registry", "build"]);
    papers_ok(
        &dir,
        &[
            "registry",
            "attach",
            "--key",
            "beta",
            "--text",
            "sources/text/beta.txt",
            "--origin",
            "https://example.org/beta.pdf",
        ],
    );
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "add beta"]);

    // Branch B adds gamma + attaches text.
    git(&dir, &["checkout", "-q", "main"]);
    git(&dir, &["checkout", "-q", "-b", "branch-b"]);
    write_file(
        &dir.join("research/papers/gamma.md"),
        &note_md("gamma", "Gamma Study", "ACL", "skimmed"),
    );
    write_file(&dir.join("sources/text/gamma.txt"), "gamma body text");
    papers_ok(&dir, &["registry", "build"]);
    papers_ok(
        &dir,
        &[
            "registry",
            "attach",
            "--key",
            "gamma",
            "--text",
            "sources/text/gamma.txt",
            "--origin",
            "https://example.org/gamma.pdf",
        ],
    );
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "add gamma"]);

    git(&dir, &["merge", "--no-edit", "branch-a"]);

    let entries = parse_jsonl(&dir.join("research/references.jsonl"));
    let keys: Vec<&str> = entries.iter().map(|e| e["key"].as_str().unwrap()).collect();
    assert_eq!(keys, ["alpha", "beta", "gamma"]);
    assert_eq!(entries[0]["texts"][0]["path"], "sources/text/alpha.txt");
    assert_eq!(entries[1]["texts"][0]["path"], "sources/text/beta.txt");
    assert_eq!(entries[2]["texts"][0]["path"], "sources/text/gamma.txt");

    assert_registry_check_clean(&dir);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn add_add_registry_creation_merges_cleanly() {
    let dir = temp_repo("add-add-registry");
    write_file(
        &dir.join("research.toml"),
        "[papers]\nnotes = \"research/papers\"\nregistry = \"references.jsonl\"\n",
    );
    papers_ok(&dir, &["setup"]);
    git(&dir, &["add", "research.toml", ".gitattributes"]);
    git(&dir, &["commit", "-q", "-m", "setup only"]);

    git(&dir, &["checkout", "-q", "-b", "branch-a"]);
    write_file(
        &dir.join("research/papers/a.md"),
        &note_md("a", "Paper A", "SIGIR", "read"),
    );
    write_file(&dir.join("sources/text/a.txt"), "text a");
    papers_ok(&dir, &["registry", "build"]);
    papers_ok(
        &dir,
        &[
            "registry",
            "attach",
            "--key",
            "a",
            "--text",
            "sources/text/a.txt",
        ],
    );
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "create registry with a"]);

    git(&dir, &["checkout", "-q", "main"]);
    git(&dir, &["checkout", "-q", "-b", "branch-b"]);
    write_file(
        &dir.join("research/papers/b.md"),
        &note_md("b", "Paper B", "WWW", "read"),
    );
    write_file(&dir.join("sources/text/b.txt"), "text b");
    papers_ok(&dir, &["registry", "build"]);
    papers_ok(
        &dir,
        &[
            "registry",
            "attach",
            "--key",
            "b",
            "--text",
            "sources/text/b.txt",
        ],
    );
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "create registry with b"]);

    git(&dir, &["merge", "--no-edit", "branch-a"]);
    let entries = parse_jsonl(&dir.join("references.jsonl"));
    let keys: Vec<&str> = entries.iter().map(|e| e["key"].as_str().unwrap()).collect();
    assert_eq!(keys, ["a", "b"]);
    assert_eq!(entries[0]["texts"][0]["path"], "sources/text/a.txt");
    assert_eq!(entries[1]["texts"][0]["path"], "sources/text/b.txt");
    assert_registry_check_clean(&dir);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn same_key_changed_on_both_branches_merges_fields_and_texts_union() {
    let dir = temp_repo("same-key");
    write_file(
        &dir.join("research.toml"),
        "[papers]\nnotes = \"research/papers\"\nregistry = \"research/references.jsonl\"\n",
    );
    papers_ok(&dir, &["setup"]);
    write_file(
        &dir.join("research/papers/kanripo-kr2a0007.md"),
        &note_md("kanripo-kr2a0007", "Initial Title", "Kanseki", "skimmed"),
    );
    write_file(&dir.join("sources/text/vol1.txt"), "volume 1");
    papers_ok(&dir, &["registry", "build"]);
    papers_ok(
        &dir,
        &[
            "registry",
            "attach",
            "--key",
            "kanripo-kr2a0007",
            "--text",
            "sources/text/vol1.txt",
            "--origin",
            "https://example.org/vol1",
        ],
    );
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "base entry"]);

    // Branch A attaches vol2.txt to the same key.
    git(&dir, &["checkout", "-q", "-b", "branch-a"]);
    write_file(&dir.join("sources/text/vol2.txt"), "volume 2");
    papers_ok(
        &dir,
        &[
            "registry",
            "attach",
            "--key",
            "kanripo-kr2a0007",
            "--text",
            "sources/text/vol2.txt",
            "--origin",
            "https://example.org/vol2",
        ],
    );
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "attach vol2"]);

    // Branch B changes metadata (title, venue, status) and attaches vol3.txt to the same key.
    git(&dir, &["checkout", "-q", "main"]);
    git(&dir, &["checkout", "-q", "-b", "branch-b"]);
    write_file(
        &dir.join("research/papers/kanripo-kr2a0007.md"),
        &note_md(
            "kanripo-kr2a0007",
            "Revised Title",
            "Kanseki Repository",
            "read",
        ),
    );
    write_file(&dir.join("sources/text/vol3.txt"), "volume 3");
    papers_ok(&dir, &["registry", "build"]);
    papers_ok(
        &dir,
        &[
            "registry",
            "attach",
            "--key",
            "kanripo-kr2a0007",
            "--text",
            "sources/text/vol3.txt",
            "--origin",
            "https://example.org/vol3",
        ],
    );
    git(&dir, &["add", "."]);
    git(
        &dir,
        &["commit", "-q", "-m", "update metadata and attach vol3"],
    );

    git(&dir, &["merge", "--no-edit", "branch-a"]);

    let entries = parse_jsonl(&dir.join("research/references.jsonl"));
    assert_eq!(entries.len(), 1);
    let e = &entries[0];
    assert_eq!(e["key"], "kanripo-kr2a0007");
    assert_eq!(e["title"], "Revised Title");
    assert_eq!(e["venue"], "Kanseki Repository");
    assert_eq!(e["depth"], "method");
    let text_paths: Vec<&str> = e["texts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        text_paths,
        [
            "sources/text/vol1.txt",
            "sources/text/vol3.txt",
            "sources/text/vol2.txt"
        ]
    );

    assert_registry_check_clean(&dir);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn catalogue_line_shifts_merge_cleanly_with_zero_check_findings() {
    let dir = temp_repo("catalogue-lines");
    write_file(
        &dir.join("research.toml"),
        "[papers]\ncatalogue = \"docs/references.md\"\nregistry = \"docs/references.jsonl\"\n",
    );
    papers_ok(&dir, &["setup"]);
    let base_cat = "\
## Reference 1

[1] Ann Lee. **First**. ICML 2026. [Original](https://example.org/1).
Inspection depth: method

## Reference 2

[2] Bo Chen. **Second**. NeurIPS 2026. [Original](https://example.org/2).
Inspection depth: method

## Reference 3

[3] Cy Wu. **Third**. ACL 2026. [Original](https://example.org/3).
Inspection depth: method
";
    write_file(&dir.join("docs/references.md"), base_cat);
    papers_ok(&dir, &["registry", "build"]);
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "base catalogue"]);

    // Branch A adds 3 lines to Reference 1 (shifting 2 and 3 by +3).
    git(&dir, &["checkout", "-q", "-b", "branch-a"]);
    let cat_a = base_cat.replace(
        "Inspection depth: method\n\n## Reference 2",
        "Inspection depth: method\n\nExtra note on ref 1.\nSecond line on ref 1.\n\n## Reference 2",
    );
    write_file(&dir.join("docs/references.md"), &cat_a);
    papers_ok(&dir, &["registry", "build"]);
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "note on ref 1"]);

    // Branch B adds 2 lines to Reference 2 (shifting 3 by +2) and attaches text to 3.
    git(&dir, &["checkout", "-q", "main"]);
    git(&dir, &["checkout", "-q", "-b", "branch-b"]);
    let cat_b = base_cat.replace(
        "Inspection depth: method\n\n## Reference 3",
        "Inspection depth: method\n\nExtra note on ref 2.\n\n## Reference 3",
    );
    write_file(&dir.join("docs/references.md"), &cat_b);
    write_file(&dir.join("sources/text/3.txt"), "third paper text");
    papers_ok(&dir, &["registry", "build"]);
    papers_ok(
        &dir,
        &[
            "registry",
            "attach",
            "--key",
            "3",
            "--text",
            "sources/text/3.txt",
        ],
    );
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "note on ref 2 and attach 3"]);

    git(&dir, &["merge", "--no-edit", "branch-a"]);

    let entries = parse_jsonl(&dir.join("docs/references.jsonl"));
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[2]["texts"][0]["path"], "sources/text/3.txt");
    assert_registry_check_clean(&dir);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn conflicting_scalar_edit_leaves_markers_only_on_conflicted_key() {
    let dir = temp_repo("scalar-conflict");
    write_file(
        &dir.join("research.toml"),
        "[papers]\nnotes = \"research/papers\"\nregistry = \"references.jsonl\"\n",
    );
    papers_ok(&dir, &["setup"]);
    write_file(
        &dir.join("research/papers/a.md"),
        &note_md("a", "Original A", "ICML", "read"),
    );
    write_file(
        &dir.join("research/papers/b.md"),
        &note_md("b", "Original B", "ACL", "read"),
    );
    papers_ok(&dir, &["registry", "build"]);
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "base"]);

    git(&dir, &["checkout", "-q", "-b", "branch-a"]);
    write_file(
        &dir.join("research/papers/a.md"),
        &note_md("a", "Title A from branch-a", "ICML", "read"),
    );
    write_file(&dir.join("sources/text/b1.txt"), "b1");
    papers_ok(&dir, &["registry", "build"]);
    papers_ok(
        &dir,
        &[
            "registry",
            "attach",
            "--key",
            "b",
            "--text",
            "sources/text/b1.txt",
        ],
    );
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "branch a edits"]);

    git(&dir, &["checkout", "-q", "main"]);
    git(&dir, &["checkout", "-q", "-b", "branch-b"]);
    write_file(
        &dir.join("research/papers/a.md"),
        &note_md("a", "Title A from branch-b", "ICML", "read"),
    );
    write_file(&dir.join("sources/text/b2.txt"), "b2");
    papers_ok(&dir, &["registry", "build"]);
    papers_ok(
        &dir,
        &[
            "registry",
            "attach",
            "--key",
            "b",
            "--text",
            "sources/text/b2.txt",
        ],
    );
    git(&dir, &["add", "."]);
    git(&dir, &["commit", "-q", "-m", "branch b edits"]);

    let merge = git_out(&dir, &["merge", "--no-edit", "branch-a"]);
    assert!(!merge.status.success(), "conflicting title must fail merge");
    let stderr = String::from_utf8_lossy(&merge.stderr);
    assert!(
        stderr.contains("merge conflict on key a: title"),
        "expected conflict diagnostic on stderr, got: {stderr}"
    );
    let content = std::fs::read_to_string(dir.join("references.jsonl")).unwrap();
    assert!(content.contains("<<<<<<< ours\n"), "{content}");
    assert!(content.contains("Title A from branch-b"), "{content}");
    assert!(content.contains("Title A from branch-a"), "{content}");
    assert!(content.contains(">>>>>>> theirs\n"), "{content}");
    // Key `b` merged cleanly with both texts.
    let last_line = content.lines().last().unwrap();
    let b_entry: serde_json::Value = serde_json::from_str(last_line).unwrap();
    assert_eq!(b_entry["key"], "b");
    assert_eq!(b_entry["texts"].as_array().unwrap().len(), 2);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn setup_dry_run_and_idempotency() {
    let dir = temp_repo("setup-idempotent");
    write_file(
        &dir.join("research.toml"),
        "[papers]\nregistry = \"research/references.jsonl\"\nsearch_log = \".research/papers/search.jsonl\"\n",
    );

    let dry = papers_ok(&dir, &["setup", "--dry-run"]);
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_out.contains("would update"), "{dry_out}");
    assert!(dry_out.contains("would configure"), "{dry_out}");
    assert!(!dir.join(".gitattributes").exists());

    let first = papers_ok(&dir, &["setup"]);
    let first_out = String::from_utf8_lossy(&first.stdout);
    assert!(first_out.contains("updated"), "{first_out}");
    assert!(first_out.contains("configured"), "{first_out}");
    let attrs = std::fs::read_to_string(dir.join(".gitattributes")).unwrap();
    assert_eq!(
        attrs,
        "research/references.jsonl merge=papers-registry\n\
         .research/papers/search.jsonl merge=union\n"
    );

    let second = papers_ok(&dir, &["setup"]);
    let second_out = String::from_utf8_lossy(&second.stdout);
    assert!(second_out.contains("unchanged"), "{second_out}");
    assert_eq!(
        std::fs::read_to_string(dir.join(".gitattributes")).unwrap(),
        attrs
    );

    // `papers registry merge` still runs even when research.toml has conflict markers.
    write_file(
        &dir.join("research.toml"),
        "<<<<<<< HEAD\n[papers]\n=======\n",
    );
    let base = dir.join("base.jsonl");
    let ours = dir.join("ours.jsonl");
    let theirs = dir.join("theirs.jsonl");
    write_file(&base, "");
    write_file(&ours, "");
    write_file(&theirs, "");
    papers_ok(
        &dir,
        &[
            "registry",
            "merge",
            base.to_str().unwrap(),
            ours.to_str().unwrap(),
            theirs.to_str().unwrap(),
        ],
    );

    std::fs::remove_dir_all(&dir).unwrap();
}
