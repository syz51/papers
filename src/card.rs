//! `papers card`: a paper card (`rf.paper-card/1`, DR043, DR051). One headless
//! model call (default: Gemini 4 Neon via official Antigravity CLI `agy`) reads
//! a paper's local text, with the card prompt as its instructions, and writes
//! items of `field`, `value` and `quote`. Each item is then checked with
//! claimcheck's text forms, and no model takes part:
//!
//! - the quote has at least [`MIN_WORDS`] words;
//! - the quote is one contiguous passage of the text, as claimcheck matches a
//!   quotation (normalised, not cutting a word or number), which gives its
//!   raw line range;
//! - every number in the value occurs in the quote, as claimcheck matches
//!   numbers, unless it is part of a name ([`missing_numbers`]).
//!
//! An item that fails is dropped and counted. A card that keeps less than
//! [`MIN_KEPT_PERCENT`] of its items is not stored. When quotes were not found,
//! the text is a suspected extraction fault; when most drops are numbers, or
//! the reply has no items, the reply is at fault ([`refusal`]).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use claimcheck::normalize;
use claimcheck::numbers;
use claimcheck::source::IndexedText;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Config;
use crate::registry::{self, Extraction};
use crate::text::words;
use crate::{derivative, finding, http, pdf};

pub const SCHEMA: &str = "rf.paper-card/1";
/// The system prompt of the call.
pub const PROMPT: &str = include_str!("card_prompt.md");
/// The JSON schema the reply must follow (`--json-schema`).
pub const REPLY_SCHEMA: &str = include_str!("card_schema.json");
/// The fields an item may have.
pub const FIELDS: [&str; 6] = ["task", "dataset", "method", "metric", "result", "limit"];
/// The fewest words a quote may have.
pub const MIN_WORDS: usize = 8;
/// The smallest share of items, in percent, a card must keep to be stored.
pub const MIN_KEPT_PERCENT: usize = 80;
/// The quote and number checks: claimcheck's text forms, as a library.
pub const CHECKER: &str = "claimcheck 0.17.1";
/// Official Antigravity CLI `--settings` JSON denying all file, URL, shell,
/// and MCP tools so the card call operates only on the supplied text.
const SETTINGS_JSON: &str = r#"{"toolPermission":"strict","allowNonWorkspaceAccess":false,"permissions":{"deny":["read_file(*)","write_file(*)","read_url(*)","execute_url(*)","download_url(*)","command(*)","mcp(*)"]}}"#;
/// Default prompt-token cap enforced by `papers card --preflight` (including
/// cached input tokens). Measured on 2026-11-29 with official `agy` 1.5.19 on
/// `gemini-4-neon`, a clean preflight used ~13,921 input tokens (`agy`'s
/// built-in harness prompt plus `card_prompt.md` and `card_schema.json`).
/// Raise it when the prompt, schema, or `agy` baseline grows.
pub const PREFLIGHT_CAP: u32 = 20_000;
/// The longest the preflight's canary call may take.
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// The longest a call may take.
const TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// The most a call may print.
const MAX_REPLY: u64 = 16 << 20;

/// Why a card under [`MIN_KEPT_PERCENT`] is not stored, by its main cause.
/// A reply without items is at fault. Quotes not found in the text, when they
/// are at least half of the drops, point at the extraction; the other drops
/// break the prompt's rules and point at the reply. `docling`: the card was
/// made from the entry's Docling text, so another Docling read is no cure.
pub fn refusal(dropped: &Dropped, path: &str, key: &str, docling: bool) -> String {
    let again = format!(
        "papers card --key {key}{} --force",
        if docling { " --docling" } else { "" }
    );
    if dropped.total() == 0 {
        return format!(
            "not stored: the reply has no items, a fault of the reply, not of {path} (try {again})"
        );
    }
    let head = format!("not stored: the card keeps under {MIN_KEPT_PERCENT}% of its items");
    let reply = dropped.number + dropped.short + dropped.field;
    if dropped.not_found < reply {
        format!(
            "{head}; most dropped items break the prompt's rules (number not in quote {}, quote under {MIN_WORDS} words {}, unknown field {}), a fault of the reply, not of {path} (try {again})",
            dropped.number, dropped.short, dropped.field
        )
    } else if docling {
        format!(
            "{head}; suspected text-extraction fault in {path}, which is already the Docling text: check that its PDF is this paper (papers read <URL> --key {key} --extraction docling --record reads one you have checked)"
        )
    } else {
        format!(
            "{head}; suspected text-extraction fault in {path} (try papers read --key {key} --extraction docling --record, then papers card --key {key} --docling)"
        )
    }
}

/// An item as the model wrote it.
#[derive(Debug, Clone, Deserialize)]
pub struct Written {
    pub field: String,
    pub value: String,
    pub quote: String,
}

/// A kept item: its quote was found at raw lines `lines` (1-based, inclusive).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub field: String,
    pub value: String,
    pub quote: String,
    pub lines: [usize; 2],
}

/// Why items were dropped, as counts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Dropped {
    /// The field is not one of [`FIELDS`].
    pub field: usize,
    /// The quote has fewer than [`MIN_WORDS`] words.
    pub short: usize,
    /// The quote is not a contiguous passage of the text.
    pub not_found: usize,
    /// The value has a number that its quote lacks.
    pub number: usize,
}

impl Dropped {
    pub fn total(&self) -> usize {
        self.field + self.short + self.not_found + self.number
    }
}

/// The items kept and the counts of those dropped.
#[derive(Debug, Default, PartialEq)]
pub struct Checked {
    pub kept: Vec<Item>,
    pub dropped: Dropped,
    /// One line per dropped item: the reason, the field and the value.
    pub why: Vec<String>,
}

impl Checked {
    pub fn written(&self) -> usize {
        self.kept.len() + self.dropped.total()
    }

    /// Whether the card keeps at least [`MIN_KEPT_PERCENT`] of its items.
    pub fn usable(&self) -> bool {
        self.written() > 0 && self.kept.len() * 100 >= self.written() * MIN_KEPT_PERCENT
    }
}

/// The text a card was checked against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CardText {
    pub path: String,
    pub sha256: String,
}

