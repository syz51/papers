//! `papers card` with a stand-in for official `agy`: the switch, the call,
//! the checks, the gate, the stored card and its stale report.

use std::path::PathBuf;
use std::process::{Command, Output};

use sha2::{Digest, Sha256};

const TEXT: &str = "A Synthetic Title\n\nAbstract\nWe train a parser on the Penn Treebank and reach an F1\nof 92.4 on section 23, which beats the baseline by 1.2 points.\nThe method fails on long sentences with more than forty words.\n";

/// Stands in for `agy`: records its arguments, working directory and
/// standard input, then prints `reply.jsonl` and exits with the code in
/// `exit-code`, else 0.
const STUB: &str = r#"#!/bin/sh
PATH="${PATH:+$PATH:}/usr/bin:/bin"
export PATH
dir=$(dirname "$0")
for a in "$@"; do printf '%s\n' "$a"; done > "$dir/args"
pwd > "$dir/cwd"
ls -A | wc -l | tr -d ' ' > "$dir/cwd-entries"
cat > "$dir/stdin"
echo call >> "$dir/calls"
cat "$dir/reply.jsonl" 2>/dev/null
exit "$(cat "$dir/exit-code" 2>/dev/null || echo 0)"
"#;

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

struct Project {
    dir: PathBuf,
}

