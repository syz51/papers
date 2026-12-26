//! Cross-worktree protection: `papers next`, `papers seen`, and
//! `papers registry check` across linked git worktrees and the default branch.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn temp_root(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("papers-wt-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: stdout={} stderr={}",
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn papers(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_papers"))
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .expect("run papers")
}

fn catalogue_entry(key: u64, title: &str, extra: &str, url: &str) -> String {
    format!(
        "\n## Reference {key}\n\n\
         [{key}] Ann Lee. **{title}**. Workshop 2026. {extra}[Original]({url}). Accessed 2026-11-19.\n\
         Inspection depth: abstract\n"
    )
}

fn init_catalogue_repo(root: &Path) -> PathBuf {
    let main = root.join("main");
    std::fs::create_dir_all(main.join("docs")).unwrap();
    std::fs::write(main.join(".gitignore"), "/.research/\n").unwrap();
    std::fs::write(
        main.join("research.toml"),
        "[papers]\ncatalogue = \"docs/references.md\"\nregistry = \"docs/references.jsonl\"\n",
    )
    .unwrap();
    let mut cat = String::from("# References\n");
    cat.push_str(&catalogue_entry(
        1,
        "Shared Baseline Study",
        "DOI: 10.1234/shared.1. ",
        "https://doi.org/10.1234/shared.1",
    ));
    cat.push_str(&catalogue_entry(
        10,
        "Existing Tenth Paper",
        "arXiv:2401.00010. ",
        "https://arxiv.org/abs/2401.00010",
    ));
    std::fs::write(main.join("docs/references.md"), &cat).unwrap();
    let build = papers(&main, &["registry", "build"]);
    assert!(
        build.status.success(),
        "initial build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    git(&main, &["init", "-q", "-b", "main"]);
    git(&main, &["add", "."]);
    git(&main, &["commit", "-q", "-m", "initial catalogue"]);
    main
}

fn add_worktree(main: &Path, path: &Path, branch: &str) {
    git(
        main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            branch,
            path.to_str().unwrap(),
            "HEAD",
        ],
    );
}