/// Tokens and cost of the call, as the card command reported them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    /// Input tokens, cached ones included.
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

/// A paper card, `rf.paper-card/1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Card {
    pub schema: String,
    pub key: String,
    /// Always `generated`: a card is never a source; a claim cites the paper.
    pub class: String,
    pub text: CardText,
    pub model: String,
    pub created: String,
    pub prompt_sha256: String,
    pub checker: String,
    pub usage: Usage,
    pub items: Vec<Item>,
    /// Items the model wrote.
    pub written: usize,
    /// Items dropped, and why.
    pub dropped: usize,
    pub dropped_by: Dropped,
}

/// Where the card of entry `key` goes.
pub fn path(config: &Config, key: &str) -> PathBuf {
    config.card_dir.join(format!("{key}.json"))
}

/// The raw line range of `quote` in `text`: its first occurrence as one
/// contiguous passage, compared as claimcheck compares a quotation.
pub fn locate(text: &IndexedText, quote: &str) -> Option<[usize; 2]> {
    let (skel, _) = normalize::skeleton(&normalize::normalize_str(quote));
    // claimcheck ignores quotation segments this short.
    if skel.len() < 4 {
        return None;
    }
    let needle: String = skel.iter().collect();
    let at = text.find_bounded(&needle, 0)?;
    let (start, end) = text.skel_span(at, at + skel.len());
    Some([text.line_of(start), text.line_of(end - 1)])
}

/// The numbers of `value` that `quote` lacks, as written in `value`. A number
/// that is part of a name is not a figure and is not checked: one in a word
/// that starts with a letter (`F1`, `GPT-4o`, `Llama-2`, `recall@5`, `top-1`,
/// `Qwen-2.5-14B`), one followed by `-` and a capital (`10-K`), one joined to a
/// capitalised word of at least five letters (`2WikiMultiHopQA`), and a dotted
/// identifier. A word is a run of letters, digits, `.`, `-` and `@`. Figures
/// joined to a word (`7-point`, `5-fold`, `200ms`) or to a unit (`200MB`,
/// `3D`, `50Hz`, `8Gb`, `10Mbps`) are checked.
///
/// A number that the quote lacks is also kept when its [`name_phrase`]
/// (`S&P 500`, `Stage 3`, `Claude 3.5`, `ViT-B/32`, `3-gram`) occurs in
/// `text` as written, apart from white space ([`written_in`]).
pub fn missing_numbers(value: &str, quote: &str, text: &IndexedText) -> Vec<String> {
    let chars: Vec<char> = normalize::normalize_str(value)
        .iter()
        .map(|n| n.c)
        .collect();
    let name = |t: &numbers::NumTok| {
        let first = chars[..t.start]
            .iter()
            .rposition(|c| !in_word(*c))
            .map_or(0, |i| i + 1);
        chars[first].is_alphabetic()
            || (chars.get(t.end) == Some(&'-')
                && chars.get(t.end + 1).is_some_and(|c| c.is_uppercase()))
            || (chars.get(t.end).is_some_and(|c| c.is_uppercase())
                && chars.get(t.end + 1).is_some_and(|c| c.is_lowercase())
                && chars[t.end..]
                    .iter()
                    .take_while(|c| c.is_alphabetic())
                    .count()
                    >= 5)
    };
    let quote = IndexedText::new(quote.to_owned());
    numbers::scan(&chars)
        .into_iter()
        .filter(|t| !(t.dotted || name(t)))
        .filter(|t| !t.lookup_keys().iter().any(|k| quote.has_number(k)))
        .filter(|t| name_phrase(&chars, t).is_none_or(|phrase| !written_in(text, &phrase)))
        .map(|t| chars[t.start..t.end].iter().collect())
        .collect()
}

/// Whether `c` belongs to a word: a letter, a digit, `.`, `-` or `@`.
fn in_word(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '.' | '-' | '@')
}

/// Whether `phrase` occurs in `text` as written: found as a quote is, and the
/// passage then has the same characters, case and marks, apart from white
/// space. So `Stage 3` is not found in `stage. 3`, nor `Accuracy 81` in
/// `Accuracy: 81`.
fn written_in(text: &IndexedText, phrase: &str) -> bool {
    let solid = |s: &str| -> Vec<char> {
        normalize::normalize_str(s)
            .iter()
            .map(|n| n.c)
            .filter(|c| !c.is_whitespace())
            .collect()
    };
    let want = solid(phrase);
    let needle = normalize::skeleton_str(phrase);
    let len = needle.chars().count();
    let mut from = 0;
    while let Some(at) = text.find_bounded(&needle, from) {
        let (start, end) = text.skel_span(at, at + len);
        if solid(&text.text[start..end]) == want {
            return true;
        }
        from = at + 1;
    }
    false
}

/// Capitalised words that start a figure, not a name (`In 2020`, `Top 20`).
const NOT_NAMES: &[&str] = &[
    "a", "about", "after", "all", "almost", "an", "and", "around", "at", "before", "below",
    "between", "by", "each", "every", "for", "from", "in", "nearly", "of", "on", "only", "or",
    "over", "since", "than", "the", "to", "top", "under", "until", "up", "with", "within",
];

/// Metric words: a number after one is a score, not a name (`BLEU 28`,
/// `ROUGE-L 41`, `Accuracy 81`). A metric with a digit (`F1`) is no name word.
const METRICS: &[&str] = &[
    "acc",
    "accuracy",
    "ap",
    "auc",
    "auprc",
    "auroc",
    "bertscore",
    "bleu",
    "cer",
    "chrf",
    "cider",
    "comet",
    "elo",
    "em",
    "f-measure",
    "f-score",
    "fid",
    "hits",
    "iou",
    "kappa",
    "kendall",
    "lpips",
    "mae",
    "map",
    "match",
    "meteor",
    "miou",
    "mrr",
    "mse",
    "ndcg",
    "pearson",
    "perplexity",
    "ppl",
    "precision",
    "psnr",
    "recall",
    "rmse",
    "rouge",
    "sacrebleu",
    "score",
    "spearman",
    "spice",
    "ssim",
    "ter",
    "wer",
];