/// Entry 4 with a plain text; `cards` is the switch.
fn project(name: &str, cards: bool) -> Project {
    let dir = std::env::temp_dir().join(format!("papers-card-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("sources/text")).unwrap();
    std::fs::write(dir.join("agy.sh"), STUB).unwrap();
    std::fs::write(
        dir.join("research.toml"),
        format!(
            "[papers]\nregistry = \"refs.jsonl\"\ncards = {cards}\ncard_command = [\"sh\", \"{}\"]\n",
            dir.join("agy.sh").display()
        ),
    )
    .unwrap();
    let text = format!(
        r#"{{"path":"sources/text/4.txt","sha256":"{}","origin":"https://example.org/4.pdf","extraction":"plain"}}"#,
        sha256(TEXT.as_bytes())
    );
    std::fs::write(
        dir.join("refs.jsonl"),
        format!(
            r#"{{"schema":"rf.reference/1","key":"4","type":"paper","title":"A Synthetic Title","authors":["Ann Lee"],"year":2026,"venue":null,"ids":{{"doi":null,"arxiv":null,"dblp":null,"openalex":null,"url":null}},"version":null,"accessed":null,"depth":null,"texts":[{text}],"duplicate_of":null,"source":null,"verified":null}}"#
        ) + "\n",
    )
    .unwrap();
    std::fs::write(dir.join("sources/text/4.txt"), TEXT).unwrap();
    Project { dir }
}

/// An official `agy --output-format stream-json` NDJSON reply with `good`
/// items whose quotes are found and whose numbers are in them, one item with a
/// number absent from its quote, and `bad` items whose quotes are not in the
/// text.
fn reply(good: usize, bad: usize) -> String {
    let mut items = Vec::new();
    for _ in 0..good {
        items.push(serde_json::json!({"field":"result","value":"A parser reaches an F1 of 92.4 on section 23.","quote":"train a parser on the Penn Treebank and reach an F1 of 92.4 on section 23"}));
    }
    items.push(serde_json::json!({"field":"result","value":"The parser beats the baseline by 3.5 points.","quote":"which beats the baseline by 1.2 points. The method fails on long sentences"}));
    for _ in 0..bad {
        items.push(serde_json::json!({"field":"limit","value":"It fails on long texts.","quote":"The method fails on very long documents and on sentences alike"}));
    }
    let init = serde_json::json!({
        "event": "init",
        "conversation_id": "conv-1",
        "init": {"model": "gemini-4-neon", "permission_mode": "strict"}
    });
    let finish = serde_json::json!({
        "event": "step_update",
        "step_update": {"conversation_id": "conv-1", "step_index": 1, "state": "DONE", "step_type": "finish"}
    });
    let result = serde_json::json!({
        "event": "result",
        "result": {
            "conversation_id": "conv-1",
            "status": "SUCCESS",
            "response": serde_json::json!({"items": items}).to_string(),
            "duration_seconds": 1.2,
            "num_turns": 1,
            "structured_output": {"items": items},
            "usage": {
                "input_tokens": 110,
                "output_tokens": 500,
                "thinking_tokens": 64,
                "cache_read_tokens": 1000,
                "total_tokens": 610
            }
        }
    });
    format!("{init}\n{finish}\n{result}\n")
}

fn preflight_reply(input_tokens: u64, cache_read_tokens: u64) -> String {
    let result = serde_json::json!({
        "event": "result",
        "result": {
            "conversation_id": "conv-pf",
            "status": "SUCCESS",
            "response": "{\"items\":[]}",
            "num_turns": 1,
            "structured_output": {"items": []},
            "usage": {
                "input_tokens": input_tokens,
                "output_tokens": 12,
                "cache_read_tokens": cache_read_tokens
            }
        }
    });
    format!("{result}\n")
}

impl Project {
    fn papers(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_papers"))
            .args(args)
            .current_dir(&self.dir)
            .output()
            .expect("run papers")
    }

    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.join(path)).ok()
    }

    fn calls(&self) -> usize {
        self.read("calls").map_or(0, |c| c.lines().count())
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn shown(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn cards_are_off_unless_switched_on() {
    let p = project("off", false);
    std::fs::write(p.dir.join("reply.jsonl"), reply(9, 0)).unwrap();
    let out = p.papers(&["card", "--key", "4"]);
    assert_eq!(out.status.code(), Some(2), "{}", shown(&out));
    assert!(shown(&out).contains("cards = true"), "{}", shown(&out));
    assert_eq!(p.calls(), 0);
    assert!(p.read("sources/cards/4.json").is_none());
}

#[test]
fn a_card_keeps_checked_items_and_counts_the_dropped() {
    let p = project("card", true);
    std::fs::write(p.dir.join("reply.jsonl"), reply(9, 0)).unwrap();
    let out = p.papers(&["card", "--key", "4"]);
    assert!(out.status.success(), "{}", shown(&out));
    assert_eq!(p.calls(), 1);

    // The call: one official `agy` stream-json user event holding the prompt
    // and paper text on stdin, strict tool-deny settings, in an empty dir.
    let stdin_line = p.read("stdin").unwrap();
    let stdin_json: serde_json::Value = serde_json::from_str(stdin_line.trim()).unwrap();
    assert_eq!(stdin_json["event"], "user");
    let content = stdin_json["message"]["content"].as_str().unwrap();
    assert!(content.contains("Every number in the value must also appear in the quote"));
    assert!(content.contains("<paper_text>"));
    assert!(content.contains(TEXT));

    let args = p.read("args").unwrap();
    let args: Vec<&str> = args.lines().collect();
    for want in ["--disable-slash-commands", "gemini-4-neon"] {
        assert!(args.contains(&want), "{want} missing from {args:?}");
    }
    assert!(
        !args.contains(&"--effort"),
        "should not override effort: {args:?}"
    );
    let after = |flag: &str| args[args.iter().position(|a| *a == flag).unwrap() + 1];
    assert_eq!(after("--input-format"), "stream-json");
    assert_eq!(after("--output-format"), "stream-json");
    assert_eq!(after("--print-timeout"), "1200s");
    let settings: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(after("--settings")).unwrap()).unwrap();
    assert_eq!(settings["toolPermission"], "strict");
    assert_eq!(settings["allowNonWorkspaceAccess"], false);
    assert!(
        settings["permissions"]["deny"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "command(*)")
    );
    let schema: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(after("--json-schema")).unwrap()).unwrap();
    assert_eq!(schema["required"], serde_json::json!(["items"]));
    assert_eq!(p.read("cwd-entries").unwrap().trim(), "0");
    assert!(
        p.read("cwd")
            .unwrap()
            .trim()
            .ends_with(".research/papers/card-cwd")
    );

    let card: serde_json::Value =
        serde_json::from_str(&p.read("sources/cards/4.json").unwrap()).unwrap();
    assert_eq!(card["schema"], "rf.paper-card/1");
    assert_eq!(card["key"], "4");
    assert_eq!(card["class"], "generated");
    assert_eq!(card["text"]["path"], "sources/text/4.txt");
    assert_eq!(card["text"]["sha256"], sha256(TEXT.as_bytes()));
    assert_eq!(card["model"], "gemini-4-neon");
    assert_eq!(card["checker"], "claimcheck 0.17.1");
    assert_eq!(card["usage"]["input_tokens"], 1110);
    assert_eq!(card["usage"]["output_tokens"], 500);
    assert!(card["usage"].get("cost_usd").is_none());
    assert_eq!(card["written"], 10);
    assert_eq!(card["dropped"], 1);
    assert_eq!(card["dropped_by"]["number"], 1);
    let items = card["items"].as_array().unwrap();
    assert_eq!(items.len(), 9);
    assert_eq!(items[0]["lines"], serde_json::json!([4, 5]));
    assert!(
        !std::fs::read_dir(p.dir.join("sources/cards"))
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().ends_with(".tmp")),
        "no staged temporary files left in sources/cards"
    );
    let replies: Vec<_> = std::fs::read_dir(p.dir.join(".research/papers/card-replies"))
        .unwrap()
        .collect();
    assert_eq!(replies.len(), 1);

    // Same text, prompt and model: no second call.
    let out = p.papers(&["card", "--key", "4"]);
    assert!(out.status.success(), "{}", shown(&out));
    assert!(shown(&out).contains("already have sources/cards/4.json"));
    assert_eq!(p.calls(), 1);

    // A saved reply is checked again without a call, and nothing is stored.
    let saved = replies[0].as_ref().unwrap().path();
    let before = p.read("sources/cards/4.json").unwrap();
    let out = p.papers(&["card", "--key", "4", "--reply", saved.to_str().unwrap()]);
    assert!(out.status.success(), "{}", shown(&out));
    assert!(
        shown(&out).contains("kept 9 of 10 items"),
        "{}",
        shown(&out)
    );
    assert!(shown(&out).contains("not stored: a saved reply is only checked"));
    assert_eq!(p.calls(), 1);
    assert_eq!(p.read("sources/cards/4.json").unwrap(), before);
}