#[test]
fn next_skips_uncommitted_entries_in_two_worktrees_and_reserves_numbers() {
    let root = temp_root("next-two-wt");
    let main = init_catalogue_repo(&root);
    let wt1 = root.join("wt1");
    let wt2 = root.join("wt2");
    add_worktree(&main, &wt1, "task/wt1");
    add_worktree(&main, &wt2, "task/wt2");

    // wt1 appends uncommitted entry 11 to catalogue AND rebuilds registry.
    let mut cat1 = std::fs::read_to_string(wt1.join("docs/references.md")).unwrap();
    cat1.push_str(&catalogue_entry(
        11,
        "Worktree One Uncommitted",
        "arXiv:2604.14227. ",
        "https://arxiv.org/abs/2604.14227",
    ));
    std::fs::write(wt1.join("docs/references.md"), &cat1).unwrap();
    let b1 = papers(&wt1, &["registry", "build"]);
    assert!(
        b1.status.success(),
        "{}",
        String::from_utf8_lossy(&b1.stderr)
    );

    // wt2 appends uncommitted entry 12 to catalogue ONLY (registry not rebuilt yet).
    let mut cat2 = std::fs::read_to_string(wt2.join("docs/references.md")).unwrap();
    cat2.push_str(&catalogue_entry(
        12,
        "Worktree Two Uncommitted",
        "arXiv:2503.04800. ",
        "https://arxiv.org/abs/2503.04800",
    ));
    std::fs::write(wt2.join("docs/references.md"), &cat2).unwrap();

    // `papers next --peek` in main skips both 11 and 12 -> 13 without reserving.
    let peek1 = papers(&main, &["next", "--peek"]);
    assert!(
        peek1.status.success(),
        "{}",
        String::from_utf8_lossy(&peek1.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&peek1.stdout).trim(), "13");

    // `papers next` in wt1 reserves 13 in main's state dir.
    let n1 = papers(&wt1, &["next"]);
    assert!(
        n1.status.success(),
        "{}",
        String::from_utf8_lossy(&n1.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&n1.stdout).trim(), "13");

    // `papers next` in wt2 sees the reservation from wt1 and reserves 14.
    let n2 = papers(&wt2, &["next"]);
    assert!(
        n2.status.success(),
        "{}",
        String::from_utf8_lossy(&n2.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&n2.stdout).trim(), "14");

    // `--peek` respects the reservation (15) and does not advance it.
    let peek2 = papers(&wt1, &["next", "--peek"]);
    assert!(peek2.status.success());
    assert_eq!(String::from_utf8_lossy(&peek2.stdout).trim(), "15");
    let peek3 = papers(&wt2, &["next", "--peek"]);
    assert!(peek3.status.success());
    assert_eq!(String::from_utf8_lossy(&peek3.stdout).trim(), "15");

    // `--count 3` prints and reserves 15, 16, 17; subsequent call gets 18.
    let batch = papers(&main, &["next", "--count", "3"]);
    assert!(batch.status.success());
    assert_eq!(String::from_utf8_lossy(&batch.stdout).trim(), "15\n16\n17");
    let after = papers(&wt1, &["next", "--peek"]);
    assert!(after.status.success());
    assert_eq!(String::from_utf8_lossy(&after.stdout).trim(), "18");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn next_counts_entries_committed_on_default_branch() {
    let root = temp_root("next-default-branch");
    let main = init_catalogue_repo(&root);
    let wt = root.join("wt");
    add_worktree(&main, &wt, "task/old-branch");

    // Advance `main` with key 25, then switch main checkout away so only the
    // `main` ref holds 25 (no worktree has it checked out).
    let mut cat = std::fs::read_to_string(main.join("docs/references.md")).unwrap();
    cat.push_str(&catalogue_entry(
        25,
        "Landed On Main",
        "DOI: 10.5555/landed.25. ",
        "https://doi.org/10.5555/landed.25",
    ));
    std::fs::write(main.join("docs/references.md"), &cat).unwrap();
    let b = papers(&main, &["registry", "build"]);
    assert!(b.status.success());
    git(&main, &["add", "."]);
    git(&main, &["commit", "-q", "-m", "add ref 25 on main"]);
    git(&main, &["checkout", "-q", "-b", "other-base", "HEAD~1"]);

    // From `wt` (which only sees keys 1 and 10 in its checkout and in `main`'s
    // working tree), `papers next --peek` still skips 25 on default branch `main`.
    let out = papers(&wt, &["next", "--peek"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "26");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn seen_reports_matches_registered_only_in_another_worktree_with_branch() {
    let root = temp_root("seen-other-wt");
    let main = init_catalogue_repo(&root);
    let wt1 = root.join("wt1");
    let wt2 = root.join("wt2");
    add_worktree(&main, &wt1, "task/alpha");
    add_worktree(&main, &wt2, "task/beta");

    // Register a DOI paper and an arXiv paper only in wt1 (uncommitted).
    let mut cat1 = std::fs::read_to_string(wt1.join("docs/references.md")).unwrap();
    cat1.push_str(&catalogue_entry(
        891,
        "FRESCO: Fast Retrieval",
        "arXiv:2604.14227. ",
        "https://arxiv.org/abs/2604.14227",
    ));
    cat1.push_str(&catalogue_entry(
        892,
        "Alpha DOI Study",
        "DOI: 10.5555/alpha.892. ",
        "https://doi.org/10.5555/alpha.892",
    ));
    std::fs::write(wt1.join("docs/references.md"), &cat1).unwrap();
    let b1 = papers(&wt1, &["registry", "build"]);
    assert!(b1.status.success());

    // From wt2, `papers seen` finds wt1's arXiv entry and names branch `task/alpha`.
    let by_arxiv = papers(&wt2, &["seen", "2604.14227v2"]);
    assert!(
        by_arxiv.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&by_arxiv.stderr)
    );
    let arxiv_stdout = String::from_utf8_lossy(&by_arxiv.stdout);
    assert_eq!(arxiv_stdout.trim(), "891\tworktree:task/alpha\tarxiv");

    // `--json` includes `branch`.
    let by_doi_json = papers(&wt2, &["seen", "10.5555/alpha.892", "--json"]);
    assert!(
        by_doi_json.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&by_doi_json.stderr)
    );
    let v: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&by_doi_json.stdout).trim()).unwrap();
    assert_eq!(v["key"], "892");
    assert_eq!(v["origin"], "worktree:task/alpha");
    assert_eq!(v["branch"], "task/alpha");
    assert_eq!(v["by"], "doi");

    // A shared entry already in wt2's local registry does not spam worktree hits.
    let shared = papers(&wt2, &["seen", "10.1234/shared.1"]);
    assert!(shared.status.success());
    assert_eq!(
        String::from_utf8_lossy(&shared.stdout).trim(),
        "1\tregistry\tdoi"
    );

    // An unseen DOI still exits 1.
    let missing = papers(&wt2, &["seen", "10.9999/unseen.1"]);
    assert_eq!(missing.status.code(), Some(1));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn registry_check_reports_cross_worktree_duplicates_and_key_conflicts() {
    let root = temp_root("check-other-wt");
    let main = init_catalogue_repo(&root);
    let wt1 = root.join("wt1");
    let wt2 = root.join("wt2");
    add_worktree(&main, &wt1, "task/rf-591");
    add_worktree(&main, &wt2, "task/rf-586");

    // wt1 registers 891 (FRESCO, arXiv 2604.14227) and 892 (Alpha, DOI 10.5555/alpha.42).
    let mut cat1 = std::fs::read_to_string(wt1.join("docs/references.md")).unwrap();
    cat1.push_str(&catalogue_entry(
        891,
        "FRESCO: Fast Retrieval",
        "arXiv:2604.14227. ",
        "https://arxiv.org/abs/2604.14227",
    ));
    cat1.push_str(&catalogue_entry(
        892,
        "Alpha DOI Study",
        "DOI: 10.5555/alpha.42. ",
        "https://doi.org/10.5555/alpha.42",
    ));
    std::fs::write(wt1.join("docs/references.md"), &cat1).unwrap();
    assert!(papers(&wt1, &["registry", "build"]).status.success());

    // wt2 registers:
    // - 891 with a DIFFERENT title (key conflict with wt1's 891)
    // - 894 with arXiv 2604.14227 (duplicate arXiv of wt1's 891)
    // - 895 with DOI 10.5555/alpha.42 (duplicate DOI of wt1's 892)
    let mut cat2 = std::fs::read_to_string(wt2.join("docs/references.md")).unwrap();
    cat2.push_str(&catalogue_entry(
        891,
        "Unrelated Collision Paper",
        "",
        "https://example.org/unrelated-891",
    ));
    cat2.push_str(&catalogue_entry(
        894,
        "FRESCO: Fast Retrieval",
        "arXiv:2604.14227. ",
        "https://arxiv.org/abs/2604.14227",
    ));
    cat2.push_str(&catalogue_entry(
        895,
        "Alpha DOI Study",
        "DOI: 10.5555/alpha.42. ",
        "https://doi.org/10.5555/alpha.42",
    ));
    std::fs::write(wt2.join("docs/references.md"), &cat2).unwrap();
    assert!(papers(&wt2, &["registry", "build"]).status.success());

    let out = papers(&wt2, &["registry", "check", "--format", "jsonl"]);
    assert!(
        out.status.success(),
        "registry check stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let findings: Vec<serde_json::Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    let find = |rule: &str, subject: &str| {
        findings
            .iter()
            .find(|f| f["rule"] == rule && f["subject"] == subject)
            .unwrap_or_else(|| panic!("missing ({rule}, {subject}) in {findings:#?}"))
    };

    let key_conflict = find("worktree-key-conflict", "891");
    assert_eq!(key_conflict["severity"], "warn");
    assert_eq!(key_conflict["data"]["branch"], "task/rf-591");
    assert!(
        key_conflict["message"]
            .as_str()
            .unwrap()
            .contains("task/rf-591"),
        "{key_conflict}"
    );

    let dup_arxiv = find("worktree-duplicate-arxiv", "894");
    assert_eq!(dup_arxiv["severity"], "warn");
    assert_eq!(dup_arxiv["data"]["branch"], "task/rf-591");
    assert_eq!(dup_arxiv["data"]["other_key"], "891");
    assert!(
        dup_arxiv["message"]
            .as_str()
            .unwrap()
            .contains("task/rf-591"),
        "{dup_arxiv}"
    );

    let dup_doi = find("worktree-duplicate-doi", "895");
    assert_eq!(dup_doi["severity"], "warn");
    assert_eq!(dup_doi["data"]["branch"], "task/rf-591");
    assert_eq!(dup_doi["data"]["other_key"], "892");
    assert!(
        dup_doi["message"].as_str().unwrap().contains("task/rf-591"),
        "{dup_doi}"
    );

    // No false positives for the shared baseline keys 1 and 10.
    assert!(
        !findings
            .iter()
            .any(|f| f["subject"] == "1" || f["subject"] == "10"),
        "unexpected findings for shared keys: {findings:#?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn missing_or_unreadable_worktree_registry_is_skipped_with_notice_not_error() {
    let root = temp_root("skip-missing-unreadable");
    let main = init_catalogue_repo(&root);
    let wt_good = root.join("wt-good");
    let wt_missing = root.join("wt-missing");
    let wt_corrupt = root.join("wt-corrupt");
    let wt_dir = root.join("wt-dir");
    add_worktree(&main, &wt_good, "task/good");
    add_worktree(&main, &wt_missing, "task/no-reg");
    add_worktree(&main, &wt_corrupt, "task/bad-reg");
    add_worktree(&main, &wt_dir, "task/dir-reg");

    // wt_good has an extra uncommitted entry 15.
    let mut cat_good = std::fs::read_to_string(wt_good.join("docs/references.md")).unwrap();
    cat_good.push_str(&catalogue_entry(
        15,
        "Good Worktree Paper",
        "DOI: 10.5555/good.15. ",
        "https://doi.org/10.5555/good.15",
    ));
    std::fs::write(wt_good.join("docs/references.md"), &cat_good).unwrap();
    assert!(papers(&wt_good, &["registry", "build"]).status.success());

    // wt_missing: registry file removed.
    std::fs::remove_file(wt_missing.join("docs/references.jsonl")).unwrap();
    // wt_corrupt: invalid JSONL in registry file.
    std::fs::write(
        wt_corrupt.join("docs/references.jsonl"),
        "{not valid json\n",
    )
    .unwrap();
    // wt_dir: registry path replaced with a directory (unreadable as file).
    std::fs::remove_file(wt_dir.join("docs/references.jsonl")).unwrap();
    std::fs::create_dir(wt_dir.join("docs/references.jsonl")).unwrap();

    // 1. `papers next --peek` succeeds, prints 16 (counting wt_good's 15), and emits notices.
    let next_out = papers(&main, &["next", "--peek"]);
    assert!(
        next_out.status.success(),
        "next stderr: {}",
        String::from_utf8_lossy(&next_out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&next_out.stdout).trim(), "16");
    let next_err = String::from_utf8_lossy(&next_out.stderr);
    for branch in ["task/no-reg", "task/bad-reg", "task/dir-reg"] {
        assert!(
            next_err.contains(branch) && next_err.contains("note:"),
            "expected skip notice for {branch} in stderr:\n{next_err}"
        );
    }

    // 2. `papers seen` succeeds, finds wt_good's DOI, and emits notices.
    let seen_out = papers(&main, &["seen", "10.5555/good.15"]);
    assert!(
        seen_out.status.success(),
        "seen stderr: {}",
        String::from_utf8_lossy(&seen_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&seen_out.stdout).trim(),
        "15\tworktree:task/good\tdoi"
    );
    let seen_err = String::from_utf8_lossy(&seen_out.stderr);
    for branch in ["task/no-reg", "task/bad-reg", "task/dir-reg"] {
        assert!(
            seen_err.contains(branch) && seen_err.contains("note:"),
            "expected skip notice for {branch} in stderr:\n{seen_err}"
        );
    }

    // 3. `papers registry check` succeeds and emits notices.
    let check_out = papers(&main, &["registry", "check", "--format", "jsonl"]);
    assert!(
        check_out.status.success(),
        "check stderr: {}",
        String::from_utf8_lossy(&check_out.stderr)
    );
    let check_err = String::from_utf8_lossy(&check_out.stderr);
    for branch in ["task/no-reg", "task/bad-reg", "task/dir-reg"] {
        assert!(
            check_err.contains(branch) && check_err.contains("note:"),
            "expected skip notice for {branch} in stderr:\n{check_err}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}