/// The name that number `t` of `chars` may be part of, as written: the number
/// joined to `-gram` (`3-gram`), or a name word and the number (`S&P 500`,
/// `Stage 3`, `Claude 3.5`, `Qwen 2.5 7B`, `ViT-B/32`, `DEF 14A`). The name
/// word comes just before the number, joined to it by a mark or one or more
/// spaces, past at most one other number. It holds a letter and no digit, and
/// a capital, unless it is a common word (`In`, `Top`), or a mark `&`, `/`,
/// `+` or `_` (`S&P`). A lowercase word (`top 20`, `reaches 92.4`,
/// `zero-shot 45`), a word that ends a clause (`Accuracy: 92.4`) and a word
/// glued by another mark (`B=256`, `US$5`) are not names. Nor is a number
/// after a metric word (`BLEU 28`, `Accuracy 81`), a percentage, or a decimal
/// with two or more digits before the point (`BLEU 28.4`): a name's number is
/// a whole number or a version (`3.5`, `2.0`).
fn name_phrase(chars: &[char], t: &numbers::NumTok) -> Option<String> {
    let whole = chars[t.start..t.end]
        .iter()
        .take_while(|c| **c != '.')
        .filter(|c| c.is_ascii_digit())
        .count();
    if t.percent || (t.decimal && whole > 1) {
        return None;
    }
    let mut end = t.end + chars[t.end..].iter().take_while(|c| in_word(**c)).count();
    while end > t.end && matches!(chars[end - 1], '.' | '-') {
        end -= 1;
    }
    let phrase = |start: usize| Some(chars[start..end].iter().collect());
    if chars[t.end..].starts_with(&['-', 'g', 'r', 'a', 'm']) {
        return phrase(t.start);
    }
    let gap = |c: char| c == ' ' || c == '\t';
    let opening = |c: char| matches!(c, '(' | '[' | '{' | '"' | '\'' | '“' | '‘');
    let mut word_end = t.start;
    let mut skipped = false;
    let mut word_start = loop {
        let run = chars[..word_end]
            .iter()
            .rev()
            .take_while(|c| !c.is_whitespace())
            .count();
        if run == 0 {
            // The number or a skipped number stands alone: step over the
            // spaces before it, on the same line.
            let spaces = chars[..word_end]
                .iter()
                .rev()
                .take_while(|c| gap(**c))
                .count();
            if spaces == 0 {
                return None;
            }
            word_end -= spaces;
            continue;
        }
        let start = word_end - run;
        let word = &chars[start..word_end];
        if word.iter().any(|c| c.is_alphabetic()) {
            break start;
        }
        // One number such as `2.5` in `Qwen 2.5 7B` may stand between.
        if skipped || word_end == t.start || !word.iter().all(|c| c.is_ascii_digit() || *c == '.') {
            return None;
        }
        skipped = true;
        word_end = start;
    };
    while word_start < word_end && opening(chars[word_start]) {
        word_start += 1;
    }
    let word = &chars[word_start..word_end];
    let last = *word.last()?;
    // A name word glued to the number ends in `/`, `(`, `-` or `_` (`ViT-B/`,
    // `Q(`); one apart from it may not end a clause (`Accuracy:`).
    let glued = word_end == t.start;
    if (glued && !matches!(last, '/' | '(' | '-' | '_')) || (!glued && !last.is_alphanumeric()) {
        return None;
    }
    if word.iter().any(|c| c.is_ascii_digit()) {
        return None;
    }
    let lower: String = word.iter().flat_map(|c| c.to_lowercase()).collect();
    let metric = |w: &str| METRICS.contains(&w.trim_end_matches(['/', '(', '-', '_', '+']));
    if metric(&lower) || lower.split_once('-').is_some_and(|(head, _)| metric(head)) {
        return None;
    }
    let capital = word.iter().any(|c| c.is_uppercase()) && !NOT_NAMES.contains(&lower.as_str());
    let inner = &word[..word.len() - usize::from(glued)];
    let mark = inner
        .iter()
        .skip(1)
        .any(|c| matches!(c, '&' | '/' | '+' | '_'));
    if capital || mark {
        phrase(word_start)
    } else {
        None
    }
}

/// Checks each written item against `text` (see the module docs).
pub fn check(text: &str, items: &[Written]) -> Checked {
    let index = IndexedText::new(text.to_owned());
    let mut out = Checked::default();
    for item in items {
        let d = &mut out.dropped;
        let reason = if !FIELDS.contains(&item.field.as_str()) {
            d.field += 1;
            "unknown field".to_owned()
        } else if words(&item.quote) < MIN_WORDS {
            d.short += 1;
            format!("quote under {MIN_WORDS} words")
        } else if let Some(lines) = locate(&index, &item.quote) {
            let missing = missing_numbers(&item.value, &item.quote, &index);
            if missing.is_empty() {
                out.kept.push(Item {
                    field: item.field.clone(),
                    value: item.value.clone(),
                    quote: item.quote.clone(),
                    lines,
                });
                continue;
            }
            d.number += 1;
            format!("number not in quote: {}", missing.join(", "))
        } else {
            d.not_found += 1;
            "quote not found".to_owned()
        };
        out.why.push(format!(
            "dropped ({reason}): {}: {}",
            item.field, item.value
        ));
    }
    out
}