#[test]
fn a_card_that_keeps_under_eighty_percent_is_not_stored() {
    let p = project("gate", true);
    // 7 found, 1 with a number absent from its quote, 2 not found: 70% kept.
    std::fs::write(p.dir.join("reply.jsonl"), reply(7, 2)).unwrap();
    let out = p.papers(&["card", "--key", "4"]);
    assert_eq!(out.status.code(), Some(1), "{}", shown(&out));
    let text = shown(&out);
    assert!(text.contains("kept 7 of 10 items"), "{text}");
    assert!(
        text.contains("suspected text-extraction fault in sources/text/4.txt"),
        "{text}"
    );
    assert!(p.read("sources/cards/4.json").is_none());
    assert!(
        p.dir
            .join("sources/cards")
            .read_dir()
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .all(|entry| !entry.file_name().to_string_lossy().ends_with(".tmp")),
        "no staged temporary files left in sources/cards"
    );
    // The raw reply is kept all the same.
    assert_eq!(
        std::fs::read_dir(p.dir.join(".research/papers/card-replies"))
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn registry_check_reports_a_stale_card() {
    let p = project("stale", true);
    std::fs::write(p.dir.join("reply.jsonl"), reply(9, 0)).unwrap();
    let out = p.papers(&["card", "--key", "4"]);
    assert!(out.status.success(), "{}", shown(&out));
    let stale = || {
        let out = p.papers(&["registry", "check", "--format", "jsonl"]);
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter(|l| l.contains("derivative-stale") && l.contains("cards/4.json"))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(stale(), Vec::<String>::new());
    std::fs::write(p.dir.join("sources/text/4.txt"), "Another text.\n").unwrap();
    let found = stale();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains("papers card --key 4 --force"),
        "{found:?}"
    );
}

#[test]
fn a_stale_docling_card_is_made_again_from_the_docling_text() {
    let p = project("stale-docling", true);
    std::fs::write(p.dir.join("reply.jsonl"), reply(9, 0)).unwrap();
    std::fs::write(p.dir.join("sources/text/4.docling.md"), TEXT).unwrap();
    let refs = p.read("refs.jsonl").unwrap();
    let docling = format!(
        r#",{{"path":"sources/text/4.docling.md","sha256":"{}","origin":"https://example.org/4.pdf","extraction":"docling"}}]"#,
        sha256(TEXT.as_bytes())
    );
    std::fs::write(
        p.dir.join("refs.jsonl"),
        refs.replacen("}],", &format!("}}{docling},"), 1),
    )
    .unwrap();
    let out = p.papers(&["card", "--key", "4", "--docling"]);
    assert!(out.status.success(), "{}", shown(&out));
    let card: serde_json::Value =
        serde_json::from_str(&p.read("sources/cards/4.json").unwrap()).unwrap();
    assert_eq!(card["text"]["path"], "sources/text/4.docling.md");
    std::fs::write(p.dir.join("sources/text/4.docling.md"), "Another text.\n").unwrap();
    let out = p.papers(&["registry", "check", "--format", "jsonl"]);
    let found: Vec<String> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter(|l| l.contains("derivative-stale") && l.contains("cards/4.json"))
        .map(str::to_owned)
        .collect();
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains("papers card --key 4 --force --docling"),
        "{found:?}"
    );
}

#[test]
fn preflight_runs_the_card_flags_through_the_command_and_checks_cap_and_exit() {
    let p = project("preflight", true);
    std::fs::write(p.dir.join("reply.jsonl"), preflight_reply(500, 1000)).unwrap();
    let out = p.papers(&["card", "--preflight"]);
    assert_eq!(out.status.code(), Some(0), "{}", shown(&out));
    assert!(
        shown(&out).contains("preflight passed (tokens in 1500 out 12)"),
        "{}",
        shown(&out)
    );
    let args: Vec<String> = p.read("args").unwrap().lines().map(String::from).collect();
    let after = |flag: &str| args[args.iter().position(|a| a == flag).unwrap() + 1].as_str();
    assert_eq!(after("--input-format"), "stream-json");
    assert_eq!(after("--output-format"), "stream-json");
    assert_eq!(after("--model"), "gemini-4-neon");
    assert_eq!(after("--print-timeout"), "300s");
    assert!(after("--settings").contains("card-settings-"));
    assert!(after("--json-schema").contains("card-schema-"));
    assert!(p.read("cwd").unwrap().trim().ends_with("card-cwd"));
    assert_eq!(p.read("cwd-entries").unwrap().trim(), "0");
    let stdin_json: serde_json::Value =
        serde_json::from_str(p.read("stdin").unwrap().trim()).unwrap();
    assert!(
        stdin_json["message"]["content"]
            .as_str()
            .unwrap()
            .contains("Preflight canary")
    );
    assert!(p.read("sources/cards/4.json").is_none());

    // Default cap (20000) fails preflight when input_tokens exceed it.
    std::fs::write(p.dir.join("reply.jsonl"), preflight_reply(10_000, 15_000)).unwrap();
    let out = p.papers(&["card", "--preflight"]);
    assert_eq!(out.status.code(), Some(2), "{}", shown(&out));
    assert!(
        shown(&out).contains("exceeded cap 20000"),
        "{}",
        shown(&out)
    );
    assert!(shown(&out).contains("start no cards"), "{}", shown(&out));

    // Zero/missing input token usage fails preflight closed.
    std::fs::write(p.dir.join("reply.jsonl"), preflight_reply(0, 0)).unwrap();
    let out = p.papers(&["card", "--preflight"]);
    assert_eq!(out.status.code(), Some(2), "{}", shown(&out));
    assert!(
        shown(&out).contains("no input token usage"),
        "{}",
        shown(&out)
    );

    // Explicit --cap fails preflight when input_tokens exceed the cap.
    std::fs::write(p.dir.join("reply.jsonl"), preflight_reply(500, 1000)).unwrap();
    let out = p.papers(&["card", "--preflight", "--cap", "1000"]);
    assert_eq!(out.status.code(), Some(2), "{}", shown(&out));
    assert!(shown(&out).contains("exceeded cap 1000"), "{}", shown(&out));
    assert!(shown(&out).contains("start no cards"), "{}", shown(&out));

    // A nonzero exit fails preflight.
    std::fs::write(p.dir.join("exit-code"), "4").unwrap();
    let out = p.papers(&["card", "--preflight"]);
    assert_eq!(out.status.code(), Some(2), "{}", shown(&out));
    assert!(shown(&out).contains("exit status: 4"), "{}", shown(&out));
    assert!(shown(&out).contains("start no cards"), "{}", shown(&out));
    assert_eq!(p.calls(), 5);
}

#[test]
fn preflight_takes_no_key_and_cap_needs_preflight() {
    let p = project("preflight-args", true);
    let out = p.papers(&["card", "--preflight", "--key", "4"]);
    assert_eq!(out.status.code(), Some(2), "{}", shown(&out));
    let out = p.papers(&["card", "--key", "4", "--cap", "10"]);
    assert_eq!(out.status.code(), Some(2), "{}", shown(&out));
    let out = p.papers(&["card"]);
    assert_eq!(out.status.code(), Some(2), "{}", shown(&out));
    assert_eq!(p.calls(), 0);
}

#[test]
fn preflight_needs_cards_switched_on() {
    let p = project("preflight-off", false);
    let out = p.papers(&["card", "--preflight"]);
    assert_eq!(out.status.code(), Some(2), "{}", shown(&out));
    assert!(shown(&out).contains("cards = true"), "{}", shown(&out));
    assert_eq!(p.calls(), 0);
}

#[cfg(unix)]
#[test]
fn default_card_command_uses_agy_and_falls_back_to_home_local_bin() {
    use std::os::unix::fs::PermissionsExt;

    let p = project("default-agy", true);
    std::fs::write(
        p.dir.join("research.toml"),
        "[papers]\nregistry = \"refs.jsonl\"\ncards = true\n",
    )
    .unwrap();

    // Put an executable stub at $HOME/.local/bin/agy and point PATH at an
    // empty directory (not /usr/bin:/bin, which may hold a system `agy`),
    // so papers must resolve the ~/.local/bin/agy fallback automatically.
    let empty_bin = p.dir.join("empty-bin");
    std::fs::create_dir_all(&empty_bin).unwrap();
    let home = p.dir.join("fake-home");
    let local_bin = home.join(".local/bin");
    std::fs::create_dir_all(&local_bin).unwrap();
    let stub = local_bin.join("agy");
    std::fs::write(&stub, STUB).unwrap();
    let mut perms = std::fs::metadata(&stub).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&stub, perms).unwrap();
    std::fs::write(local_bin.join("reply.jsonl"), reply(9, 0)).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_papers"))
        .args(["card", "--key", "4"])
        .current_dir(&p.dir)
        .env("HOME", &home)
        .env("PATH", &empty_bin)
        .output()
        .expect("run papers");
    assert!(out.status.success(), "{}", shown(&out));
    let card: serde_json::Value =
        serde_json::from_str(&p.read("sources/cards/4.json").unwrap()).unwrap();
    assert_eq!(card["model"], "gemini-4-neon");
    assert_eq!(card["items"].as_array().unwrap().len(), 9);
    let args = std::fs::read_to_string(local_bin.join("args")).unwrap();
    let args_vec: Vec<&str> = args.lines().collect();
    assert!(args_vec.contains(&"gemini-4-neon"), "{args}");
    let timeout_pos = args_vec
        .iter()
        .position(|a| *a == "--print-timeout")
        .unwrap();
    assert_eq!(args_vec[timeout_pos + 1], "1200s");

    // Relative/empty PATH segment pointing at a cwd executable must not shadow
    // the $HOME/.local/bin/agy fallback (since card calls run in card-cwd).
    let cwd_stub = p.dir.join("agy");
    std::fs::write(&cwd_stub, "#!/bin/sh\nexit 99\n").unwrap();
    let mut perms = std::fs::metadata(&cwd_stub).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&cwd_stub, perms).unwrap();
    std::fs::write(local_bin.join("reply.jsonl"), preflight_reply(100, 200)).unwrap();
    let relative_path =
        std::env::join_paths([std::path::Path::new(""), empty_bin.as_path()]).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_papers"))
        .args(["card", "--preflight"])
        .current_dir(&p.dir)
        .env("HOME", &home)
        .env("PATH", &relative_path)
        .output()
        .expect("run papers");
    assert!(out.status.success(), "{}", shown(&out));
    let args = std::fs::read_to_string(local_bin.join("args")).unwrap();
    let args_vec: Vec<&str> = args.lines().collect();
    let timeout_pos = args_vec
        .iter()
        .position(|a| *a == "--print-timeout")
        .unwrap();
    assert_eq!(args_vec[timeout_pos + 1], "300s");
}