/// Parses a single terminal result object (from `agy --output-format json`,
/// the `result` payload of `agy --output-format stream-json`, or a legacy
/// saved JSON reply).
fn parse_result_object(reply: &Value, model: &str) -> Result<(Vec<Written>, Usage), String> {
    if reply.get("is_error").and_then(Value::as_bool) == Some(true) {
        let why = reply
            .get("result")
            .and_then(Value::as_str)
            .or_else(|| reply.get("error").and_then(Value::as_str))
            .unwrap_or("no reason given");
        return Err(format!("the call failed: {why}"));
    }
    if let Some(status) = reply.get("status").and_then(Value::as_str)
        && status != "SUCCESS"
    {
        let why = reply
            .get("error")
            .and_then(Value::as_str)
            .or_else(|| reply.get("result").and_then(Value::as_str))
            .unwrap_or("no reason given");
        return Err(format!("the call failed ({status}): {why}"));
    }
    let items = reply
        .pointer("/structured_output/items")
        .ok_or("the reply has no structured_output.items")?;
    let items: Vec<Written> = serde_json::from_value(items.clone())
        .map_err(|e| format!("the reply's items do not follow the schema: {e}"))?;
    let n = |v: &Value, name: &str| v.get(name).and_then(Value::as_u64).unwrap_or(0);
    let usage = match reply.pointer("/modelUsage").and_then(|m| m.get(model)) {
        Some(u) => Usage {
            input_tokens: n(u, "inputTokens")
                + n(u, "cacheCreationInputTokens")
                + n(u, "cacheReadInputTokens"),
            output_tokens: n(u, "outputTokens"),
            cost_usd: u.get("costUSD").and_then(Value::as_f64).map(round4),
        },
        None => {
            let u = reply.get("usage").cloned().unwrap_or_default();
            Usage {
                input_tokens: n(&u, "input_tokens")
                    + n(&u, "cache_creation_input_tokens")
                    + n(&u, "cache_read_input_tokens")
                    + n(&u, "cache_read_tokens"),
                output_tokens: n(&u, "output_tokens"),
                cost_usd: reply
                    .get("total_cost_usd")
                    .and_then(Value::as_f64)
                    .or_else(|| reply.get("cost_usd").and_then(Value::as_f64))
                    .map(round4),
            }
        }
    };
    Ok((items, usage))
}

/// The items and usage of an official `agy --output-format stream-json` NDJSON
/// reply, an `agy --output-format json` reply, or a legacy saved JSON reply
/// for `model`.
pub fn parse_reply(bytes: &[u8], model: &str) -> Result<(Vec<Written>, Usage), String> {
    if let Ok(reply) = serde_json::from_slice::<Value>(bytes)
        && reply.get("event").is_none()
    {
        return parse_result_object(&reply, model);
    }
    let text = std::str::from_utf8(bytes).map_err(|e| format!("the reply is not UTF-8: {e}"))?;
    let mut saw_json = false;
    let mut terminal: Option<Value> = None;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !line.starts_with('{') {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        saw_json = true;
        match msg.get("event").and_then(Value::as_str) {
            Some("step_update") => {
                if let Some(step) = msg.get("step_update") {
                    if step.get("subagent_info").is_some()
                        || step.get("step_type").and_then(Value::as_str) == Some("subagent")
                    {
                        return Err("the call attempted to spawn a subagent".into());
                    }
                    if step.get("step_type").and_then(Value::as_str) == Some("tool") {
                        let tool = step
                            .get("tool_name")
                            .and_then(Value::as_str)
                            .or_else(|| step.pointer("/tool_info/name").and_then(Value::as_str))
                            .unwrap_or("unknown");
                        if tool != "finish" {
                            return Err(format!("the call attempted a disallowed tool: {tool}"));
                        }
                    }
                }
            }
            Some("result") => {
                if let Some(res) = msg.get("result") {
                    terminal = Some(res.clone());
                }
            }
            _ => {}
        }
    }
    if !saw_json {
        return Err("the reply is not JSON".into());
    }
    let res = terminal.ok_or("the reply ended without a result event")?;
    parse_result_object(&res, model)
}

fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

fn on_path(program: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    // The child runs in the empty `card-cwd` directory, so empty or relative
    // PATH segments cannot resolve an executable there.
    std::env::split_paths(&paths)
        .filter(|dir| dir.is_absolute())
        .any(|dir| is_executable_file(&dir.join(program)))
}

/// Resolves the configured card command executable: expands a leading `~/`
/// against `$HOME`, and when the default `agy` is not on `PATH`, falls back
/// to `$HOME/.local/bin/agy` if present.
fn resolve_program(program: &str) -> PathBuf {
    if let Some(rest) = program.strip_prefix("~/")
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    if program == crate::config::DEFAULT_CARD_COMMAND
        && !on_path(program)
        && let Some(home) = home_dir()
    {
        let fallback = home.join(".local/bin").join(program);
        if is_executable_file(&fallback) {
            return fallback;
        }
    }
    PathBuf::from(program)
}

/// Writes a content-addressed file under `state` via a temporary file and
/// rename, so parallel calls never read it half-written.
fn write_state_file(
    state: &Path,
    prefix: &str,
    ext: &str,
    content: &str,
) -> Result<PathBuf, String> {
    let sha = http::sha256_hex(content.as_bytes());
    let path = state.join(format!("{prefix}-{}.{ext}", &sha[..12]));
    if !path.is_file() {
        derivative::write(&path, content.as_bytes())?;
    }
    Ok(path)
}

/// Encodes one official `agy --input-format stream-json` user event line.
fn user_event(content: &str) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&serde_json::json!({
        "event": "user",
        "message": { "content": content }
    }))
    .expect("user event serializes");
    bytes.push(b'\n');
    bytes
}

/// The card call's command: official Antigravity CLI headless `stream-json`
/// mode (`config.card_command`), run in an empty directory with strict
/// tool-deny `--settings` and `--json-schema`.
fn command(config: &Config, timeout: Duration) -> Result<(String, Command), String> {
    let [program, args @ ..] = config.card_command.as_slice() else {
        return Err(
            "[papers] card_command is empty; it names the command that runs the card model (default: agy)"
                .into(),
        );
    };
    let at = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
    let work = config.state.join("card-cwd");
    std::fs::create_dir_all(&work).map_err(|e| at(&work, e))?;
    if std::fs::read_dir(&work)
        .map_err(|e| at(&work, e))?
        .next()
        .is_some()
    {
        return Err(format!(
            "{} is not empty; the card call runs in an empty directory",
            work.display()
        ));
    }
    let settings = write_state_file(&config.state, "card-settings", "json", SETTINGS_JSON)?;
    let schema = write_state_file(&config.state, "card-schema", "json", REPLY_SCHEMA.trim())?;
    let resolved = resolve_program(program);
    let mut command = Command::new(&resolved);
    command
        .args(args)
        .args([
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--model",
            &config.card_model,
            "--disable-slash-commands",
            "--print-timeout",
            &format!("{}s", timeout.as_secs()),
            "--settings",
        ])
        .arg(&settings)
        .arg("--json-schema")
        .arg(&schema)
        .env("AGENT_BOARD_HOOKS", "off")
        .current_dir(&work);
    Ok((resolved.display().to_string(), command))
}

/// Runs the card call: `config.card_command` with one `stream-json` user event
/// holding `PROMPT` and the paper text inside `<paper_text>...</paper_text>` on
/// standard input, in an empty directory with strict tool-deny settings and
/// slash commands disabled.
fn call(config: &Config, paper_text: &str) -> Result<Vec<u8>, String> {
    let (program, command) = command(config, TIMEOUT)?;
    let content = format!("{PROMPT}\n\n<paper_text>\n{paper_text}\n</paper_text>");
    pdf::run_with_input(
        &program,
        command,
        Some(user_event(&content)),
        TIMEOUT,
        MAX_REPLY,
    )
}

/// `papers card --preflight`: sends a minimal canary prompt through
/// `[papers] card_command` (default: official `agy`) with the card call's
/// strict settings and schema, verifies the reply parses cleanly without
/// disallowed tool or subagent calls, and enforces `cap` on input tokens
/// (failing closed when no input token usage is reported).
pub fn preflight(config: &Config, cap: u32) -> Result<bool, String> {
    if !config.cards {
        return Err(
            "paper cards are off: set `cards = true` under [papers] in research.toml (DR043)"
                .into(),
        );
    }
    let (program, command) = command(config, PREFLIGHT_TIMEOUT)?;
    println!(
        "preflight: {} ({} with the card flags, cap {cap})",
        config.card_command.join(" "),
        config.card_model
    );
    let content = format!(
        "{PROMPT}\n\n<paper_text>\nPreflight canary: no paper text is supplied; submit {{\"items\":[]}} immediately.\n</paper_text>"
    );
    let raw = pdf::run_with_input(
        &program,
        command,
        Some(user_event(&content)),
        PREFLIGHT_TIMEOUT,
        MAX_REPLY,
    )
    .map_err(|e| format!("{e}; start no cards"))?;
    let (_, usage) = parse_reply(&raw, &config.card_model)
        .map_err(|e| format!("preflight reply invalid: {e}; start no cards"))?;
    if usage.input_tokens == 0 {
        return Err("preflight saw no input token usage; start no cards".into());
    }
    if usage.input_tokens > u64::from(cap) {
        return Err(format!(
            "preflight prompt tokens {} exceeded cap {cap}; start no cards",
            usage.input_tokens
        ));
    }
    println!(
        "preflight passed (tokens in {} out {})",
        usage.input_tokens, usage.output_tokens
    );
    Ok(true)
}