#[cfg(unix)]
#[test]
fn legacy_claude_config_key_and_tilde_expansion_still_work() {
    use std::os::unix::fs::PermissionsExt;

    let p = project("legacy-tilde", true);
    let empty_bin = p.dir.join("empty-bin");
    std::fs::create_dir_all(&empty_bin).unwrap();
    let home = p.dir.join("fake-home");
    let bin = home.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let stub = bin.join("custom-agy");
    std::fs::write(&stub, STUB).unwrap();
    let mut perms = std::fs::metadata(&stub).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&stub, perms).unwrap();
    std::fs::write(bin.join("reply.jsonl"), reply(9, 0)).unwrap();

    std::fs::write(
        p.dir.join("research.toml"),
        "[papers]\nregistry = \"refs.jsonl\"\ncards = true\nclaude = [\"~/.local/bin/custom-agy\"]\n",
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_papers"))
        .args(["card", "--key", "4"])
        .current_dir(&p.dir)
        .env("HOME", &home)
        .env("PATH", &empty_bin)
        .output()
        .expect("run papers");
    assert!(out.status.success(), "{}", shown(&out));
    let card: serde_json::Value =
        serde_json::from_str(&p.read("sources/cards/4.json").unwrap()).unwrap();
    assert_eq!(card["model"], "gemini-4-neon");
}