/// Saves a raw reply under `<state>/card-replies/`, named by key and time.
fn keep_reply(config: &Config, key: &str, created: &str, reply: &[u8]) -> Result<PathBuf, String> {
    let dir = config.state.join("card-replies");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let stamp: String = created
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let path = dir.join(format!("{key}-{stamp}.jsonl"));
    std::fs::write(&path, reply).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

/// The recorded text of `entry` a card is made from: its Docling text with
/// `docling`, else its first other text.
fn text_of(entry: &registry::Reference, docling: bool) -> Result<&registry::Text, String> {
    entry
        .texts
        .iter()
        .find(|t| (t.extraction() == Ok(Some(Extraction::Docling))) == docling)
        .ok_or_else(|| match docling {
            true => format!(
                "entry {} has no Docling text; run papers read --key {} --extraction docling --record",
                entry.key, entry.key
            ),
            false => format!(
                "entry {} has no local text; run papers read --key {} --record",
                entry.key, entry.key
            ),
        })
}

/// `papers card`: makes and stores the card of entry `key`, or only checks
/// the saved raw reply `reply` without calling the model or storing a card.
/// Returns false when the card keeps too few items to be stored.
pub fn run(
    config: &Config,
    key: &str,
    docling: bool,
    force: bool,
    reply: Option<&Path>,
) -> Result<bool, String> {
    if !config.cards {
        return Err(
            "paper cards are off: set `cards = true` under [papers] in research.toml (DR043)"
                .into(),
        );
    }
    let records = registry::load(&config.registry)?
        .ok_or_else(|| format!("{}: no registry", config.display(&config.registry)))?;
    let entry = records
        .iter()
        .find(|r| r.key == key)
        .ok_or_else(|| format!("key {key} is not in {}", config.display(&config.registry)))?;
    let text = text_of(entry, docling)?;
    let file = config.root.join(&text.path);
    let bytes = std::fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let sha256 = http::sha256_hex(&bytes);
    if sha256 != text.sha256 {
        return Err(format!(
            "{} has sha256 {}, not the {} the registry records; read it again before making its card",
            text.path,
            &sha256[..12],
            &text.sha256[..text.sha256.len().min(12)]
        ));
    }
    let content = String::from_utf8(bytes).map_err(|_| format!("{} is not UTF-8", text.path))?;
    let card_path = path(config, key);
    let prompt_sha256 = http::sha256_hex(PROMPT.as_bytes());
    let shown = config.display(&card_path);
    if !force
        && reply.is_none()
        && let Some(old) = std::fs::read(&card_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Card>(&b).ok())
        && old.text.sha256 == sha256
        && old.prompt_sha256 == prompt_sha256
        && old.model == config.card_model
    {
        println!(
            "already have {shown} (same text, prompt and model); not calling the model (--force to make it again)"
        );
        return Ok(true);
    }
    let created = finding::now();
    let raw = match reply {
        Some(saved) => std::fs::read(saved).map_err(|e| format!("{}: {e}", saved.display()))?,
        None => {
            println!(
                "calling {} for key {key} ({} on {})",
                config.card_command.join(" "),
                config.card_model,
                text.path
            );
            let raw = call(config, &content)?;
            let kept = keep_reply(config, key, &created, &raw)?;
            println!("reply: {}", config.display(&kept));
            raw
        }
    };
    let (items, usage) = parse_reply(&raw, &config.card_model)?;
    let checked = check(&content, &items);
    let d = &checked.dropped;
    let summary = format!(
        "kept {} of {} items; dropped {} (quote under {MIN_WORDS} words {}, quote not found {}, number not in quote {}, unknown field {}); tokens in {} out {}{}",
        checked.kept.len(),
        checked.written(),
        d.total(),
        d.short,
        d.not_found,
        d.number,
        d.field,
        usage.input_tokens,
        usage.output_tokens,
        usage
            .cost_usd
            .map(|c| format!(", {c} USD"))
            .unwrap_or_default()
    );
    for line in &checked.why {
        println!("{line}");
    }
    if !checked.usable() {
        println!("{summary}");
        println!("{}", refusal(&checked.dropped, &text.path, key, docling));
        return Ok(false);
    }
    if reply.is_some() {
        // A saved reply does not record its prompt or the model it was asked
        // for, so a card stored from it could claim the wrong provenance.
        println!("{summary}");
        println!("not stored: a saved reply is only checked (--reply)");
        return Ok(true);
    }
    let card = Card {
        schema: SCHEMA.to_owned(),
        key: key.to_owned(),
        class: "generated".to_owned(),
        text: CardText {
            path: text.path.clone(),
            sha256,
        },
        model: config.card_model.clone(),
        created,
        prompt_sha256,
        checker: CHECKER.to_owned(),
        usage,
        written: checked.written(),
        dropped: checked.dropped.total(),
        dropped_by: checked.dropped,
        items: checked.kept,
    };
    std::fs::create_dir_all(&config.card_dir)
        .map_err(|e| format!("{}: {e}", config.card_dir.display()))?;
    let json = serde_json::to_string_pretty(&card).expect("cards serialize");
    derivative::write(&card_path, format!("{json}\n").as_bytes())?;
    println!("{summary}");
    println!("card: {shown}");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "Abstract\nWe train a parser on the Penn Treebank and reach an F1\nof 92.4 on section 23, which beats the baseline by 1.2 points.\nThe method fails on long sentences.\n";

    /// The numbers of `value` that `quote` lacks, against the text [`TEXT`].
    fn missing(value: &str, quote: &str) -> Vec<String> {
        missing_numbers(value, quote, &IndexedText::new(TEXT.to_owned()))
    }

    fn item(field: &str, value: &str, quote: &str) -> Written {
        Written {
            field: field.into(),
            value: value.into(),
            quote: quote.into(),
        }
    }

    #[test]
    fn a_found_quote_is_kept_with_its_raw_lines() {
        let checked = check(
            TEXT,
            &[item(
                "result",
                "The parser reaches an F1 of 92.4 on section 23.",
                "train a parser on the Penn Treebank and reach an F1 of 92.4 on section 23",
            )],
        );
        assert_eq!(checked.dropped, Dropped::default());
        assert_eq!(checked.kept[0].lines, [2, 3]);
    }

    #[test]
    fn a_value_with_a_number_absent_from_its_quote_is_dropped_and_counted() {
        let quote = "We train a parser on the Penn Treebank and reach an F1";
        let checked = check(
            TEXT,
            &[
                // 92.4 is in the text but not in this quote.
                item("result", "The parser reaches 92.4 F1.", quote),
                item("method", "A parser trained on the Penn Treebank.", quote),
            ],
        );
        assert_eq!(checked.kept.len(), 1);
        assert_eq!(checked.kept[0].field, "method");
        assert_eq!(
            checked.dropped,
            Dropped {
                number: 1,
                ..Dropped::default()
            }
        );
        assert_eq!(
            checked.why,
            ["dropped (number not in quote: 92.4): result: The parser reaches 92.4 F1."]
        );
        assert_eq!(
            missing("up 1,200 (12.0%)", "rose by 1200 or 12 %"),
            Vec::<String>::new()
        );
        assert_eq!(missing("reaches 92.4 F1", quote), vec!["92.4"]);
        // A name with a digit is not a figure.
        assert_eq!(
            missing("uses F1 and H133", "no numbers here"),
            Vec::<String>::new()
        );
        assert_eq!(
            missing(
                "recall@5 with Llama-2 and GPT-4o on 10-K filings and Qwen-2.5-14B",
                "no numbers here"
            ),
            Vec::<String>::new()
        );
        // A name may start with a digit joined to a capitalised word.
        assert_eq!(
            missing("on 2WikiMultiHopQA and HotpotQA", "on HotpotQA and MuSiQue"),
            Vec::<String>::new()
        );
        assert_eq!(
            missing("uses 200MB in 3D at 50Hz, 8Gb, 10Mbps", "no numbers here"),
            vec!["200", "3", "50", "8", "10"]
        );
        // A figure beside such a name is still checked.
        assert_eq!(
            missing("top-1 accuracy of 57.04 at k = 3", "top-1 accuracy"),
            vec!["57.04", "3"]
        );
        // A figure joined to a word is checked, and found when the quote has it.
        assert_eq!(
            missing("a 7-point gain, 5-fold, 200ms", "no numbers here"),
            vec!["7", "5", "200"]
        );
        assert_eq!(
            missing("a 7-point gain in 200ms", "gains 7 points at 200ms"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_spaced_name_in_the_paper_text_is_not_a_figure() {
        let text = IndexedText::new(
            "Firms of the S&P 500 index. In Stage 3 we ask Claude 3.5 Sonnet,\n\
             Qwen 2.5 7B and ViT-B/32 (DEF 14A forms), and count 3-gram overlap.\n\
             The parser reaches 92.4 F1 with the top 20 results in 2020.\n\
             Accuracy 81 overall.\n"
                .to_owned(),
        );
        let quote = "no numbers here";
        let names =
            "S&P 500 firms; (Stage 3) uses Claude 3.5, Qwen 2.5 7B, ViT-B/32, DEF 14A and 3-gram";
        assert_eq!(missing_numbers(names, quote, &text), Vec::<String>::new());
        // A name the paper text lacks is checked.
        assert_eq!(
            missing_numbers("Stage 4 and Claude 3", quote, &text),
            vec!["4", "3"]
        );
        // A figure after a lowercase or common word, or a clause, is checked
        // even when the paper text has the phrase.
        assert_eq!(
            missing_numbers(
                "reaches 92.4 F1 with the top 20 results, Top 20 results, In 2020, Accuracy: 81",
                quote,
                &text
            ),
            vec!["92.4", "20", "20", "2020", "81"]
        );
        assert_eq!(missing_numbers("Accuracy 81", quote, &text), vec!["81"]);
        assert_eq!(
            missing_numbers("a 7-point gain, 5-fold, 200ms", quote, &text),
            vec!["7", "5", "200"]
        );
        // Figures that look like names are checked: a metric's score, a
        // percentage, a setting, an assignment or a price.
        let text = IndexedText::new(
            "We reach BLEU 28.4 and BLEU 28 with Recall 90%.\n\
             The zero-shot 45 score uses N=128 and US$5 per run.\n\
             Accuracy: 81 on the final stage. 3 runs failed.\n\
             ROUGE 41, ROUGE-L 39, Accuracy 81 and Exact Match 45 on S&P 500.\n\
             BLEU/28, chrF++ 50 and PSNR 30.\n"
                .to_owned(),
        );
        assert_eq!(
            missing_numbers(
                "BLEU 28.4, Recall 90%, zero-shot 45, N=128, US$5, Accuracy 81, Stage 3",
                quote,
                &text
            ),
            vec!["28.4", "90", "45", "128", "5", "81", "3"]
        );
        // A whole number after a metric word is a score, even where the
        // text writes the phrase so.
        assert_eq!(
            missing_numbers(
                "BLEU 28, ROUGE 41, ROUGE-L 39, Accuracy 81, Exact Match 45, BLEU/28, chrF++ 50, PSNR 30",
                quote,
                &text
            ),
            vec!["28", "41", "39", "81", "45", "28", "50", "30"]
        );
        assert_eq!(
            missing_numbers("S&P 500", quote, &text),
            Vec::<String>::new()
        );
    }

    #[test]
    fn a_cjk_character_counts_as_a_word() {
        assert_eq!(words("書類管理番号は"), 7);
        assert_eq!(words("先頭 8 文字です。"), 7);
        assert_eq!(words("eight plain words in this short quote here"), 8);
        // Full-width and ASCII punctuation, and the katakana middle dot, are
        // no words.
        assert_eq!(words("模型，数据，方法"), 6);
        assert_eq!(words("模型(数据)：方法；"), 6);
        assert_eq!(words("データ・モデル"), 6);
        assert_eq!(words("a — b , c"), 3);
        // Full-width punctuation separates the words it joins.
        assert_eq!(words("GPT，BERT，T5（LLaMA）"), 4);
        assert_eq!(words("방법，모델"), 2);
        // Korean spaces its words: four words, not eleven syllables.
        assert_eq!(words("연도 혼동을 완화하는 방법"), 4);
        assert_eq!(words("검색 증강 생성"), 3);
    }

    #[test]
    fn a_refused_card_names_its_main_cause() {
        let numbers = Dropped {
            number: 4,
            not_found: 1,
            ..Dropped::default()
        };
        let text = refusal(&numbers, "sources/text/4.txt", "4", false);
        assert!(text.contains("number not in quote 4"), "{text}");
        assert!(text.contains("(try papers card --key 4 --force)"), "{text}");
        assert!(!text.contains("extraction fault"), "{text}");
        let text = refusal(&numbers, "sources/text/4.docling.md", "4", true);
        assert!(
            text.contains("(try papers card --key 4 --docling --force)"),
            "{text}"
        );
        let quotes = Dropped {
            number: 2,
            not_found: 2,
            ..Dropped::default()
        };
        let text = refusal(&quotes, "sources/text/4.txt", "4", false);
        assert!(
            text.contains("suspected text-extraction fault in sources/text/4.txt"),
            "{text}"
        );
        assert!(text.contains("--extraction docling --record"), "{text}");
        // From the Docling text, another Docling read is no cure.
        let text = refusal(&quotes, "sources/text/4.docling.md", "4", true);
        assert!(text.contains("already the Docling text"), "{text}");
        assert!(!text.contains("then papers card"), "{text}");
        // A reply without items is the reply's fault.
        let text = refusal(&Dropped::default(), "sources/text/4.txt", "4", false);
        assert!(text.contains("the reply has no items"), "{text}");
        assert!(!text.contains("extraction fault"), "{text}");
        assert!(!text.contains("under 80%"), "{text}");
    }

    #[test]
    fn short_unknown_and_missing_quotes_are_dropped_and_counted() {
        let checked = check(
            TEXT,
            &[
                item("result", "Beats it.", "beats the baseline by 1.2 points"),
                item(
                    "summary",
                    "A parser.",
                    "We train a parser on the Penn Treebank and reach",
                ),
                item(
                    "limit",
                    "Fails on long texts.",
                    "The method fails on very long documents and sentences alike",
                ),
                // Cuts the number 92.4: not a bounded match.
                item(
                    "result",
                    "Reaches 92.",
                    "on the Penn Treebank and reach an F1 of 92",
                ),
            ],
        );
        assert!(checked.kept.is_empty());
        assert_eq!(
            checked.dropped,
            Dropped {
                field: 1,
                short: 1,
                not_found: 2,
                number: 0
            }
        );
    }

    #[test]
    fn the_gate_needs_eighty_percent_kept() {
        let with = |kept: usize, dropped: usize| Checked {
            kept: vec![
                Item {
                    field: "task".into(),
                    value: String::new(),
                    quote: String::new(),
                    lines: [1, 1]
                };
                kept
            ],
            dropped: Dropped {
                not_found: dropped,
                ..Dropped::default()
            },
            why: Vec::new(),
        };
        assert!(with(8, 2).usable());
        assert!(with(12, 3).usable());
        assert!(!with(11, 3).usable());
        assert!(!with(1, 13).usable());
        assert!(!with(0, 0).usable());
    }

    #[test]
    fn the_reply_gives_items_and_the_model_s_own_usage() {
        let reply = br#"{"is_error":false,"structured_output":{"items":[{"field":"task","value":"v","quote":"q"}]},
            "usage":{"input_tokens":9,"output_tokens":9},"total_cost_usd":1.0,
            "modelUsage":{"claude-haiku-5-5":{"inputTokens":3,"cacheCreationInputTokens":20,"cacheReadInputTokens":100,"outputTokens":50,"costUSD":0.123456},
                          "claude-fable-5-2":{"inputTokens":7,"outputTokens":7,"costUSD":0.001}}}"#;
        let (items, usage) = parse_reply(reply, "claude-haiku-5-5").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(
            usage,
            Usage {
                input_tokens: 123,
                output_tokens: 50,
                cost_usd: Some(0.1235)
            }
        );
        let e = parse_reply(br#"{"is_error":true,"result":"usage limit"}"#, "m").unwrap_err();
        assert!(e.contains("usage limit"), "{e}");

        // Official agy --output-format stream-json NDJSON reply.
        let stream = concat!(
            r#"{"event":"init","conversation_id":"c1","init":{"model":"gemini-4-neon"}}"#,
            "\n",
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"finish"}}"#,
            "\n",
            r#"{"event":"result","result":{"conversation_id":"c1","status":"SUCCESS","structured_output":{"items":[{"field":"task","value":"v","quote":"q"}]},"usage":{"input_tokens":2117,"output_tokens":510,"thinking_tokens":450,"cache_read_tokens":11967,"total_tokens":2627}}}"#,
            "\n"
        );
        let (items, usage) = parse_reply(stream.as_bytes(), "gemini-4-neon").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(
            usage,
            Usage {
                input_tokens: 14084,
                output_tokens: 510,
                cost_usd: None,
            }
        );

        // Non-SUCCESS agy status fails with error detail.
        let agy_err = concat!(
            r#"{"event":"result","result":{"status":"ERROR","error":"authentication required"}}"#,
            "\n"
        );
        let e = parse_reply(agy_err.as_bytes(), "gemini-4-neon").unwrap_err();
        assert!(e.contains("authentication required"), "{e}");

        // Disallowed tool or subagent step in stream-json fails.
        let tool_err = concat!(
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"tool","tool_name":"run_command"}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"SUCCESS","structured_output":{"items":[]}}}"#,
            "\n"
        );
        let e = parse_reply(tool_err.as_bytes(), "gemini-4-neon").unwrap_err();
        assert!(e.contains("disallowed tool: run_command"), "{e}");

        let subagent_err = concat!(
            r#"{"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"other","subagent_info":{"role":"helper"}}}"#,
            "\n",
            r#"{"event":"result","result":{"status":"SUCCESS","structured_output":{"items":[]}}}"#,
            "\n"
        );
        let e = parse_reply(subagent_err.as_bytes(), "gemini-4-neon").unwrap_err();
        assert!(e.contains("subagent"), "{e}");

        // Legacy single-JSON error reply with null result must not shadow error.
        let e = parse_reply(
            br#"{"is_error":true,"result":null,"error":"timed out"}"#,
            "gemini-4-neon",
        )
        .unwrap_err();
        assert!(e.contains("timed out"), "{e}");

        // Null total_cost_usd must not shadow cost_usd.
        let null_total = br#"{"is_error":false,"structured_output":{"items":[{"field":"task","value":"v","quote":"q"}]},"usage":{"input_tokens":10,"output_tokens":5},"total_cost_usd":null,"cost_usd":0.0}"#;
        let (_, usage) = parse_reply(null_total, "gemini-4-neon").unwrap();
        assert_eq!(usage.cost_usd, Some(0.0));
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
    fn write_state_file_stages_atomically_and_cleans_up_on_write_and_rename_errors() {
        let dir =
            std::env::temp_dir().join(format!("papers-card-state-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Happy path: writes content-addressed file with zero .tmp leftovers.
        let written = write_state_file(&dir, "card-settings", "json", SETTINGS_JSON).unwrap();
        assert_eq!(std::fs::read_to_string(&written).unwrap(), SETTINGS_JSON);
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));

        // Concurrent writers targeting a fresh content-addressed path do not collide.
        let concurrent_dir = dir.join("concurrent");
        std::fs::create_dir_all(&concurrent_dir).unwrap();
        let handles: Vec<_> = (0..6usize)
            .map(|_| {
                let state = concurrent_dir.clone();
                std::thread::spawn(move || {
                    write_state_file(&state, "card-schema", "json", REPLY_SCHEMA.trim()).unwrap()
                })
            })
            .collect();
        let mut expected = None;
        for h in handles {
            let p = h.join().unwrap();
            if let Some(ref prev) = expected {
                assert_eq!(&p, prev);
            } else {
                expected = Some(p);
            }
        }
        assert_eq!(
            std::fs::read_to_string(expected.unwrap()).unwrap(),
            REPLY_SCHEMA.trim()
        );
        assert!(
            tmp_files(&concurrent_dir).is_empty(),
            "{:?}",
            tmp_files(&concurrent_dir)
        );

        // Write/stage failure: missing state directory fails cleanly with no temp files.
        let missing = dir.join("missing");
        assert!(write_state_file(&missing, "card-settings", "json", SETTINGS_JSON).is_err());
        assert!(!missing.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let ro_dir = dir.join("readonly");
            std::fs::create_dir_all(&ro_dir).unwrap();
            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let ro_enforced = std::fs::write(ro_dir.join(".probe"), b"").is_err();
            let outcome = if ro_enforced {
                Some(write_state_file(
                    &ro_dir,
                    "card-settings",
                    "json",
                    SETTINGS_JSON,
                ))
            } else {
                let _ = std::fs::remove_file(ro_dir.join(".probe"));
                None
            };
            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            if let Some(res) = outcome {
                assert!(res.is_err());
                assert!(tmp_files(&ro_dir).is_empty(), "{:?}", tmp_files(&ro_dir));
            }
        }

        // Rename failure: target path occupied by a non-empty directory must fail
        // and clean up the staged temporary file.
        let rename_dir = dir.join("rename-fail");
        std::fs::create_dir_all(&rename_dir).unwrap();
        let sha = http::sha256_hex(SETTINGS_JSON.as_bytes());
        let occupied = rename_dir.join(format!("card-settings-{}.json", &sha[..12]));
        std::fs::create_dir_all(&occupied).unwrap();
        std::fs::write(occupied.join("keep"), b"x").unwrap();

        let err =
            write_state_file(&rename_dir, "card-settings", "json", SETTINGS_JSON).unwrap_err();
        assert!(err.contains("card-settings-"), "{err}");
        assert!(
            tmp_files(&rename_dir).is_empty(),
            "rename failure must not leak .tmp files: {:?}",
            tmp_files(&rename_dir)
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
