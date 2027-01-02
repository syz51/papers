//! `papers`: paper lookups (arXiv, Crossref, OpenAlex), arXiv search,
//! open-access reading, note verification, and note stubs for a research
//! archive. Requests are throttled per host across processes (arXiv ≤1 per 3 s,
//! other hosts ≤1 per second).

mod abstracts;
mod arxiv;
mod atom;
mod bib;
mod browser;
mod card;
mod catalogue;
mod check;
mod cite;
mod config;
mod crossref;
mod derivative;
mod docling;
mod file_lock;
mod finding;
mod graph;
mod http;
mod id;
mod next;
mod notes;
mod openalex;
mod pdf;
mod refs;
mod registered;
mod registry;
mod registry_cmd;
mod registry_merge;
mod searchlog;
mod seen;
mod setup;
mod sources;
mod structure;
mod text;
mod verify;
mod work;
mod worktree;

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use jiff::civil::Date;
use serde::Serialize;

use crate::arxiv::{Client, Sort};
use crate::atom::Paper;
use crate::http::{Get, Http};
use crate::id::ArxivId;
use crate::refs::{Doi, Ref};
use crate::work::{Record, Resolved};

/// Largest PDF `read` downloads.
const PDF_LIMIT: u64 = 64 << 20;
/// Title-search results scanned for other versions of a paper with no open copy.
const OTHER_VERSIONS: usize = 5;
/// URLs the headless browser retries before following links found on pages.
const BROWSER_URLS: usize = 8;
/// Attempts per PDF candidate (5xx and transport errors only; 403/429 are reported).
const PDF_ATTEMPTS: u32 = 2;
/// Title-search results `fetch --title` shows.
const TITLE_RESULTS: usize = 3;

#[derive(Parser)]
#[command(
    name = "papers",
    version,
    about = "Literature CLI for research archives: arXiv, Crossref, and OpenAlex"
)]
struct Cli {
    /// Project config (default: the first research.toml found walking up from here).
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Paper notes directory, used to annotate results and by verify/stub
    /// (default: [papers] notes, else research/papers).
    #[arg(long, global = true, value_name = "DIR")]
    papers: Option<PathBuf>,
    /// HTTP response cache directory (overrides PAPERS_CACHE_DIR and [papers] cache_dir).
    #[arg(long, global = true, value_name = "DIR")]
    cache_dir: Option<PathBuf>,
    /// Maximum seconds to wait on rate limits, retries, and slow requests
    /// (default: 90 for `search`, unlimited for other commands).
    #[arg(long, global = true, value_name = "SECONDS")]
    max_wait: Option<u64>,
    /// Ignore cached API responses and fetch them again ([papers] cache_dir);
    /// `fetch` also looks up a paper that the registry already holds.
    #[arg(long, global = true)]
    refresh: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print metadata for arXiv ids, DOIs, SSRN/NBER URLs, or OpenAlex work ids
    /// (openalex:W123), in input order.
    Fetch {
        #[arg(
            required_unless_present = "title",
            conflicts_with = "title",
            value_name = "REF"
        )]
        refs: Vec<String>,
        /// Look a work up by title (OpenAlex) and show the closest matches.
        #[arg(long, value_name = "TITLE")]
        title: Option<String>,
        /// Do not append this lookup to the search log ([papers] search_log).
        #[arg(long)]
        no_log: bool,
        /// Include abstracts in text output (the default for `fetch`; accepted
        /// for compatibility, and JSON always includes them).
        #[arg(long = "abstract", hide = true)]
        with_abstract: bool,
        /// Omit abstracts from text output (JSON always includes them).
        #[arg(long = "no-abstract", conflicts_with = "with_abstract")]
        no_abstract: bool,
        /// One JSON object per line.
        #[arg(long)]
        json: bool,
    },
    /// Search arXiv (default), OpenAlex, DBLP, Semantic Scholar, or CiNii Research.
    /// For arXiv, plain words are AND-ed and arXiv field syntax passes through.
    Search {
        query: String,
        /// Where to search.
        #[arg(long, value_enum, default_value_t = sources::Source::Arxiv)]
        source: sources::Source,
        /// Results to return (at most 200).
        #[arg(
            long,
            alias = "limit",
            short_alias = 'n',
            default_value_t = 20,
            value_parser = clap::value_parser!(u16).range(1..=200)
        )]
        max: u16,
        /// Only papers first submitted on or after this date (YYYY-MM-DD).
        #[arg(long, value_name = "YYYY-MM-DD", value_parser = parse_date)]
        since: Option<Date>,
        /// Restrict to an arXiv category (repeatable; categories are OR-ed).
        #[arg(long = "category", value_name = "CAT")]
        categories: Vec<String>,
        /// arXiv sort order, always descending (default submitted); other sources
        /// return relevance order.
        #[arg(long, value_enum)]
        sort: Option<Sort>,
        /// Do not append this search to the search log ([papers] search_log).
        #[arg(long)]
        no_log: bool,
        /// Include abstracts in text output (JSON always includes them).
        #[arg(long = "abstract")]
        with_abstract: bool,
        /// One JSON object per line.
        #[arg(long)]
        json: bool,
    },
    /// Download an open-access PDF of a paper (or read a local PDF with --file)
    /// and extract its text; the last stdout line is the text's manifest
    /// {path, sha256, origin, retrieved, extraction, pdf_sha256} as JSON.
    Read {
        #[arg(
            required_unless_present_any = ["key", "file"],
            conflicts_with = "file",
            value_name = "REF"
        )]
        /// An arXiv id, DOI, SSRN or NBER URL, or the http(s) URL of an open PDF
        /// or landing page. With --key, read for that entry instead of its own
        /// ids, always downloading it (with --record, it replaces the entry's
        /// text).
        reference: Option<String>,
        /// Read a local PDF file instead of downloading one; copies it into
        /// --out, extracts its text, and records its pdf_sha256.
        #[arg(long, alias = "pdf", value_name = "PATH")]
        file: Option<PathBuf>,
        /// Origin URL to record for a local PDF (with --file).
        #[arg(long, requires = "file", value_name = "URL")]
        origin: Option<String>,
        /// Read the registry entry with this key (its arXiv version, DOI, or URL,
        /// unless REF or --file is given); files are named after the key, or after
        /// the entry's plain text when that has another name (`coral.txt` gives
        /// `coral.pdf`).
        #[arg(long, value_name = "KEY")]
        key: Option<String>,
        /// Directory for <name>.pdf, <name>.txt and the <name>.json manifest
        /// (default: the directory of the entry's texts, else the one with most
        /// of the registry's texts, else sources/text under the project root).
        #[arg(long, value_name = "DIR")]
        out: Option<PathBuf>,
        /// Add the text to the registry entry's texts (with --key).
        #[arg(long)]
        record: bool,
        /// Download again even when a copy with the recorded sha256 exists.
        #[arg(long)]
        force: bool,
        /// How to extract the text: plain (pdf-extract, else pdftotext), layout
        /// (`pdftotext -layout`), or docling (Docling's Markdown, a second text
        /// <name>.docling.md beside <name>.txt). Default: the mode recorded for
        /// the text in its manifest or registry entry, else plain.
        #[arg(long, value_enum, value_name = "MODE")]
        extraction: Option<registry::Extraction>,
        /// Skip the headless-browser retry of pages that answer with a JavaScript
        /// check (never used after a 403, 429, or other refusal).
        #[arg(long)]
        no_browser: bool,
    },
    /// Compare registry entries (or, without a registry, paper notes) with arXiv,
    /// Crossref, or OpenAlex; differences are rf.finding/1 (exit 1 on any error).
    Verify {
        /// Only these keys (repeatable or comma-separated).
        #[arg(long, value_delimiter = ',', value_name = "KEY")]
        keys: Vec<String>,
        /// Only registry entries without a verified result.
        #[arg(long)]
        unverified: bool,
        /// Check at most N entries, in key order, after the other filters.
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Write each result to the registry entry's verified field.
        #[arg(long, conflicts_with = "notes")]
        record: bool,
        /// Check the notes directory even when a registry exists.
        #[arg(long)]
        notes: bool,
        #[arg(long, value_enum, default_value_t = finding::Format::Text)]
        format: finding::Format,
    },
    /// Report whether a work is already in the registry or notes (including
    /// other git worktrees' registries), by DOI, arXiv id, URL, or normalized
    /// title; prints matching keys. When an arXiv id has no local match,
    /// resolves its arXiv metadata and matches by DOI or normalized title.
    /// Exit 0 if seen, 1 if not.
    Seen {
        #[arg(
            required_unless_present = "title",
            conflicts_with = "title",
            value_name = "REF"
        )]
        reference: Option<String>,
        /// Look the work up by title (case, accents, and punctuation ignored).
        #[arg(long, value_name = "TITLE")]
        title: Option<String>,
        /// One JSON object per match: key, origin, by (plus branch for another worktree).
        #[arg(long)]
        json: bool,
    },
    /// Print the next free numeric catalogue reference number across this
    /// checkout, the default branch, and every other `git worktree list`
    /// checkout, reserving it in the main checkout's ignored state directory
    /// so concurrent worktrees do not take the same number.
    Next {
        /// How many consecutive numbers to print (and reserve), one per line.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u64).range(1..=1000))]
        count: u64,
        /// Only print the number(s); do not record a reservation.
        #[arg(long)]
        peek: bool,
        /// Numbered Markdown catalogue (overrides [papers] catalogue).
        #[arg(long, value_name = "PATH")]
        catalogue: Option<PathBuf>,
        /// Registry file (overrides [papers] registry).
        #[arg(long, value_name = "PATH")]
        registry: Option<PathBuf>,
    },
    /// List the works a paper cites (OpenAlex, else Semantic Scholar, else the
    /// registered paper's local text), marking those already in the registry or notes.
    Refs {
        #[command(flatten)]
        args: RefsArgs,
    },
    /// List works citing a paper (OpenAlex, else Semantic Scholar), marking those
    /// already in the registry or notes.
    CitedBy {
        #[command(flatten)]
        args: GraphArgs,
        /// Only citing works published on or after this date (YYYY-MM-DD).
        #[arg(long, value_name = "YYYY-MM-DD", value_parser = parse_date)]
        since: Option<Date>,
        /// Order of citing works, always descending (default: source default,
        /// citation count on OpenAlex).
        #[arg(long, value_enum)]
        sort: Option<graph::CitedBySort>,
    },
    /// Export registry entries as BibTeX or CSL-JSON, with stable citation keys.
    Bib {
        /// Registry keys, in output order (default: every entry that is not a duplicate).
        #[arg(value_name = "KEY")]
        keys: Vec<String>,
        #[arg(long, value_enum, default_value_t = bib::Format::Bibtex)]
        format: bib::Format,
    },
    /// Number the citations in Markdown documents by first appearance, write
    /// renumbered copies, and print the reference list (exit 1 on an unknown key).
    Cite {
        /// Documents, scanned in this order.
        #[arg(value_name = "DOC", required = true)]
        docs: Vec<PathBuf>,
        /// Write renumbered copies into this directory. The documents
        /// themselves are never rewritten: they keep their citation keys, so
        /// `cite` can run again after edits.
        #[arg(long, value_name = "DIR")]
        out: Option<PathBuf>,
        /// Citation regex with a (?P<key>…) group; repeat for several (default:
        /// [papers] cite_patterns, else `[N](…#reference-KEY)` and `[@KEY]`).
        #[arg(long = "pattern", value_name = "REGEX")]
        patterns: Vec<String>,
        /// Replacement for each citation, with {n}, {key}, {citekey} (default:
        /// [papers] cite_replace, else "[{n}]").
        #[arg(long, value_name = "TEMPLATE")]
        replace: Option<String>,
        #[arg(long, value_enum, default_value_t = cite::Style::Ipsj)]
        style: cite::Style,
        /// One JSON object per reference: {n, key, citekey, text}.
        #[arg(long)]
        json: bool,
    },
    /// Write the structure sidecar (rf.paper-structure/1) of texts that exist:
    /// `<text file name>.structure.json` beside each text, with its pages,
    /// section spans, reference list and the registry entries that list cites.
    /// Downloads nothing and never changes a text.
    Structure {
        /// Registry keys (all texts of the entry) or text files.
        #[arg(
            required_unless_present = "all",
            conflicts_with = "all",
            value_name = "KEY|PATH"
        )]
        targets: Vec<String>,
        /// Every text the registry records.
        #[arg(long)]
        all: bool,
        /// Print what each sidecar would hold; write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Make the paper card (rf.paper-card/1) of a registered paper: one
    /// headless model call (default: Gemini 4 Neon via official Antigravity CLI
    /// `agy`) on its local text, then a check of every item. An item is kept
    /// only when its quote, of at least 8 words, is found in the text and every
    /// number of its value is in its quote. A card that keeps under 80% of its
    /// items is not stored; the message names the main cause, the reply or a
    /// suspected text-extraction fault. Off unless `[papers] cards = true`.
    Card {
        /// The registry key.
        #[arg(long, required_unless_present = "preflight")]
        key: Option<String>,
        /// Make it from the entry's Docling text (default: its first other text).
        #[arg(long)]
        docling: bool,
        /// Call the model even when the card matches the text, prompt and model.
        #[arg(long)]
        force: bool,
        /// Only check a saved raw reply: no call, nothing stored.
        #[arg(long, value_name = "FILE")]
        reply: Option<PathBuf>,
        /// Make no card: send a minimal canary prompt through `[papers] card_command`
        /// (default: official `agy`) with the card call's strict settings and
        /// schema, and exit 2 if it fails, calls a disallowed tool/subagent,
        /// reports no input token usage, exceeds `--cap`, or takes over 5 minutes.
        /// Run it before a batch of cards.
        #[arg(long, conflicts_with_all = ["key", "docling", "force", "reply"])]
        preflight: bool,
        /// The preflight's cap on input tokens (cached tokens included;
        /// default 20000, a clean `agy` preflight takes about 14000).
        // `requires = "preflight"` would pass: a flag counts as present at false.
        #[arg(long, conflicts_with = "key")]
        cap: Option<u32>,
    },
    /// Build, check, remove vanished entries from, or merge the reference
    /// registry (rf.reference/1 JSONL), attach a text to an entry, or fill
    /// abstracts.
    Registry {
        #[command(subcommand)]
        action: RegistryAction,
    },
    /// Configure Git merge rules for the reference registry and search log
    /// (.gitattributes and the `papers-registry` merge driver).
    Setup {
        /// Register the `papers-registry` merge driver in your global Git
        /// config (~/.gitconfig) instead of updating a repository's
        /// .gitattributes and local config.
        #[arg(long)]
        global: bool,
        /// Print what would be written; change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Print the resolved configuration: config file, project root, and paths.
    Config {
        /// One JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Print a paper note filled from arXiv or Crossref/OpenAlex, using the archive's
    /// template ([papers] template, else <notes>/../_templates/paper.md).
    /// An OpenAlex work id (openalex:W123) fills the note from OpenAlex alone.
    Stub {
        #[arg(
            required_unless_present = "title",
            conflicts_with = "title",
            value_name = "REF"
        )]
        id: Option<String>,
        /// Fill the note from the OpenAlex work with this title; for a work
        /// with no DOI or arXiv id.
        #[arg(long, value_name = "TITLE")]
        title: Option<String>,
        /// Create <papers>/<id>.md instead of printing (never overwrites).
        #[arg(long)]
        write: bool,
    },
}

#[derive(clap::Args)]
struct RefsArgs {
    /// An arXiv id or URL, a DOI, an SSRN/NBER URL, an OpenAlex work id
    /// (W123), or a registry key.
    #[arg(
        value_name = "REF|KEY",
        required_unless_present = "key",
        conflicts_with = "key"
    )]
    reference: Option<String>,
    /// Registry key of the paper; reads its local text's reference list
    /// (building the structure sidecar if missing), falling back to APIs
    /// when the entry has no local text.
    #[arg(
        long,
        value_name = "KEY",
        required_unless_present = "reference",
        conflicts_with = "reference"
    )]
    key: Option<String>,
    /// Where to look (default: OpenAlex, else Semantic Scholar, else local text).
    #[arg(long, value_enum, default_value_t = graph::RefsSource::Auto)]
    source: graph::RefsSource,
    /// Works to list (at most 1000).
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u16).range(1..=1000))]
    max: u16,
    /// Do not append this lookup to the search log.
    #[arg(long)]
    no_log: bool,
    /// One JSON object per line.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct GraphArgs {
    /// An arXiv id or URL, a DOI, an SSRN/NBER URL, or an OpenAlex work id (W123).
    #[arg(value_name = "REF")]
    reference: String,
    /// Where to look.
    #[arg(long, value_enum, default_value_t = graph::GraphSource::Auto)]
    source: graph::GraphSource,
    /// Works to list (at most 1000).
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u16).range(1..=1000))]
    max: u16,
    /// Do not append this lookup to the search log.
    #[arg(long)]
    no_log: bool,
    /// One JSON object per line.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct RegistrySource {
    /// Where entries come from (default: the catalogue when one is configured, else the notes).
    #[arg(long, value_enum)]
    from: Option<registry_cmd::From>,
    /// Numbered Markdown catalogue (overrides [papers] catalogue; implies --from catalogue).
    #[arg(long, value_name = "PATH")]
    catalogue: Option<PathBuf>,
    /// Registry file (overrides [papers] registry).
    #[arg(long, value_name = "PATH")]
    registry: Option<PathBuf>,
}

#[derive(Subcommand)]
enum RegistryAction {
    /// Parse the catalogue or notes and write the registry, keeping tool-added state
    /// (exit 1 when any parse issue is an error; the registry is still written).
    Build {
        #[command(flatten)]
        source: RegistrySource,
        /// Print the registry to stdout instead of writing it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Report duplicates, missing identifiers, malformed dates, and parse problems
    /// as rf.finding/1 (exit 1 when any finding is an error).
    Check {
        #[command(flatten)]
        source: RegistrySource,
        #[arg(long, value_enum, default_value_t = finding::Format::Text)]
        format: finding::Format,
    },
    /// Remove entries whose key is no longer given by the source (notes or
    /// catalogue), leaving every other entry and its texts unchanged. Refuses
    /// with exit 1 if any named key is still in the source.
    Remove {
        /// Registry key(s) to remove.
        #[arg(value_name = "KEY", required = true)]
        keys: Vec<String>,
        #[command(flatten)]
        source: RegistrySource,
        /// Print what would be removed; write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Record a text file already in the project (fetched by hand, or by another
    /// tool) in an entry's `texts`, with its sha256. Replaces a text at the same path,
    /// and updates the <name>.json manifest that `read` left beside a <name>.txt.
    Attach {
        /// Registry key of the entry.
        #[arg(long)]
        key: String,
        /// The text file; its path must be inside the project root. Symlinks on
        /// the path are kept, so a linked sources directory may lead elsewhere.
        #[arg(long, value_name = "PATH")]
        text: PathBuf,
        /// Where the text came from, such as the URL of the original.
        #[arg(long, value_name = "URL")]
        origin: Option<String>,
        /// When the original was downloaded (RFC 3339, such as 2026-11-07T10:00:00Z).
        #[arg(long, value_name = "TIME", value_parser = parse_timestamp)]
        retrieved: Option<String>,
        /// How the text was extracted from its PDF: plain, layout (`pdftotext
        /// -layout`) or docling.
        #[arg(long, value_enum, value_name = "MODE")]
        extraction: Option<registry::Extraction>,
        /// Registry file (overrides [papers] registry).
        #[arg(long, value_name = "PATH")]
        registry: Option<PathBuf>,
    },
    /// Record `pdf_sha256` for texts that `read` saved before it recorded that
    /// field, so that `read --extraction <mode>` can extract them again from the
    /// saved PDF. For each <name>.json manifest without one and with <name>.pdf
    /// beside it, extracts the PDF in the text's recorded mode (plain, then
    /// layout, when none is recorded) and records the PDF's sha256, in the
    /// manifest and the registry, only when that gives the recorded text
    /// sha256. A <name>.txt with <name>.pdf and no manifest gets one from the
    /// registry text that lists it. Other texts are left unchanged and listed
    /// as `not reproduced`. Makes no network request.
    RecordPdfs {
        /// Directory of the texts, their PDFs and manifests (default: the one
        /// with most of the registry's texts, else sources/text under the
        /// project root).
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
        /// Print what would be recorded; write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Registry file (overrides [papers] registry).
        #[arg(long, value_name = "PATH")]
        registry: Option<PathBuf>,
    },
    /// Fill the `abstract` field of entries that have none, from arXiv (by
    /// arXiv id) and OpenAlex (by DOI or OpenAlex id), with the response cache.
    /// Sends only those ids; downloads no PDF. Changes no other field.
    Abstracts {
        /// Only these entries (repeatable; default: every entry).
        #[arg(long = "key", value_name = "KEY")]
        keys: Vec<String>,
        /// Look up at most this many entries.
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Print what would be added; write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Registry file (overrides [papers] registry).
        #[arg(long, value_name = "PATH")]
        registry: Option<PathBuf>,
    },
    /// Three-way by-key merge of rf.reference/1 registries, for use as a Git
    /// custom merge driver (`papers registry merge %O %A %B`). Merges entries
    /// by key and field-by-field (keeping the union of `texts[]` by path),
    /// overwrites <OURS>, and exits 0 when clean or 1 on a conflict.
    Merge {
        /// Ancestor (base) registry file (%O).
        #[arg(value_name = "BASE")]
        base: PathBuf,
        /// Current (ours) registry file (%A); overwritten with the merged result.
        #[arg(value_name = "OURS")]
        ours: PathBuf,
        /// Other (theirs) registry file (%B).
        #[arg(value_name = "THEIRS")]
        theirs: PathBuf,
    },
}

/// The registry entry for a text file inside the project: its root-relative path
/// (with `/` separators) and sha256, and the file's path as named.
///
/// The path is taken as written, after removing `.` and `..`, and is inside
/// the project when one of its directories is the project root, under any name
/// (the root may be reached through a link). Directories below that may be
/// symlinks, so a `sources` directory linked to shared storage is accepted and
/// the text is recorded under its in-project name. A symlinked file must point
/// into the project or into its own directory.
fn local_text(
    config: &config::Config,
    cwd: &Path,
    path: &Path,
    origin: Option<String>,
) -> Result<(registry::Text, PathBuf), String> {
    let canonical =
        |p: &Path| std::fs::canonicalize(p).map_err(|e| format!("{}: {e}", p.display()));
    let raw = cwd.join(path);
    let given = config::normalize(&raw);
    if !given.is_file() {
        // Says why: missing, or a directory.
        std::fs::metadata(&given).map_err(|e| format!("{}: {e}", given.display()))?;
        return Err(format!("{} is not a file", given.display()));
    }
    // `..` is removed here by its name, but the system resolves a `..` after a
    // symlinked directory from the link's target: the two can be other files.
    if std::fs::canonicalize(&raw).ok() != std::fs::canonicalize(&given).ok() {
        return Err(format!(
            "{}: a `..` after a symlinked directory leads elsewhere than the path without it; \
             name the file without `..`",
            raw.display()
        ));
    }
    let root = canonical(&config.root)?;
    let outside = |what: &str| {
        format!(
            "{} {what} outside the project root {}; texts are recorded relative to it",
            given.display(),
            config.root.display()
        )
    };
    let rel = given
        .ancestors()
        .find(|dir| std::fs::canonicalize(dir).is_ok_and(|d| d == root))
        .map(|dir| given.strip_prefix(dir).expect("an ancestor is a prefix"))
        .ok_or_else(|| outside("is"))?;
    if std::fs::symlink_metadata(&given).is_ok_and(|m| m.is_symlink()) {
        let target = canonical(&given)?;
        let dir = canonical(given.parent().expect("a file has a parent"))?;
        if !target.starts_with(&root) && !target.starts_with(&dir) {
            return Err(outside("is a symlink to a file"));
        }
    }
    let rel = rel
        .iter()
        .map(|c| c.to_str())
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| format!("{}: the path is not valid UTF-8", given.display()))?
        .join("/");
    let bytes = std::fs::read(&given).map_err(|e| format!("{}: {e}", given.display()))?;
    if bytes.is_empty() {
        return Err(format!("{} is empty", given.display()));
    }
    if std::str::from_utf8(&bytes).is_err() {
        return Err(format!(
            "{} is not UTF-8 text; attach the extracted text, not the PDF",
            given.display()
        ));
    }
    let text = registry::Text {
        path: rel,
        sha256: http::sha256_hex(&bytes),
        origin,
        retrieved: None,
        extra: Default::default(),
    };
    Ok((text, given))
}

/// The manifest `read` left beside the text at `file` (`<name>.json` beside
/// `<name>.txt`, `<name>.docling.json` beside `<name>.docling.md`), with its
/// path. `None` when there is none, or when the JSON file there is not a
/// manifest of the text at `path`, which is said.
fn sidecar_manifest(file: &Path, path: &str) -> Result<Option<(PathBuf, registry::Text)>, String> {
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let sidecar = if let Some(stem) = name.strip_suffix(docling::TEXT_SUFFIX) {
        file.with_file_name(format!("{stem}{}", docling::MANIFEST_SUFFIX))
    } else if file
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("txt"))
    {
        file.with_extension("json")
    } else {
        return Ok(None);
    };
    let bytes = match std::fs::read(&sidecar) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", sidecar.display())),
    };
    match serde_json::from_slice::<registry::Text>(&bytes) {
        Ok(t) if t.path == path => Ok(Some((sidecar, t))),
        _ => {
            println!(
                "manifest: left {} alone; it is not a manifest of {path}",
                sidecar.display()
            );
            Ok(None)
        }
    }
}

/// Fills in what `text` leaves unset from `old`, an earlier record of a text at
/// the same path: its origin, and when the file is unchanged (same sha256), its
/// download time and other fields (the extraction mode, and fields this
/// version does not know). Returns notes on what a changed file drops.
fn inherit(text: &mut registry::Text, old: &registry::Text) -> Vec<String> {
    if text.origin.is_none() {
        text.origin.clone_from(&old.origin);
    }
    if old.sha256 == text.sha256 {
        if text.retrieved.is_none() {
            text.retrieved.clone_from(&old.retrieved);
        }
        for (k, v) in &old.extra {
            text.extra.entry(k.clone()).or_insert_with(|| v.clone());
        }
        return Vec::new();
    }
    // A changed file may be another extraction or download: what was recorded
    // for the old one is not carried over, but said.
    let mut notes = Vec::new();
    let old_mode = match old.extraction() {
        Ok(mode) => mode.map(|m| m.name().to_owned()),
        Err(value) => Some(value),
    };
    if let (Ok(None), Some(mode)) = (text.extraction(), old_mode) {
        notes.push(format!(
            "note: {} changed; its recorded extraction mode {mode} is dropped \
             (--extraction to record one)",
            text.path
        ));
    }
    if let (None, Some(at)) = (&text.retrieved, &old.retrieved) {
        notes.push(format!(
            "note: {} changed; its recorded download time {at} is dropped \
             (--retrieved to record one)",
            text.path
        ));
    }
    notes
}

/// Records `text` in entry `key`'s `texts`, replacing a text at the same path.
/// With `file`, the text's file, the manifest `read` left beside it is read
/// first and rewritten with the recorded text, under the registry's lock; when
/// that write fails, the registry is left unchanged. What `text` leaves unset
/// is filled in from those of the manifest and the replaced text that record
/// the same file (same sha256), then from the others (see `inherit`). Returns the text as recorded and the manifest's path, if any.
fn record_text(
    config: &config::Config,
    key: &str,
    mut text: registry::Text,
    file: Option<&Path>,
    missing: impl FnOnce() -> String,
) -> Result<(registry::Text, Option<PathBuf>), String> {
    let (text, manifest, notes) = registry::update(&config.registry, |records| {
        let r = records
            .iter_mut()
            .find(|r| r.key == key)
            .ok_or_else(missing)?;
        if let Some(target) = &r.duplicate_of {
            println!("note: entry {key} is a duplicate of {target}");
        }
        let manifest = match file {
            Some(file) => sidecar_manifest(file, &text.path)?,
            None => None,
        };
        // Records of this very file first: a stale one's origin is older.
        let mut older: Vec<&registry::Text> = manifest.iter().map(|(_, t)| t).collect();
        older.extend(r.texts.iter().filter(|t| t.path == text.path));
        older.sort_by_key(|t| t.sha256 != text.sha256);
        let mut notes = Vec::new();
        for old in older {
            for note in inherit(&mut text, old) {
                if !notes.contains(&note) {
                    notes.push(note);
                }
            }
        }
        if let Some((sidecar, _)) = &manifest {
            let line = serde_json::to_string(&text).expect("texts serialize");
            derivative::write(sidecar, format!("{line}\n").as_bytes())?;
        }
        // An entry keeps one Docling text: a new one replaces it, wherever it is.
        // A text read again keeps its place.
        let docling = is_docling(&text);
        let replaced = |t: &registry::Text| t.path == text.path || (docling && is_docling(t));
        let at = r.texts.iter().position(replaced);
        r.texts.retain(|t| !replaced(t));
        match at {
            Some(at) => r.texts.insert(at.min(r.texts.len()), text.clone()),
            None => r.texts.push(text.clone()),
        }
        Ok((text, manifest.map(|(path, _)| path), notes))
    })?;
    for note in notes {
        println!("{note}");
    }
    Ok((text, manifest))
}

/// What `record_pdfs` found; texts are named by key (see `record_pdfs`).
#[derive(Debug, Default, PartialEq)]
struct PdfRecords {
    recorded: Vec<String>,
    not_reproduced: Vec<String>,
    /// Manifests that already had a `pdf_sha256`.
    already: usize,
    /// Manifests without a `<name>.pdf` beside them.
    no_pdf: usize,
}

/// The mode and extractor with which the PDF at `path`, whose bytes are
/// `bytes`, gives the text with `sha256` in `mode`, or why none does.
/// `pdftotext` gives the program, or why it cannot run.
///
/// A plain text came from pdf-extract or from `pdftotext`: which one `read`
/// kept depended on the title it knew then, so both are tried here, and either
/// reproducing the text shows that it came from this PDF. A layout text came
/// from `pdftotext -layout` only. A text with no recorded mode, such as one
/// attached by hand, is tried in plain mode, then in layout mode.
fn reproduce<'a>(
    path: &Path,
    bytes: &[u8],
    mode: Result<Option<registry::Extraction>, String>,
    sha256: &str,
    pdftotext: impl Fn() -> Result<&'a str, String>,
) -> Result<(registry::Extraction, String), String> {
    use registry::Extraction::{Docling, Layout, Plain};
    let same = |text: &str| http::sha256_hex(text.as_bytes()) == sha256;
    let run = |program: &str, layout: bool| {
        pdf::pdftotext(
            program,
            path,
            layout,
            pdf::PDFTOTEXT_TIMEOUT,
            pdf::PDFTOTEXT_MAX_OUTPUT,
        )
    };
    let plain = || {
        let first = match pdf::extract_text(bytes) {
            Ok(text) if same(&text) => return Ok((Plain, "pdf-extract".to_owned())),
            Ok(_) => "pdf-extract gives another text".to_owned(),
            Err(e) => e,
        };
        let program = pdftotext().map_err(|e| format!("{first}; {e}"))?;
        match run(program, false) {
            Ok(text) if same(&text) => Ok((Plain, program.to_owned())),
            Ok(_) => Err(format!("{first}, and so does {program}")),
            Err(e) => Err(format!("{first}; {e}")),
        }
    };
    let layout = || {
        let program = pdftotext()
            .map_err(|e| format!("layout extraction needs pdftotext from Poppler ({e})"))?;
        match run(program, true)? {
            text if same(&text) => Ok((Layout, format!("{program} -layout"))),
            _ => Err(format!("{program} -layout gives another text")),
        }
    };
    match mode {
        Ok(None) => plain().or_else(|p| {
            layout().map_err(|l| {
                format!("no mode is recorded; in plain mode, {p}; in layout mode, {l}")
            })
        }),
        Ok(Some(Plain)) => plain(),
        Ok(Some(Layout)) => layout(),
        Ok(Some(Docling)) => {
            Err("a Docling text has its own <name>.docling.json manifest".to_owned())
        }
        Err(value) => Err(format!(
            "its extraction mode {value} is not known to this version of papers"
        )),
    }
}

/// Records `pdf_sha256` for the texts in `dir` that `read` saved before it
/// recorded that field: each `<name>.json` manifest of `<name>.txt` without a
/// `pdf_sha256` and with `<name>.pdf` beside it. A `<name>.txt` with
/// `<name>.pdf` beside it and no `<name>.json`, such as a text attached by
/// hand, gets its manifest from the registry text that lists its path with the
/// file's sha256. The PDF is extracted in the text's recorded mode, or in plain
/// then layout mode when none is recorded (see `reproduce`). Only when that
/// gives the recorded text sha256 is the PDF's sha256 written to the manifest
/// and to each registry text with the same path and sha256, under the
/// registry's lock; a text with no recorded mode also gets the mode that
/// reproduced it. Any other text is left as it is and listed. Makes no network
/// request; with `dry_run`, writes nothing.
///
/// A text is named by the keys of the registry entries that list its path,
/// else by its file name without the extension. `pdftotext` is
/// `pdf::PDFTOTEXT`, or a stand-in in tests.
fn record_pdfs(
    config: &config::Config,
    dir: &Path,
    dry_run: bool,
    pdftotext: &str,
) -> Result<PdfRecords, String> {
    struct Reproduced {
        manifest: PathBuf,
        /// The manifest as it was read; `None` when there was none.
        was: Option<registry::Text>,
        text: registry::Text,
        key: String,
        pdf_sha256: String,
        mode: registry::Extraction,
        extractor: String,
    }
    let at = |path: &Path, e: std::io::Error| format!("{}: {e}", path.display());
    let mut files = std::fs::read_dir(dir)
        .map_err(|e| at(dir, e))?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| at(dir, e))?;
    files.sort();
    let has = |path: &Path| files.binary_search_by(|p| p.as_path().cmp(path)).is_ok();
    let known = registry::load(&config.registry)?.unwrap_or_default();
    // Started once, and only when a text needs it.
    let checked = std::cell::OnceCell::new();
    let program = || {
        checked
            .get_or_init(|| pdf::check_pdftotext(pdftotext))
            .clone()
            .map(|()| pdftotext)
    };
    let mut out = PdfRecords::default();
    let mut reproduced = Vec::new();
    for file in &files {
        let (manifest, text, was) = match file.extension().and_then(|e| e.to_str()) {
            // A Docling manifest records its PDF's sha256 when it is written.
            Some("json")
                if !structure::is_sidecar(file)
                    && !file.to_string_lossy().ends_with(docling::MANIFEST_SUFFIX) =>
            {
                let path = config.display(&file.with_extension("txt"));
                let bytes = std::fs::read(file).map_err(|e| at(file, e))?;
                let Some(text) = serde_json::from_slice::<registry::Text>(&bytes)
                    .ok()
                    .filter(|t| t.path == path)
                else {
                    println!(
                        "skipped: {} is not a manifest of {path}",
                        config.display(file)
                    );
                    continue;
                };
                (file.clone(), text.clone(), Some(text))
            }
            Some("txt")
                if !has(&file.with_extension("json")) && has(&file.with_extension("pdf")) =>
            {
                let path = config.display(file);
                let listed: Vec<&registry::Text> = known
                    .iter()
                    .flat_map(|r| &r.texts)
                    .filter(|t| t.path == path)
                    .collect();
                if listed.is_empty() {
                    println!("skipped: {path} has no manifest, and no registry entry lists it");
                    continue;
                }
                let sha256 = std::fs::read(file)
                    .map(|b| http::sha256_hex(&b))
                    .map_err(|e| at(file, e))?;
                let Some(&text) = listed.iter().find(|t| t.sha256 == sha256) else {
                    println!(
                        "skipped: {path} has no manifest, and the registry lists it with another sha256"
                    );
                    continue;
                };
                (file.with_extension("json"), text.clone(), None)
            }
            _ => continue,
        };
        let path = text.path.clone();
        if text.pdf_sha256().is_some() {
            out.already += 1;
            continue;
        }
        let pdf_path = manifest.with_extension("pdf");
        let pdf = match std::fs::read(&pdf_path) {
            Ok(pdf) => pdf,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                out.no_pdf += 1;
                continue;
            }
            Err(e) => return Err(at(&pdf_path, e)),
        };
        let keys: Vec<&str> = known
            .iter()
            .filter(|r| r.texts.iter().any(|t| t.path == path))
            .map(|r| r.key.as_str())
            .collect();
        let key = match keys.is_empty() {
            true => manifest
                .with_extension("")
                .file_name()
                .map_or_else(|| path.clone(), |name| name.to_string_lossy().into_owned()),
            false => keys.join(","),
        };
        let pdf_sha256 = http::sha256_hex(&pdf);
        // pdftotext reads the file, not `pdf`: the two must be the same PDF.
        let found = reproduce(&pdf_path, &pdf, text.extraction(), &text.sha256, program).and_then(
            |found| match sha256_file(&pdf_path).as_deref() == Some(pdf_sha256.as_str()) {
                true => Ok(found),
                false => Err("the PDF changed during the run".to_owned()),
            },
        );
        match found {
            Ok((mode, extractor)) => reproduced.push(Reproduced {
                manifest,
                was,
                text,
                key,
                pdf_sha256,
                mode,
                extractor,
            }),
            Err(why) => {
                println!("not reproduced: {key} ({path}): {why}");
                out.not_reproduced.push(key);
            }
        }
    }
    let nothing = reproduced.is_empty();
    let record = |records: &mut Vec<registry::Reference>| -> Result<(), String> {
        for found in reproduced {
            let Reproduced {
                manifest,
                was,
                mut text,
                key,
                pdf_sha256,
                mode,
                extractor,
            } = found;
            // The manifest as it is under the lock: a `read` may have replaced
            // the text, or written a manifest for one that had none.
            let now = match std::fs::read(&manifest) {
                Ok(now) => Some(serde_json::from_slice::<registry::Text>(&now).ok()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(at(&manifest, e)),
            };
            if now != was.clone().map(Some) {
                println!(
                    "not reproduced: {key} ({}): its manifest changed during the run",
                    text.path
                );
                out.not_reproduced.push(key);
                continue;
            }
            let unmoded = text.extraction() == Ok(None);
            if unmoded {
                text.set_extraction(mode);
            }
            text.set_pdf_sha256(pdf_sha256.clone());
            if !dry_run {
                let line = format!(
                    "{}\n",
                    serde_json::to_string(&text).expect("texts serialize")
                );
                match was {
                    Some(_) => derivative::write(&manifest, line.as_bytes())?,
                    // `read` writes its manifest outside the registry's lock: one
                    // written since the check above wins.
                    None => {
                        match std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&manifest)
                            .and_then(|mut file| {
                                std::io::Write::write_all(&mut file, line.as_bytes())
                            }) {
                            Ok(()) => {}
                            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                                println!(
                                    "not reproduced: {key} ({}): its manifest changed during the run",
                                    text.path
                                );
                                out.not_reproduced.push(key);
                                continue;
                            }
                            Err(e) => return Err(at(&manifest, e)),
                        }
                    }
                }
            }
            let mut in_registry = false;
            for t in records
                .iter_mut()
                .flat_map(|r| &mut r.texts)
                .filter(|t| t.path == text.path && t.sha256 == text.sha256)
                .filter(|t| t.pdf_sha256().is_none())
            {
                if t.extraction() == Ok(None) {
                    t.set_extraction(mode);
                }
                t.set_pdf_sha256(pdf_sha256.clone());
                in_registry = true;
            }
            println!(
                "{}: {key} ({}): pdf_sha256 {pdf_sha256}{}, reproduced by {extractor}; {}{}",
                if dry_run { "would record" } else { "recorded" },
                text.path,
                match unmoded {
                    true => format!(" and extraction {}", mode.name()),
                    false => String::new(),
                },
                match was {
                    Some(_) => "in the manifest",
                    None => "in a new manifest",
                },
                match in_registry {
                    true => " and the registry",
                    false => " only (no registry entry lists this text with this sha256)",
                }
            );
            out.recorded.push(key);
        }
        Ok(())
    };
    if nothing {
        // Nothing to write: the registry is not rewritten.
    } else if dry_run || !config.registry.is_file() {
        record(&mut { known })?;
    } else {
        registry::update(&config.registry, record)?;
    }
    Ok(out)
}

/// An RFC 3339 time, in UTC to the second as `read` records it.
fn parse_timestamp(s: &str) -> Result<String, String> {
    let t: jiff::Timestamp = s
        .parse()
        .map_err(|e| format!("expected an RFC 3339 time such as 2026-11-07T10:00:00Z: {e}"))?;
    let t = t
        .round(jiff::Unit::Second)
        .map_err(|e| format!("{s}: {e}"))?;
    Ok(t.to_string())
}

fn parse_date(s: &str) -> Result<Date, String> {
    let ok = s.len() == 10 && s.as_bytes()[4] == b'-' && s.as_bytes()[7] == b'-';
    ok.then(|| s.parse::<Date>().ok())
        .flatten()
        .ok_or_else(|| format!("expected a date as YYYY-MM-DD, got {s:?}"))
}

fn exit_code(result: Result<bool, String>) -> ExitCode {
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(message) => {
            eprintln!("papers: error: {message}");
            ExitCode::from(2)
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // Commands that do not need `research.toml` run before config loading, so
    // a mid-merge or broken config file never blocks the Git merge driver.
    match &cli.command {
        Command::Registry {
            action: RegistryAction::Merge { base, ours, theirs },
        } => return exit_code(registry_merge::merge_files(base, ours, theirs)),
        Command::Setup {
            global: true,
            dry_run,
        } => return exit_code(setup::run_global(*dry_run)),
        _ => {}
    }
    let config = match load_config(&cli) {
        Ok(config) => config,
        Err(message) => {
            eprintln!("papers: error: {message}");
            return ExitCode::from(2);
        }
    };
    let mut http = Http::new().with_cache(http::Cache {
        dir: config.cache_dir.join("http"),
        refresh: cli.refresh,
    });
    if let Some(secs) = effective_max_wait(&cli) {
        http = http.with_max_wait(std::time::Duration::from_secs(secs));
    }
    let result = match cli.command {
        Command::Fetch {
            refs,
            title,
            no_log,
            with_abstract: _,
            no_abstract,
            json,
        } => {
            let out = Output {
                with_abstract: !no_abstract,
                json,
                log: !no_log,
            };
            match title {
                Some(title) => fetch_title(&http, &config, &title, out, cli.refresh),
                None => fetch(&Client::new(&http), &http, &config, &refs, out, cli.refresh),
            }
        }
        Command::Search {
            query,
            source,
            max,
            since,
            categories,
            sort,
            no_log,
            with_abstract,
            json,
        } if source != sources::Source::Arxiv => {
            let out = Output {
                with_abstract,
                json,
                log: !no_log,
            };
            if !categories.is_empty() || sort.is_some() {
                Err(format!(
                    "--category and --sort apply to arXiv only, not --source {}",
                    source.name()
                ))
            } else {
                search_source(&http, &config, source, &query, max.into(), since, out)
            }
        }
        Command::Search {
            query,
            source: _,
            max,
            since,
            categories,
            sort,
            no_log,
            with_abstract,
            json,
        } => {
            let sort = sort.unwrap_or(Sort::Submitted);
            let params = serde_json::json!({
                "max": max,
                "since": since.map(|d| d.to_string()),
                "categories": categories,
                "sort": format!("{sort:?}").to_lowercase(),
            });
            let arxiv_query = arxiv::build_query(&query, &categories, since);
            let hint = arxiv::and_hint(&query, &categories, since);
            let mut params = params;
            params["arxiv_query"] = arxiv_query.clone().into();
            search(
                &Client::new(&http),
                &config,
                (&query, &arxiv_query, hint.as_deref()),
                sort,
                max.into(),
                params,
                Output {
                    with_abstract,
                    json,
                    log: !no_log,
                },
            )
        }
        Command::Read {
            reference,
            file,
            origin,
            key,
            out,
            record,
            force,
            extraction,
            no_browser,
        } => read(
            &http,
            &config,
            &ReadOptions {
                reference,
                file,
                origin,
                key,
                out,
                record,
                force,
                extraction,
                browser: !no_browser,
            },
            pdf::PDFTOTEXT,
        ),
        Command::Verify {
            keys,
            unverified,
            limit,
            record,
            notes,
            format,
        } => verify(
            &http,
            &config,
            &VerifyOptions {
                keys,
                unverified,
                limit,
                record,
                notes,
                format,
            },
        ),
        Command::Stub { id, title, write } => {
            let work = match (id, title) {
                (Some(id), _) => StubWork::Ref(id),
                (None, Some(title)) => StubWork::Title(title),
                (None, None) => unreachable!("clap requires a reference or --title"),
            };
            stub(&http, &config, &work, write)
        }
        Command::Seen {
            reference,
            title,
            json,
        } => seen(
            &Client::new(&http),
            &config,
            reference.as_deref(),
            title.as_deref(),
            json,
        ),
        Command::Next {
            count,
            peek,
            catalogue,
            registry,
        } => next_cmd(config, count, peek, catalogue, registry),
        Command::Refs { args } => refs_cmd(&http, &config, &args),
        Command::CitedBy { args, since, sort } => citations(
            &http,
            &config,
            graph::Direction::CitedBy(graph::CitedByOptions { since, sort }),
            &args,
        ),
        Command::Bib { keys, format } => export_bib(&config, &keys, format),
        Command::Cite {
            docs,
            out,
            patterns,
            replace,
            style,
            json,
        } => cite_docs(
            &config,
            &CiteOptions {
                docs,
                out,
                patterns,
                replace,
                style,
                json,
            },
        ),
        Command::Structure {
            targets,
            all,
            dry_run,
        } => structure_cmd(&config, &targets, all, dry_run),
        Command::Card {
            preflight: true,
            cap,
            ..
        } => card::preflight(&config, cap.unwrap_or(card::PREFLIGHT_CAP)),
        Command::Card {
            key,
            docling,
            force,
            reply,
            ..
        } => card::run(
            &config,
            &key.expect("clap requires --key without --preflight"),
            docling,
            force,
            reply.as_deref(),
        ),
        Command::Registry { action } => registry(config, action, &http),
        Command::Setup { dry_run, .. } => setup::run_repo(&config, dry_run),
        Command::Config { json } => {
            show_config(&config, json);
            Ok(true)
        }
    };
    exit_code(result)
}

fn export_bib(
    config: &config::Config,
    keys: &[String],
    format: bib::Format,
) -> Result<bool, String> {
    let records = registry::load(&config.registry)?
        .ok_or_else(|| format!("no registry at {}", config.display(&config.registry)))?;
    let by_key: HashMap<&str, &registry::Reference> =
        records.iter().map(|r| (r.key.as_str(), r)).collect();
    let resolver = cite::Resolver::new(&records)?;
    let mut chosen: Vec<&registry::Reference> = Vec::new();
    if keys.is_empty() {
        let mut all: Vec<&registry::Reference> = records
            .iter()
            .filter(|r| r.duplicate_of.is_none())
            .collect();
        all.sort_by(|a, b| registry::key_order(&a.key, &b.key));
        chosen = all;
    }
    for key in keys {
        let entry = *by_key.get(key.as_str()).ok_or_else(|| {
            format!(
                "{}: no entry with key {key}",
                config.display(&config.registry)
            )
        })?;
        let r = resolver.canonical(entry)?;
        if r.key != entry.key {
            eprintln!(
                "papers: entry {key} is a duplicate of {0}; exporting {0}",
                r.key
            );
        }
        if !chosen.iter().any(|c| c.key == r.key) {
            chosen.push(r);
        }
    }
    let citekey = |r: &registry::Reference| resolver.citekey(r).to_owned();
    let mut out = std::io::stdout().lock();
    let text = match format {
        bib::Format::Bibtex => chosen
            .iter()
            .map(|r| bib::bibtex(r, &citekey(r)))
            .collect::<Vec<_>>()
            .join("\n"),
        bib::Format::CslJson => {
            let items: Vec<serde_json::Value> =
                chosen.iter().map(|r| bib::csl(r, &citekey(r))).collect();
            serde_json::to_string_pretty(&items).expect("CSL-JSON serializes") + "\n"
        }
    };
    out.write_all(text.as_bytes())
        .map_err(|e| format!("stdout: {e}"))?;
    Ok(true)
}

struct CiteOptions {
    docs: Vec<PathBuf>,
    out: Option<PathBuf>,
    patterns: Vec<String>,
    replace: Option<String>,
    style: cite::Style,
    json: bool,
}

fn cite_docs(config: &config::Config, o: &CiteOptions) -> Result<bool, String> {
    let patterns = cite::Patterns::new(if o.patterns.is_empty() {
        &config.cite_patterns
    } else {
        &o.patterns
    })?;
    let template = o
        .replace
        .as_deref()
        .or(config.cite_replace.as_deref())
        .unwrap_or(cite::DEFAULT_REPLACE);
    let records = registry::load(&config.registry)?
        .ok_or_else(|| format!("no registry at {}", config.display(&config.registry)))?;
    let resolver = cite::Resolver::new(&records)?;
    let mut numbering = cite::Numbering::default();
    let mut rewritten: Vec<(PathBuf, String)> = Vec::new();
    let mut unknown = 0;
    let mut citations = 0;
    for doc in &o.docs {
        let text = std::fs::read_to_string(doc).map_err(|e| format!("{}: {e}", doc.display()))?;
        let mut replacements = Vec::new();
        for c in cite::scan(&text, &patterns) {
            let Some(r) = resolver.resolve(&c.key)? else {
                eprintln!(
                    "{}:{}:{}: unknown citation key {}",
                    doc.display(),
                    c.line,
                    c.column,
                    c.key
                );
                unknown += 1;
                continue;
            };
            citations += 1;
            let n = numbering.number(&r.key);
            replacements.push((
                c.span,
                cite::expand(template, n, &r.key, resolver.citekey(r)),
            ));
        }
        rewritten.push((doc.clone(), cite::rewrite(&text, &replacements)));
    }
    if unknown > 0 {
        eprintln!("papers: {unknown} unknown citation key(s); nothing written");
        return Ok(false);
    }
    let targets: Vec<PathBuf> = match &o.out {
        Some(dir) => {
            let mut names = std::collections::HashSet::new();
            let mut targets = Vec::new();
            for (doc, _) in &rewritten {
                let name = doc
                    .file_name()
                    .ok_or_else(|| format!("{}: not a file name", doc.display()))?;
                if !names.insert(name.to_owned()) {
                    return Err(format!(
                        "two documents are named {}; --out would write both to one file",
                        name.to_string_lossy()
                    ));
                }
                let target = dir.join(name);
                let same = match (std::fs::canonicalize(doc), std::fs::canonicalize(&target)) {
                    (Ok(a), Ok(b)) => a == b,
                    _ => false,
                };
                if same {
                    return Err(format!(
                        "{} is the input itself; --out must not overwrite the documents",
                        target.display()
                    ));
                }
                targets.push(target);
            }
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            targets
        }
        None => Vec::new(),
    };
    // Every copy is staged before any is moved into place, so a failed write
    // leaves no mix of old and new outputs, and any write or rename error
    // drops and removes every remaining uncommitted temporary file.
    let mut staged: Vec<derivative::StagedFile> = Vec::with_capacity(targets.len());
    for (target, (_, text)) in targets.iter().zip(&rewritten) {
        staged.push(derivative::stage(target, text.as_bytes())?);
    }
    for file in staged {
        file.commit()?;
    }
    let by_key: HashMap<&str, &registry::Reference> =
        records.iter().map(|r| (r.key.as_str(), r)).collect();
    match o.style {
        cite::Style::Ipsj => eprintln!(
            "papers: style ipsj follows {} (read {})",
            cite::IPSJ_GUIDE,
            cite::IPSJ_ACCESSED
        ),
    }
    let mut out = std::io::stdout().lock();
    for (i, key) in numbering.order.iter().enumerate() {
        let r = by_key[key.as_str()];
        let text = match o.style {
            cite::Style::Ipsj => cite::ipsj(r),
        };
        let line = if o.json {
            serde_json::json!({"n": i + 1, "key": key, "citekey": resolver.citekey(r), "text": text})
                .to_string()
        } else {
            format!("[{}] {text}", i + 1)
        };
        writeln!(out, "{line}").map_err(|e| format!("stdout: {e}"))?;
    }
    eprintln!(
        "papers: {citations} citation(s) of {} work(s) in {} document(s){}",
        numbering.order.len(),
        o.docs.len(),
        if targets.is_empty() {
            String::new()
        } else {
            format!("; wrote {}", targets.len())
        }
    );
    Ok(true)
}

fn next_cmd(
    mut config: config::Config,
    count: u64,
    peek: bool,
    catalogue: Option<PathBuf>,
    registry_path: Option<PathBuf>,
) -> Result<bool, String> {
    let cwd = std::env::current_dir().map_err(|e| format!("current directory: {e}"))?;
    if let Some(path) = registry_path {
        config.registry = config::normalize(&cwd.join(path));
    }
    if let Some(path) = catalogue {
        config.catalogue = Some(config::normalize(&cwd.join(path)));
    }
    let result = next::next_numbers(&config, count, peek)?;
    for notice in &result.notices {
        eprintln!("papers: note: {notice}");
    }
    for n in result.numbers {
        println!("{n}");
    }
    Ok(true)
}

fn seen(
    arxiv: &Client,
    config: &config::Config,
    reference: Option<&str>,
    title: Option<&str>,
    json: bool,
) -> Result<bool, String> {
    let (index, notices) = seen::Index::load_with_worktrees(config)?;
    for notice in &notices {
        eprintln!("papers: note: {notice}");
    }
    if !index.loaded {
        return Err(format!(
            "nothing to look in: no registry {} and no notes directory {}",
            config.display(&config.registry),
            config.display(&config.notes)
        ));
    }
    let query = match reference {
        Some(r) => seen::parse_input(r)?,
        None => seen::Query {
            title: title.map(str::to_owned),
            ..seen::Query::default()
        },
    };
    let hits =
        seen::suppress_redundant_worktree_hits(seen::lookup_or_resolve(&index, &query, arxiv)?);
    for h in &hits {
        if json {
            println!("{}", serde_json::to_string(h).expect("hits serialize"));
        } else {
            println!("{}\t{}\t{}", h.key, h.origin, h.by);
        }
    }
    if hits.is_empty() {
        eprintln!("papers: not seen");
    }
    Ok(!hits.is_empty())
}

/// The structure of the text at the root-relative `path`, read from its file.
/// The text's own entries are those that record the path.
fn structure_of(
    config: &config::Config,
    records: &[registry::Reference],
    headings: &[regex::Regex],
    path: &str,
) -> Result<structure::Structure, String> {
    let file = config.root.join(path);
    let bytes = std::fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let sha256 = http::sha256_hex(&bytes);
    let own: Vec<String> = records
        .iter()
        .filter(|r| r.texts.iter().any(|t| t.path == path))
        .map(|r| r.key.clone())
        .collect();
    let recorded: Vec<&registry::Text> = records
        .iter()
        .flat_map(|r| &r.texts)
        .filter(|t| t.path == path)
        .collect();
    let extraction = recorded
        .iter()
        .find(|t| t.sha256 == sha256)
        .or(recorded.first())
        .and_then(|t| t.extra.get("extraction"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_owned();
    let markdown = file
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"));
    let mut built = structure::build(
        &String::from_utf8_lossy(&bytes),
        structure::TextInfo {
            path: path.to_owned(),
            sha256: sha256.clone(),
            lines: 0,
            extraction,
        },
        markdown,
        headings,
        &structure::Targets::new(records, &own),
        format!("papers {}", env!("CARGO_PKG_VERSION")),
    );
    if !recorded.is_empty() && recorded.iter().all(|t| t.sha256 != sha256) {
        built
            .warnings
            .push("the file's sha256 is not the one the registry records".to_owned());
    }
    Ok(built)
}

/// Writes the sidecar beside the text unless it already holds `built`; gives
/// the sidecar's path.
fn write_structure(
    config: &config::Config,
    built: &structure::Structure,
) -> Result<PathBuf, String> {
    let sidecar = structure::sidecar(&config.root.join(&built.text.path));
    let rendered = built.render();
    if std::fs::read_to_string(&sidecar).ok().as_deref() != Some(rendered.as_str()) {
        derivative::write(&sidecar, rendered.as_bytes())?;
    }
    Ok(sidecar)
}

/// `papers structure`: one line per text, then its warnings. False when a
/// text could not be read.
fn structure_cmd(
    config: &config::Config,
    targets: &[String],
    all: bool,
    dry_run: bool,
) -> Result<bool, String> {
    let cwd = std::env::current_dir().map_err(|e| format!("current directory: {e}"))?;
    let records = registry::load(&config.registry)?.unwrap_or_default();
    let mut paths: Vec<String> = Vec::new();
    let mut add = |path: String| {
        if !paths.contains(&path) {
            paths.push(path);
        }
    };
    if all {
        records
            .iter()
            .flat_map(|r| &r.texts)
            .for_each(|t| add(t.path.clone()));
    }
    for target in targets {
        match records.iter().find(|r| &r.key == target) {
            Some(r) if r.texts.is_empty() => {
                return Err(format!("entry {target} records no text"));
            }
            Some(r) => r.texts.iter().for_each(|t| add(t.path.clone())),
            None => add(config.display(&config::normalize(&cwd.join(target)))),
        }
    }
    let headings = structure::heading_patterns(&config.structure_headings)?;
    let mut ok = true;
    let (mut with_refs, mut with_abstract) = (0, 0);
    let mut unlisted = structure::Unlisted::default();
    for path in &paths {
        let built = match structure_of(config, &records, &headings, path) {
            Ok(built) => built,
            Err(e) => {
                eprintln!("papers: {e}");
                ok = false;
                continue;
            }
        };
        if !dry_run {
            write_structure(config, &built)?;
        }
        println!("{}", built.summary());
        for w in &built.warnings {
            println!("  warning: {w}");
        }
        with_refs += usize::from(built.references.known().is_some());
        unlisted.add(&built);
        with_abstract += usize::from(
            built
                .sections
                .iter()
                .any(|s| s.kind == structure::Kind::Abstract),
        );
    }
    println!(
        "{} texts{}: {with_refs} with a reference list, {with_abstract} with an abstract span",
        paths.len(),
        if dry_run { " (nothing written)" } else { "" }
    );
    if let Some(line) = unlisted.line() {
        println!("{line}");
    }
    Ok(ok)
}

fn registry(
    mut config: config::Config,
    action: RegistryAction,
    http: &Http,
) -> Result<bool, String> {
    let cwd = std::env::current_dir().map_err(|e| format!("current directory: {e}"))?;
    let set_registry = |config: &mut config::Config, path: Option<PathBuf>| {
        if let Some(path) = path {
            config.registry = config::normalize(&cwd.join(path));
        }
    };
    // `--catalogue` overrides the configured one and implies `--from catalogue`.
    let apply = |config: &mut config::Config, source: RegistrySource| {
        set_registry(config, source.registry);
        match source.catalogue {
            Some(path) => {
                config.catalogue = Some(config::normalize(&cwd.join(path)));
                source.from.or(Some(registry_cmd::From::Catalogue))
            }
            None => source.from,
        }
    };
    match action {
        RegistryAction::Build { source, dry_run } => {
            let from = apply(&mut config, source);
            let from = from.unwrap_or_else(|| registry_cmd::default_from(&config));
            registry_cmd::build(&config, from, dry_run)
        }
        RegistryAction::Check { source, format } => {
            let from = apply(&mut config, source);
            registry_cmd::check(&config, from, format)
        }
        RegistryAction::Remove {
            keys,
            source,
            dry_run,
        } => {
            let from = apply(&mut config, source);
            let from = from.unwrap_or_else(|| registry_cmd::default_from(&config));
            registry_cmd::remove(&config, from, &keys, dry_run)
        }
        RegistryAction::Attach {
            key,
            text,
            origin,
            retrieved,
            extraction,
            registry,
        } => {
            set_registry(&mut config, registry);
            if !config.registry.is_file() {
                return Err(format!(
                    "attach needs a registry; none at {}",
                    config.display(&config.registry)
                ));
            }
            let (mut text, file) = local_text(&config, &cwd, &text, origin)?;
            text.retrieved = retrieved;
            if let Some(mode) = extraction {
                text.set_extraction(mode);
            }
            let (text, manifest) = record_text(&config, &key, text, Some(&file), || {
                format!(
                    "{}: no entry with key {key}",
                    config.display(&config.registry)
                )
            })?;
            println!(
                "recorded in {} (key {key})",
                config.display(&config.registry)
            );
            if let Some(manifest) = manifest {
                println!("manifest: {} updated", manifest.display());
            }
            println!("{}", serde_json::to_string(&text).expect("texts serialize"));
            Ok(true)
        }
        RegistryAction::Abstracts {
            keys,
            limit,
            dry_run,
            registry,
        } => {
            set_registry(&mut config, registry);
            let client = openalex::Client::new(http);
            let lookup = |r: &registry::Reference| abstracts::from_openalex(&client, r);
            let got =
                abstracts::backfill(&config, &Client::new(http), &lookup, &keys, limit, dry_run)?;
            for line in &got.failed {
                eprintln!("papers: {line}");
            }
            println!(
                "{} abstracts {} ({} from arXiv, {} from OpenAlex), {} without an abstract at the \
                 source, {} failed, {} without an arXiv id, DOI or OpenAlex id, {} had one before",
                got.arxiv.len() + got.openalex.len(),
                if dry_run { "to add" } else { "added" },
                got.arxiv.len(),
                got.openalex.len(),
                got.without.len(),
                got.failed.len(),
                got.no_id,
                got.already
            );
            if !got.without.is_empty() {
                println!("without an abstract: {}", got.without.join(" "));
            }
            Ok(got.failed.is_empty())
        }
        RegistryAction::RecordPdfs {
            dir,
            dry_run,
            registry,
        } => {
            set_registry(&mut config, registry);
            let dir = match dir {
                Some(dir) => config::normalize(&cwd.join(dir)),
                None => {
                    let records = registry::load(&config.registry)?.unwrap_or_default();
                    default_text_dir(&config, &records, None)
                }
            };
            let found = record_pdfs(&config, &dir, dry_run, pdf::PDFTOTEXT)?;
            println!(
                "{} {}, {} not reproduced, {} already with a pdf_sha256, {} without a saved PDF",
                found.recorded.len(),
                if dry_run { "to record" } else { "recorded" },
                found.not_reproduced.len(),
                found.already,
                found.no_pdf
            );
            if !found.not_reproduced.is_empty() {
                println!("not reproduced: {}", found.not_reproduced.join(" "));
            }
            Ok(true)
        }
        RegistryAction::Merge { base, ours, theirs } => {
            registry_merge::merge_files(&base, &ours, &theirs)
        }
    }
}

fn effective_max_wait(cli: &Cli) -> Option<u64> {
    cli.max_wait.or(match cli.command {
        Command::Search { .. } => Some(http::DEFAULT_SEARCH_MAX_WAIT_S),
        _ => None,
    })
}

fn load_config(cli: &Cli) -> Result<config::Config, String> {
    let cwd = std::env::current_dir().map_err(|e| format!("current directory: {e}"))?;
    let env_cache_dir = std::env::var_os(config::CACHE_DIR_VAR);
    load_config_in(cli, &cwd, env_cache_dir.as_deref())
}

fn load_config_in(
    cli: &Cli,
    cwd: &Path,
    env_cache_dir: Option<&std::ffi::OsStr>,
) -> Result<config::Config, String> {
    let mut config = config::Config::load(cli.config.as_deref(), cwd)?;
    if let Some(notes) = &cli.papers {
        config.set_notes(cwd.join(notes));
    }
    if let Some(cache_dir) = &cli.cache_dir {
        if cache_dir.as_os_str().is_empty() {
            return Err("--cache-dir must not be empty".to_owned());
        }
        config.set_cache_dir(cache_dir, cwd);
    } else if let Some(cache_dir) = env_cache_dir.filter(|v| !v.is_empty()) {
        config.set_cache_dir(Path::new(cache_dir), cwd);
    }
    Ok(config)
}

fn show_config(c: &config::Config, json: bool) {
    let path = |p: &Path| p.display().to_string();
    let fields = [
        ("file", c.file.as_deref().map(path)),
        ("root", Some(path(&c.root))),
        ("notes", Some(c.display(&c.notes))),
        ("template", Some(c.display(&c.template))),
        ("registry", Some(c.display(&c.registry))),
        ("catalogue", c.catalogue.as_deref().map(|p| c.display(p))),
        ("search_log", Some(c.display(&c.search_log))),
        ("cache_dir", Some(c.display(&c.cache_dir))),
        ("docling", Some(c.docling.join(" "))),
        ("cards", Some(c.cards.to_string())),
        ("card_dir", Some(c.display(&c.card_dir))),
        ("card_command", Some(c.card_command.join(" "))),
        ("card_model", Some(c.card_model.clone())),
    ];
    if json {
        let map: serde_json::Map<String, serde_json::Value> = fields
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.map_or(serde_json::Value::Null, Into::into)))
            .collect();
        println!("{}", serde_json::Value::Object(map));
    } else {
        for (k, v) in fields {
            println!("{k:<12} {}", v.as_deref().unwrap_or("(none)"));
        }
    }
}

/// The note citing an arXiv paper, by its id or its journal DOI.
fn paper_note<'a>(index: &'a seen::Index, paper: &Paper) -> Option<&'a str> {
    index.note(&format!("arxiv:{}", paper.id)).or_else(|| {
        let doi = Doi::parse(paper.doi.as_deref()?)?;
        doi_note(index, &doi)
    })
}

fn doi_note<'a>(index: &'a seen::Index, doi: &Doi) -> Option<&'a str> {
    index.note(&Ref::from_doi(doi.clone()).key())
}

/// An arXiv paper as `fetch` and `search` print it. `seen`: the archive keys
/// that hold it, which `search` gives and `fetch` (which prints the registered
/// block instead) does not.
fn paper_text(
    paper: &Paper,
    note: Option<&str>,
    seen: Option<&[String]>,
    with_abstract: bool,
    json: bool,
) -> String {
    if json {
        #[derive(Serialize)]
        struct Line<'a> {
            #[serde(flatten)]
            paper: &'a Paper,
            note: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            seen: Option<&'a [String]>,
        }
        let line = Line {
            paper,
            note: note.map(str::to_owned),
            seen,
        };
        return serde_json::to_string(&line).expect("Paper serializes to JSON");
    }
    let mut out = seen
        .and_then(registered::seen_line)
        .map(|line| line + "\n")
        .unwrap_or_default();
    out += &format!(
        "{}v{} · published {} · updated {} · {}\n{}\n{}\n{}",
        paper.id,
        paper.version,
        paper.published,
        paper.updated,
        paper.primary_category,
        paper.title,
        paper.authors.join(", "),
        paper.abs_url
    );
    if let Some(j) = &paper.journal_ref {
        out += &format!("  [journal: {j}]");
    }
    if let Some(d) = &paper.doi {
        out += &format!("  [doi: {d}]");
    }
    if let Some(p) = note {
        out += &format!("\nnote: {p}");
    }
    if with_abstract && !paper.abstract_text.is_empty() {
        out += &format!("\n{}", paper.abstract_text);
    }
    out + "\n"
}

/// Prints the registry's entries for `input`, each as the registered block
/// and a blank line, or as `{"input", "registered"}` in JSON.
fn print_registered(input: &str, entries: &[registered::Registered], json: bool) {
    for r in entries {
        if json {
            println!("{}", serde_json::json!({ "input": input, "registered": r }));
        } else {
            println!("{}\n", r.block());
        }
    }
}

/// The registry's entries that match `query`, as the commands report them.
fn registered_for(
    config: &config::Config,
    index: &seen::Index,
    query: &seen::Query,
) -> Vec<registered::Registered> {
    index
        .registered(query)
        .into_iter()
        .map(|r| registered::Registered::new(config, r))
        .collect()
}

/// The line `search` prints when the log holds the same query and source.
fn earlier_line(e: &searchlog::Earlier, source: &str, log: &str) -> String {
    format!(
        "papers: searched before: last run {}, {} results ({} of this {source} query in {log})",
        e.at,
        e.results,
        match e.runs {
            1 => "1 run".to_owned(),
            n => format!("{n} runs"),
        }
    )
}

/// Says when the log holds the same search. A log that cannot be read is
/// said and does not stop the search.
fn report_earlier(config: &config::Config, same: &searchlog::Same) {
    let log = config.display(&config.search_log);
    match searchlog::earlier(&config.search_log, same) {
        Ok(Some(e)) => eprintln!("{}", earlier_line(&e, same.source, &log)),
        Ok(None) => {}
        Err(e) => eprintln!("papers: earlier runs not checked: {e}"),
    }
}

/// Unified DOI metadata: bibliographic fields from Crossref when it has the
/// DOI (else OpenAlex), abstract and open access from OpenAlex.
#[derive(Serialize)]
struct DoiLine<'a> {
    doi: &'a str,
    metadata_source: &'static str,
    title: String,
    authors: Vec<String>,
    /// `(field, date)` pairs: Crossref's posted/published/issued dates, or
    /// OpenAlex's publication date.
    dates: Vec<(String, String)>,
    earliest_year: Option<i64>,
    #[serde(rename = "type")]
    kind: Option<String>,
    venue: Option<String>,
    publisher: Option<String>,
    #[serde(rename = "abstract")]
    abstract_text: Option<&'a str>,
    openalex_id: Option<&'a str>,
    oa_status: Option<&'a str>,
    oa_locations: &'a [openalex::Location],
    url: String,
    note: Option<String>,
}

impl<'a> DoiLine<'a> {
    fn new(r: &'a Resolved, note: Option<&str>) -> Self {
        let rec: Record = r.record();
        let oa = r.openalex.as_ref();
        let (dates, kind, publisher) = match (&r.crossref, oa) {
            (Some(c), _) => (c.dates.clone(), Some(c.kind.clone()), c.publisher.clone()),
            (None, Some(o)) => (
                o.publication_date
                    .iter()
                    .map(|d| ("publication_date".to_owned(), d.clone()))
                    .collect(),
                o.kind.clone(),
                None,
            ),
            (None, None) => (Vec::new(), None, None),
        };
        DoiLine {
            doi: r.doi.as_str(),
            metadata_source: rec.source,
            title: rec.titles.last().cloned().unwrap_or_default(),
            authors: rec.authors,
            dates,
            earliest_year: r.earliest_year().0,
            kind,
            venue: r.venue(),
            publisher,
            abstract_text: r.abstract_text(),
            openalex_id: oa.map(|o| o.id.as_str()),
            oa_status: oa.and_then(|o| o.oa_status.as_deref()),
            oa_locations: oa.map_or(&[], |o| o.oa_locations.as_slice()),
            url: r.doi.url(),
            note: note.map(str::to_owned),
        }
    }
}

fn print_resolved(r: &Resolved, note: Option<&str>, with_abstract: bool, json: bool) {
    let line = DoiLine::new(r, note);
    if json {
        println!(
            "{}",
            serde_json::to_string(&line).expect("DOI metadata serializes to JSON")
        );
        return;
    }
    let mut head = format!("doi:{}", line.doi);
    if let Some(kind) = &line.kind {
        head += &format!(" · {kind}");
    }
    head += &format!(" · {}", line.metadata_source);
    if r.crossref.is_none() {
        head += " (not in Crossref)";
    }
    let mut out = format!("{head}\n{}\n{}", line.title, line.authors.join(", "));
    let publisher = line
        .publisher
        .as_deref()
        .filter(|p| !line.venue.as_deref().is_some_and(|v| v.starts_with(p)));
    let venue = [line.venue.as_deref(), publisher]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
    if !venue.is_empty() {
        out += &format!("\n{venue}");
    }
    let (earliest, years) = r.earliest_year();
    let dates: Vec<String> = line.dates.iter().map(|(f, d)| format!("{f} {d}")).collect();
    out += &format!("\ndates: {}", dates.join(", "));
    if let Some(y) = earliest {
        out += &format!(" · earliest year {y} ({years})");
    }
    out += &format!("\n{}", line.url);
    match &r.openalex {
        Some(o) => {
            out += &format!(
                "\nOpenAlex {} · OA {}",
                o.id,
                o.oa_status.as_deref().unwrap_or("unknown")
            );
            for loc in &o.oa_locations {
                out += &format!("\n  open access: {}", describe_location(loc));
            }
        }
        None => out += "\nOpenAlex: no record",
    }
    if let Some(p) = &line.note {
        out += &format!("\nnote: {p}");
    }
    if with_abstract {
        out += &format!(
            "\n{}",
            line.abstract_text
                .unwrap_or("(no abstract from OpenAlex or Crossref)")
        );
    }
    println!("{out}\n");
}

fn describe_location(loc: &openalex::Location) -> String {
    let (url, kind) = match (&loc.pdf_url, &loc.landing_page_url) {
        (Some(pdf), _) => (pdf.as_str(), "pdf"),
        (None, Some(page)) => (page.as_str(), "landing page"),
        (None, None) => ("(no URL)", "?"),
    };
    let detail = [Some(kind), loc.version.as_deref(), loc.source.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("; ");
    format!("{url} ({detail})")
}

fn report_error(input: &str, message: &str, json: bool) {
    if json {
        println!(
            "{}",
            serde_json::json!({ "input": input, "error": message })
        );
    } else {
        eprintln!("papers: {input}: {message}");
    }
}

/// How lookups print and whether they are logged.
#[derive(Clone, Copy)]
struct Output {
    with_abstract: bool,
    json: bool,
    log: bool,
}

fn paper_found(p: &Paper) -> searchlog::Found {
    searchlog::Found {
        id: format!("arxiv:{}v{}", p.id, p.version),
        title: Some(p.title.clone()),
        year: p.published.get(..4).and_then(|y| y.parse().ok()),
        doi: p.doi.clone(),
        arxiv: Some(p.id.clone()),
        openalex: None,
        url: Some(p.abs_url.clone()),
    }
}

fn work_found(w: &openalex::Work) -> searchlog::Found {
    searchlog::Found {
        id: format!("openalex:{}", w.id),
        title: Some(w.title.clone()),
        year: w.publication_year,
        doi: w.doi.as_ref().map(|d| d.as_str().to_owned()),
        openalex: Some(w.id.clone()),
        ..searchlog::Found::default()
    }
}

/// Appends log entries unless logging is off; `entries` builds them from the index.
fn log_searches(
    config: &config::Config,
    out: Output,
    index: &seen::Index,
    entries: impl FnOnce(&seen::Index) -> Vec<searchlog::Entry>,
) -> Result<(), String> {
    if !out.log {
        return Ok(());
    }
    searchlog::append(&config.search_log, &entries(index))
}

/// Prints metadata for `inputs`. A registered input prints the registered
/// block first and, unless `refresh` (`--refresh`), is not fetched.
fn fetch(
    arxiv: &Client,
    http: &Http,
    config: &config::Config,
    inputs: &[String],
    out: Output,
    refresh: bool,
) -> Result<bool, String> {
    let (with_abstract, json) = (out.with_abstract, out.json);
    let index = seen::Index::load(config)?;
    let mut logged: Vec<(String, &'static str, Vec<searchlog::Found>)> = Vec::new();
    let parsed: Vec<Result<Ref, String>> = inputs.iter().map(|s| Ref::parse(s)).collect();
    let registered: Vec<Vec<registered::Registered>> = inputs
        .iter()
        .map(|s| match seen::parse_input(s) {
            Ok(query) => registered_for(config, &index, &query),
            Err(_) => Vec::new(),
        })
        .collect();
    let skip = |i: usize| !refresh && !registered[i].is_empty();
    let arxiv_ids: Vec<ArxivId> = parsed
        .iter()
        .enumerate()
        .filter_map(|(i, r)| match r {
            Ok(Ref::Arxiv(id)) if !skip(i) => Some(id.clone()),
            _ => None,
        })
        .collect();
    let mut looked_up = if arxiv_ids.is_empty() {
        Vec::new()
    } else {
        arxiv.fetch(&arxiv_ids)
    }
    .into_iter();
    let mut all_ok = true;
    for (i, (input, reference)) in inputs.iter().zip(parsed).enumerate() {
        print_registered(input, &registered[i], json);
        if skip(i) {
            eprintln!("papers: {input}: registered; not fetched (--refresh to fetch)");
            continue;
        }
        let result = match reference {
            Err(message) => {
                if let Some(id) = openalex::parse_id(input) {
                    match openalex::Client::new(http).by_id(&id) {
                        Ok(Some(w)) => {
                            print_work(&index, &w, None, with_abstract, json);
                            logged.push((input.clone(), "openalex", vec![work_found(&w)]));
                            Ok(())
                        }
                        Ok(None) => {
                            logged.push((input.clone(), "openalex", Vec::new()));
                            Err(format!("not found: OpenAlex has no work {id}"))
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    Err(message)
                }
            }
            Ok(Ref::Arxiv(_)) => match looked_up.next().expect("one result per arXiv id") {
                Ok(paper) => {
                    let note = paper_note(&index, &paper);
                    println!("{}", paper_text(&paper, note, None, with_abstract, json));
                    logged.push((input.clone(), "arxiv", vec![paper_found(&paper)]));
                    Ok(())
                }
                Err(e) => {
                    if e.starts_with("not found") {
                        logged.push((input.clone(), "arxiv", Vec::new()));
                    }
                    Err(e)
                }
            },
            Ok(Ref::Doi(doi)) => match Resolved::fetch(http, &doi) {
                Ok(Some(r)) => {
                    print_resolved(&r, doi_note(&index, &doi), with_abstract, json);
                    let source = if r.crossref.is_some() {
                        "crossref"
                    } else {
                        "openalex"
                    };
                    let rec = r.record();
                    logged.push((
                        input.clone(),
                        source,
                        vec![searchlog::Found {
                            id: format!("doi:{doi}"),
                            title: rec.titles.first().cloned(),
                            year: r.earliest_year().0,
                            doi: Some(doi.as_str().to_owned()),
                            ..searchlog::Found::default()
                        }],
                    ));
                    Ok(())
                }
                Ok(None) => {
                    logged.push((input.clone(), "crossref", Vec::new()));
                    Err(format!(
                        "not found: neither Crossref nor OpenAlex knows doi:{doi}"
                    ))
                }
                Err(e) => Err(e),
            },
        };
        if let Err(message) = result {
            all_ok = false;
            report_error(input, &message, json);
        }
    }
    log_searches(config, out, &index, |index| {
        logged
            .iter()
            .map(|(query, source, found)| {
                searchlog::Entry::new(
                    source,
                    query,
                    serde_json::json!({"command": "fetch"}),
                    found,
                    index,
                )
            })
            .collect()
    })?;
    Ok(all_ok)
}

/// Prints an OpenAlex work; `score` is its title's similarity to a searched title.
fn print_work(
    index: &seen::Index,
    w: &openalex::Work,
    score: Option<f64>,
    with_abstract: bool,
    json: bool,
) {
    // By DOI, else by the OpenAlex id a note gives for a work without one.
    let note = w
        .doi
        .as_ref()
        .and_then(|d| doi_note(index, d))
        .or_else(|| index.note(&format!("openalex:{}", w.id.to_ascii_uppercase())))
        .map(str::to_owned);
    if json {
        #[derive(Serialize)]
        struct Line<'a> {
            #[serde(skip_serializing_if = "Option::is_none")]
            similarity: Option<f64>,
            #[serde(flatten)]
            work: &'a openalex::Work,
            note: Option<String>,
        }
        let line = Line {
            similarity: score.map(|s| (s * 100.0).round() / 100.0),
            work: w,
            note,
        };
        println!(
            "{}",
            serde_json::to_string(&line).expect("OpenAlex work serializes to JSON")
        );
        return;
    }
    let mut head = match score {
        Some(score) => format!("similarity {score:.2} · OpenAlex {}", w.id),
        None => format!("OpenAlex {}", w.id),
    };
    if let Some(d) = &w.doi {
        head += &format!(" · doi:{d}");
    }
    if let Some(y) = w.publication_year {
        head += &format!(" · {y}");
    }
    if let Some(k) = &w.kind {
        head += &format!(" · {k}");
    }
    let mut out = format!("{head}\n{}\n{}", w.title, w.authors.join(", "));
    if let Some(v) = &w.venue {
        out += &format!("\n{v}");
    }
    if let Some(n) = &note {
        out += &format!("\nnote: {n}");
    }
    if with_abstract {
        out += &format!(
            "\n{}",
            w.abstract_text
                .as_deref()
                .unwrap_or("(no abstract from OpenAlex)")
        );
    }
    println!("{out}\n");
}

fn fetch_title(
    http: &Http,
    config: &config::Config,
    title: &str,
    out: Output,
    refresh: bool,
) -> Result<bool, String> {
    let (with_abstract, json) = (out.with_abstract, out.json);
    let index = seen::Index::load(config)?;
    let registered = registered_for(
        config,
        &index,
        &seen::Query {
            title: Some(title.to_owned()),
            ..seen::Query::default()
        },
    );
    print_registered(title, &registered, json);
    if !refresh && !registered.is_empty() {
        eprintln!("papers: {title:?}: registered; not looked up (--refresh to look it up)");
        return Ok(true);
    }
    let results = openalex::Client::new(http).search_title(title, TITLE_RESULTS)?;
    log_searches(config, out, &index, |index| {
        let found: Vec<searchlog::Found> = results.iter().map(work_found).collect();
        vec![searchlog::Entry::new(
            "openalex",
            title,
            serde_json::json!({"command": "fetch", "by": "title", "per_page": TITLE_RESULTS}),
            &found,
            index,
        )]
    })?;
    if results.is_empty() {
        eprintln!("papers: OpenAlex found no works for title {title:?}");
        return Ok(false);
    }
    for w in &results {
        let score = text::similarity(title, &w.title);
        print_work(&index, w, Some(score), with_abstract, json);
    }
    Ok(true)
}

const ARXIV_RATE_LIMITED_ZERO_WARNING: &str =
    "papers: warning: arXiv rate-limited this run; 0 results may be false, re-run later";

fn search(
    client: &Client,
    config: &config::Config,
    (words, query, hint): (&str, &str, Option<&str>),
    sort: Sort,
    max: usize,
    params: serde_json::Value,
    out: Output,
) -> Result<bool, String> {
    let (with_abstract, json) = (out.with_abstract, out.json);
    if query.is_empty() {
        return Err("empty search query".to_owned());
    }
    report_earlier(
        config,
        &searchlog::Same {
            source: "arxiv",
            query: words,
            arxiv_query: Some(query),
            since: None,
        },
    );
    let found = client.search(query, sort, max)?;
    let (total, results) = (found.total, found.papers);
    if found.rate_limited_zero {
        for line in result_lines(query, total, results.len(), hint, true) {
            eprintln!("{line}");
        }
        return Ok(false);
    }
    let index = seen::Index::load(config)?;
    log_searches(config, out, &index, |index| {
        let found: Vec<searchlog::Found> = results.iter().map(paper_found).collect();
        let mut params = params;
        params["total"] = total.into();
        vec![searchlog::Entry::new("arxiv", words, params, &found, index)]
    })?;
    for line in result_lines(query, total, results.len(), hint, false) {
        eprintln!("{line}");
    }
    for paper in &results {
        let seen = searchlog::seen_keys(&index, &paper_found(paper));
        let note = paper_note(&index, paper);
        println!(
            "{}",
            paper_text(paper, note, Some(&seen), with_abstract, json)
        );
    }
    Ok(true)
}

/// The stderr lines after an arXiv search: the result count, then either the
/// rate-limit warning (when 0 results followed a 429) or `hint` when nothing
/// matched.
fn result_lines(
    query: &str,
    total: u64,
    shown: usize,
    hint: Option<&str>,
    rate_limited_zero: bool,
) -> Vec<String> {
    let mut lines = vec![format!(
        "papers: {total} results for {query} (showing {shown})"
    )];
    if rate_limited_zero {
        lines.push(ARXIV_RATE_LIMITED_ZERO_WARNING.to_owned());
    } else {
        lines.extend(hint.filter(|_| total == 0).map(str::to_owned));
    }
    lines
}

fn search_source(
    http: &Http,
    config: &config::Config,
    source: sources::Source,
    query: &str,
    max: usize,
    since: Option<Date>,
    out: Output,
) -> Result<bool, String> {
    use sources::Source;
    if query.trim().is_empty() {
        return Err("empty search query".to_owned());
    }
    let since_text = since.map(|d| d.to_string());
    report_earlier(
        config,
        &searchlog::Same {
            source: source.name(),
            query,
            arxiv_query: None,
            since: since_text.as_deref(),
        },
    );
    let since_year = since.map(|d| i64::from(d.year()));
    let mut fallback = None;
    let (total, hits) = match source {
        Source::Openalex => sources::openalex(http, query, since_text.as_deref(), max)?,
        Source::Dblp => {
            let ((total, mut hits), via) = sources::dblp(http, query, max)?;
            if via == sources::DblpVia::Sparql {
                fallback = Some(sources::DblpVia::SPARQL_NOTE);
            }
            if let Some(y) = since_year {
                hits.retain(|h| h.year.is_some_and(|hy| hy >= y));
            }
            (total, hits)
        }
        Source::S2 => sources::s2(http, query, since_year, max)?,
        Source::Cinii => sources::cinii(http, query, since_year, max)?,
        Source::Arxiv => unreachable!("arXiv searches take the arXiv path"),
    };
    let total_text = total.map_or_else(|| "?".to_owned(), |t| t.to_string());
    eprintln!(
        "papers: {total_text} results from {} for {query:?} (showing {})",
        source.name(),
        hits.len()
    );
    if let Some(note) = fallback {
        eprintln!("papers: {note}");
    }
    let index = seen::Index::load(config)?;
    let found: Vec<searchlog::Found> = hits.iter().map(sources::Hit::found).collect();
    for (hit, f) in hits.iter().zip(&found) {
        println!("{}", hit_text(hit, &searchlog::seen_keys(&index, f), out));
    }
    if out.log {
        let params = source_log_params(source, max, since_text.as_deref(), total, fallback);
        let entry = searchlog::Entry::new(source.name(), query, params, &found, &index);
        searchlog::append(&config.search_log, &[entry])?;
    }
    Ok(true)
}

/// The search-log `params` of a non-arXiv search; `fallback` says how a DBLP
/// search left its search API.
fn source_log_params(
    source: sources::Source,
    max: usize,
    since: Option<&str>,
    total: Option<u64>,
    fallback: Option<&str>,
) -> serde_json::Value {
    use sources::Source;
    // Date filters other than OpenAlex's and CiNii's are applied to the year here.
    let mut params = serde_json::json!({
        "max": max,
        "since": since,
        "since_applied": match source {
            Source::Openalex => "server, publication date",
            Source::Cinii => "server, year",
            _ => "client, year",
        },
        "total": total,
    });
    if let Some(note) = fallback {
        params["fallback"] = serde_json::json!(note);
    }
    params
}

/// Output of a `refs` or `cited-by` run, kept structured so tests can inspect
/// stdout lines, stderr notices, and the summary line without capturing
/// process stdio.
struct GraphOutput {
    notes: Vec<String>,
    lines: Vec<String>,
    summary: String,
}

fn refs_cmd(http: &Http, config: &config::Config, args: &RefsArgs) -> Result<bool, String> {
    let out = run_refs(http, config, args, None, graph::S2_PAPER)?;
    for note in out.notes {
        eprintln!("{note}");
    }
    for line in out.lines {
        println!("{line}");
    }
    eprintln!("{}", out.summary);
    Ok(true)
}

fn run_refs(
    http: &Http,
    config: &config::Config,
    args: &RefsArgs,
    openalex_endpoint: Option<&str>,
    s2_paper: &str,
) -> Result<GraphOutput, String> {
    let loaded_registry = registry::load(&config.registry)?;
    if args.key.is_some() && loaded_registry.is_none() {
        return Err(format!(
            "--key needs a registry; none at {}",
            config.display(&config.registry)
        ));
    }
    let records = loaded_registry.unwrap_or_default();
    let index = seen::Index::load(config)?;

    let (query_label, given_key, work): (
        String,
        Option<&registry::Reference>,
        Option<graph::Work>,
    ) = match (&args.key, &args.reference) {
        (Some(key), _) => {
            let key = key.trim();
            let entry = records.iter().find(|r| r.key == key).ok_or_else(|| {
                format!(
                    "{}: no entry with key {key}",
                    config.display(&config.registry)
                )
            })?;
            (key.to_owned(), Some(entry), work_of_entry(entry))
        }
        (None, Some(raw)) => {
            let input = raw.trim();
            match graph::Work::parse(input) {
                Ok(w) => (input.to_owned(), None, Some(w)),
                Err(work_err) => match records.iter().find(|r| r.key == input) {
                    Some(entry) => (input.to_owned(), Some(entry), work_of_entry(entry)),
                    None => {
                        let hint = if records.is_empty() && !config.registry.exists() {
                            format!("no registry at {}", config.display(&config.registry))
                        } else {
                            format!("no entry {input:?} in {}", config.display(&config.registry))
                        };
                        return Err(format!("{work_err}; or a registry key ({hint})"));
                    }
                },
            }
        }
        (None, None) => unreachable!("clap requires REF|KEY or --key"),
    };

    let out = Output {
        with_abstract: false,
        json: args.json,
        log: !args.no_log,
    };
    let ctx = RefsRenderCtx {
        config,
        query: &query_label,
        max: args.max,
        out,
        index: &index,
    };

    match args.source {
        graph::RefsSource::Local => {
            let entries: Vec<&registry::Reference> = match given_key {
                Some(entry) => vec![entry],
                None => matching_entries(&records, &index, &query_label, None, None),
            };
            if entries.is_empty() {
                return Err(format!(
                    "no registered entry matches {query_label:?}; --source local needs a \
                     registered paper with a local text"
                ));
            }
            let local =
                local_refs_for_entries(config, &records, &entries, &index, args.max.into())?;
            render_local_refs(&ctx, local, Vec::new())
        }
        graph::RefsSource::Openalex | graph::RefsSource::S2 => {
            let src = match args.source {
                graph::RefsSource::Openalex => graph::GraphSource::Openalex,
                graph::RefsSource::S2 => graph::GraphSource::S2,
                _ => unreachable!(),
            };
            let Some(w) = work else {
                let key = given_key.map(|e| e.key.as_str()).unwrap_or(&query_label);
                return Err(format!(
                    "entry {key} has no DOI, arXiv, or OpenAlex id for --source {}; \
                     omit --source or pass --source local to read its local text",
                    match src {
                        graph::GraphSource::Openalex => "openalex",
                        graph::GraphSource::S2 => "s2",
                        graph::GraphSource::Auto => "auto",
                    }
                ));
            };
            let links = match graph::links_checked_with(
                http,
                openalex_endpoint,
                s2_paper,
                &w,
                graph::Direction::Refs,
                src,
                args.max.into(),
            )? {
                graph::LinksResult::Found(links) => links,
                graph::LinksResult::Empty(no) => return Err(no.reason),
            };
            render_api_refs(&ctx, links, Vec::new(), None)
        }
        graph::RefsSource::Auto => {
            if let Some(entry) = given_key {
                match local_refs_for_entries(config, &records, &[entry], &index, args.max.into()) {
                    Ok(local) => {
                        return render_local_refs(&ctx, local, Vec::new());
                    }
                    Err(local_err) => {
                        let Some(w) = work else {
                            return Err(format!(
                                "entry {} has no DOI, arXiv, or OpenAlex id, and local text \
                                 fallback failed: {local_err}",
                                entry.key
                            ));
                        };
                        let notes = vec![format!("papers: {local_err}; trying OpenAlex")];
                        return match graph::links_checked_with(
                            http,
                            openalex_endpoint,
                            s2_paper,
                            &w,
                            graph::Direction::Refs,
                            graph::GraphSource::Auto,
                            args.max.into(),
                        )? {
                            graph::LinksResult::Found(links) => {
                                render_api_refs(&ctx, links, notes, None)
                            }
                            graph::LinksResult::Empty(no) => match no.empty_reply {
                                Some(reply) => render_api_refs(
                                    &ctx,
                                    reply.into_links(),
                                    notes,
                                    Some(format!("local text fallback unavailable: {local_err}")),
                                ),
                                None => Err(format!(
                                    "{}; local text fallback unavailable: {local_err}",
                                    no.reason
                                )),
                            },
                        };
                    }
                }
            }

            let w = work.expect("parsed paper reference");
            match graph::links_checked_with(
                http,
                openalex_endpoint,
                s2_paper,
                &w,
                graph::Direction::Refs,
                graph::GraphSource::Auto,
                args.max.into(),
            )? {
                graph::LinksResult::Found(links) => render_api_refs(&ctx, links, Vec::new(), None),
                graph::LinksResult::Empty(no) => {
                    let entries = matching_entries(
                        &records,
                        &index,
                        &query_label,
                        no.openalex.as_deref(),
                        no.doi.as_deref(),
                    );
                    if !entries.is_empty() {
                        match local_refs_for_entries(
                            config,
                            &records,
                            &entries,
                            &index,
                            args.max.into(),
                        ) {
                            Ok(local) => {
                                let notes = vec![format!(
                                    "papers: {}; falling back to local text (key {}, {})",
                                    no.reason, local.key, local.path
                                )];
                                return render_local_refs(&ctx, local, notes);
                            }
                            Err(local_err) => {
                                return match no.empty_reply {
                                    Some(reply) => render_api_refs(
                                        &ctx,
                                        reply.into_links(),
                                        Vec::new(),
                                        Some(format!("local text fallback: {local_err}")),
                                    ),
                                    None => Err(format!(
                                        "{}; local text fallback unavailable: {local_err}",
                                        no.reason
                                    )),
                                };
                            }
                        }
                    }
                    let hint = "no registered local text to fall back to (register the paper and \
                                save its text with `papers read --key <key> --record` to read \
                                references from local text)";
                    match no.empty_reply {
                        Some(reply) => render_api_refs(
                            &ctx,
                            reply.into_links(),
                            Vec::new(),
                            Some(hint.to_owned()),
                        ),
                        None => Err(format!("{}; {hint}", no.reason)),
                    }
                }
            }
        }
    }
}

fn work_of_entry(r: &registry::Reference) -> Option<graph::Work> {
    if let Some(doi) = r.ids.doi.as_deref().and_then(Doi::parse) {
        return Some(graph::Work::Ref(Ref::from_doi(doi)));
    }
    if let Some(id) = r.ids.arxiv.as_deref().and_then(|s| ArxivId::parse(s).ok()) {
        return Some(graph::Work::Ref(Ref::Arxiv(id)));
    }
    if let Some(rf) = r.ids.url.as_deref().and_then(Ref::from_note_url) {
        return Some(graph::Work::Ref(rf));
    }
    if let Some(oa) = r.ids.openalex.as_deref().and_then(openalex::parse_id) {
        return Some(graph::Work::OpenAlex(oa));
    }
    r.ids
        .url
        .as_deref()
        .and_then(openalex::parse_id)
        .map(graph::Work::OpenAlex)
}

fn matching_entries<'a>(
    records: &'a [registry::Reference],
    index: &seen::Index,
    input: &str,
    openalex_id: Option<&str>,
    doi: Option<&str>,
) -> Vec<&'a registry::Reference> {
    let mut keys: Vec<String> = Vec::new();
    let mut add = |q: &seen::Query| {
        for r in index.registered(q) {
            if !keys.contains(&r.key) {
                keys.push(r.key.clone());
            }
        }
    };
    if let Ok(q) = seen::parse_input(input) {
        add(&q);
    }
    if openalex_id.is_some() || doi.is_some() {
        add(&seen::Query {
            doi: doi.map(str::to_owned),
            openalex: openalex_id.map(str::to_owned),
            ..seen::Query::default()
        });
    }
    keys.sort_by(|a, b| registry::key_order(a, b));
    keys.into_iter()
        .filter_map(|k| records.iter().find(|r| r.key == k))
        .collect()
}

struct LocalRefsResult {
    key: String,
    path: String,
    first_line: usize,
    last_line: usize,
    split: String,
    total: usize,
    items: Vec<(sources::Hit, Vec<String>)>,
    notes: Vec<String>,
}

fn local_refs_for_entries(
    config: &config::Config,
    records: &[registry::Reference],
    entries: &[&registry::Reference],
    index: &seen::Index,
    max: usize,
) -> Result<LocalRefsResult, String> {
    let mut candidates: Vec<(&str, &registry::Text)> = Vec::new();
    for entry in entries {
        let mut target = *entry;
        for _ in 0..8 {
            if !target.texts.is_empty() {
                break;
            }
            let Some(dup) = target.duplicate_of.as_deref() else {
                break;
            };
            let Some(next) = records.iter().find(|r| r.key == dup) else {
                break;
            };
            target = next;
        }
        for t in &target.texts {
            if !candidates.iter().any(|(_, seen_t)| seen_t.path == t.path) {
                candidates.push((target.key.as_str(), t));
            }
        }
    }
    if candidates.is_empty() {
        let keys: Vec<&str> = entries.iter().map(|e| e.key.as_str()).collect();
        let first = keys.first().copied().unwrap_or("<key>");
        return Err(format!(
            "entry {} records no text (run `papers read --key {first} --record` to save the text)",
            keys.join(", ")
        ));
    }

    let headings = structure::heading_patterns(&config.structure_headings)?;
    let mut reasons: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();

    for (entry_key, text) in candidates {
        let file = config.root.join(&text.path);
        let bytes = match std::fs::read(&file) {
            Ok(bytes) => bytes,
            Err(e) => {
                reasons.push(format!("{} could not be read ({e})", text.path));
                continue;
            }
        };
        let sha256 = http::sha256_hex(&bytes);
        let sidecar_path = structure::sidecar(&file);
        let (refs, warnings) = match structure::read_sidecar(&sidecar_path) {
            Some(loaded) if loaded.sha256 == sha256 => (loaded.references, loaded.warnings),
            _ => {
                let built = structure_of(config, records, &headings, &text.path)?;
                if let Err(e) = write_structure(config, &built) {
                    notes.push(format!(
                        "papers: structure sidecar not written (`papers structure {}` builds it): {e}",
                        text.path
                    ));
                }
                (built.loaded_refs(), built.warnings)
            }
        };
        let Some(ref_list) = refs else {
            let detail = warnings
                .iter()
                .find(|w| w.contains("reference"))
                .map(String::as_str)
                .unwrap_or("no reference list detected");
            reasons.push(format!("no reference list in {} ({detail})", text.path));
            continue;
        };
        if ref_list.entries.is_empty() {
            reasons.push(format!(
                "no reference entries extracted from {} (lines {}-{}, {} split)",
                text.path, ref_list.first_line, ref_list.last_line, ref_list.split
            ));
            continue;
        }

        // Keys of this paper itself must not be marked as seen in its own
        // reference list.
        let mut own: Vec<String> = records
            .iter()
            .filter(|r| r.texts.iter().any(|t| t.path == text.path) || r.key == entry_key)
            .map(|r| r.key.clone())
            .collect();
        let mut extra_own: Vec<String> = Vec::new();
        for r in records {
            if own.contains(&r.key)
                && let Some(dup) = &r.duplicate_of
            {
                extra_own.push(dup.clone());
            }
            if r.duplicate_of.as_ref().is_some_and(|d| own.contains(d)) {
                extra_own.push(r.key.clone());
            }
        }
        own.extend(extra_own);

        let targets = structure::Targets::new(records, &own);
        let content = String::from_utf8_lossy(&bytes);
        let extracted = structure::extract_local_refs(&content, &ref_list.entries);
        let total = extracted.len();
        let mut items = Vec::with_capacity(total.min(max));
        for local_ref in extracted.into_iter().take(max) {
            let id = if local_ref.first_line == local_ref.last_line {
                format!("local:{}:{}", text.path, local_ref.first_line)
            } else {
                format!(
                    "local:{}:{}-{}",
                    text.path, local_ref.first_line, local_ref.last_line
                )
            };
            let sidecar_key = local_ref.key;
            let hit = sources::Hit {
                id,
                title: local_ref.text,
                authors: Vec::new(),
                year: local_ref.year,
                venue: None,
                doi: local_ref.doi,
                arxiv: local_ref.arxiv,
                url: local_ref.url,
                abstract_text: None,
            };
            let mut keys: Vec<String> = Vec::new();
            if let Some(k) = &sidecar_key
                && !own.contains(k)
                && records.iter().any(|r| &r.key == k)
            {
                keys.push(k.clone());
            }
            let id_query = seen::Query {
                doi: hit.doi.clone(),
                arxiv: hit.arxiv.clone(),
                url: hit.url.clone(),
                ..seen::Query::default()
            };
            for h in index.lookup(&id_query) {
                if !own.contains(&h.key) && !keys.contains(&h.key) {
                    keys.push(h.key);
                }
            }
            if keys.is_empty()
                && let Some(k) = targets.match_title(&hit.title)
                && !own.iter().any(|o| o == k)
            {
                keys.push(k.to_owned());
            }
            keys.sort_by(|a, b| registry::key_order(a, b));
            keys.dedup();
            items.push((hit, keys));
        }

        if ref_list.split == "unknown" {
            notes.push(format!(
                "papers: reference list in {} (lines {}-{}) did not split into entries; \
                 listing only the {total} matched registry references",
                text.path, ref_list.first_line, ref_list.last_line
            ));
        }

        return Ok(LocalRefsResult {
            key: entry_key.to_owned(),
            path: text.path.clone(),
            first_line: ref_list.first_line,
            last_line: ref_list.last_line,
            split: ref_list.split,
            total,
            items,
            notes,
        });
    }

    Err(reasons.join("; "))
}

struct RefsRenderCtx<'a> {
    config: &'a config::Config,
    query: &'a str,
    max: u16,
    out: Output,
    index: &'a seen::Index,
}

fn render_api_refs(
    ctx: &RefsRenderCtx<'_>,
    links: graph::Links,
    notes: Vec<String>,
    fallback_note: Option<String>,
) -> Result<GraphOutput, String> {
    let (total, hits) = &links.page;
    let found: Vec<searchlog::Found> = hits.iter().map(sources::Hit::found).collect();
    let mut lines = Vec::with_capacity(hits.len());
    let mut in_archive = 0;
    for (hit, f) in hits.iter().zip(&found) {
        let keys = searchlog::seen_keys(ctx.index, f);
        in_archive += usize::from(!keys.is_empty());
        lines.push(hit_text(hit, &keys, ctx.out));
    }
    let total_str = total.map_or_else(String::new, |t| format!(" of {t}"));
    let mut extras: Vec<&str> = Vec::new();
    if let Some(note) = links.fallback_note.as_deref() {
        extras.push(note);
    }
    if let Some(note) = fallback_note.as_deref() {
        extras.push(note);
    }
    let extra = if extras.is_empty() {
        String::new()
    } else {
        format!("; {}", extras.join("; "))
    };
    let summary = format!(
        "papers: {} references{total_str} for {} from {}{extra}; {in_archive} already in the archive",
        hits.len(),
        links.work,
        links.source
    );
    if ctx.out.log {
        let params = citations_log_params(
            graph::Direction::Refs,
            links.source,
            &links.work,
            ctx.max,
            *total,
        );
        let entry = searchlog::Entry::new(links.source, ctx.query, params, &found, ctx.index);
        searchlog::append(&ctx.config.search_log, &[entry])?;
    }
    Ok(GraphOutput {
        notes,
        lines,
        summary,
    })
}

fn render_local_refs(
    ctx: &RefsRenderCtx<'_>,
    mut local: LocalRefsResult,
    mut notes: Vec<String>,
) -> Result<GraphOutput, String> {
    notes.append(&mut local.notes);
    let mut lines = Vec::with_capacity(local.items.len());
    let mut found = Vec::with_capacity(local.items.len());
    let mut all_seen: Vec<String> = Vec::new();
    let mut in_archive = 0;
    for (hit, keys) in &local.items {
        in_archive += usize::from(!keys.is_empty());
        for k in keys {
            if !all_seen.contains(k) {
                all_seen.push(k.clone());
            }
        }
        lines.push(hit_text(hit, keys, ctx.out));
        found.push(hit.found());
    }
    all_seen.sort_by(|a, b| registry::key_order(a, b));
    let work = format!("key {}", local.key);
    let summary = format!(
        "papers: {} references of {} for {work} from local text ({}, lines {}-{}, {} split); \
         {in_archive} already in the archive",
        local.items.len(),
        local.total,
        local.path,
        local.first_line,
        local.last_line,
        local.split
    );
    if ctx.out.log {
        let params = serde_json::json!({
            "command": "refs",
            "work": work,
            "path": local.path,
            "split": local.split,
            "max": ctx.max,
            "total": local.total,
        });
        let mut entry = searchlog::Entry::new("local", ctx.query, params, &found, ctx.index);
        for k in all_seen {
            if !entry.seen.contains(&k) {
                entry.seen.push(k);
            }
        }
        entry.seen.sort_by(|a, b| registry::key_order(a, b));
        searchlog::append(&ctx.config.search_log, &[entry])?;
    }
    Ok(GraphOutput {
        notes,
        lines,
        summary,
    })
}

fn citations(
    http: &Http,
    config: &config::Config,
    direction: graph::Direction,
    args: &GraphArgs,
) -> Result<bool, String> {
    let out = run_citations(http, config, direction, args, None, graph::S2_PAPER)?;
    for note in out.notes {
        eprintln!("{note}");
    }
    for line in out.lines {
        println!("{line}");
    }
    eprintln!("{}", out.summary);
    Ok(true)
}

fn run_citations(
    http: &Http,
    config: &config::Config,
    direction: graph::Direction,
    args: &GraphArgs,
    openalex_endpoint: Option<&str>,
    s2_paper: &str,
) -> Result<GraphOutput, String> {
    let work = graph::Work::parse(&args.reference)?;
    let links = graph::links_with(
        http,
        openalex_endpoint,
        s2_paper,
        &work,
        direction,
        args.source,
        args.max.into(),
    )?;
    let (total, hits) = &links.page;
    let index = seen::Index::load(config)?;
    let found: Vec<searchlog::Found> = hits.iter().map(sources::Hit::found).collect();
    let out = Output {
        with_abstract: false,
        json: args.json,
        log: !args.no_log,
    };
    let mut lines = Vec::with_capacity(hits.len());
    let mut in_archive = 0;
    for (hit, f) in hits.iter().zip(&found) {
        let keys = searchlog::seen_keys(&index, f);
        in_archive += usize::from(!keys.is_empty());
        lines.push(hit_text(hit, &keys, out));
    }
    let total = total.map_or_else(String::new, |t| format!(" of {t}"));
    let extra = links
        .fallback_note
        .as_deref()
        .map_or_else(String::new, |note| format!("; {note}"));
    let summary = format!(
        "papers: {} {}{total} for {} from {}{extra}; {in_archive} already in the archive",
        hits.len(),
        match direction {
            graph::Direction::Refs => "references",
            graph::Direction::CitedBy(_) => "citing works",
        },
        links.work,
        links.source
    );
    if out.log {
        let params =
            citations_log_params(direction, links.source, &links.work, args.max, links.page.0);
        let entry = searchlog::Entry::new(links.source, &args.reference, params, &found, &index);
        searchlog::append(&config.search_log, &[entry])?;
    }
    Ok(GraphOutput {
        notes: Vec::new(),
        lines,
        summary,
    })
}

/// The search-log `params` of a `refs` or `cited-by` lookup.
fn citations_log_params(
    direction: graph::Direction,
    source: &str,
    work: &str,
    max: u16,
    total: Option<u64>,
) -> serde_json::Value {
    match direction {
        graph::Direction::Refs => serde_json::json!({
            "command": direction.command(),
            "work": work,
            "max": max,
            "total": total,
        }),
        graph::Direction::CitedBy(opts) => serde_json::json!({
            "command": direction.command(),
            "work": work,
            "max": max,
            "since": opts.since.map(|d| d.to_string()),
            "since_applied": match source {
                "openalex" => "server, publication date",
                _ => "client, publication date",
            },
            "sort": opts.sort.map(graph::CitedBySort::name),
            "total": total,
        }),
    }
}

/// A search or citation result as printed; a result the archive holds starts
/// with its `seen:` line.
fn hit_text(hit: &sources::Hit, seen: &[String], out: Output) -> String {
    if out.json {
        #[derive(Serialize)]
        struct Line<'a> {
            #[serde(flatten)]
            hit: &'a sources::Hit,
            seen: &'a [String],
        }
        return serde_json::to_string(&Line { hit, seen }).expect("hits serialize to JSON");
    }
    let mut head = registered::seen_line(seen)
        .map(|line| line + "\n")
        .unwrap_or_default();
    head += &hit.id;
    if let Some(y) = hit.year {
        head += &format!(" · {y}");
    }
    if let Some(d) = &hit.doi {
        head += &format!(" · doi:{d}");
    }
    if let Some(a) = &hit.arxiv {
        head += &format!(" · arXiv:{a}");
    }
    let mut text = format!("{head}\n{}", hit.title);
    if !hit.authors.is_empty() {
        text += &format!("\n{}", hit.authors.join(", "));
    }
    if let Some(v) = &hit.venue {
        text += &format!("\n{v}");
    }
    if let Some(u) = &hit.url {
        text += &format!("\n{u}");
    }
    if out.with_abstract
        && let Some(a) = &hit.abstract_text
    {
        text += &format!("\n{a}");
    }
    text + "\n"
}

/// A place `read` may find the full text.
#[derive(Debug, Clone, PartialEq)]
enum Candidate {
    Pdf(String),
    /// An open-access landing page without a PDF URL; scanned for PDF links.
    Landing(String),
    /// A PDF link on a landing page other than its `citation_pdf_url`: any of
    /// the site's PDFs, so kept only when its first page holds the title.
    PageLink(String),
}

impl Candidate {
    fn url(&self) -> &str {
        match self {
            Candidate::Pdf(u) | Candidate::Landing(u) | Candidate::PageLink(u) => u,
        }
    }

    /// The candidate for a PDF link found on a landing page.
    fn of_link(link: pdf::PageLink) -> Candidate {
        match link.cited {
            true => Candidate::Pdf(link.url),
            false => Candidate::PageLink(link.url),
        }
    }
}

/// PDF candidates from OpenAlex's open-access locations: PDF URLs first, then
/// landing pages (with any OSF `/download/<id>/` candidate just ahead of its
/// landing page), deduplicated, in OpenAlex's order.
fn oa_candidates(locations: &[openalex::Location]) -> Vec<Candidate> {
    let pdfs = locations
        .iter()
        .filter_map(|l| l.pdf_url.as_ref())
        .flat_map(|pdf| {
            pdf::osf_download_url(pdf)
                .map(Candidate::Pdf)
                .into_iter()
                .chain(std::iter::once(Candidate::Pdf(pdf.clone())))
        });
    let pages = locations
        .iter()
        .filter(|l| l.pdf_url.is_none())
        .filter_map(|l| l.landing_page_url.as_ref())
        .flat_map(|page| {
            pdf::osf_download_url(page)
                .map(Candidate::Pdf)
                .into_iter()
                .chain(std::iter::once(Candidate::Landing(page.clone())))
        });
    let mut out: Vec<Candidate> = Vec::new();
    for c in pdfs.chain(pages) {
        if http::host(c.url()).is_ok() && !out.iter().any(|o| o.url() == c.url()) {
            out.push(c);
        }
    }
    out
}

/// Candidates for a direct http(s) URL without a paper id: a `.pdf` URL as a
/// direct PDF, an OSF landing page via `/download/<id>/` with the landing page
/// as fallback, and anything else as a landing page.
fn url_candidates(input: &str) -> Vec<Candidate> {
    if input.to_ascii_lowercase().ends_with(".pdf") {
        return vec![Candidate::Pdf(input.to_owned())];
    }
    let mut out = Vec::new();
    if let Some(dl) = pdf::osf_download_url(input) {
        out.push(Candidate::Pdf(dl));
    }
    out.push(Candidate::Landing(input.to_owned()));
    out
}

#[derive(Clone)]
struct ReadOptions {
    reference: Option<String>,
    file: Option<PathBuf>,
    origin: Option<String>,
    key: Option<String>,
    out: Option<PathBuf>,
    record: bool,
    force: bool,
    /// `None`: the recorded mode, else plain.
    extraction: Option<registry::Extraction>,
    browser: bool,
}

/// Where a downloaded PDF and its text go.
struct Target<'a> {
    config: &'a config::Config,
    dir: PathBuf,
    /// File name stem.
    name: String,
    title: String,
    extraction: registry::Extraction,
    /// The `pdftotext` program: `pdf::PDFTOTEXT`, or a stand-in in tests.
    pdftotext: &'a str,
    /// The command that runs Python with Docling: `[papers] docling`.
    docling: &'a [String],
}

/// What a successful download or extraction produced.
enum Saved {
    Text(Box<SavedText>),
    /// A PDF with no extractable text.
    PdfOnly,
}

/// Extracted text record and its staged output files.
struct SavedText {
    text: registry::Text,
    /// The text file staged by this run.
    staged_text: derivative::StagedFile,
    /// The PDF file staged by this run (`None` when reused or unchanged).
    staged_pdf: Option<derivative::StagedFile>,
}

/// Files staged by the current run for [`finish_text`] to commit or discard.
#[derive(Default)]
struct Staged {
    text: Option<derivative::StagedFile>,
    pdf: Option<derivative::StagedFile>,
}

/// A file-name stem for a URL without a paper id: its host and last path
/// segment, plus a short hash of the whole URL so that different URLs never
/// share files. `None` for anything that is not an http(s) URL.
fn url_file_name(url: &str) -> Option<String> {
    let normal = text::normalize_url(url)?;
    let host_path = normal.split('?').next().unwrap_or_default();
    let (host, path) = host_path.split_once('/').unwrap_or((host_path, ""));
    let last = path.rsplit('/').find(|p| !p.is_empty()).unwrap_or_default();
    let stem = match last.rsplit_once('.') {
        Some((stem, ext))
            if ["pdf", "html", "htm", "php", "aspx"]
                .contains(&ext.to_ascii_lowercase().as_str()) =>
        {
            stem
        }
        _ => last,
    };
    let stem: String = stem.chars().take(60).collect();
    let stem = stem.trim_end_matches(['-', '_', '.']);
    let hash = &http::sha256_hex(normal.as_bytes())[..8];
    Some(file_name_key(&format!("{host}_{stem}_{hash}")))
}

/// A file-name stem for a local PDF read without `--key`: its file stem plus
/// 8 hex digits of its sha256 so two local files with the same name never
/// overwrite each other.
fn local_file_name(path: &Path, bytes: &[u8]) -> String {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let stem: String = stem.chars().take(60).collect();
    let stem = stem.trim_end_matches(['-', '_', '.']);
    let stem = if stem.is_empty() { "pdf" } else { stem };
    let hash = &http::sha256_hex(bytes)[..8];
    file_name_key(&format!("{stem}_{hash}"))
}

/// Where `read` and `registry record-pdfs` keep texts when no directory is
/// given: the directory of `entry`'s first text, else the one that holds most
/// of the registry's texts (the first by name on a tie), else `sources/text`
/// under the project root. So a project that keeps its texts elsewhere, such
/// as `docs/research/sources/text`, needs no `--out` or `--dir`. A text at
/// the root counts for the root.
fn default_text_dir(
    config: &config::Config,
    records: &[registry::Reference],
    entry: Option<&registry::Reference>,
) -> PathBuf {
    let dir_of = |t: &registry::Text| {
        t.path
            .rsplit_once('/')
            .map_or("", |(dir, _)| dir)
            .to_owned()
    };
    if let Some(dir) = entry.into_iter().flat_map(|r| &r.texts).map(dir_of).next() {
        return config.root.join(dir);
    }
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for dir in records.iter().flat_map(|r| &r.texts).map(dir_of) {
        *counts.entry(dir).or_default() += 1;
    }
    let most = counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)));
    config
        .root
        .join(most.map_or_else(|| "sources/text".to_owned(), |(dir, _)| dir))
}

/// The name `read --key` gives entry `r`'s files in `dir`: the key's (see
/// `file_name_key`), unless the entry's only plain or layout text in `dir` has
/// another name, such as `coral.txt`, and no file named after the key is
/// there; then that name, so the PDF and the Docling text sit beside it as
/// `coral.pdf` and `coral.docling.md`. A plain or layout read (not `docling`)
/// writes `<name>.txt`, so it takes that name only when `read` made the text
/// (its `coral.json` manifest is there): a text attached by hand is never
/// overwritten.
fn entry_file_name(
    config: &config::Config,
    r: &registry::Reference,
    dir: &Path,
    docling: bool,
) -> String {
    let key = file_name_key(&r.key);
    let names: Vec<String> = r
        .texts
        .iter()
        .filter(|t| !is_docling(t))
        .map(|t| config.root.join(&t.path))
        .filter(|p| p.parent() == Some(dir))
        .filter_map(|p| {
            let name = p.file_name()?.to_str()?;
            name.strip_suffix(".txt").map(str::to_owned)
        })
        .collect();
    let keyed = names.contains(&key)
        || [
            ".txt",
            ".json",
            ".pdf",
            docling::TEXT_SUFFIX,
            docling::MANIFEST_SUFFIX,
        ]
        .iter()
        .any(|suffix| dir.join(format!("{key}{suffix}")).exists());
    match names.as_slice() {
        [name] if !keyed && (docling || dir.join(format!("{name}.json")).exists()) => name.clone(),
        _ => key,
    }
}

/// A file-name-safe form of a registry key.
fn file_name_key(key: &str) -> String {
    let safe: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe.starts_with('.') || safe.is_empty() {
        format!("_{safe}")
    } else {
        safe
    }
}

fn sha256_file_checked(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read(path) {
        Ok(b) => Ok(Some(http::sha256_hex(&b))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

fn sha256_file(path: &Path) -> Option<String> {
    sha256_file_checked(path).ok().flatten()
}

/// A recorded text whose file still has the recorded hash. When there is none,
/// says which recorded files changed since. Returns an error on read failures
/// other than `NotFound` so an unreadable recorded text is never silently
/// redownloaded or replaced.
fn existing_text(
    config: &config::Config,
    recorded: &[registry::Text],
) -> Result<Option<registry::Text>, String> {
    let mut changed: Vec<&str> = Vec::new();
    for t in recorded {
        match sha256_file_checked(&config.root.join(&t.path))? {
            Some(sha) if sha == t.sha256 => return Ok(Some(t.clone())),
            Some(_) if !changed.contains(&t.path.as_str()) => changed.push(&t.path),
            Some(_) | None => {}
        }
    }
    for path in changed {
        println!("{path} changed since its sha256 was recorded; downloading again");
    }
    Ok(None)
}

fn normalize_read_input(input: &str) -> String {
    let trimmed = input.trim();
    if Ref::parse(trimmed).is_err()
        && text::normalize_url(trimmed).is_none()
        && pdf::osf_download_url(trimmed).is_some()
    {
        format!("https://{trimmed}")
    } else {
        trimmed.to_owned()
    }
}

/// Fallback candidate when neither Crossref nor OpenAlex indexes `doi`.
fn unindexed_doi_fallback(doi: &Doi) -> Option<Candidate> {
    doi.osf_download_url().map(Candidate::Pdf)
}

/// Reads `o`'s paper; `pdftotext` is `pdf::PDFTOTEXT`, or a stand-in in tests.
fn read(
    http: &Http,
    config: &config::Config,
    o: &ReadOptions,
    pdftotext: &str,
) -> Result<bool, String> {
    if o.record && o.key.is_none() {
        return Err("--record adds the text to a registry entry; name it with --key".to_owned());
    }
    if o.file.is_some() {
        return read_local_file(config, o, pdftotext);
    }
    // A REF given with the key is a copy to fetch for the entry: a text it
    // already has would otherwise answer the run.
    if let (Some(given), Some(key), false) = (&o.reference, &o.key, o.force) {
        println!("{given} given with --key {key}: downloading it, as --force does");
        let forced = ReadOptions {
            force: true,
            ..o.clone()
        };
        return read(http, config, &forced, pdftotext);
    }
    let cwd = std::env::current_dir().map_err(|e| format!("current directory: {e}"))?;
    let (input, entry, records) = match &o.key {
        Some(key) => {
            let all = registry::load(&config.registry)?.ok_or_else(|| {
                format!(
                    "--key needs a registry; none at {}",
                    config.display(&config.registry)
                )
            })?;
            let r = all.iter().find(|r| &r.key == key).cloned().ok_or_else(|| {
                format!(
                    "{}: no entry with key {key}",
                    config.display(&config.registry)
                )
            })?;
            // A REF given with the key replaces the entry's own ids, such as
            // the URL of a PDF checked by hand.
            let input = match (&o.reference, &r.ids.arxiv, &r.ids.doi, &r.ids.url) {
                (Some(given), ..) => given.trim().to_owned(),
                (None, Some(id), _, _) => {
                    format!("{id}{}", r.version.as_deref().unwrap_or(""))
                }
                (None, None, Some(doi), _) => doi.clone(),
                (None, None, None, Some(url)) => url.clone(),
                (None, None, None, None) => {
                    return Err(format!("entry {key} has no arXiv id, DOI, or URL to read"));
                }
            };
            (input, Some(r), all)
        }
        None => {
            // A registry that does not load is said and does not stop the
            // read, which does not need it.
            let records = match registry::load(&config.registry) {
                Ok(records) => records.unwrap_or_default(),
                Err(e) => {
                    eprintln!("papers: registry not checked for this paper: {e}");
                    Vec::new()
                }
            };
            let input = o
                .reference
                .as_deref()
                .expect("clap requires REF or --key")
                .trim()
                .to_owned();
            (input, None, records)
        }
    };
    let input = normalize_read_input(&input);
    // The registry's entries for the paper come first: the one `--key` names,
    // else those with the reference's arXiv id, DOI or URL.
    let registered: Vec<registry::Reference> = match &entry {
        Some(r) => vec![r.clone()],
        None => match seen::parse_input(&input) {
            Ok(query) => seen::Index::of_registry(records.clone())
                .registered(&query)
                .into_iter()
                .cloned()
                .collect(),
            Err(_) => Vec::new(),
        },
    };
    let out_dir = match &o.out {
        Some(dir) => config::normalize(&cwd.join(dir)),
        None => default_text_dir(config, &records, registered.first()),
    };
    for r in &registered {
        println!("{}", registered::Registered::new(config, r).block());
    }
    // Without `--key`, a recorded text of a registered paper is the answer:
    // nothing is downloaded and no file is written.
    if entry.is_none()
        && let Some(first) = registered.first()
    {
        // Only texts in the asked mode answer the run.
        let texts: Vec<registry::Text> = registered
            .iter()
            .flat_map(|r| r.texts.clone())
            .filter(|t| keeps_mode(o.extraction, t))
            .collect();
        let kept = match o.force {
            true => None,
            false => existing_text(config, &texts)?,
        };
        let Some(text) = kept else {
            if !o.force {
                println!(
                    "no text recorded in the entry answers this run \
                     (`papers read --key {} --record` records one)",
                    first.key
                );
            }
            return read_from(http, config, o, pdftotext, out_dir, input, entry);
        };
        println!(
            "already have {} (sha256 matches); not downloading (--force to fetch again)",
            text.path
        );
        if let Some(dir) = &o.out {
            println!(
                "--out {} was not used; recorded text is at {}",
                dir.display(),
                text.path
            );
        }
        println!("{}", serde_json::to_string(&text).expect("texts serialize"));
        return Ok(true);
    }
    read_from(http, config, o, pdftotext, out_dir, input, entry)
}

/// Reads a local PDF given via `--file`, copying it into the output directory
/// and extracting its text through the same pipeline as a download.
fn read_local_file(
    config: &config::Config,
    o: &ReadOptions,
    pdftotext: &str,
) -> Result<bool, String> {
    let file = o.file.as_deref().expect("read_local_file requires --file");
    let origin = match &o.origin {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("--origin must not be empty".to_owned());
            }
            Some(trimmed.to_owned())
        }
        None => None,
    };
    let cwd = std::env::current_dir().map_err(|e| format!("current directory: {e}"))?;
    let given = cwd.join(file);
    if !given.is_file() {
        std::fs::metadata(&given).map_err(|e| format!("{}: {e}", given.display()))?;
        return Err(format!("{} is not a file", given.display()));
    }
    let bytes = std::fs::read(&given).map_err(|e| format!("{}: {e}", given.display()))?;
    if !bytes.starts_with(b"%PDF-") {
        return Err(format!(
            "{}: not a PDF (missing %PDF- header)",
            given.display()
        ));
    }
    let (entry, records) = match &o.key {
        Some(key) => {
            let all = registry::load(&config.registry)?.ok_or_else(|| {
                format!(
                    "--key needs a registry; none at {}",
                    config.display(&config.registry)
                )
            })?;
            let r = all.iter().find(|r| &r.key == key).cloned().ok_or_else(|| {
                format!(
                    "{}: no entry with key {key}",
                    config.display(&config.registry)
                )
            })?;
            (Some(r), all)
        }
        None => {
            let records = match registry::load(&config.registry) {
                Ok(records) => records.unwrap_or_default(),
                Err(e) => {
                    eprintln!("papers: registry not checked for this paper: {e}");
                    Vec::new()
                }
            };
            (None, records)
        }
    };
    let out_dir = match &o.out {
        Some(dir) => config::normalize(&cwd.join(dir)),
        None => default_text_dir(config, &records, entry.as_ref()),
    };
    if let Some(r) = &entry {
        println!("{}", registered::Registered::new(config, r).block());
    }
    let is_docling_mode = o.extraction == Some(registry::Extraction::Docling);
    let name = match &entry {
        Some(r) => entry_file_name(config, r, &out_dir, is_docling_mode),
        None => local_file_name(&given, &bytes),
    };
    let (extraction, manifest, out_text) = if is_docling_mode {
        let version = docling::version(&config.docling).map_err(|e| {
            format!(
                "Docling extraction needs Docling ({e}); install uv, or set [papers] docling \
                 to a command that runs Python with Docling"
            )
        })?;
        println!("docling: {version}");
        (
            registry::Extraction::Docling,
            out_dir.join(format!("{name}{}", docling::MANIFEST_SUFFIX)),
            out_dir.join(format!("{name}{}", docling::TEXT_SUFFIX)),
        )
    } else {
        let sidecar = out_dir.join(format!("{name}.json"));
        let txt_file = out_dir.join(format!("{name}.txt"));
        let mut recorded: Vec<registry::Text> = Vec::new();
        if let Ok(json) = std::fs::read_to_string(&sidecar)
            && let Ok(t) = serde_json::from_str::<registry::Text>(&json)
        {
            recorded.push(t);
        }
        recorded.extend(
            entry
                .iter()
                .flat_map(|r| r.texts.clone())
                .filter(|t| !is_docling(t)),
        );
        let txt_path = config.display(&txt_file);
        let recorded_mode = recorded
            .iter()
            .filter(|t| t.path == txt_path)
            .map(registry::Text::extraction)
            .find(|m| m != &Ok(None))
            .unwrap_or(Ok(None));
        let extraction = match (o.extraction, recorded_mode) {
            (Some(asked), _) => asked,
            (None, Ok(mode)) => mode.unwrap_or(registry::Extraction::Plain),
            (None, Err(value)) => {
                return Err(format!(
                    "{txt_path} was extracted in mode {value}, which this version of papers \
                     does not know; pass --extraction plain or layout"
                ));
            }
        };
        if o.extraction.is_none() && extraction == registry::Extraction::Layout {
            println!("extraction: layout, as recorded (--extraction plain to change)");
        }
        if extraction == registry::Extraction::Layout {
            pdf::check_pdftotext(pdftotext).map_err(|e| {
                format!(
                    "layout extraction needs pdftotext from Poppler ({e}); install Poppler \
                     or pass --extraction plain"
                )
            })?;
        }
        (extraction, sidecar, txt_file)
    };
    let target = Target {
        config,
        dir: out_dir,
        name,
        title: entry
            .as_ref()
            .and_then(|r| r.title.clone())
            .unwrap_or_default(),
        extraction,
        pdftotext,
        docling: &config.docling,
    };
    std::fs::create_dir_all(&target.dir).map_err(|e| format!("{}: {e}", target.dir.display()))?;
    println!("file: {}", given.display());
    if let Some(source) = &origin {
        println!("source: {source}");
    }
    let pdf_path = target.dir.join(format!("{}.pdf", target.name));
    let pdf_staged = if sha256_file(&pdf_path).as_deref() == Some(http::sha256_hex(&bytes).as_str())
    {
        println!("pdf: {} (unchanged)", pdf_path.display());
        None
    } else {
        Some(derivative::stage(&pdf_path, &bytes)?)
    };
    let read_pdf = pdf_staged
        .as_ref()
        .map_or(pdf_path.as_path(), derivative::StagedFile::temp_path);
    let extracted = match extract_pdf_from(&target, read_pdf, &bytes, origin, Some(finding::now()))
    {
        Ok(saved) => saved,
        Err(e) => {
            if let Some(staged) = pdf_staged {
                staged.discard();
            }
            return Err(e);
        }
    };
    match extracted {
        Saved::Text(saved) => finish_text(
            config,
            o,
            entry.as_ref(),
            &manifest,
            &out_text,
            saved.text,
            Staged {
                text: Some(saved.staged_text),
                pdf: pdf_staged,
            },
        ),
        Saved::PdfOnly => {
            if let Some(staged) = pdf_staged {
                staged.commit()?;
                println!("pdf: {}", pdf_path.display());
            }
            Ok(false)
        }
    }
}

/// True for a text recorded as Docling's Markdown, the entry's second text.
fn is_docling(text: &registry::Text) -> bool {
    text.extraction() == Ok(Some(registry::Extraction::Docling))
}

/// True when a recorded text answers a run that asks for mode `asked`. A text
/// without a recorded mode counts as plain.
fn keeps_mode(asked: Option<registry::Extraction>, text: &registry::Text) -> bool {
    match (asked, text.extraction()) {
        // A Docling text is a second text; only `--extraction docling` asks for it.
        (None, Ok(Some(registry::Extraction::Docling))) => false,
        (None, _) => true,
        (Some(asked), Ok(mode)) => mode.unwrap_or(registry::Extraction::Plain) == asked,
        (Some(_), Err(_)) => false,
    }
}

/// Printed when `papers read` finds no PDF across all candidates, pointing to
/// the local-text and local-PDF alternatives.
const NO_CANDIDATE_PDF_MSG: &str = "\
no candidate yielded a PDF; open the landing page in a browser\n\
a text you already hold: `papers registry attach --key <KEY> --text <PATH> --origin <URL>` \
(a local PDF: `papers read --file <PATH> --key <KEY> --origin <URL> --record`)";

/// `read` after the registered report: finds a recorded copy named for this
/// run, else downloads.
fn read_from(
    http: &Http,
    config: &config::Config,
    o: &ReadOptions,
    pdftotext: &str,
    out_dir: PathBuf,
    input: String,
    entry: Option<registry::Reference>,
) -> Result<bool, String> {
    // `None`: an http(s) URL without a paper id, read as a PDF or landing page.
    let input = normalize_read_input(&input);
    let reference = match Ref::parse(&input) {
        Ok(r) => Some(r),
        Err(_) if text::normalize_url(&input).is_some() => None,
        Err(_) => {
            return Err(format!(
                "no paper id in {input:?}: read takes an arXiv id or URL, a DOI, an SSRN \
                 abstract URL, an NBER paper URL, or the http(s) URL of an open PDF or \
                 landing page (for a local PDF, pass --file <path>)"
            ));
        }
    };
    let name = match (&entry, &reference) {
        (Some(r), _) => entry_file_name(
            config,
            r,
            &out_dir,
            o.extraction == Some(registry::Extraction::Docling),
        ),
        (None, Some(Ref::Arxiv(id))) => id.to_string().replace('/', "_"),
        (None, Some(Ref::Doi(doi))) => doi.file_key(),
        (None, None) => url_file_name(&input).expect("normalize_url accepted the input"),
    };
    if o.extraction == Some(registry::Extraction::Docling) {
        return read_docling(
            http,
            config,
            o,
            pdftotext,
            out_dir,
            &input,
            reference.as_ref(),
            name,
            entry,
        );
    }
    let sidecar = out_dir.join(format!("{name}.json"));
    let txt_file = out_dir.join(format!("{name}.txt"));
    // The sidecar first: it keeps the download time, which a text
    // attached by hand to the entry does not have.
    let mut recorded: Vec<registry::Text> = Vec::new();
    if let Ok(json) = std::fs::read_to_string(&sidecar)
        && let Ok(t) = serde_json::from_str::<registry::Text>(&json)
    {
        recorded.push(t);
    }
    // The plain or layout text only: a Docling text is a second text.
    recorded.extend(
        entry
            .iter()
            .flat_map(|r| r.texts.clone())
            .filter(|t| !is_docling(t)),
    );
    let current = existing_text(config, &recorded)?;
    let txt_path = config.display(&out_dir.join(format!("{name}.txt")));
    // The mode of the text this run would replace: the current one, else one
    // recorded at the same path. Texts recorded before modes were, or attached
    // without one, count as plain.
    let recorded_mode = match &current {
        Some(t) => t.extraction(),
        None => recorded
            .iter()
            .filter(|t| t.path == txt_path)
            .map(registry::Text::extraction)
            .find(|m| m != &Ok(None))
            .unwrap_or(Ok(None)),
    };
    // For a mode change: the saved PDF, when it has the sha256 recorded for
    // the text, and that text. Its text is extracted again without a download.
    let mut local = None;
    if !o.force
        && let Some(mut t) = current
    {
        let mode = t.extraction();
        if keeps_mode(o.extraction, &t) {
            if let (Some(asked), Ok(None)) = (o.extraction, &mode) {
                t.set_extraction(asked);
            }
            println!(
                "already have {} (sha256 matches); not downloading (--force to fetch again)",
                t.path
            );
            return finish_text(
                config,
                o,
                entry.as_ref(),
                &sidecar,
                &txt_file,
                t,
                Staged::default(),
            );
        }
        let pdf_path = out_dir.join(format!("{name}.pdf"));
        let pdf = match (t.pdf_sha256(), std::fs::read(&pdf_path)) {
            (Some(sha), Ok(bytes)) if http::sha256_hex(&bytes) == sha => Some(bytes),
            (Some(_), Ok(_)) => {
                println!(
                    "{} changed since its sha256 was recorded",
                    config.display(&pdf_path)
                );
                None
            }
            _ => None,
        };
        println!(
            "{} was extracted in {} mode; {} for {} mode",
            t.path,
            match &mode {
                Ok(m) => m.unwrap_or(registry::Extraction::Plain).name().to_owned(),
                Err(value) => value.clone(),
            },
            match pdf {
                Some(_) => format!(
                    "extracting it again from {} (sha256 matches)",
                    config.display(&pdf_path)
                ),
                None => "downloading it again".to_owned(),
            },
            o.extraction.expect("kept unless a mode is asked").name()
        );
        local = pdf.map(|bytes| (bytes, t));
    }
    // A text extracted in layout mode stays so unless `--extraction` says
    // otherwise: a plain re-extraction would silently lose its layout.
    let extraction = match (o.extraction, recorded_mode) {
        (Some(asked), _) => asked,
        (None, Ok(mode)) => mode.unwrap_or(registry::Extraction::Plain),
        (None, Err(value)) => {
            return Err(format!(
                "{txt_path} was extracted in mode {value}, which this version of papers \
                 does not know; pass --extraction plain or layout"
            ));
        }
    };
    if o.extraction.is_none() && extraction == registry::Extraction::Layout {
        println!("extraction: layout, as recorded (--extraction plain to change)");
    }
    // Only pdftotext extracts layout text: check it before any download.
    if extraction == registry::Extraction::Layout {
        pdf::check_pdftotext(pdftotext).map_err(|e| {
            format!(
                "layout extraction needs pdftotext from Poppler ({e}); install Poppler \
                 or pass --extraction plain"
            )
        })?;
    }
    let target = Target {
        config,
        dir: out_dir,
        name,
        // A paper id's lookup replaces it with the indexed title.
        title: entry
            .as_ref()
            .and_then(|r| r.title.clone())
            .unwrap_or_default(),
        extraction,
        pdftotext,
        docling: &config.docling,
    };
    if let Some((bytes, t)) = local {
        // The PDF's origin and download time stay those recorded for it.
        return match extract_pdf(&target, &bytes, t.origin, t.retrieved)? {
            Saved::Text(saved) => finish_text(
                config,
                o,
                entry.as_ref(),
                &sidecar,
                &txt_file,
                saved.text,
                Staged {
                    text: Some(saved.staged_text),
                    pdf: saved.staged_pdf,
                },
            ),
            Saved::PdfOnly => Ok(false),
        };
    }
    let mut browse = |pages: &[Candidate], target: &Target, rejected: &mut Vec<String>| {
        if o.browser {
            try_in_browser(pages, target, rejected)
        } else {
            println!("not retrying the JavaScript check page(s) in a browser (--no-browser)");
            Ok(None)
        }
    };
    let saved = download(http, &input, reference.as_ref(), target, &mut browse)?;
    match saved {
        Some(Saved::Text(saved)) => finish_text(
            config,
            o,
            entry.as_ref(),
            &sidecar,
            &txt_file,
            saved.text,
            Staged {
                text: Some(saved.staged_text),
                pdf: saved.staged_pdf,
            },
        ),
        Some(Saved::PdfOnly) => Ok(false),
        None => {
            println!("{NO_CANDIDATE_PDF_MSG}");
            Ok(false)
        }
    }
}

/// Records a read text in `entry`, applied to the registry as it is now, not
/// the copy loaded before the download.
fn record_read(
    config: &config::Config,
    entry: &registry::Reference,
    text: registry::Text,
) -> Result<(), String> {
    record_text(config, &entry.key, text, None, || {
        format!("entry {} left the registry during the download", entry.key)
    })?;
    println!(
        "recorded in {} (key {})",
        config.display(&config.registry),
        entry.key
    );
    Ok(())
}

/// Writes the structure sidecar of a read text, from the registry as it is
/// now. A registry that does not load gives no citation edges, which is said.
/// The sidecar can be built again, so a failure here does not fail the read.
fn structure_after_read(
    config: &config::Config,
    entry: Option<&registry::Reference>,
    saved: registry::Text,
) {
    let path = saved.path.clone();
    let mut records = registry::load(&config.registry)
        .unwrap_or_else(|e| {
            eprintln!("papers: registry not read for the structure's citations: {e}");
            None
        })
        .unwrap_or_default();
    // The text as read, also where the registry does not record it (yet).
    if let Some(entry) = entry
        && let Some(r) = records.iter_mut().find(|r| r.key == entry.key)
    {
        r.texts.retain(|t| t.path != path);
        r.texts.push(saved);
    } else if !records
        .iter()
        .any(|r| r.texts.iter().any(|t| t.path == path))
    {
        let mut unregistered = registry::Reference::new(String::new());
        unregistered.texts.push(saved);
        records.push(unregistered);
    }
    let built = structure::heading_patterns(&config.structure_headings)
        .and_then(|headings| structure_of(config, &records, &headings, &path));
    match built.and_then(|b| write_structure(config, &b)) {
        Ok(written) => println!("structure: {}", config.display(&written)),
        Err(e) => eprintln!(
            "papers: structure sidecar not written (`papers structure {path}` builds it): {e}"
        ),
    }
}

/// `read --extraction docling`: Docling's Markdown of the saved PDF, as a
/// second text `<name>.docling.md` with its manifest `<name>.docling.json`.
/// The plain text, its manifest and its entry stay as they are. The PDF is
/// downloaded only when none is saved (or with `--force`).
#[allow(clippy::too_many_arguments)]
fn read_docling(
    http: &Http,
    config: &config::Config,
    o: &ReadOptions,
    pdftotext: &str,
    out_dir: PathBuf,
    input: &str,
    reference: Option<&Ref>,
    name: String,
    entry: Option<registry::Reference>,
) -> Result<bool, String> {
    let md_path = out_dir.join(format!("{name}{}", docling::TEXT_SUFFIX));
    let manifest = out_dir.join(format!("{name}{}", docling::MANIFEST_SUFFIX));
    let pdf_path = out_dir.join(format!("{name}.pdf"));
    let read_text = |path: &Path| {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|json| serde_json::from_str::<registry::Text>(&json).ok())
    };
    // The Docling texts recorded for this paper: its manifest first, then the
    // entry's.
    let entry_texts = entry.iter().flat_map(|r| r.texts.iter().cloned());
    let recorded: Vec<registry::Text> = read_text(&manifest)
        .into_iter()
        .chain(entry_texts.clone().filter(is_docling))
        .collect();
    let saved_pdf = std::fs::read(&pdf_path).ok();
    let pdf_sha = saved_pdf.as_deref().map(http::sha256_hex);
    if !o.force {
        for t in &recorded {
            if sha256_file_checked(&config.root.join(&t.path))?.as_deref()
                == Some(t.sha256.as_str())
                && (pdf_sha.is_none() || pdf_sha.as_deref() == t.pdf_sha256())
            {
                println!(
                    "already have {} (sha256 matches); not converting (--force to convert again)",
                    t.path
                );
                return finish_text(
                    config,
                    o,
                    entry.as_ref(),
                    &manifest,
                    &md_path,
                    t.clone(),
                    Staged::default(),
                );
            }
        }
    }
    // Every text that names the PDF it was made from: the PDF's origin and
    // download time stay those recorded for it.
    let known: Vec<registry::Text> = recorded
        .iter()
        .cloned()
        .chain(read_text(&out_dir.join(format!("{name}.json"))))
        .chain(entry_texts)
        .filter(|t| t.pdf_sha256().is_some())
        .collect();
    let local = match (saved_pdf, &pdf_sha) {
        (Some(bytes), Some(sha)) => match known.iter().find(|t| t.pdf_sha256() == Some(sha)) {
            Some(t) => Some((bytes, t.origin.clone(), t.retrieved.clone())),
            None if o.force => None,
            None => {
                return Err(format!(
                    "{} has no sha256 recorded for this paper's texts, so it may not be the \
                     PDF they were read from; `papers registry record-pdfs` records it when it \
                     reproduces the text, or --force downloads the PDF again",
                    config.display(&pdf_path)
                ));
            }
        },
        _ => None,
    };
    // Checked before any download.
    let version = docling::version(&config.docling).map_err(|e| {
        format!(
            "Docling extraction needs Docling ({e}); install uv, or set [papers] docling \
             to a command that runs Python with Docling"
        )
    })?;
    println!("docling: {version}");
    let target = Target {
        config,
        dir: out_dir,
        name,
        title: entry
            .as_ref()
            .and_then(|r| r.title.clone())
            .unwrap_or_default(),
        extraction: registry::Extraction::Docling,
        pdftotext,
        docling: &config.docling,
    };
    let saved = match local {
        Some((bytes, origin, retrieved)) => {
            println!("converting {} (sha256 matches)", config.display(&pdf_path));
            Some(extract_pdf(&target, &bytes, origin, retrieved)?)
        }
        None => {
            let mut browse = |pages: &[Candidate], target: &Target, rejected: &mut Vec<String>| {
                if o.browser {
                    try_in_browser(pages, target, rejected)
                } else {
                    println!(
                        "not retrying the JavaScript check page(s) in a browser (--no-browser)"
                    );
                    Ok(None)
                }
            };
            download(http, input, reference, target, &mut browse)?
        }
    };
    match saved {
        Some(Saved::Text(saved)) => finish_text(
            config,
            o,
            entry.as_ref(),
            &manifest,
            &md_path,
            saved.text,
            Staged {
                text: Some(saved.staged_text),
                pdf: saved.staged_pdf,
            },
        ),
        Some(Saved::PdfOnly) => Ok(false),
        None => {
            println!("{NO_CANDIDATE_PDF_MSG}");
            Ok(false)
        }
    }
}

/// Records a read text, writes its manifest, then moves the staged text and
/// PDF (see [`derivative::StagedFile`]) into place when staged by this run: a
/// reader never finds the text without its record. When a step fails, the
/// steps before it are undone: any text or PDF staged by this run is removed,
/// the old manifest is put back, and the entry gets back the text it had. The
/// structure sidecar comes last.
fn finish_text(
    config: &config::Config,
    o: &ReadOptions,
    entry: Option<&registry::Reference>,
    manifest: &Path,
    md_path: &Path,
    text: registry::Text,
    staged: Staged,
) -> Result<bool, String> {
    let line = serde_json::to_string(&text).expect("texts serialize");
    let old_manifest = std::fs::read(manifest).ok();
    let mut recorded = None;
    let mut manifest_written = false;
    let staged_text_present = staged.text.is_some();
    let staged_pdf_target = staged.pdf.as_ref().map(|s| s.target().to_path_buf());
    let Staged {
        text: mut staged_text,
        pdf: mut staged_pdf,
    } = staged;
    let written = (|| {
        if o.record
            && let Some(entry) = entry
        {
            record_read(config, entry, text.clone())?;
            recorded = Some(entry);
        }
        derivative::write(manifest, format!("{line}\n").as_bytes())?;
        manifest_written = true;
        if let Some(staged) = staged_text.take() {
            staged.commit()?;
        }
        if let Some(staged) = staged_pdf.take() {
            staged.commit()?;
        }
        Ok::<_, String>(())
    })();
    if let Err(e) = written {
        if let Some(staged) = staged_text {
            staged.discard();
        }
        if let Some(staged) = staged_pdf {
            staged.discard();
        }
        let mut undo = Vec::new();
        if manifest_written {
            let restored = match &old_manifest {
                Some(bytes) => derivative::write(manifest, bytes),
                None => std::fs::remove_file(manifest)
                    .map_err(|e| format!("{}: {e}", manifest.display())),
            };
            undo.extend(restored.err());
        }
        if let Some(entry) = recorded {
            undo.extend(unrecord_text(config, entry, &text).err());
        }
        return Err(match undo.is_empty() {
            true => e,
            false => format!("{e}; undoing it also failed: {}", undo.join("; ")),
        });
    }
    if let Some(p) = &staged_pdf_target {
        println!("pdf: {}", p.display());
    }
    // A staged text's path is printed once it is in place.
    if staged_text_present {
        println!("text: {}", config.display(md_path));
    }
    structure_after_read(config, entry, text);
    println!("{line}");
    Ok(true)
}

/// Takes the read text `text` out of `entry` in the registry and puts back
/// the text it replaced when `read` started, if any (see `record_text`).
fn unrecord_text(
    config: &config::Config,
    entry: &registry::Reference,
    text: &registry::Text,
) -> Result<(), String> {
    let docling = is_docling(text);
    let previous = entry
        .texts
        .iter()
        .find(|t| t.path == text.path || (docling && is_docling(t)))
        .cloned();
    registry::update(&config.registry, |records| {
        if let Some(r) = records.iter_mut().find(|r| r.key == entry.key)
            && let Some(at) = r
                .texts
                .iter()
                .position(|t| t.path == text.path && t.sha256 == text.sha256)
        {
            r.texts.remove(at);
            if let Some(previous) = previous {
                r.texts.insert(at, previous);
            }
        }
        Ok(())
    })
}

/// Retries JavaScript check pages in a browser: `try_in_browser`, or a
/// stand-in in tests.
type Browse<'b> =
    dyn FnMut(&[Candidate], &Target, &mut Vec<String>) -> Result<Option<Saved>, String> + 'b;

/// Finds and downloads an open-access PDF; `None` when no candidate was one.
fn download(
    http: &Http,
    input: &str,
    reference: Option<&Ref>,
    mut target: Target,
    browse: &mut Browse,
) -> Result<Option<Saved>, String> {
    let candidates = match reference {
        Some(Ref::Arxiv(id)) => {
            let paper = Client::new(http)
                .fetch(std::slice::from_ref(id))
                .remove(0)
                .map_err(|e| format!("{input}: {e}"))?;
            println!("{}", paper_text(&paper, None, None, true, false));
            target.title = paper.title;
            vec![Candidate::Pdf(format!("https://arxiv.org/pdf/{id}"))]
        }
        Some(Ref::Doi(doi)) => match doi_candidates(http, doi)? {
            Some((title, candidates)) => {
                target.title = title;
                candidates
            }
            None => match unindexed_doi_fallback(doi) {
                Some(dl) => {
                    println!("neither Crossref nor OpenAlex knows doi:{doi}");
                    vec![dl]
                }
                None => {
                    return Err(format!(
                        "not found: neither Crossref nor OpenAlex knows doi:{doi}"
                    ));
                }
            },
        },
        None => url_candidates(input),
    };
    let mut tried = Vec::new();
    // Candidates whose plain-HTTP reply was a JavaScript check page.
    let mut challenged = Vec::new();
    // Linked PDFs whose first page lacks the title.
    let mut rejected = Vec::new();
    // For a URL without a paper id: the DOI its landing page names.
    let mut page_doi = None;
    if candidates.is_empty() {
        println!("no open-access full-text locations known for {input}");
    } else if let Some(saved) = try_candidates(
        http,
        candidates,
        &mut tried,
        &mut challenged,
        &mut rejected,
        reference.is_none().then_some(&mut page_doi),
        &target,
    )? {
        return Ok(Some(saved));
    }
    let mut doi = match reference {
        Some(Ref::Doi(doi)) => Some(doi.clone()),
        _ => None,
    };
    if reference.is_none() {
        // The copy the user named comes first: its JavaScript check pages are
        // retried in the browser before other copies are looked for. A browser
        // failure here leaves those other copies to try.
        match retry_challenged(&mut challenged, &target, &mut rejected, browse) {
            Ok(Some(saved)) => return Ok(Some(saved)),
            Ok(None) => {}
            Err(e) => println!("browser: {e}"),
        }
    }
    // A URL whose landing page names a DOI: try the DOI's open-access
    // locations, and its other versions below.
    if let Some(page_doi) = page_doi {
        println!("the landing page names doi:{page_doi}");
        match doi_candidates(http, &page_doi) {
            Ok(Some((title, found))) => {
                if target.title.is_empty() {
                    target.title = title;
                }
                let more: Vec<Candidate> = found
                    .into_iter()
                    .filter(|c| !tried.iter().any(|t| t.url() == c.url()))
                    .collect();
                if !more.is_empty()
                    && let Some(saved) = try_candidates(
                        http,
                        more,
                        &mut tried,
                        &mut challenged,
                        &mut rejected,
                        None,
                        &target,
                    )?
                {
                    return Ok(Some(saved));
                }
                doi = Some(page_doi);
            }
            Ok(None) => {
                println!("neither Crossref nor OpenAlex knows doi:{page_doi}");
                if let Some(dl) = unindexed_doi_fallback(&page_doi)
                    && !tried.iter().any(|t| t.url() == dl.url())
                    && let Some(saved) = try_candidates(
                        http,
                        vec![dl],
                        &mut tried,
                        &mut challenged,
                        &mut rejected,
                        None,
                        &target,
                    )?
                {
                    return Ok(Some(saved));
                }
            }
            Err(e) => println!("doi:{page_doi}: {e}"),
        }
    }
    let title = target.title.clone();
    // A closed journal version often has an open working-paper or preprint
    // version under the same title, indexed as a separate work.
    if let Some(doi) = &doi
        && !title.is_empty()
    {
        // The search is best effort: its failure leaves the browser retry below.
        match openalex::Client::new(http).search_title(&title, OTHER_VERSIONS) {
            Err(e) => println!("other versions: the OpenAlex title search failed: {e}"),
            Ok(found) => {
                let others: Vec<openalex::Work> = found
                    .into_iter()
                    .filter(|w| {
                        notes::title_matches(&title, &w.title) && w.doi.as_ref() != Some(doi)
                    })
                    .collect();
                let alternates: Vec<Candidate> = others
                    .iter()
                    .flat_map(|w| oa_candidates(&w.oa_locations))
                    .filter(|c| !tried.iter().any(|t| t.url() == c.url()))
                    .collect();
                if alternates.is_empty() {
                    println!("no other open-access version with the same title found");
                } else {
                    println!("other versions with the same title:");
                    for w in &others {
                        let doi = w
                            .doi
                            .as_ref()
                            .map(|d| format!(" doi:{d}"))
                            .unwrap_or_default();
                        println!("  {}{doi}", w.id);
                    }
                    if let Some(saved) = try_candidates(
                        http,
                        alternates,
                        &mut tried,
                        &mut challenged,
                        &mut rejected,
                        None,
                        &target,
                    )? {
                        return Ok(Some(saved));
                    }
                }
            }
        }
    }
    let saved = retry_challenged(&mut challenged, &target, &mut rejected, browse)?;
    if saved.is_none() && !rejected.is_empty() {
        return Err(format!(
            "no PDF of {input} found: the landing page links to {}, whose first page lacks \
             the title {:?}, so not registered. Given the URL of a PDF you have checked, \
             `papers read <URL> --key <KEY> --record` registers it; for a text you already \
             hold, `papers registry attach --key <KEY> --text <PATH> --origin <URL>` \
             (for a local PDF, `papers read --file <PATH> --key <KEY> --origin <URL> --record`)",
            rejected.join(", "),
            target.title
        ));
    }
    Ok(saved)
}

/// Whether the first page of the PDF `body` holds `target`'s title (any PDF
/// does when the title is unknown): pdf-extract's text of it, else
/// pdftotext's. pdftotext reads the PDF from a file in the system's temporary
/// directory, removed after. `Err` says why the title was not found.
fn first_page_holds_title(target: &Target, body: &[u8]) -> Result<(), String> {
    let title = &target.title;
    if title.is_empty() {
        return Ok(());
    }
    let extracted = match pdf::first_page_text(body) {
        Ok(text) if pdf::has_title(&text, title) => return Ok(()),
        Ok(_) => "pdf-extract's text of its first page lacks the title".to_owned(),
        Err(e) => e,
    };
    let program = target.pdftotext;
    let pdf_path =
        std::env::temp_dir().join(format!("papers-{}-{}.pdf", std::process::id(), target.name));
    let fallback = derivative::stage(&pdf_path, body).and_then(|staged| {
        let text = pdf::pdftotext_first_page(
            program,
            staged.temp_path(),
            pdf::PDFTOTEXT_TIMEOUT,
            pdf::PDFTOTEXT_MAX_OUTPUT,
        );
        staged.discard();
        text
    });
    match fallback {
        Ok(text) if pdf::has_title(&text, title) => Ok(()),
        Ok(_) => Err(format!("{extracted}, and so does {program}'s")),
        Err(e) => Err(format!("{extracted}; {e}")),
    }
}

/// Looks `doi` up and prints it. Returns its title and the open-access
/// candidates OpenAlex lists for it (plus any OSF `/download/<id>/` candidate
/// for an OSF DOI); `None` when neither Crossref nor OpenAlex knows it.
fn doi_candidates(http: &Http, doi: &Doi) -> Result<Option<(String, Vec<Candidate>)>, String> {
    let Some(r) = Resolved::fetch(http, doi)? else {
        return Ok(None);
    };
    print_resolved(&r, None, true, false);
    let locations = r.openalex.as_ref().map_or(&[][..], |o| &o.oa_locations);
    let mut candidates = oa_candidates(locations);
    if let Some(dl) = doi.osf_download_url()
        && !candidates.iter().any(|c| c.url() == dl)
    {
        let pos = candidates
            .iter()
            .position(|c| !matches!(c, Candidate::Pdf(_)))
            .unwrap_or(candidates.len());
        candidates.insert(pos, Candidate::Pdf(dl));
    }
    Ok(Some((r.record().titles[0].clone(), candidates)))
}

/// Retries the JavaScript check pages in `challenged` with `browse`, and
/// empties `challenged`. Linked PDFs the browser skips go to `rejected`.
fn retry_challenged(
    challenged: &mut Vec<Candidate>,
    target: &Target,
    rejected: &mut Vec<String>,
    browse: &mut Browse,
) -> Result<Option<Saved>, String> {
    if challenged.is_empty() {
        return Ok(None);
    }
    browse(&std::mem::take(challenged), target, rejected)
}

/// Retries in headless Chromium the candidates that answered with a JavaScript
/// check page (see `pdf::is_js_challenge`), following PDF links on the pages it
/// loads. URLs refused with 403, 429, or an error never come here. A PDF from
/// a linked URL that is not a page's `citation_pdf_url` is taken only when its
/// first page holds the title; else its URL goes to `rejected`. Returns like
/// `try_candidates`.
fn try_in_browser(
    challenged: &[Candidate],
    target: &Target,
    rejected: &mut Vec<String>,
) -> Result<Option<Saved>, String> {
    let mut queue: Vec<String> = Vec::new();
    // Linked URLs that are not a page's `citation_pdf_url`.
    let mut unchecked: Vec<String> = Vec::new();
    for c in challenged {
        let url = c.url().to_owned();
        if !queue.contains(&url) && queue.len() < BROWSER_URLS {
            if matches!(c, Candidate::PageLink(_)) {
                unchecked.push(url.clone());
            }
            queue.push(url);
        }
    }
    println!("retrying in headless Chromium:");
    let browser = browser::Browser::launch()?;
    let mut i = 0;
    while i < queue.len() {
        let url = queue[i].clone();
        i += 1;
        let loaded = http::throttled(&http::host(&url)?, || browser.load(&url, PDF_LIMIT))?;
        match loaded {
            Ok(browser::Loaded::Download(bytes)) if bytes.starts_with(b"%PDF-") => {
                if unchecked.contains(&url)
                    && let Err(why) = first_page_holds_title(target, &bytes)
                {
                    println!("browser: {url}: linked PDF not taken: {why}");
                    rejected.push(url);
                    continue;
                }
                return save_pdf(target, &bytes, &url).map(Some);
            }
            Ok(browser::Loaded::Download(_)) => println!("browser: {url}: download is not a PDF"),
            Ok(browser::Loaded::Page { html, url: page }) => {
                let links: Vec<String> = pdf::page_pdf_links(&html, &page)
                    .into_iter()
                    .filter(|l| !queue.contains(&l.url))
                    .map(|l| {
                        if !l.cited {
                            unchecked.push(l.url.clone());
                        }
                        l.url
                    })
                    .collect();
                println!(
                    "browser: {url}: page loaded; {} PDF link(s) on it",
                    links.len()
                );
                for (n, link) in links.into_iter().enumerate() {
                    println!("  {link}");
                    queue.insert(i + n, link);
                }
            }
            Ok(browser::Loaded::Blocked(why)) => {
                println!("browser: {url}: the host blocks automated browsers ({why})")
            }
            Err(e) => println!("browser: {url}: {e}"),
        }
    }
    Ok(None)
}

/// Tries `candidates` in order, expanding a landing page into the PDF links it
/// carries, until one is a PDF. Saves it and returns whether text was extracted;
/// `None` when no candidate was a PDF. Every URL attempted is added to `tried`,
/// those that answered with a JavaScript check page to `challenged`, and
/// linked PDFs whose first page lacks the title to `rejected`. When
/// `page_doi` is given and empty, it is set to the first DOI a landing page
/// names in its metadata.
fn try_candidates(
    http: &Http,
    mut candidates: Vec<Candidate>,
    tried: &mut Vec<Candidate>,
    challenged: &mut Vec<Candidate>,
    rejected: &mut Vec<String>,
    mut page_doi: Option<&mut Option<Doi>>,
    target: &Target,
) -> Result<Option<Saved>, String> {
    println!("full-text candidates:");
    for c in &candidates {
        println!("  {}", c.url());
    }
    let mut i = 0;
    while i < candidates.len() {
        let candidate = candidates[i].clone();
        i += 1;
        tried.push(candidate.clone());
        let url = candidate.url();
        let reply = match http.get(&Get {
            url,
            // 202 is how AWS WAF serves its JavaScript challenge.
            accept: &[200, 202],
            attempts: PDF_ATTEMPTS,
            retry_429: false,
            body_limit: PDF_LIMIT,
            headers: &[],
            headers_host: "",
            cache: false,
        }) {
            Ok(reply) => reply,
            Err(e) => {
                println!("skip {url}: {e}");
                continue;
            }
        };
        if pdf::is_pdf(&reply.content_type, &reply.body) {
            if matches!(candidate, Candidate::PageLink(_))
                && let Err(why) = first_page_holds_title(target, &reply.body)
            {
                println!("skip {url}: linked PDF not taken: {why}");
                rejected.push(url.to_owned());
                continue;
            }
            return save_pdf(target, &reply.body, pdf::stable_origin(url, &reply.url)).map(Some);
        }
        let html = reply.content_type.contains("html");
        let found: Vec<Candidate> = if matches!(candidate, Candidate::Landing(_)) && html {
            let page = reply.text();
            if let Some(slot) = page_doi.as_deref_mut()
                && slot.is_none()
            {
                *slot = pdf::page_doi(&page);
            }
            let seen = |c: &Candidate| {
                candidates
                    .iter()
                    .chain(tried.iter())
                    .any(|o| o.url() == c.url())
            };
            pdf::page_pdf_links(&page, &reply.url)
                .into_iter()
                .map(Candidate::of_link)
                .filter(|c| !seen(c))
                .collect()
        } else {
            Vec::new()
        };
        if found.is_empty() && pdf::is_js_challenge(reply.status, &reply.content_type, &reply.body)
        {
            println!("skip {url}: JavaScript check page (HTTP {})", reply.status);
            challenged.push(candidate.clone());
        } else if matches!(candidate, Candidate::Landing(_)) && html {
            println!(
                "skip {url}: landing page; {} PDF link(s) found on it",
                found.len()
            );
            for (n, c) in found.into_iter().enumerate() {
                println!("  {}", c.url());
                candidates.insert(i + n, c);
            }
        } else {
            println!(
                "skip {url}: not a PDF (content type {:?})",
                reply.content_type
            );
        }
    }
    Ok(None)
}

/// Stages `<dir>/<name>.pdf` and its extracted text `<dir>/<name>.txt`
/// (see [`extract_pdf`]); an unchanged PDF is not rewritten. The staged PDF
/// is committed by [`finish_text`] (or immediately on `PdfOnly`) and discarded
/// on failure so an earlier PDF is never overwritten by a failed step.
fn save_pdf(target: &Target, body: &[u8], source: &str) -> Result<Saved, String> {
    let (dir, name) = (&target.dir, &target.name);
    debug_assert!(!name.contains(['/', '\\']) && !name.starts_with('.'));
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let pdf_path = dir.join(format!("{name}.pdf"));
    let origin = if pdf::is_signed_url(source) {
        println!(
            "warning: download URL looks signed and expiring; not recording it as origin \
             (use `papers registry attach --origin <stable URL>` if needed)"
        );
        None
    } else {
        println!("source: {source}");
        Some(source.to_owned())
    };
    let staged_pdf = if sha256_file(&pdf_path).as_deref() == Some(http::sha256_hex(body).as_str()) {
        println!("pdf: {} (unchanged)", pdf_path.display());
        None
    } else {
        Some(derivative::stage(&pdf_path, body)?)
    };
    let read_pdf = staged_pdf
        .as_ref()
        .map_or(pdf_path.as_path(), derivative::StagedFile::temp_path);
    match extract_pdf_from(target, read_pdf, body, origin, Some(finding::now())) {
        Ok(Saved::PdfOnly) => {
            if let Some(staged) = staged_pdf {
                staged.commit()?;
                println!("pdf: {}", pdf_path.display());
            }
            Ok(Saved::PdfOnly)
        }
        Ok(Saved::Text(mut saved)) => {
            saved.staged_pdf = staged_pdf;
            Ok(Saved::Text(saved))
        }
        Err(e) => {
            if let Some(staged) = staged_pdf {
                staged.discard();
            }
            Err(e)
        }
    }
}

/// Converts `pdf_path`, whose bytes are `body`, with Docling into a unique
/// sibling temporary file for `<dir>/<name>.docling.md` (see
/// [`derivative::reserve`]); the caller moves it into place once its record is
/// written. Control characters are dropped as for a plain text (see
/// [`pdf::drop_controls`]).
fn docling_text(
    target: &Target,
    pdf_path: &Path,
    body: &[u8],
    origin: Option<String>,
    retrieved: Option<String>,
) -> Result<Saved, String> {
    let md_path = target
        .dir
        .join(format!("{}{}", target.name, docling::TEXT_SUFFIX));
    let staged_md = derivative::reserve(&md_path);
    let tmp = staged_md.temp_path();
    let staged = docling::convert(target.docling, pdf_path, tmp).and_then(|version| {
        let raw = std::fs::read(tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        let text = pdf::drop_controls(String::from_utf8_lossy(&raw).into_owned());
        if text.as_bytes() != raw {
            std::fs::write(tmp, &text).map_err(|e| format!("{}: {e}", tmp.display()))?;
        }
        Ok((version, text))
    });
    let (version, text) = match staged {
        Ok(pair) => pair,
        Err(e) => {
            staged_md.discard();
            return Err(format!(
                "Docling did not convert {}: {e}",
                pdf_path.display()
            ));
        }
    };
    println!(
        "text: {} words, extracted by docling {version}",
        text::words(&text)
    );
    if !pdf::has_title(&text, &target.title) {
        println!(
            "warning: the title does not appear in the extracted text; check this is the right paper"
        );
    }
    warn_text_quality(body, &text);
    let mut saved = registry::Text {
        path: target.config.display(&md_path),
        sha256: http::sha256_hex(text.as_bytes()),
        origin,
        retrieved,
        extra: Default::default(),
    };
    saved.set_extraction(registry::Extraction::Docling);
    saved.set_pdf_sha256(http::sha256_hex(body));
    saved
        .extra
        .insert("extractor".to_owned(), format!("docling {version}").into());
    Ok(Saved::Text(Box::new(SavedText {
        text: saved,
        staged_text: staged_md,
        staged_pdf: None,
    })))
}

/// Prints extraction-quality warnings shared across every extraction mode:
/// hidden OCR layers (`GlyphLessFont` or invisible text) and Unicode
/// private-use code points.
fn warn_text_quality(pdf_bytes: &[u8], text: &str) {
    if let Some(layer) = pdf::detect_ocr_layer(pdf_bytes) {
        println!("warning: {}", layer.warning());
    }
    if let Some(warning) = pdf::private_use_warning(text) {
        println!("warning: {warning}");
    }
}

/// Extracts the text of `<dir>/<name>.pdf`, whose bytes are `body`, into a
/// unique sibling temporary file for `<dir>/<name>.txt` (see
/// [`derivative::stage`]), and returns its record with the PDF's `origin`,
/// download time and sha256.
fn extract_pdf(
    target: &Target,
    body: &[u8],
    origin: Option<String>,
    retrieved: Option<String>,
) -> Result<Saved, String> {
    let pdf_path = target.dir.join(format!("{}.pdf", target.name));
    extract_pdf_from(target, &pdf_path, body, origin, retrieved)
}

fn extract_pdf_from(
    target: &Target,
    pdf_path: &Path,
    body: &[u8],
    origin: Option<String>,
    retrieved: Option<String>,
) -> Result<Saved, String> {
    if target.extraction == registry::Extraction::Docling {
        return docling_text(target, pdf_path, body, origin, retrieved);
    }
    let txt_path = target.dir.join(format!("{}.txt", target.name));
    let chosen = match target.extraction {
        registry::Extraction::Docling => unreachable!("handled above"),
        registry::Extraction::Plain => pdf::choose_text(
            pdf::extract_text(body),
            pdf_path,
            &target.title,
            target.pdftotext,
            pdf::PDFTOTEXT_TIMEOUT,
            pdf::PDFTOTEXT_MAX_OUTPUT,
        ),
        // Only pdftotext keeps the layout: no fallback to pdf-extract.
        registry::Extraction::Layout => pdf::pdftotext(
            target.pdftotext,
            pdf_path,
            true,
            pdf::PDFTOTEXT_TIMEOUT,
            pdf::PDFTOTEXT_MAX_OUTPUT,
        )
        .map(|text| pdf::Chosen {
            text,
            extractor: "pdftotext -layout",
            note: None,
            warning: None,
        }),
    };
    let pdf::Chosen {
        text,
        extractor,
        note,
        warning,
    } = match chosen {
        Ok(chosen) => chosen,
        Err(e) => {
            println!("text: not written ({e})");
            return Ok(Saved::PdfOnly);
        }
    };
    if let Some(note) = note {
        println!("text: {note}");
    }
    let text = pdf::drop_controls(text);
    // Staged: the caller moves it into place once its record is written.
    let staged_text = derivative::stage(&txt_path, text.as_bytes())?;
    println!(
        "text: {} words, extracted by {extractor}",
        text::words(&text)
    );
    if let Some(warning) = warning {
        println!("warning: {warning}");
    }
    if !pdf::has_title(&text, &target.title) {
        println!(
            "warning: the title does not appear in the extracted text; check this is the right paper"
        );
    }
    warn_text_quality(body, &text);
    let mut saved = registry::Text {
        path: target.config.display(&txt_path),
        sha256: http::sha256_hex(text.as_bytes()),
        origin,
        retrieved,
        extra: Default::default(),
    };
    saved.set_extraction(target.extraction);
    saved.set_pdf_sha256(http::sha256_hex(body));
    Ok(Saved::Text(Box::new(SavedText {
        text: saved,
        staged_text,
        staged_pdf: None,
    })))
}

struct VerifyOptions {
    keys: Vec<String>,
    unverified: bool,
    limit: Option<usize>,
    record: bool,
    notes: bool,
    format: finding::Format,
}

fn verify(http: &Http, config: &config::Config, o: &VerifyOptions) -> Result<bool, String> {
    let registry = if o.notes {
        None
    } else {
        registry::load(&config.registry)?
    };
    if o.record && registry.is_none() {
        return Err(format!(
            "--record writes the registry, and there is none at {}",
            config.display(&config.registry)
        ));
    }
    let mut subjects: Vec<verify::Subject> = match &registry {
        Some(records) => records
            .iter()
            .map(verify::Subject::from_reference)
            .collect(),
        None => notes::load(&config.notes)?
            .ok_or_else(|| {
                format!(
                    "nothing to verify: no registry {} and no notes directory {}",
                    config.display(&config.registry),
                    config.display(&config.notes)
                )
            })?
            .iter()
            .map(|n| verify::Subject::from_note(n, &config.display(&n.path)))
            .collect(),
    };
    let unknown: Vec<&str> = o
        .keys
        .iter()
        .filter(|k| !subjects.iter().any(|s| &s.key == *k))
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        return Err(format!("unknown keys: {}", unknown.join(", ")));
    }
    if !o.keys.is_empty() {
        subjects.retain(|s| o.keys.contains(&s.key));
    }
    if o.unverified
        && let Some(records) = &registry
    {
        subjects.retain(|s| {
            records
                .iter()
                .any(|r| r.key == s.key && r.verified.is_none())
        });
    }
    if let Some(n) = o.limit {
        subjects.truncate(n);
    }
    let outcomes = verify::run(http, &subjects);
    let findings: Vec<finding::Finding> = subjects
        .iter()
        .zip(&outcomes)
        .flat_map(|(s, outcome)| outcome.findings(s))
        .collect();
    let ok = finding::emit(&findings, o.format);
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for outcome in &outcomes {
        *counts.entry(outcome.label()).or_default() += 1;
    }
    let counts: Vec<String> = counts.iter().map(|(l, n)| format!("{n} {l}")).collect();
    eprintln!(
        "papers: verified {} entries: {}",
        subjects.len(),
        counts.join(", ")
    );
    if o.record && registry.is_some() {
        let today = jiff::ZonedDateTime::now().date().to_string();
        let results: HashMap<&str, registry::Verified> = subjects
            .iter()
            .zip(&outcomes)
            .filter_map(|(s, outcome)| {
                let (against, status) = outcome.verified()?;
                Some((
                    s.key.as_str(),
                    registry::Verified {
                        at: today.clone(),
                        against: against.to_lowercase(),
                        status: status.to_owned(),
                    },
                ))
            })
            .collect();
        // Applied to the registry as it is now, not the copy loaded at the start.
        let written = registry::update(&config.registry, |records| {
            let mut written = 0;
            for r in records.iter_mut() {
                if let Some(v) = results.get(r.key.as_str()) {
                    r.verified = Some(v.clone());
                    written += 1;
                }
            }
            Ok(written)
        })?;
        eprintln!(
            "papers: recorded {written} results in {}",
            config.display(&config.registry)
        );
    }
    let failed = outcomes.iter().filter(|o| o.failed()).count();
    if failed > 0 {
        return Err(format!(
            "{failed} lookups failed; rerun to retry them (successful responses are cached)"
        ));
    }
    Ok(ok)
}

/// Frontmatter values for a DOI stub.
fn doi_stub_fields(r: &Resolved) -> Result<notes::StubFields, String> {
    let rec = r.record();
    let (year, detail) = r.earliest_year();
    let year = year.ok_or_else(|| format!("doi:{}: no source reports a year", r.doi))?;
    Ok(notes::StubFields {
        title: rec.titles.last().cloned().unwrap_or_default(),
        authors: rec.authors,
        year,
        year_comment: Some(format!(
            "TODO: confirm the first public version's year (sources report {detail})"
        )),
        venue: r.venue().unwrap_or_default(),
        url: r.doi.url(),
        openalex: None,
    })
}

/// Frontmatter values for a stub of an OpenAlex work. The URL is the work's
/// DOI when it has one, else its OpenAlex page.
fn work_stub_fields(w: &openalex::Work) -> Result<notes::StubFields, String> {
    let year = w
        .publication_year
        .ok_or_else(|| format!("openalex:{}: OpenAlex reports no year", w.id))?;
    Ok(notes::StubFields {
        title: w.title.clone(),
        authors: w.authors.clone(),
        year,
        year_comment: None,
        venue: w.venue.clone().unwrap_or_default(),
        url: w
            .doi
            .as_ref()
            .map_or_else(|| format!("https://openalex.org/{}", w.id), Doi::url),
        openalex: Some(w.id.clone()),
    })
}

/// The work a stub is for.
enum StubWork {
    /// An arXiv id, a DOI, an SSRN/NBER URL, or an OpenAlex work id.
    Ref(String),
    /// A title to find on OpenAlex.
    Title(String),
}

/// The one OpenAlex work whose title equals `title` after normalization.
/// With none or several, the error lists the results, so the caller can
/// choose one by id.
fn work_by_title(client: &openalex::Client, title: &str) -> Result<openalex::Work, String> {
    let mut results = client.search_title(title, TITLE_RESULTS)?;
    if results.is_empty() {
        return Err(format!("OpenAlex found no works for title {title:?}"));
    }
    let equal: Vec<usize> = (0..results.len())
        .filter(|&i| notes::title_matches(title, &results[i].title))
        .collect();
    if let [i] = equal[..] {
        return Ok(results.swap_remove(i));
    }
    let describe = |w: &openalex::Work| {
        let year = w
            .publication_year
            .map_or_else(String::new, |y| format!(" {y}"));
        format!(
            "openalex:{} {:?} ({}{year})",
            w.id,
            w.title,
            w.authors.join(", ")
        )
    };
    let (what, list): (&str, Vec<String>) = if equal.is_empty() {
        (
            "no OpenAlex work has",
            results.iter().map(describe).collect(),
        )
    } else {
        (
            "several OpenAlex works have",
            equal.iter().map(|&i| describe(&results[i])).collect(),
        )
    };
    Err(format!(
        "{what} the title {title:?}: {}; run papers stub with the id of the right one",
        list.join("; ")
    ))
}

fn stub(
    http: &Http,
    config: &config::Config,
    work: &StubWork,
    write: bool,
) -> Result<bool, String> {
    let papers = config.notes.as_path();
    let fields = match work {
        StubWork::Title(title) => {
            work_stub_fields(&work_by_title(&openalex::Client::new(http), title)?)?
        }
        StubWork::Ref(input) => stub_ref_fields(http, input)?,
    };
    write_stub(config, papers, &fields, write)
}

fn stub_ref_fields(http: &Http, input: &str) -> Result<notes::StubFields, String> {
    if let Some(id) = openalex::parse_id(input) {
        let w = openalex::Client::new(http)
            .by_id(&id)?
            .ok_or_else(|| format!("{input}: not found: OpenAlex has no work {id}"))?;
        return work_stub_fields(&w);
    }
    Ok(match Ref::parse(input)? {
        Ref::Arxiv(id) => {
            let paper = Client::new(http)
                .fetch(std::slice::from_ref(&id))
                .remove(0)
                .map_err(|e| format!("{input}: {e}"))?;
            notes::StubFields::from_paper(&paper)
        }
        Ref::Doi(doi) => {
            let r = Resolved::fetch(http, &doi)?.ok_or_else(|| {
                format!("{input}: not found: neither Crossref nor OpenAlex knows doi:{doi}")
            })?;
            doi_stub_fields(&r)?
        }
    })
}

fn write_stub(
    config: &config::Config,
    papers: &Path,
    fields: &notes::StubFields,
    write: bool,
) -> Result<bool, String> {
    // The file name is the note id, and this one is not the work's own.
    if write && fields.id_needs_romanising() {
        return Err(format!(
            "the author or the title has no Latin letters, so the note id {} is not complete; \
             run without --write and save the note under an id in Latin letters",
            fields.note_id()
        ));
    }
    let template_path = &config.template;
    let template = std::fs::read_to_string(template_path)
        .map_err(|e| format!("template {}: {e}", template_path.display()))?;
    let added = jiff::ZonedDateTime::now().date().to_string();
    let note = notes::stub_fields(fields, &template, &added)?;
    if !write {
        print!("{note}");
        return Ok(true);
    }
    let path = papers.join(format!("{}.md", fields.note_id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => {
                format!("{} exists; refusing to overwrite", path.display())
            }
            _ => format!("{}: {e}", path.display()),
        })?;
    file.write_all(note.as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    println!("{}", config.display(&path));
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn source_log_params_record_the_dblp_fallback() {
        let note = sources::DblpVia::SPARQL_NOTE;
        let params = source_log_params(sources::Source::Dblp, 5, None, None, Some(note));
        assert_eq!(params["fallback"], note);
        assert_eq!(params["since_applied"], "client, year");
        let api = source_log_params(sources::Source::Dblp, 5, None, Some(3), None);
        assert!(api.get("fallback").is_none());
        assert_eq!(api["total"], 3);
    }

    #[test]
    fn parses_cited_by_since_and_sort_and_keeps_refs_clean() {
        let cli = Cli::try_parse_from([
            "papers",
            "cited-by",
            "2406.16964",
            "--since",
            "2025-01-01",
            "--sort",
            "date",
            "--max",
            "25",
        ])
        .unwrap();
        let Command::CitedBy { args, since, sort } = cli.command else {
            panic!("expected cited-by");
        };
        assert_eq!(args.reference, "2406.16964");
        assert_eq!(args.max, 25);
        assert_eq!(since, Date::new(2025, 1, 1).ok());
        assert_eq!(sort, Some(graph::CitedBySort::Date));

        let cited = Cli::try_parse_from(["papers", "cited-by", "W123", "--sort", "cited"]).unwrap();
        assert!(matches!(
            cited.command,
            Command::CitedBy {
                since: None,
                sort: Some(graph::CitedBySort::Cited),
                ..
            }
        ));

        let default = Cli::try_parse_from(["papers", "cited-by", "W123"]).unwrap();
        assert!(matches!(
            default.command,
            Command::CitedBy {
                since: None,
                sort: None,
                ..
            }
        ));

        // --sort relevance is out of scope and must be rejected.
        assert!(
            Cli::try_parse_from(["papers", "cited-by", "W123", "--sort", "relevance"]).is_err()
        );
        // Invalid --since dates are rejected like `papers search`.
        for bad in ["2025-1-1", "2025-13-01", "2025-02-29", "2025", "not-a-date"] {
            assert!(
                Cli::try_parse_from(["papers", "cited-by", "W123", "--since", bad]).is_err(),
                "{bad}"
            );
        }
        // `papers refs` does not accept --since or --sort.
        assert!(Cli::try_parse_from(["papers", "refs", "W123", "--since", "2025-01-01"]).is_err());
        assert!(Cli::try_parse_from(["papers", "refs", "W123", "--sort", "date"]).is_err());
    }

    #[test]
    fn citations_log_params_record_since_since_applied_and_sort_for_cited_by() {
        let oa = citations_log_params(
            graph::Direction::CitedBy(graph::CitedByOptions {
                since: Date::new(2025, 1, 1).ok(),
                sort: Some(graph::CitedBySort::Date),
            }),
            "openalex",
            "W4415797292",
            20,
            Some(512),
        );
        assert_eq!(oa["command"], "cited-by");
        assert_eq!(oa["work"], "W4415797292");
        assert_eq!(oa["max"], 20);
        assert_eq!(oa["since"], "2025-01-01");
        assert_eq!(oa["since_applied"], "server, publication date");
        assert_eq!(oa["sort"], "date");
        assert_eq!(oa["total"], 512);

        let s2 = citations_log_params(
            graph::Direction::CitedBy(graph::CitedByOptions {
                since: None,
                sort: Some(graph::CitedBySort::Cited),
            }),
            "s2",
            "ARXIV:2406.16964",
            10,
            None,
        );
        assert_eq!(s2["command"], "cited-by");
        assert_eq!(s2["since"], serde_json::Value::Null);
        assert_eq!(s2["since_applied"], "client, publication date");
        assert_eq!(s2["sort"], "cited");
        assert_eq!(s2["total"], serde_json::Value::Null);

        let s2_default = citations_log_params(
            graph::Direction::CitedBy(graph::CitedByOptions::default()),
            "s2",
            "DOI:10.1234/x",
            100,
            None,
        );
        assert_eq!(s2_default["sort"], serde_json::Value::Null);
        assert_eq!(s2_default["since"], serde_json::Value::Null);
        assert_eq!(s2_default["since_applied"], "client, publication date");

        // `refs` keeps its existing shape without since/sort keys.
        let refs = citations_log_params(graph::Direction::Refs, "openalex", "W1", 50, Some(30));
        assert_eq!(refs["command"], "refs");
        assert!(refs.get("since").is_none());
        assert!(refs.get("since_applied").is_none());
        assert!(refs.get("sort").is_none());

        // Serializes cleanly as an `rf.papers-search/1` JSONL record.
        let entry =
            searchlog::Entry::new("openalex", "2406.16964", oa, &[], &seen::Index::default());
        let parsed: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&entry).unwrap()).unwrap();
        assert_eq!(parsed["schema"], "rf.papers-search/1");
        assert_eq!(parsed["source"], "openalex");
        assert_eq!(parsed["params"]["since"], "2025-01-01");
        assert_eq!(
            parsed["params"]["since_applied"],
            "server, publication date"
        );
        assert_eq!(parsed["params"]["sort"], "date");
    }

    #[test]
    fn parses_refs_key_positional_and_source_local() {
        let by_flag = Cli::try_parse_from(["papers", "refs", "--key", "631"]).unwrap();
        let Command::Refs { args } = by_flag.command else {
            panic!("expected refs");
        };
        assert_eq!(args.key.as_deref(), Some("631"));
        assert_eq!(args.reference, None);
        assert_eq!(args.source, graph::RefsSource::Auto);

        let by_pos = Cli::try_parse_from([
            "papers",
            "refs",
            "2021-cheng-anda-shijing-wenben-liuchuan",
            "--source",
            "local",
            "--max",
            "20",
        ])
        .unwrap();
        let Command::Refs { args } = by_pos.command else {
            panic!("expected refs");
        };
        assert_eq!(
            args.reference.as_deref(),
            Some("2021-cheng-anda-shijing-wenben-liuchuan")
        );
        assert_eq!(args.key, None);
        assert_eq!(args.source, graph::RefsSource::Local);
        assert_eq!(args.max, 20);

        // Both positional REF and --key conflict; omitting both fails.
        assert!(Cli::try_parse_from(["papers", "refs", "631", "--key", "631"]).is_err());
        assert!(Cli::try_parse_from(["papers", "refs"]).is_err());
        // `cited-by` does not accept --key or --source local.
        assert!(Cli::try_parse_from(["papers", "cited-by", "--key", "631"]).is_err());
        assert!(Cli::try_parse_from(["papers", "cited-by", "W123", "--source", "local"]).is_err());
    }

    #[test]
    fn refs_falls_back_to_local_text_when_both_apis_return_no_references() {
        let dir =
            std::env::temp_dir().join(format!("papers-refs-local-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sources/text")).unwrap();
        std::fs::write(
            dir.join("research.toml"),
            "[papers]\nregistry = \"refs.jsonl\"\nsearch_log = \"search.jsonl\"\n",
        )
        .unwrap();

        let mut text_lines = vec![
            "1 Introduction".to_owned(),
            "This working paper studies retrieval.".to_owned(),
            "References".to_owned(),
        ];
        text_lines.push(
            "[1] Ann Lee. 2024. First Registered Work. https://doi.org/10.1234/first.1".to_owned(),
        );
        text_lines.push(
            "[2] Bo Kim. 2023. Long Synthetic Benchmark Title For Citation Matching. Proc. Test."
                .to_owned(),
        );
        for n in 3..=18 {
            text_lines.push(format!(
                "[{n}] Author {n}. 2022. Unseen Reference Number {n}. Journal {n}."
            ));
        }
        let body = text_lines.join("\n") + "\n";
        let text_path = dir.join("sources/text/631.txt");
        std::fs::write(&text_path, &body).unwrap();
        let sha = http::sha256_hex(body.as_bytes());

        let mut r12 = registry::Reference::new("12".into());
        r12.title = Some("First Registered Work".into());
        r12.ids.doi = Some("10.1234/first.1".into());
        let mut r40 = registry::Reference::new("40".into());
        r40.title = Some("Long Synthetic Benchmark Title For Citation Matching".into());
        let mut r631 = registry::Reference::new("631".into());
        r631.title = Some("SSRN Preprint".into());
        r631.ids.url = Some("https://papers.ssrn.com/sol3/papers.cfm?abstract_id=7415198".into());
        r631.texts.push(registry::Text {
            path: "sources/text/631.txt".into(),
            sha256: sha,
            origin: None,
            retrieved: None,
            extra: serde_json::Map::new(),
        });
        registry::save(&dir.join("refs.jsonl"), &mut [r12, r40, r631]).unwrap();
        let config = config::Config::load(Some(&dir.join("research.toml")), &dir).unwrap();

        // OpenAlex lists 0 references for W7212293189; Semantic Scholar returns 404.
        let oa_body = r#"{"id":"https://openalex.org/W7212293189","doi":"https://doi.org/10.2139/ssrn.7415198","title":"SSRN Preprint","publication_year":2026,"referenced_works":[]}"#;
        let (base, server) = http::serve(vec![
            http::response("200 OK", &["Content-Type: application/json"], oa_body),
            http::response("404 Not Found", &[], ""),
        ]);
        let sidecar = structure::sidecar(&text_path);
        assert!(!sidecar.exists());

        let args = RefsArgs {
            reference: Some("https://papers.ssrn.com/sol3/papers.cfm?abstract_id=7415198".into()),
            key: None,
            source: graph::RefsSource::Auto,
            max: 100,
            no_log: false,
            json: false,
        };
        let out = run_refs(
            &Http::new(),
            &config,
            &args,
            Some(&format!("{base}/works")),
            &format!("{base}/paper"),
        )
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 2);
        // Sidecar was built because it was missing.
        assert!(sidecar.exists());
        assert_eq!(out.lines.len(), 18);
        let seen_count = out
            .lines
            .iter()
            .filter(|l| l.starts_with("seen: key "))
            .count();
        assert_eq!(seen_count, 2);
        assert!(out.lines[0].starts_with("seen: key 12\nlocal:sources/text/631.txt:4"));
        assert!(out.lines[1].starts_with("seen: key 40\nlocal:sources/text/631.txt:5"));
        assert!(out.lines[2].starts_with("local:sources/text/631.txt:6"));
        assert!(
            out.summary
                .contains("18 references of 18 for key 631 from local text (sources/text/631.txt"),
            "{}",
            out.summary
        );
        assert!(
            out.summary.contains("2 already in the archive"),
            "{}",
            out.summary
        );
        assert!(
            out.notes
                .iter()
                .any(|n| n.contains("falling back to local text (key 631, sources/text/631.txt)")),
            "{:?}",
            out.notes
        );

        // Search log records source "local" and both seen keys.
        let log = std::fs::read_to_string(dir.join("search.jsonl")).unwrap();
        let logged: serde_json::Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
        assert_eq!(logged["source"], "local");
        assert_eq!(logged["seen"], serde_json::json!(["12", "40"]));
        assert_eq!(logged["params"]["path"], "sources/text/631.txt");

        // `--key 631` and positional `631` read the local text directly with 0 HTTP requests.
        let by_key = RefsArgs {
            reference: None,
            key: Some("631".into()),
            source: graph::RefsSource::Auto,
            max: 100,
            no_log: true,
            json: true,
        };
        let key_out = run_refs(
            &Http::new(),
            &config,
            &by_key,
            Some("http://127.0.0.1:9/unused"),
            "http://127.0.0.1:9/unused",
        )
        .unwrap();
        assert_eq!(key_out.lines.len(), 18);
        let first_json: serde_json::Value = serde_json::from_str(&key_out.lines[0]).unwrap();
        assert_eq!(first_json["id"], "local:sources/text/631.txt:4");
        assert_eq!(first_json["seen"], serde_json::json!(["12"]));
        assert_eq!(first_json["doi"], "10.1234/first.1");
        let second_json: serde_json::Value = serde_json::from_str(&key_out.lines[1]).unwrap();
        assert_eq!(second_json["seen"], serde_json::json!(["40"]));
        let third_json: serde_json::Value = serde_json::from_str(&key_out.lines[2]).unwrap();
        assert_eq!(third_json["seen"], serde_json::json!([]));

        let by_pos = RefsArgs {
            reference: Some("631".into()),
            key: None,
            source: graph::RefsSource::Auto,
            max: 5,
            no_log: true,
            json: false,
        };
        let pos_out = run_refs(
            &Http::new(),
            &config,
            &by_pos,
            Some("http://127.0.0.1:9/unused"),
            "http://127.0.0.1:9/unused",
        )
        .unwrap();
        assert_eq!(pos_out.lines.len(), 5);
        assert!(
            pos_out
                .summary
                .contains("5 references of 18 for key 631 from local text")
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refs_handles_key_without_doi_and_openalex_without_s2_id() {
        let dir =
            std::env::temp_dir().join(format!("papers-refs-cjk-and-oa-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sources/text")).unwrap();
        std::fs::write(
            dir.join("research.toml"),
            "[papers]\nregistry = \"refs.jsonl\"\n",
        )
        .unwrap();

        let body = [
            "一、引言",
            "正文。",
            "参考文献",
            "[1] 朱熹. 四书章句集注. 1983. https://doi.org/10.5555/zhuxi",
            "[2] 程树德. 论语集释. 1990.",
            "[3] 杨伯峻. 论语译注. 1980.",
        ]
        .join("\n")
            + "\n";
        let path = dir.join("sources/text/cheng.txt");
        std::fs::write(&path, &body).unwrap();
        let sha = http::sha256_hex(body.as_bytes());

        let mut target = registry::Reference::new("zhuxi-1983".into());
        target.ids.doi = Some("10.5555/zhuxi".into());
        let mut cheng = registry::Reference::new("2021-cheng-anda-shijing".into());
        cheng.texts.push(registry::Text {
            path: "sources/text/cheng.txt".into(),
            sha256: sha.clone(),
            origin: None,
            retrieved: None,
            extra: serde_json::Map::new(),
        });
        let mut chen = registry::Reference::new("chen-2007".into());
        chen.ids.openalex = Some("W658550744".into());
        chen.texts.push(registry::Text {
            path: "sources/text/cheng.txt".into(),
            sha256: sha,
            origin: None,
            retrieved: None,
            extra: serde_json::Map::new(),
        });
        registry::save(&dir.join("refs.jsonl"), &mut [target, cheng, chen]).unwrap();
        let config = config::Config::load(Some(&dir.join("research.toml")), &dir).unwrap();

        // Positional Chinese registry key with no DOI/arXiv/OpenAlex id works locally.
        let cjk_args = RefsArgs {
            reference: Some("2021-cheng-anda-shijing".into()),
            key: None,
            source: graph::RefsSource::Auto,
            max: 100,
            no_log: true,
            json: false,
        };
        let cjk_out = run_refs(
            &Http::new(),
            &config,
            &cjk_args,
            Some("http://127.0.0.1:9/unused"),
            "http://127.0.0.1:9/unused",
        )
        .unwrap();
        assert_eq!(cjk_out.lines.len(), 3);
        assert!(
            cjk_out.lines[0].starts_with("seen: key zhuxi-1983\nlocal:sources/text/cheng.txt:")
        );
        assert!(cjk_out.summary.contains("from local text"));

        // OpenAlex work id with 0 refs and no DOI/arXiv (so S2 cannot run) falls back to local text.
        let oa_body = r#"{"id":"https://openalex.org/W658550744","doi":null,"title":"Chen 2007","publication_year":2007,"referenced_works":[]}"#;
        let (base, server) = http::serve(vec![http::response(
            "200 OK",
            &["Content-Type: application/json"],
            oa_body,
        )]);
        let oa_args = RefsArgs {
            reference: Some("W658550744".into()),
            key: None,
            source: graph::RefsSource::Auto,
            max: 100,
            no_log: true,
            json: false,
        };
        let oa_out = run_refs(
            &Http::new(),
            &config,
            &oa_args,
            Some(&format!("{base}/works")),
            "http://127.0.0.1:9/unused",
        )
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 1);
        assert_eq!(oa_out.lines.len(), 3);
        assert!(oa_out.summary.contains("for key chen-2007 from local text"));
        assert!(
            oa_out
                .notes
                .iter()
                .any(|n| n.contains("Semantic Scholar needs a DOI or arXiv id")
                    && n.contains("falling back to local text")),
            "{:?}",
            oa_out.notes
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refs_rebuilds_stale_sidecar_and_names_fallback_on_missing_refs() {
        let dir = std::env::temp_dir().join(format!(
            "papers-refs-stale-and-errors-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sources/text")).unwrap();
        std::fs::write(
            dir.join("research.toml"),
            "[papers]\nregistry = \"refs.jsonl\"\n",
        )
        .unwrap();

        let good_text =
            "1 Intro\nHi.\nReferences\n[1] A. 2021. One.\n[2] B. 2022. Two.\n[3] C. 2023. Three.\n";
        let good_path = dir.join("sources/text/1.txt");
        std::fs::write(&good_path, good_text).unwrap();
        // Write a stale sidecar with a mismatched sha256 and empty references.
        std::fs::write(
            structure::sidecar(&good_path),
            r#"{"schema":"rf.paper-structure/1","text":{"path":"sources/text/1.txt","sha256":"0000","lines":1,"extraction":"unknown"},"generator":"old","pages":"unknown","sections":[],"references":"unknown","tables":"unknown","warnings":[]}"#,
        )
        .unwrap();

        let no_heading_text = "Just a short note without any heading or reference list.\n";
        let no_heading_path = dir.join("sources/text/2.txt");
        std::fs::write(&no_heading_path, no_heading_text).unwrap();

        let mut r1 = registry::Reference::new("1".into());
        r1.ids.doi = Some("10.1234/has-text".into());
        r1.texts.push(registry::Text {
            path: "sources/text/1.txt".into(),
            sha256: http::sha256_hex(good_text.as_bytes()),
            origin: None,
            retrieved: None,
            extra: serde_json::Map::new(),
        });
        let mut r2 = registry::Reference::new("2".into());
        r2.ids.doi = Some("10.1234/no-heading".into());
        r2.texts.push(registry::Text {
            path: "sources/text/2.txt".into(),
            sha256: http::sha256_hex(no_heading_text.as_bytes()),
            origin: None,
            retrieved: None,
            extra: serde_json::Map::new(),
        });
        let mut r3 = registry::Reference::new("3".into());
        r3.ids.doi = Some("10.1234/no-text".into());
        registry::save(&dir.join("refs.jsonl"), &mut [r1, r2, r3]).unwrap();
        let config = config::Config::load(Some(&dir.join("research.toml")), &dir).unwrap();

        // OpenAlex 404 + S2 200 empty -> rebuilds stale sidecar and returns 3 local refs.
        let (base, server) = http::serve(vec![
            http::response("404 Not Found", &[], ""),
            http::response(
                "200 OK",
                &["Content-Type: application/json"],
                r#"{"data":[]}"#,
            ),
        ]);
        let out = run_refs(
            &Http::new(),
            &config,
            &RefsArgs {
                reference: Some("10.1234/has-text".into()),
                key: None,
                source: graph::RefsSource::Auto,
                max: 100,
                no_log: true,
                json: false,
            },
            Some(&format!("{base}/works")),
            &format!("{base}/paper"),
        )
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 2);
        assert_eq!(out.lines.len(), 3);
        let refreshed = structure::read_sidecar(&structure::sidecar(&good_path)).unwrap();
        assert_eq!(refreshed.sha256, http::sha256_hex(good_text.as_bytes()));

        // Explicit --source openalex does NOT fall back to local text.
        let oa_empty = r#"{"id":"https://openalex.org/W9","doi":"https://doi.org/10.1234/has-text","title":"T","publication_year":2024,"referenced_works":[]}"#;
        let (base, server) = http::serve(vec![http::response(
            "200 OK",
            &["Content-Type: application/json"],
            oa_empty,
        )]);
        let explicit = run_refs(
            &Http::new(),
            &config,
            &RefsArgs {
                reference: Some("10.1234/has-text".into()),
                key: None,
                source: graph::RefsSource::Openalex,
                max: 100,
                no_log: true,
                json: false,
            },
            Some(&format!("{base}/works")),
            "http://127.0.0.1:9/unused",
        )
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 1);
        assert!(explicit.lines.is_empty());
        assert!(explicit.summary.contains("from openalex"));

        // Unregistered paper: error names the local text fallback.
        let (base, server) = http::serve(vec![
            http::response("404 Not Found", &[], ""),
            http::response("404 Not Found", &[], ""),
        ]);
        let err = run_refs(
            &Http::new(),
            &config,
            &RefsArgs {
                reference: Some("10.1234/unregistered".into()),
                key: None,
                source: graph::RefsSource::Auto,
                max: 100,
                no_log: true,
                json: false,
            },
            Some(&format!("{base}/works")),
            &format!("{base}/paper"),
        )
        .err()
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 2);
        assert!(err.contains("local text"), "{err}");

        // Registered paper with no recorded text: error names local text fallback & entry key.
        let (base, server) = http::serve(vec![
            http::response("404 Not Found", &[], ""),
            http::response("404 Not Found", &[], ""),
        ]);
        let err = run_refs(
            &Http::new(),
            &config,
            &RefsArgs {
                reference: Some("10.1234/no-text".into()),
                key: None,
                source: graph::RefsSource::Auto,
                max: 100,
                no_log: true,
                json: false,
            },
            Some(&format!("{base}/works")),
            &format!("{base}/paper"),
        )
        .err()
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 2);
        assert!(
            err.contains("local text fallback") && err.contains("entry 3 records no text"),
            "{err}"
        );

        // Registered paper whose text has no reference list: error names local text fallback & path.
        let (base, server) = http::serve(vec![
            http::response("404 Not Found", &[], ""),
            http::response("404 Not Found", &[], ""),
        ]);
        let err = run_refs(
            &Http::new(),
            &config,
            &RefsArgs {
                reference: Some("10.1234/no-heading".into()),
                key: None,
                source: graph::RefsSource::Auto,
                max: 100,
                no_log: true,
                json: false,
            },
            Some(&format!("{base}/works")),
            &format!("{base}/paper"),
        )
        .err()
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 2);
        assert!(
            err.contains("local text fallback") && err.contains("sources/text/2.txt"),
            "{err}"
        );

        // Metadata-only --key falls back to OpenAlex when it has a DOI and no local text.
        let oa_with_ref = r#"{"id":"https://openalex.org/W10","doi":"https://doi.org/10.1234/no-text","title":"Meta","publication_year":2024,"referenced_works":["https://openalex.org/W99"]}"#;
        let oa_ref_list = r#"{"meta":{"count":1},"results":[{"id":"https://openalex.org/W99","title":"Cited Work","publication_year":2020}]}"#;
        let (base, server) = http::serve(vec![
            http::response("200 OK", &["Content-Type: application/json"], oa_with_ref),
            http::response("200 OK", &["Content-Type: application/json"], oa_ref_list),
        ]);
        let meta_out = run_refs(
            &Http::new(),
            &config,
            &RefsArgs {
                reference: None,
                key: Some("3".into()),
                source: graph::RefsSource::Auto,
                max: 100,
                no_log: true,
                json: false,
            },
            Some(&format!("{base}/works")),
            "http://127.0.0.1:9/unused",
        )
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 2);
        assert_eq!(meta_out.lines.len(), 1);
        assert!(meta_out.lines[0].contains("openalex:W99"));
        assert!(meta_out.summary.contains("from openalex"));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refs_and_cited_by_exit_zero_on_true_zero_and_name_skipped_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "papers-refs-citedby-true-zero-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("research.toml"),
            "[papers]\nregistry = \"refs.jsonl\"\nsearch_log = \"search.jsonl\"\n",
        )
        .unwrap();
        let mut reg_only = registry::Reference::new("chen-2012".into());
        reg_only.ids.openalex = Some("W2345273518".into());
        registry::save(&dir.join("refs.jsonl"), &mut [reg_only]).unwrap();
        let config = config::Config::load(Some(&dir.join("research.toml")), &dir).unwrap();

        let ok = |body: &str| http::response("200 OK", &["Content-Type: application/json"], body);
        let oa_zero_no_doi = r#"{"id":"https://openalex.org/W2345273518","doi":null,"title":"Chen 2012","publication_year":2012,"cited_by_count":0,"referenced_works":[]}"#;
        let oa_empty_list = r#"{"meta":{"count":0},"results":[]}"#;

        // 1. `papers refs W2345273518` (registered without local text, 0 OA refs, no DOI)
        //    succeeds (exit 0) and says Semantic Scholar was not tried.
        let (base, server) = http::serve(vec![ok(oa_zero_no_doi)]);
        let refs_out = run_refs(
            &Http::new(),
            &config,
            &RefsArgs {
                reference: Some("W2345273518".into()),
                key: None,
                source: graph::RefsSource::Auto,
                max: 50,
                no_log: false,
                json: false,
            },
            Some(&format!("{base}/works")),
            "http://127.0.0.1:9/unused",
        )
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 1);
        assert!(refs_out.lines.is_empty());
        assert!(
            refs_out
                .summary
                .contains("0 references of 0 for W2345273518 from openalex")
                && refs_out
                    .summary
                    .contains("Semantic Scholar not tried: no DOI or arXiv id")
                && refs_out.summary.contains("local text fallback"),
            "{}",
            refs_out.summary
        );
        assert_eq!(exit_code(Ok(true)), ExitCode::SUCCESS);

        // 2. `papers refs --key chen-2012` (no local text, falls back to OpenAlex W2345273518,
        //    0 refs, no DOI) also exits 0 and names Semantic Scholar not tried.
        let (base, server) = http::serve(vec![ok(oa_zero_no_doi)]);
        let key_out = run_refs(
            &Http::new(),
            &config,
            &RefsArgs {
                reference: None,
                key: Some("chen-2012".into()),
                source: graph::RefsSource::Auto,
                max: 50,
                no_log: true,
                json: true,
            },
            Some(&format!("{base}/works")),
            "http://127.0.0.1:9/unused",
        )
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 1);
        assert!(key_out.lines.is_empty());
        assert!(
            key_out
                .summary
                .contains("0 references of 0 for W2345273518 from openalex")
                && key_out
                    .summary
                    .contains("Semantic Scholar not tried: no DOI or arXiv id"),
            "{}",
            key_out.summary
        );

        // 3. Unregistered OpenAlex work with 0 refs and no DOI also exits 0.
        let oa_unreg = r#"{"id":"https://openalex.org/W2345273519","doi":null,"title":"Unreg","publication_year":2012,"cited_by_count":0,"referenced_works":[]}"#;
        let (base, server) = http::serve(vec![ok(oa_unreg)]);
        let unreg_out = run_refs(
            &Http::new(),
            &config,
            &RefsArgs {
                reference: Some("W2345273519".into()),
                key: None,
                source: graph::RefsSource::Auto,
                max: 50,
                no_log: true,
                json: false,
            },
            Some(&format!("{base}/works")),
            "http://127.0.0.1:9/unused",
        )
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 1);
        assert!(unreg_out.lines.is_empty());
        assert!(
            unreg_out
                .summary
                .contains("0 references of 0 for W2345273519 from openalex")
                && unreg_out
                    .summary
                    .contains("Semantic Scholar not tried: no DOI or arXiv id")
                && unreg_out.summary.contains("no registered local text"),
            "{}",
            unreg_out.summary
        );

        // 4. `papers cited-by W2345273518` (0 citing works, no DOI) exits 0 and
        //    says Semantic Scholar was not tried.
        let (base, server) = http::serve(vec![ok(oa_zero_no_doi), ok(oa_empty_list)]);
        let cited_out = run_citations(
            &Http::new(),
            &config,
            graph::Direction::CitedBy(graph::CitedByOptions::default()),
            &GraphArgs {
                reference: "W2345273518".into(),
                source: graph::GraphSource::Auto,
                max: 50,
                no_log: false,
                json: false,
            },
            Some(&format!("{base}/works")),
            "http://127.0.0.1:9/unused",
        )
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 2);
        assert!(cited_out.lines.is_empty());
        assert!(
            cited_out
                .summary
                .contains("0 citing works of 0 for W2345273518 from openalex")
                && cited_out
                    .summary
                    .contains("Semantic Scholar not tried: no DOI or arXiv id"),
            "{}",
            cited_out.summary
        );

        // Both runs logged to search.jsonl with source "openalex" and 0 results.
        let log = std::fs::read_to_string(dir.join("search.jsonl")).unwrap();
        let entries: Vec<serde_json::Value> = log
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["source"], "openalex");
        assert_eq!(entries[0]["params"]["command"], "refs");
        assert_eq!(entries[0]["params"]["total"], 0);
        assert_eq!(entries[1]["source"], "openalex");
        assert_eq!(entries[1]["params"]["command"], "cited-by");
        assert_eq!(entries[1]["params"]["total"], 0);

        // 5. Failed request (HTTP 400) still returns Err -> exit 2 for both commands.
        let (base, server) = http::serve(vec![http::response("400 Bad Request", &[], "")]);
        let err = run_refs(
            &Http::new(),
            &config,
            &RefsArgs {
                reference: Some("W2345273518".into()),
                key: None,
                source: graph::RefsSource::Auto,
                max: 50,
                no_log: true,
                json: false,
            },
            Some(&format!("{base}/works")),
            "http://127.0.0.1:9/unused",
        )
        .err()
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 1);
        assert_eq!(exit_code(Err(err)), ExitCode::from(2));

        let (base, server) = http::serve(vec![http::response("400 Bad Request", &[], "")]);
        let err = run_citations(
            &Http::new(),
            &config,
            graph::Direction::CitedBy(graph::CitedByOptions::default()),
            &GraphArgs {
                reference: "W2345273518".into(),
                source: graph::GraphSource::Auto,
                max: 50,
                no_log: true,
                json: false,
            },
            Some(&format!("{base}/works")),
            "http://127.0.0.1:9/unused",
        )
        .err()
        .unwrap();
        assert_eq!(server.join().unwrap().len(), 1);
        assert_eq!(exit_code(Err(err)), ExitCode::from(2));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn note_index_paths_are_relative_to_the_project_root() {
        let dir = std::env::temp_dir().join(format!("papers-note-index-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("research/papers")).unwrap();
        // An explicit config, so a research.toml above the temp dir is not used.
        std::fs::write(dir.join("research.toml"), "[papers]\n").unwrap();
        std::fs::write(
            dir.join("research/papers/2026-lee-synthetic.md"),
            "---\nid: 2026-lee-synthetic\ntitle: A Synthetic Title\nauthors: [Ann Lee]\nyear: 2026\nurl: https://doi.org/10.1234/synthetic\n---\n",
        )
        .unwrap();
        let config = config::Config::load(Some(&dir.join("research.toml")), &dir).unwrap();
        let index = seen::Index::load(&config);
        std::fs::remove_dir_all(&dir).unwrap();
        let index = index.unwrap();
        let doi = Doi::parse("10.1234/synthetic").unwrap();
        assert_eq!(
            doi_note(&index, &doi),
            Some("research/papers/2026-lee-synthetic.md")
        );
        // A registry entry with the same DOI is not a note.
        assert_eq!(index.note("doi:10.9999/none"), None);
    }

    /// A project whose registry holds key 87 for arXiv 2601.99901 (the first
    /// paper of the arXiv fixture), with one text, and its config.
    fn registered_project(name: &str) -> (PathBuf, config::Config) {
        let dir = std::env::temp_dir().join(format!("papers-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("texts")).unwrap();
        std::fs::write(dir.join("research.toml"), "[papers]\n").unwrap();
        std::fs::write(dir.join("texts/87.txt"), "the recorded text").unwrap();
        let mut r = registry::Reference::new("87".into());
        r.title = Some("Rebalancing Costs of a Synthetic Market Maker".into());
        r.depth = Some("full".into());
        r.ids.arxiv = Some("2601.99901".into());
        r.ids.doi = Some("10.1234/Synthetic.87".into());
        r.ids.url = Some("https://example.org/papers/87/".into());
        r.texts = vec![registry::Text {
            path: "texts/87.txt".into(),
            sha256: http::sha256_hex(b"the recorded text"),
            origin: Some("https://arxiv.org/pdf/2601.99901v4".into()),
            retrieved: None,
            extra: serde_json::Map::new(),
        }];
        std::fs::write(dir.join("references.jsonl"), registry::render(&[r])).unwrap();
        let config = config::Config::load(Some(&dir.join("research.toml")), &dir).unwrap();
        (dir, config)
    }

    const QUIET: Output = Output {
        with_abstract: false,
        json: false,
        log: false,
    };

    const ARXIV_FEED: &str = include_str!("../tests/fixtures/arxiv-entries.xml");

    fn arxiv_feed() -> String {
        http::response(
            "200 OK",
            &["Content-Type: application/atom+xml"],
            ARXIV_FEED,
        )
    }

    #[test]
    fn fetch_skips_a_registered_paper_unless_refreshed() {
        let (dir, config) = registered_project("fetch-registered");
        let http = Http::new();
        let ids = ["arXiv:2601.99901v4".to_owned()];
        // No response is queued: a request would fail the fetch.
        let (base, server) = http::serve(Vec::new());
        let endpoint = format!("{base}/api/query");
        let arxiv = Client::at(&http, &endpoint);
        assert_eq!(fetch(&arxiv, &http, &config, &ids, QUIET, false), Ok(true));
        assert!(server.join().unwrap().is_empty());
        // By DOI and by URL too: a lookup of this DOI would not find it, and a
        // URL is not an id that `fetch` can look up.
        let other = [
            "https://doi.org/10.1234/synthetic.87".to_owned(),
            "http://example.org/papers/87".to_owned(),
        ];
        assert_eq!(
            fetch(&arxiv, &http, &config, &other, QUIET, false),
            Ok(true)
        );
        // `--refresh` asks arXiv.
        let (base, server) = http::serve(vec![arxiv_feed()]);
        let endpoint = format!("{base}/api/query");
        let arxiv = Client::at(&http, &endpoint);
        assert_eq!(fetch(&arxiv, &http, &config, &ids, QUIET, true), Ok(true));
        let heads = server.join().unwrap();
        assert_eq!(heads.len(), 1);
        assert!(heads[0].contains("id_list=2601.99901v4"), "{}", heads[0]);
        // A paper the registry does not hold is fetched without `--refresh`.
        let (base, server) = http::serve(vec![arxiv_feed()]);
        let endpoint = format!("{base}/api/query");
        let arxiv = Client::at(&http, &endpoint);
        let both = ["2601.99901".to_owned(), "2601.99902".to_owned()];
        assert_eq!(fetch(&arxiv, &http, &config, &both, QUIET, false), Ok(true));
        let heads = server.join().unwrap();
        assert!(heads[0].contains("id_list=2601.99902&"), "{}", heads[0]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fetch_by_title_skips_a_registered_title() {
        let (dir, config) = registered_project("fetch-title-registered");
        // A lookup would go to OpenAlex and fail or differ; none is made.
        let got = fetch_title(
            &Http::new(),
            &config,
            "rebalancing costs of a synthetic market-maker",
            QUIET,
            false,
        );
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got, Ok(true));
    }

    #[test]
    fn read_gives_the_recorded_text_of_a_registered_paper_without_a_download() {
        let (dir, config) = registered_project("read-registered");
        let out = dir.join("out");
        let options = |extraction| ReadOptions {
            reference: Some("https://arxiv.org/abs/2601.99901".into()),
            file: None,
            origin: None,
            key: None,
            out: Some(out.clone()),
            record: false,
            force: false,
            extraction,
            browser: false,
        };
        let absent = pdf::tests::fake_program("absent");
        // A download would ask arXiv and write into `out`; nothing is written.
        assert_eq!(
            read(&Http::new(), &config, &options(None), &absent),
            Ok(true)
        );
        assert_eq!(
            read(
                &Http::new(),
                &config,
                &options(Some(registry::Extraction::Plain)),
                &absent
            ),
            Ok(true)
        );
        assert!(!out.exists());
        // A registry that does not load does not stop a read; this one then
        // stops at the missing pdftotext, before any request.
        let registry = std::fs::read_to_string(&config.registry).unwrap();
        std::fs::write(&config.registry, "not json\n").unwrap();
        let err = read(
            &Http::new(),
            &config,
            &options(Some(registry::Extraction::Layout)),
            &absent,
        )
        .unwrap_err();
        assert!(err.contains("layout extraction needs pdftotext"), "{err}");
        // A later recorded text in the asked mode is the one reused.
        std::fs::write(dir.join("texts/87-layout.txt"), "the  layout  text").unwrap();
        let mut entries = registry::parse(&registry, "registry").unwrap();
        let mut layout = entries[0].texts[0].clone();
        layout.path = "texts/87-layout.txt".into();
        layout.sha256 = http::sha256_hex(b"the  layout  text");
        layout.set_extraction(registry::Extraction::Layout);
        entries[0].texts.push(layout);
        std::fs::write(&config.registry, registry::render(&entries)).unwrap();
        assert_eq!(
            read(
                &Http::new(),
                &config,
                &options(Some(registry::Extraction::Layout)),
                &absent
            ),
            Ok(true)
        );
        std::fs::write(&config.registry, registry).unwrap();
        // Another mode is not answered by the recorded text: the run goes on to
        // extract, and stops at the missing pdftotext before any request.
        let err = read(
            &Http::new(),
            &config,
            &options(Some(registry::Extraction::Layout)),
            &absent,
        )
        .unwrap_err();
        assert!(err.contains("layout extraction needs pdftotext"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_empty_plain_word_search_prints_the_and_hint() {
        let empty = http::response(
            "200 OK",
            &["Content-Type: application/atom+xml"],
            include_str!("../tests/fixtures/arxiv-empty.xml"),
        );
        let (base, server) = http::serve(vec![empty]);
        let http = Http::new();
        let endpoint = format!("{base}/api/query");
        let query = arxiv::build_query("funding rate", &[], None);
        let hint = arxiv::and_hint("funding rate", &[], None);
        let found = Client::at(&http, &endpoint)
            .search(&query, Sort::Submitted, 20)
            .unwrap();
        assert!(!found.rate_limited_zero);
        server.join().unwrap();
        let lines = result_lines(
            &query,
            found.total,
            found.papers.len(),
            hint.as_deref(),
            false,
        );
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(
            lines[0],
            "papers: 0 results for all:funding AND all:rate (showing 0)"
        );
        assert!(lines[1].contains("plain words are AND-ed"), "{}", lines[1]);
        // A search with results prints only its count.
        assert_eq!(result_lines(&query, 3, 3, hint.as_deref(), false).len(), 1);
    }

    #[test]
    fn search_flags_zero_result_after_429_with_warning_exit_1_and_no_log() {
        let (dir, config) = registered_project("search-429-zero");
        let empty = || {
            http::response(
                "200 OK",
                &["Content-Type: application/atom+xml"],
                include_str!("../tests/fixtures/arxiv-empty.xml"),
            )
        };
        let limited = || http::response("429 Too Many Requests", &["Retry-After: 0"], "");
        let query = arxiv::build_query("funding rate", &[], None);
        let hint = arxiv::and_hint("funding rate", &[], None);

        // Both text and --json modes retry once, warn, skip logging, and exit 1.
        for json in [false, true] {
            let (base, server) = http::serve(vec![limited(), empty(), empty()]);
            let http = Http::new().with_max_wait(std::time::Duration::from_secs(30));
            let endpoint = format!("{base}/api/query");
            let got = search(
                &Client::at(&http, &endpoint),
                &config,
                ("funding rate", &query, hint.as_deref()),
                Sort::Submitted,
                20,
                serde_json::json!({"arxiv_query": &query}),
                Output {
                    log: true,
                    json,
                    with_abstract: false,
                },
            );
            assert_eq!(server.join().unwrap().len(), 3);
            assert_eq!(got, Ok(false));
            assert_eq!(exit_code(got), ExitCode::from(1));
        }

        // Suspect false-zero runs are not written to the search log.
        assert!(!config.search_log.exists());

        // Stderr lines replace the AND-hint with the rate-limit warning.
        let lines = result_lines(&query, 0, 0, hint.as_deref(), true);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(
            lines[0],
            "papers: 0 results for all:funding AND all:rate (showing 0)"
        );
        assert!(
            lines[1].contains("arXiv rate-limited this run; 0 results may be false, re-run later"),
            "{}",
            lines[1]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn search_marks_registered_results_and_finds_the_earlier_run() {
        let (dir, config) = registered_project("search-registered");
        let http = Http::new();
        let logging = Output { log: true, ..QUIET };
        let run = || {
            let (base, server) = http::serve(vec![arxiv_feed()]);
            let endpoint = format!("{base}/api/query");
            let got = search(
                &Client::at(&http, &endpoint),
                &config,
                ("Synthetic  Market", "all:synthetic AND all:market", None),
                Sort::Submitted,
                3,
                serde_json::json!({"arxiv_query": "all:synthetic AND all:market"}),
                logging,
            );
            server.join().unwrap();
            got
        };
        let same = searchlog::Same {
            source: "arxiv",
            query: "synthetic market",
            arxiv_query: Some("all:synthetic AND all:market"),
            since: None,
        };
        assert_eq!(searchlog::earlier(&config.search_log, &same), Ok(None));
        assert_eq!(run(), Ok(true));
        let first = searchlog::earlier(&config.search_log, &same)
            .unwrap()
            .unwrap();
        assert_eq!((first.results, first.runs), (3, 1));
        assert_eq!(
            earlier_line(&first, "arxiv", ".research/papers/search.jsonl"),
            format!(
                "papers: searched before: last run {}, 3 results (1 run of this arxiv \
                 query in .research/papers/search.jsonl)",
                first.at
            )
        );
        assert_eq!(run(), Ok(true));
        let second = searchlog::earlier(&config.search_log, &same)
            .unwrap()
            .unwrap();
        assert_eq!(second.runs, 2);
        // The registered paper's result starts with its key; another has no mark.
        let index = seen::Index::load(&config).unwrap();
        let papers = atom::parse_feed(ARXIV_FEED).unwrap().papers;
        let text = |p: &Paper, json: bool| {
            let seen = searchlog::seen_keys(&index, &paper_found(p));
            paper_text(p, None, Some(&seen), false, json)
        };
        assert!(
            text(&papers[0], false).starts_with("seen: key 87\n2601.99901v4 · published "),
            "{}",
            text(&papers[0], false)
        );
        assert!(text(&papers[1], false).starts_with("2601.99902v1 · "));
        let json: serde_json::Value = serde_json::from_str(&text(&papers[0], true)).unwrap();
        assert_eq!(json["seen"], serde_json::json!(["87"]));
        let hit = sources::Hit {
            id: "openalex:W1".into(),
            title: "Rebalancing costs of a synthetic market maker".into(),
            authors: vec!["Ann Lee".into()],
            year: Some(2026),
            venue: None,
            doi: None,
            arxiv: None,
            url: None,
            abstract_text: None,
        };
        let seen = searchlog::seen_keys(&index, &hit.found());
        assert_eq!(
            hit_text(&hit, &seen, QUIET),
            "seen: key 87\nopenalex:W1 · 2026\nRebalancing costs of a synthetic market maker\nAnn Lee\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_javascript_check_pages_are_queued_for_the_browser() {
        use crate::http::response;
        let html = ["Content-Type: text/html"];
        let notice = "<html>JavaScript is required to view this page.</html>";
        let (base, server) = http::serve(vec![
            response("403 Forbidden", &html, notice),
            response("429 Too Many Requests", &html, notice),
            response(
                "202 Accepted",
                &html,
                "<html><script src=c.js></script></html>",
            ),
            response(
                "200 OK",
                &html,
                "<html>An ordinary page without links</html>",
            ),
        ]);
        // The challenged candidate is a page's link: the browser must still
        // check its title, so it keeps its kind.
        let candidates: Vec<Candidate> = ["blocked.pdf", "limited.pdf", "challenge", "plain"]
            .iter()
            .map(|p| match *p {
                "challenge" => Candidate::PageLink(format!("{base}/{p}")),
                _ => Candidate::Landing(format!("{base}/{p}")),
            })
            .collect();
        let dir = std::env::temp_dir().join(format!("papers-browser-test-{}", std::process::id()));
        let config = config::Config::load(None, &dir).unwrap();
        let absent = pdf::tests::fake_program("absent");
        let target = Target {
            config: &config,
            dir: dir.clone(),
            name: "x".into(),
            title: "X".into(),
            extraction: registry::Extraction::Plain,
            pdftotext: &absent,
            docling: &[],
        };
        let (mut tried, mut challenged, mut rejected) = (Vec::new(), Vec::new(), Vec::new());
        let saved = try_candidates(
            &Http::new(),
            candidates,
            &mut tried,
            &mut challenged,
            &mut rejected,
            None,
            &target,
        );
        server.join().unwrap();
        assert!(saved.unwrap().is_none());
        assert_eq!(tried.len(), 4);
        assert_eq!(
            challenged,
            [Candidate::PageLink(format!("{base}/challenge"))]
        );
        assert!(!dir.exists(), "nothing was saved");
    }

    /// A one-page PDF whose text is `text` (ASCII, no parentheses).
    fn tiny_pdf(text: &str) -> String {
        let stream = format!("BT /F1 24 Tf 72 700 Td ({text}) Tj ET");
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".to_owned(),
            format!("<< /Length {} >>\nstream\n{stream}\nendstream", stream.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        ];
        let mut out = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out += &format!("{} 0 obj\n{body}\nendobj\n", i + 1);
        }
        let xref = out.len();
        out += &format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for o in offsets {
            out += &format!("{o:010} 00000 n \n");
        }
        out + &format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
    }

    fn read_url(url: String, out: &Path) -> Result<bool, String> {
        read_url_with(url, out, false, None, &pdf::tests::fake_program("absent"))
    }

    fn read_url_with(
        url: String,
        out: &Path,
        force: bool,
        extraction: Option<registry::Extraction>,
        pdftotext: &str,
    ) -> Result<bool, String> {
        let config = config::Config::load(None, out).unwrap();
        read(
            &Http::new(),
            &config,
            &ReadOptions {
                reference: Some(url),
                file: None,
                origin: None,
                key: None,
                out: Some(out.to_path_buf()),
                record: false,
                force,
                extraction,
                browser: false,
            },
            pdftotext,
        )
    }

    /// The manifest sidecar `read` wrote for `url` in `dir`.
    fn manifest(dir: &Path, url: &str) -> registry::Text {
        let name = url_file_name(url).unwrap();
        let json = std::fs::read_to_string(dir.join(format!("{name}.json"))).unwrap();
        serde_json::from_str(&json).unwrap()
    }

    #[test]
    fn reads_a_pdf_url_without_a_paper_id() {
        use crate::http::response;
        let pdf = tiny_pdf("Synthetic Working Paper");
        let (base, server) = http::serve(vec![response(
            "200 OK",
            &["Content-Type: application/pdf"],
            &pdf,
        )]);
        let dir = std::env::temp_dir().join(format!("papers-read-pdf-url-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let url = format!("{base}/files/working-paper.pdf");
        assert_eq!(read_url(url.clone(), &dir), Ok(true));
        server.join().unwrap();
        let text = manifest(&dir, &url);
        assert_eq!(text.origin.as_deref(), Some(url.as_str()));
        let retrieved: jiff::Timestamp = text.retrieved.as_deref().unwrap().parse().unwrap();
        assert!(jiff::Timestamp::now().duration_since(retrieved).as_secs() < 600);
        let saved =
            std::fs::read_to_string(dir.join(text.path.rsplit('/').next().unwrap())).unwrap();
        assert!(saved.contains("Synthetic Working Paper"), "{saved}");
        assert_eq!(text.sha256, http::sha256_hex(saved.as_bytes()));
        let pdf_sha256 = http::sha256_hex(pdf.as_bytes());
        assert_eq!(text.pdf_sha256(), Some(pdf_sha256.as_str()));
        // The structure sidecar lies beside the text and names its sha256.
        let name = text.path.rsplit('/').next().unwrap();
        let sidecar = std::fs::read_to_string(dir.join(format!("{name}.structure.json"))).unwrap();
        let sidecar: serde_json::Value = serde_json::from_str(&sidecar).unwrap();
        assert_eq!(sidecar["schema"], structure::SCHEMA);
        assert_eq!(sidecar["text"]["sha256"], text.sha256.as_str());
        assert_eq!(sidecar["text"]["path"], text.path.as_str());
        // The mode `read` used, though no registry entry records the text.
        assert_eq!(sidecar["text"]["extraction"], "plain");
        assert_eq!(
            sidecar["warnings"].as_array().unwrap().len(),
            1,
            "{sidecar}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Journal systems such as Magtech send an open PDF as a plain download.
    /// The bytes decide then: a PDF is saved and extracted, anything else is
    /// skipped as before.
    #[test]
    fn reads_a_pdf_sent_as_octet_stream_and_skips_other_downloads() {
        use crate::http::response;
        let pdf = tiny_pdf("Synthetic Journal Article");
        let (base, server) = http::serve(vec![
            response("200 OK", &["Content-Type: application/octet-stream"], &pdf),
            response(
                "200 OK",
                &["Content-Type: application/octet-stream"],
                "PK not a PDF",
            ),
            // No Content-Type header at all.
            response("200 OK", &[], &pdf),
        ]);
        let dir = std::env::temp_dir().join(format!("papers-read-octet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let url = format!("{base}/downloadArticleFile.do?attachType=PDF&id=1");
        assert_eq!(read_url(url.clone(), &dir), Ok(true));
        let text = manifest(&dir, &url);
        assert_eq!(text.origin.as_deref(), Some(url.as_str()));
        let saved =
            std::fs::read_to_string(dir.join(text.path.rsplit('/').next().unwrap())).unwrap();
        assert!(saved.contains("Synthetic Journal Article"), "{saved}");
        let pdf_sha256 = http::sha256_hex(pdf.as_bytes());
        assert_eq!(text.pdf_sha256(), Some(pdf_sha256.as_str()));

        let other = format!("{base}/downloadArticleFile.do?attachType=PDF&id=2");
        let name = url_file_name(&other).unwrap();
        // Skipped, not saved as a PDF without text.
        assert_eq!(read_url(other, &dir), Ok(false));
        assert!(!dir.join(format!("{name}.pdf")).exists());
        assert!(!dir.join(format!("{name}.txt")).exists());

        let untyped = format!("{base}/downloadArticleFile.do?attachType=PDF&id=3");
        assert_eq!(read_url(untyped.clone(), &dir), Ok(true));
        server.join().unwrap();
        assert_eq!(
            manifest(&dir, &untyped).pdf_sha256(),
            Some(pdf_sha256.as_str())
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A text recorded in layout mode is kept, and a later run does not
    /// replace it with plain text unless `--extraction plain` asks for that.
    #[test]
    fn read_keeps_a_layout_text_unless_told_otherwise() {
        use crate::http::response;
        use registry::Extraction::{Layout, Plain};
        let pdf = tiny_pdf("Synthetic Layout Paper");
        let reply = || response("200 OK", &["Content-Type: application/pdf"], &pdf);
        // One download for --force with pdftotext, one for the switch to plain.
        let (base, server) = http::serve(vec![reply(), reply()]);
        let dir = std::env::temp_dir().join(format!("papers-read-layout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("{base}/files/layout.pdf");
        let name = url_file_name(&url).unwrap();
        let read_with = |force, extraction, program: &str| {
            read_url_with(
                url.clone(),
                &dir,
                force,
                extraction,
                &pdf::tests::fake_program(program),
            )
        };
        // A layout text, as `read --extraction layout` or attach would leave it.
        let layout = "Synthetic      Layout      Paper\n";
        std::fs::write(dir.join(format!("{name}.txt")), layout).unwrap();
        let mut recorded = registry::Text {
            path: format!("{name}.txt"),
            sha256: http::sha256_hex(layout.as_bytes()),
            origin: Some(url.clone()),
            retrieved: Some("2026-11-07T10:00:00Z".into()),
            extra: Default::default(),
        };
        recorded.set_extraction(Layout);
        let sidecar = dir.join(format!("{name}.json"));
        std::fs::write(&sidecar, serde_json::to_string(&recorded).unwrap()).unwrap();

        // Without --extraction the recorded text is kept, with no request,
        // and with no need for pdftotext.
        assert_eq!(read_with(false, None, "absent"), Ok(true));
        assert_eq!(manifest(&dir, &url), recorded);
        // An explicit layout request is satisfied by it too.
        assert_eq!(read_with(false, Some(Layout), "absent"), Ok(true));

        // --force extracts again in the recorded layout mode. Without
        // pdftotext it fails before any request, and the layout text stays.
        let err = read_with(true, None, "absent").unwrap_err();
        assert!(err.contains("pdftotext"), "{err}");
        assert_eq!(manifest(&dir, &url), recorded);
        let kept = std::fs::read_to_string(dir.join(&recorded.path)).unwrap();
        assert_eq!(kept, layout);
        // With pdftotext it downloads and writes a layout text.
        assert_eq!(read_with(true, None, "prints"), Ok(true));
        let text = manifest(&dir, &url);
        assert_eq!(text.extraction(), Ok(Some(Layout)));
        assert_ne!(text.retrieved, recorded.retrieved);
        let written = std::fs::read_to_string(dir.join(&text.path)).unwrap();
        // The fake echoes its arguments: "text of $3 with $1 $2 $4".
        assert!(
            written.starts_with("text of UTF-8 with -layout -enc "),
            "{written}"
        );
        // Without the PDF's sha256 the switch to plain downloads again.
        let mut unmarked = text.clone();
        unmarked.extra.remove("pdf_sha256");
        std::fs::write(&sidecar, serde_json::to_string(&unmarked).unwrap()).unwrap();

        // Asking for plain extracts plain text over it, without pdftotext.
        assert_eq!(read_with(false, Some(Plain), "absent"), Ok(true));
        let heads = server.join().unwrap();
        assert_eq!(heads.len(), 2, "{heads:?}");
        let text = manifest(&dir, &url);
        assert_eq!(text.extraction(), Ok(Some(Plain)));
        let saved = std::fs::read_to_string(dir.join(&text.path)).unwrap();
        assert!(saved.contains("Synthetic Layout Paper"), "{saved}");
        assert_eq!(text.sha256, http::sha256_hex(saved.as_bytes()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A text replaced by hand and attached to the entry, beside a stale
    /// sidecar: `read --key` keeps the attached text and rewrites the sidecar.
    #[test]
    fn read_by_key_keeps_an_attached_layout_text_over_a_stale_sidecar() {
        let root =
            std::env::temp_dir().join(format!("papers-read-key-layout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sources/text")).unwrap();
        std::fs::write(
            root.join("research.toml"),
            "[papers]\nregistry = \"refs.jsonl\"\n",
        )
        .unwrap();
        let layout = "Synthetic      Layout\n";
        std::fs::write(root.join("sources/text/k.txt"), layout).unwrap();
        let mut attached = registry::Text {
            path: "sources/text/k.txt".into(),
            sha256: http::sha256_hex(layout.as_bytes()),
            origin: Some("https://example.org/k.pdf".into()),
            retrieved: Some("2026-11-07T10:00:00Z".into()),
            extra: Default::default(),
        };
        let stale = registry::Text {
            sha256: "0".repeat(64),
            origin: Some("https://example.org/old.pdf".into()),
            ..attached.clone()
        };
        attached.set_extraction(registry::Extraction::Layout);
        let mut entry = registry::Reference::new("k".into());
        // Never fetched: the recorded text is reused.
        entry.ids.url = Some("https://example.invalid/k.pdf".into());
        entry.texts.push(attached.clone());
        std::fs::write(
            root.join("refs.jsonl"),
            format!("{}\n", serde_json::to_string(&entry).unwrap()),
        )
        .unwrap();
        let sidecar = root.join("sources/text/k.json");
        std::fs::write(&sidecar, serde_json::to_string(&stale).unwrap()).unwrap();

        let config = config::Config::load(None, &root).unwrap();
        let options = ReadOptions {
            reference: None,
            file: None,
            origin: None,
            key: Some("k".into()),
            out: None,
            record: false,
            force: false,
            extraction: None,
            browser: false,
        };
        assert_eq!(
            read(
                &Http::new(),
                &config,
                &options,
                &pdf::tests::fake_program("absent")
            ),
            Ok(true)
        );
        let json = std::fs::read_to_string(&sidecar).unwrap();
        let text: registry::Text = serde_json::from_str(&json).unwrap();
        assert_eq!(text, attached);
        assert_eq!(
            std::fs::read_to_string(root.join("sources/text/k.txt")).unwrap(),
            layout
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A project that keeps its texts in `docs/research/sources/text`, as
    /// masters does: `read --key` without `--out` uses that directory, and
    /// names the files of an entry whose text has a slug name after the slug.
    #[test]
    fn read_by_key_uses_the_registry_text_directory_and_the_slug_name() {
        let root =
            std::env::temp_dir().join(format!("papers-read-text-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("docs/research/sources/text");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            root.join("research.toml"),
            "[papers]\nregistry = \"refs.jsonl\"\n",
        )
        .unwrap();
        let body = "Synthetic coral text\n";
        std::fs::write(dir.join("coral.txt"), body).unwrap();
        let text = |path: &str, sha256: String| registry::Text {
            path: path.into(),
            sha256,
            origin: Some("https://example.org/coral.pdf".into()),
            retrieved: None,
            extra: Default::default(),
        };
        let coral = text(
            "docs/research/sources/text/coral.txt",
            http::sha256_hex(body.as_bytes()),
        );
        let mut entry = registry::Reference::new("36".into());
        // Never fetched: the recorded text is reused.
        entry.ids.url = Some("https://example.invalid/coral.pdf".into());
        entry.texts.push(coral.clone());
        let mut other = registry::Reference::new("2".into());
        other
            .texts
            .push(text("docs/research/sources/text/2.txt", "0".repeat(64)));
        let mut bare = registry::Reference::new("3".into());
        bare.ids.url = Some("https://example.invalid/3.pdf".into());
        let records = vec![entry.clone(), other, bare.clone()];
        std::fs::write(
            root.join("refs.jsonl"),
            records
                .iter()
                .map(|r| format!("{}\n", serde_json::to_string(r).unwrap()))
                .collect::<String>(),
        )
        .unwrap();
        let config = config::Config::load(None, &root).unwrap();

        // An entry without texts takes the directory of most registry texts.
        assert_eq!(default_text_dir(&config, &records, Some(&bare)), dir);
        assert_eq!(
            default_text_dir(&config, &[], None),
            root.join("sources/text")
        );
        // A Docling read writes new files beside the slug's text; a plain
        // read would overwrite `coral.txt`, which was attached by hand.
        assert_eq!(entry_file_name(&config, &entry, &dir, true), "coral");
        assert_eq!(entry_file_name(&config, &entry, &dir, false), "36");
        assert_eq!(entry_file_name(&config, &bare, &dir, true), "3");
        // Files already named after the key keep the key.
        for name in ["36.json", "36.pdf", "36.docling.md"] {
            std::fs::write(dir.join(name), "{}").unwrap();
            assert_eq!(entry_file_name(&config, &entry, &dir, true), "36");
            std::fs::remove_file(dir.join(name)).unwrap();
        }
        // A text `read` made has its manifest, and is read again in place.
        std::fs::write(
            dir.join("coral.json"),
            serde_json::to_string(&coral).unwrap(),
        )
        .unwrap();
        assert_eq!(entry_file_name(&config, &entry, &dir, false), "coral");

        let options = ReadOptions {
            reference: None,
            file: None,
            origin: None,
            key: Some("36".into()),
            out: None,
            record: false,
            force: false,
            extraction: None,
            browser: false,
        };
        assert_eq!(
            read(
                &Http::new(),
                &config,
                &options,
                &pdf::tests::fake_program("absent")
            ),
            Ok(true)
        );
        let json = std::fs::read_to_string(dir.join("coral.json")).unwrap();
        let written: registry::Text = serde_json::from_str(&json).unwrap();
        assert_eq!(written, coral);
        assert!(!root.join("sources").exists());
        assert!(!dir.join("36.json").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A project with a registry entry `k` whose URL is `url`, and its text
    /// `sources/text/k.txt` with a manifest that records no mode, as `read`
    /// left it before modes were recorded.
    fn unmarked_project(name: &str, url: &str) -> (PathBuf, registry::Text) {
        let root = std::env::temp_dir().join(format!("papers-read-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sources/text")).unwrap();
        std::fs::write(
            root.join("research.toml"),
            "[papers]\nregistry = \"refs.jsonl\"\n",
        )
        .unwrap();
        let body = "synthetic plain text\n";
        std::fs::write(root.join("sources/text/k.txt"), body).unwrap();
        let text = registry::Text {
            path: "sources/text/k.txt".into(),
            sha256: http::sha256_hex(body.as_bytes()),
            origin: Some(url.to_owned()),
            retrieved: Some("2026-11-07T10:00:00Z".into()),
            extra: Default::default(),
        };
        std::fs::write(
            root.join("sources/text/k.json"),
            serde_json::to_string(&text).unwrap(),
        )
        .unwrap();
        // Another text of the entry, at another path, in layout mode.
        let mut tables = registry::Text {
            path: "sources/text/k-tables.txt".into(),
            sha256: "0".repeat(64),
            ..text.clone()
        };
        tables.set_extraction(registry::Extraction::Layout);
        let mut entry = registry::Reference::new("k".into());
        entry.ids.url = Some(url.to_owned());
        entry.texts.push(tables);
        std::fs::write(
            root.join("refs.jsonl"),
            format!("{}\n", serde_json::to_string(&entry).unwrap()),
        )
        .unwrap();
        (root, text)
    }

    fn read_key(
        root: &Path,
        force: bool,
        extraction: Option<registry::Extraction>,
    ) -> Result<bool, String> {
        read_key_with(root, force, extraction, &pdf::tests::fake_program("absent"))
    }

    fn read_key_with(
        root: &Path,
        force: bool,
        extraction: Option<registry::Extraction>,
        pdftotext: &str,
    ) -> Result<bool, String> {
        let config = config::Config::load(None, root).unwrap();
        let options = ReadOptions {
            reference: None,
            file: None,
            origin: None,
            key: Some("k".into()),
            out: None,
            record: false,
            force,
            extraction,
            browser: false,
        };
        read(&Http::new(), &config, &options, pdftotext)
    }

    fn sidecar_of(root: &Path) -> registry::Text {
        let json = std::fs::read_to_string(root.join("sources/text/k.json")).unwrap();
        serde_json::from_str(&json).unwrap()
    }

    /// A text without a recorded mode counts as plain: an explicit plain
    /// request keeps it and records the mode, and --force extracts plain text,
    /// whatever mode the entry's other texts have.
    #[test]
    fn read_takes_the_mode_only_from_the_text_it_replaces() {
        use crate::http::response;
        let pdf = tiny_pdf("Synthetic Unmarked Paper");
        let (base, server) = http::serve(vec![response(
            "200 OK",
            &["Content-Type: application/pdf"],
            &pdf,
        )]);
        let url = format!("{base}/k.pdf");
        let (root, _) = unmarked_project("unmarked", &url);

        // The entry's layout text at another path does not set the mode.
        assert_eq!(read_key(&root, true, None), Ok(true));
        server.join().unwrap();
        let mut forced = sidecar_of(&root);
        assert_eq!(forced.extraction(), Ok(Some(registry::Extraction::Plain)));
        let saved = std::fs::read_to_string(root.join("sources/text/k.txt")).unwrap();
        assert!(saved.contains("Synthetic Unmarked Paper"), "{saved}");

        // An explicit plain request keeps an unmarked text and records its mode.
        forced.extra.remove("extraction");
        std::fs::write(
            root.join("sources/text/k.json"),
            serde_json::to_string(&forced).unwrap(),
        )
        .unwrap();
        assert_eq!(
            read_key(&root, false, Some(registry::Extraction::Plain)),
            Ok(true)
        );
        let kept = sidecar_of(&root);
        assert_eq!(kept.sha256, forced.sha256, "not downloaded");
        assert_eq!(kept.extraction(), Ok(Some(registry::Extraction::Plain)));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A project with a registry entry `k` titled `title`, whose URL is `url`,
    /// and with `texts`.
    fn titled_project(name: &str, title: &str, url: &str, texts: &[registry::Text]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("papers-read-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sources/text")).unwrap();
        std::fs::write(
            root.join("research.toml"),
            "[papers]\nregistry = \"refs.jsonl\"\n",
        )
        .unwrap();
        let mut entry = registry::Reference::new("k".into());
        entry.title = Some(title.to_owned());
        entry.ids.url = Some(url.to_owned());
        entry.texts = texts.to_vec();
        std::fs::write(
            root.join("refs.jsonl"),
            format!("{}\n", serde_json::to_string(&entry).unwrap()),
        )
        .unwrap();
        root
    }

    /// `read --key k --record`, of `reference` when given.
    fn record_key(root: &Path, reference: Option<String>, force: bool) -> Result<bool, String> {
        let config = config::Config::load(None, root).unwrap();
        let options = ReadOptions {
            reference,
            file: None,
            origin: None,
            key: Some("k".into()),
            out: None,
            record: true,
            force,
            extraction: None,
            browser: false,
        };
        read(
            &Http::new(),
            &config,
            &options,
            &pdf::tests::fake_program("absent"),
        )
    }

    /// The texts the registry at `root` records for entry `k`.
    fn texts_of_k(root: &Path) -> Vec<registry::Text> {
        let records = registry::load(&root.join("refs.jsonl")).unwrap().unwrap();
        records.into_iter().find(|r| r.key == "k").unwrap().texts
    }

    /// The title check of a linked PDF: pdftotext's first page counts when
    /// pdf-extract's lacks the title, and its staged copy is removed. An
    /// unknown title takes any PDF.
    #[test]
    fn linked_pdf_title_check_falls_back_to_pdftotext() {
        let dir = std::env::temp_dir().join(format!("papers-title-check-{}", std::process::id()));
        let config = config::Config::load(None, &dir).unwrap();
        let (titled, prints, absent) = (
            pdf::tests::fake_program("titled"),
            pdf::tests::fake_program("prints"),
            pdf::tests::fake_program("absent"),
        );
        let target = |title: &str, pdftotext| Target {
            config: &config,
            dir: dir.clone(),
            name: "check".into(),
            title: title.into(),
            extraction: registry::Extraction::Plain,
            pdftotext,
            docling: &[],
        };
        let staged_prefix = format!("papers-{}-check.pdf.", std::process::id());
        let has_staged = || {
            std::fs::read_dir(std::env::temp_dir())
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    name.starts_with(&staged_prefix) && name.ends_with(".tmp")
                })
        };
        let other = tiny_pdf("Something Else Entirely");
        let title = "On Readable Titles: A Study";
        assert_eq!(
            first_page_holds_title(&target(title, &titled), other.as_bytes()),
            Ok(())
        );
        assert!(!has_staged());
        let err = first_page_holds_title(&target(title, &prints), other.as_bytes()).unwrap_err();
        assert!(err.contains("and so does"), "{err}");
        assert!(!has_staged());
        assert_eq!(
            first_page_holds_title(&target(title, &prints), tiny_pdf(title).as_bytes()),
            Ok(())
        );
        // Neither extractor reads this body, yet no title takes it.
        assert_eq!(
            first_page_holds_title(&target("", &absent), b"%PDF-"),
            Ok(())
        );
        assert!(!dir.exists(), "nothing written to the text directory");
    }

    /// A landing page's PDF link that is not its `citation_pdf_url`, such as
    /// a site-wide help sheet, is skipped when its first page lacks the
    /// entry's title; the page's next link, the paper, is registered.
    #[test]
    fn read_key_skips_a_linked_pdf_without_the_title() {
        use crate::http::response;
        let title = "Year Confusion in Synthetic Retrieval";
        let page = r#"<html><head><meta name="citation_doi" content=""></head><body>
            <a href="/resources/help.pdf">Export format help</a>
            <a href="/files/paper.pdf">Full text</a></body></html>"#;
        let (base, server) = http::serve(vec![
            response("200 OK", &["Content-Type: text/html"], page),
            response(
                "200 OK",
                &["Content-Type: application/pdf"],
                &tiny_pdf("Export Format Help"),
            ),
            response(
                "200 OK",
                &["Content-Type: application/pdf"],
                &tiny_pdf(title),
            ),
        ]);
        let root = titled_project("linked", title, &format!("{base}/article"), &[]);
        assert_eq!(record_key(&root, None, false), Ok(true));
        let heads = server.join().unwrap();
        assert!(
            heads[1].starts_with("GET /resources/help.pdf "),
            "{}",
            heads[1]
        );
        let texts = texts_of_k(&root);
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0].origin, Some(format!("{base}/files/paper.pdf")));
        let saved = std::fs::read_to_string(root.join("sources/text/k.txt")).unwrap();
        assert!(saved.contains(title), "{saved}");
        assert!(
            !std::fs::read_dir(root.join("sources/text"))
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().ends_with(".tmp")),
            "no staged temporary files left in sources/text"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// When the only PDF a landing page links to lacks the title on its first
    /// page, nothing is saved or registered, and the error names its URL.
    #[test]
    fn read_key_fails_naming_a_linked_pdf_without_the_title() {
        use crate::http::response;
        let page = r#"<html><body><a href="/resources/help.pdf">Help</a></body></html>"#;
        let (base, server) = http::serve(vec![
            response("200 OK", &["Content-Type: text/html"], page),
            response(
                "200 OK",
                &["Content-Type: application/pdf"],
                &tiny_pdf("Export Format Help"),
            ),
        ]);
        let root = titled_project(
            "unlinked",
            "Synthetic Paper",
            &format!("{base}/article"),
            &[],
        );
        let err = record_key(&root, None, false).unwrap_err();
        server.join().unwrap();
        assert!(err.contains("no PDF of"), "{err}");
        assert!(err.contains(&format!("{base}/resources/help.pdf")), "{err}");
        assert!(err.contains("lacks the title"), "{err}");
        assert!(
            err.contains("papers registry attach --key <KEY> --text <PATH> --origin <URL>"),
            "{err}"
        );
        assert!(
            err.contains("papers read --file <PATH> --key <KEY> --origin <URL> --record"),
            "{err}"
        );
        assert!(texts_of_k(&root).is_empty());
        let left: Vec<_> = std::fs::read_dir(root.join("sources/text"))
            .unwrap()
            .collect();
        assert!(left.is_empty(), "{left:?}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// `read <URL> --key k --record` downloads the URL, not the entry's own,
    /// even without --force, and replaces the entry's text in one command.
    #[test]
    fn read_url_with_key_replaces_the_entrys_text() {
        use crate::http::response;
        let title = "Synthetic Replaced Paper";
        let (base, server) = http::serve(vec![response(
            "200 OK",
            &["Content-Type: application/pdf"],
            &tiny_pdf(title),
        )]);
        let wrong = "Export format help\n";
        let old = registry::Text {
            path: "sources/text/k.txt".into(),
            sha256: http::sha256_hex(wrong.as_bytes()),
            origin: Some("https://example.invalid/help.pdf".into()),
            retrieved: Some("2026-11-07T10:00:00Z".into()),
            extra: Default::default(),
        };
        let root = titled_project(
            "replace",
            title,
            "https://example.invalid/article",
            std::slice::from_ref(&old),
        );
        std::fs::write(root.join("sources/text/k.txt"), wrong).unwrap();
        let url = format!("{base}/files/paper.pdf");
        // Without --force: the given URL is downloaded all the same.
        assert_eq!(record_key(&root, Some(url.clone()), false), Ok(true));
        server.join().unwrap();
        let texts = texts_of_k(&root);
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert_eq!(texts[0].path, old.path);
        assert_eq!(texts[0].origin.as_deref(), Some(url.as_str()));
        let saved = std::fs::read_to_string(root.join("sources/text/k.txt")).unwrap();
        assert!(saved.contains(title), "{saved}");
        assert_eq!(texts[0].sha256, http::sha256_hex(saved.as_bytes()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A mode this version does not know is kept, and never guessed.
    #[test]
    fn read_does_not_guess_an_unknown_recorded_mode() {
        let url = "https://example.invalid/k.pdf";
        let (root, mut text) = unmarked_project("unknown-mode", url);
        text.extra.insert("extraction".into(), "ocr".into());
        let sidecar = root.join("sources/text/k.json");
        std::fs::write(&sidecar, serde_json::to_string(&text).unwrap()).unwrap();
        let before = std::fs::read_to_string(&sidecar).unwrap();

        // Kept as it is without --force, with no request.
        assert_eq!(read_key(&root, false, None), Ok(true));
        assert_eq!(sidecar_of(&root), text);
        // Refused with --force and no mode, before any request.
        let err = read_key(&root, true, None).unwrap_err();
        assert!(err.contains("mode \"ocr\""), "{err}");
        assert!(err.contains("--extraction"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&sidecar).unwrap().trim(),
            before.trim()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A mode change extracts the text again from the saved PDF when it has
    /// the recorded sha256. The entry's URL does not resolve, so a download
    /// would find no PDF.
    #[test]
    fn read_switches_mode_from_the_saved_pdf() {
        use registry::Extraction::{Layout, Plain};
        let (root, mut text) = unmarked_project("local-pdf", "https://example.invalid/k.pdf");
        let pdf = tiny_pdf("Synthetic Local Paper");
        std::fs::write(root.join("sources/text/k.pdf"), &pdf).unwrap();
        text.set_pdf_sha256(http::sha256_hex(pdf.as_bytes()));
        std::fs::write(
            root.join("sources/text/k.json"),
            serde_json::to_string(&text).unwrap(),
        )
        .unwrap();
        let prints = pdf::tests::fake_program("prints");

        assert_eq!(read_key_with(&root, false, Some(Layout), &prints), Ok(true));
        let layout = sidecar_of(&root);
        let written = std::fs::read_to_string(root.join("sources/text/k.txt")).unwrap();
        // The fake echoes its arguments: "text of $3 with $1 $2 $4".
        assert!(
            written.starts_with("text of UTF-8 with -layout -enc "),
            "{written}"
        );
        assert_eq!(layout.sha256, http::sha256_hex(written.as_bytes()));
        assert_eq!(layout.extraction(), Ok(Some(Layout)));
        assert_eq!(layout.pdf_sha256(), text.pdf_sha256());
        // The PDF's origin and download time are kept.
        assert_eq!(
            (&layout.origin, &layout.retrieved),
            (&text.origin, &text.retrieved)
        );

        // And back to plain, from the same PDF.
        assert_eq!(read_key_with(&root, false, Some(Plain), &prints), Ok(true));
        let plain = sidecar_of(&root);
        let written = std::fs::read_to_string(root.join("sources/text/k.txt")).unwrap();
        assert!(written.contains("Synthetic Local Paper"), "{written}");
        assert_eq!(plain.extraction(), Ok(Some(Plain)));
        assert_eq!(plain.pdf_sha256(), text.pdf_sha256());
        assert_eq!(plain.retrieved, text.retrieved);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Without a recorded PDF sha256, or when the saved PDF does not have it,
    /// a mode change downloads the PDF again.
    #[test]
    fn read_downloads_for_a_mode_change_without_a_matching_pdf_sha256() {
        use crate::http::response;
        use registry::Extraction::{Layout, Plain};
        let pdf = tiny_pdf("Synthetic Served Paper");
        let reply = || response("200 OK", &["Content-Type: application/pdf"], &pdf);
        let (base, server) = http::serve(vec![reply(), reply()]);
        let (root, mut text) = unmarked_project("pdf-mismatch", &format!("{base}/k.pdf"));
        let pdf_path = root.join("sources/text/k.pdf");
        let sidecar = root.join("sources/text/k.json");
        let prints = pdf::tests::fake_program("prints");

        // A recorded sha256 that the saved PDF does not have.
        std::fs::write(&pdf_path, tiny_pdf("Another Paper")).unwrap();
        text.set_pdf_sha256(http::sha256_hex(pdf.as_bytes()));
        std::fs::write(&sidecar, serde_json::to_string(&text).unwrap()).unwrap();
        assert_eq!(read_key_with(&root, false, Some(Layout), &prints), Ok(true));
        let downloaded = sidecar_of(&root);
        assert_eq!(downloaded.extraction(), Ok(Some(Layout)));
        assert_ne!(downloaded.retrieved, text.retrieved, "downloaded again");
        assert_eq!(std::fs::read(&pdf_path).unwrap(), pdf.as_bytes());

        // No recorded sha256, beside the PDF as the download left it.
        let mut unmarked = downloaded.clone();
        unmarked.extra.remove("pdf_sha256");
        unmarked.retrieved = text.retrieved.clone();
        std::fs::write(&sidecar, serde_json::to_string(&unmarked).unwrap()).unwrap();
        assert_eq!(read_key_with(&root, false, Some(Plain), &prints), Ok(true));
        let heads = server.join().unwrap();
        assert_eq!(heads.len(), 2, "{heads:?}");
        let plain = sidecar_of(&root);
        assert_eq!(plain.extraction(), Ok(Some(Plain)));
        assert_ne!(plain.retrieved, text.retrieved, "downloaded again");
        let pdf_sha256 = http::sha256_hex(pdf.as_bytes());
        assert_eq!(plain.pdf_sha256(), Some(pdf_sha256.as_str()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Without pdftotext, layout mode fails before any request, whether it is
    /// asked for or recorded, and before extracting from a saved PDF. Plain
    /// mode does not need pdftotext.
    #[test]
    fn read_in_layout_mode_needs_pdftotext_before_any_request() {
        use crate::http::response;
        use registry::Extraction::{Layout, Plain};
        let absent = pdf::tests::fake_program("absent");
        let pdf = tiny_pdf("Synthetic Precheck Paper");
        let reply = || response("200 OK", &["Content-Type: application/pdf"], &pdf);
        let (base, server) = http::serve_within(vec![reply()], std::time::Duration::from_secs(1));
        let (root, mut text) = unmarked_project("no-pdftotext", &format!("{base}/k.pdf"));
        let sidecar = root.join("sources/text/k.json");
        let refused = |err: String| {
            assert!(err.contains("pdftotext"), "{err}");
            assert!(err.contains("Poppler"), "{err}");
            assert!(err.contains("absent is not on PATH"), "{err}");
        };

        // Asked for: a download is needed, as the text is plain.
        refused(read_key_with(&root, false, Some(Layout), &absent).unwrap_err());
        // Recorded: --force downloads again in the recorded mode.
        text.set_extraction(Layout);
        std::fs::write(&sidecar, serde_json::to_string(&text).unwrap()).unwrap();
        refused(read_key_with(&root, true, None, &absent).unwrap_err());
        let panic = server.join().unwrap_err();
        let message = panic.downcast_ref::<String>().unwrap();
        assert!(message.contains("got 0 of 1 requests"), "{message}");

        // From the saved PDF, which has the recorded sha256.
        std::fs::write(root.join("sources/text/k.pdf"), &pdf).unwrap();
        text.set_extraction(Plain);
        text.set_pdf_sha256(http::sha256_hex(pdf.as_bytes()));
        std::fs::write(&sidecar, serde_json::to_string(&text).unwrap()).unwrap();
        refused(read_key_with(&root, false, Some(Layout), &absent).unwrap_err());
        assert_eq!(sidecar_of(&root), text);

        // Plain mode runs without it, from the same PDF.
        text.set_extraction(Layout);
        std::fs::write(&sidecar, serde_json::to_string(&text).unwrap()).unwrap();
        assert_eq!(read_key_with(&root, false, Some(Plain), &absent), Ok(true));
        let plain = sidecar_of(&root);
        assert_eq!(plain.extraction(), Ok(Some(Plain)));
        let written = std::fs::read_to_string(root.join("sources/text/k.txt")).unwrap();
        assert!(written.contains("Synthetic Precheck Paper"), "{written}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Writes `text` as `sources/text/<name>.txt` in `root`, with its manifest
    /// as `read` left it before it recorded `pdf_sha256`, and returns that.
    fn old_text(
        root: &Path,
        name: &str,
        text: &str,
        mode: Option<registry::Extraction>,
    ) -> registry::Text {
        let dir = root.join("sources/text");
        std::fs::write(dir.join(format!("{name}.txt")), text).unwrap();
        let mut manifest = registry::Text {
            path: format!("sources/text/{name}.txt"),
            sha256: http::sha256_hex(text.as_bytes()),
            origin: Some(format!("https://example.invalid/{name}.pdf")),
            retrieved: Some("2026-11-07T10:00:00Z".into()),
            extra: Default::default(),
        };
        if let Some(mode) = mode {
            manifest.set_extraction(mode);
        }
        std::fs::write(
            dir.join(format!("{name}.json")),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
        manifest
    }

    /// `record-pdfs` records the sha256 of a PDF that reproduces its text, in
    /// the manifest and the registry, and leaves the other texts alone. Then a
    /// mode change extracts from the saved PDF. Neither makes a request: the
    /// entry's URL is a server that fails when it gets none.
    #[test]
    fn record_pdfs_records_only_a_pdf_that_reproduces_its_text() {
        use crate::http::response;
        let absent = pdf::tests::fake_program("absent");
        let pdf = tiny_pdf("Synthetic Recorded Paper");
        let reply = response("200 OK", &["Content-Type: application/pdf"], &pdf);
        let (base, server) = http::serve_within(vec![reply], std::time::Duration::from_secs(1));
        let (root, _) = unmarked_project("record-pdfs", &format!("{base}/k.pdf"));
        let dir = root.join("sources/text");
        let config = config::Config::load(None, &root).unwrap();
        let registry_path = root.join("refs.jsonl");

        // `k`: the text pdf-extract gives for its PDF, recorded in the entry.
        std::fs::write(dir.join("k.pdf"), &pdf).unwrap();
        let plain = pdf::extract_text(pdf.as_bytes()).unwrap();
        let text = old_text(&root, "k", &plain, None);
        registry::update(&registry_path, |records| {
            records[0].texts.push(text.clone());
            Ok(())
        })
        .unwrap();
        // `other`: a PDF of another paper beside the text, and no entry.
        std::fs::write(dir.join("other.pdf"), tiny_pdf("Another Paper")).unwrap();
        old_text(&root, "other", "text of some paper\n", None);
        // A text without a PDF, and a JSON file that is no manifest.
        old_text(&root, "bare", "text without a PDF\n", None);
        std::fs::write(dir.join("notes.json"), "{\"a\":1}").unwrap();
        let files = || {
            ["k.json", "other.json", "bare.json", "notes.json"]
                .map(|name| std::fs::read_to_string(dir.join(name)).unwrap())
        };
        let (before, registry_before) = (files(), std::fs::read(&registry_path).unwrap());
        let expected = PdfRecords {
            recorded: vec!["k".into()],
            not_reproduced: vec!["other".into()],
            already: 0,
            no_pdf: 1,
        };

        // A dry run finds the same and writes nothing.
        assert_eq!(record_pdfs(&config, &dir, true, &absent), Ok(expected));
        assert_eq!(files(), before);
        assert_eq!(std::fs::read(&registry_path).unwrap(), registry_before);

        let found = record_pdfs(&config, &dir, false, &absent).unwrap();
        assert_eq!(found.recorded, ["k"]);
        assert_eq!(found.not_reproduced, ["other"]);
        let pdf_sha256 = http::sha256_hex(pdf.as_bytes());
        // pdf-extract reproduced it: the text without a mode gets plain.
        let mut recorded = text.clone();
        recorded.set_extraction(registry::Extraction::Plain);
        recorded.set_pdf_sha256(pdf_sha256.clone());
        assert_eq!(sidecar_of(&root), recorded);
        let entry = registry::load(&registry_path).unwrap().unwrap().remove(0);
        assert_eq!(entry.texts.len(), 2);
        // The entry's other text, at another path, is not touched.
        assert_eq!(entry.texts[0].pdf_sha256(), None);
        assert_eq!(entry.texts[1], recorded);
        assert_eq!(files()[1..], before[1..]);

        // A second run has nothing left to record.
        let again = PdfRecords {
            recorded: vec![],
            not_reproduced: vec!["other".into()],
            already: 1,
            no_pdf: 1,
        };
        assert_eq!(record_pdfs(&config, &dir, false, &absent), Ok(again));

        // The mode change now extracts from the saved PDF.
        let prints = pdf::tests::fake_program("prints");
        let layout = Some(registry::Extraction::Layout);
        assert_eq!(read_key_with(&root, false, layout, &prints), Ok(true));
        let written = std::fs::read_to_string(dir.join("k.txt")).unwrap();
        assert!(
            written.starts_with("text of UTF-8 with -layout -enc "),
            "{written}"
        );
        let switched = sidecar_of(&root);
        assert_eq!(switched.extraction(), Ok(layout));
        assert_eq!(switched.pdf_sha256(), Some(pdf_sha256.as_str()));
        assert_eq!(switched.retrieved, text.retrieved, "not downloaded");

        let panic = server.join().unwrap_err();
        let message = panic.downcast_ref::<String>().unwrap();
        assert!(message.contains("got 0 of 1 requests"), "{message}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A plain text that pdf-extract does not reproduce is tried with
    /// pdftotext, and a layout text with `pdftotext -layout` only. A text with
    /// no recorded mode is tried in plain mode, then in layout mode, and gets
    /// the mode that reproduced it. Without pdftotext, or in a mode this
    /// version does not know, nothing is recorded. Without a registry, only
    /// the manifests are written.
    #[test]
    fn record_pdfs_tries_pdftotext_in_the_recorded_mode() {
        use registry::Extraction::{Layout, Plain};
        let root =
            std::env::temp_dir().join(format!("papers-record-pdfs-modes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sources/text")).unwrap();
        std::fs::write(root.join("research.toml"), "").unwrap();
        let config = config::Config::load(None, &root).unwrap();
        let dir = config.root.join("sources/text");
        let pdf = tiny_pdf("Synthetic Fallback Paper");
        // What the fake pdftotext prints for a PDF: "text of $3 with $1 $2 $4".
        let fake = |name: &str, layout: bool| {
            let path = dir.join(format!("{name}.pdf"));
            std::fs::write(&path, &pdf).unwrap();
            match layout {
                true => format!("text of UTF-8 with -layout -enc {}\n", path.display()),
                false => format!("text of {} with -enc UTF-8 -\n", path.display()),
            }
        };
        let texts = [
            old_text(&root, "a", &fake("a", false), None),
            old_text(&root, "b", &fake("b", true), Some(Layout)),
            // A plain text recorded as layout, and a layout text with no mode.
            old_text(&root, "c", &fake("c", false), Some(Layout)),
            old_text(&root, "d", &fake("d", true), None),
            // A layout text recorded as plain: not tried in layout mode.
            old_text(&root, "f", &fake("f", true), Some(Plain)),
        ];
        let mut unknown = old_text(&root, "e", &fake("e", false), None);
        unknown.extra.insert("extraction".into(), "ocr".into());
        std::fs::write(dir.join("e.json"), serde_json::to_string(&unknown).unwrap()).unwrap();
        let manifest = |name: &str| -> registry::Text {
            let json = std::fs::read_to_string(dir.join(format!("{name}.json"))).unwrap();
            serde_json::from_str(&json).unwrap()
        };

        let absent = pdf::tests::fake_program("absent");
        let found = record_pdfs(&config, &dir, false, &absent).unwrap();
        assert_eq!(found.recorded, [""; 0]);
        assert_eq!(found.not_reproduced, ["a", "b", "c", "d", "e", "f"]);
        assert_eq!(manifest("a"), texts[0]);
        assert_eq!(manifest("d"), texts[3]);

        let prints = pdf::tests::fake_program("prints");
        let found = record_pdfs(&config, &dir, false, &prints).unwrap();
        assert_eq!(found.recorded, ["a", "b", "d"]);
        assert_eq!(found.not_reproduced, ["c", "e", "f"]);
        let pdf_sha256 = http::sha256_hex(pdf.as_bytes());
        for (name, i, mode) in [("a", 0, Plain), ("b", 1, Layout), ("d", 3, Layout)] {
            let mut recorded = texts[i].clone();
            recorded.set_extraction(mode);
            recorded.set_pdf_sha256(pdf_sha256.clone());
            assert_eq!(manifest(name), recorded);
        }
        assert_eq!(manifest("c"), texts[2]);
        assert_eq!(manifest("e"), unknown);
        assert_eq!(manifest("f"), texts[4]);
        assert!(!config.registry.exists(), "no registry was created");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A text with a saved PDF and no manifest, such as one attached by hand,
    /// gets a manifest built from the registry text that lists its path with
    /// its sha256, when its PDF reproduces it. A text the registry does not
    /// list, or lists with another sha256, is skipped and gets no manifest.
    #[test]
    fn record_pdfs_writes_a_manifest_for_a_text_without_one() {
        use registry::Extraction::{Layout, Plain};
        let root = std::env::temp_dir().join(format!(
            "papers-record-pdfs-no-manifest-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sources/text")).unwrap();
        std::fs::write(
            root.join("research.toml"),
            "[papers]\nregistry = \"refs.jsonl\"\n",
        )
        .unwrap();
        let config = config::Config::load(None, &root).unwrap();
        let dir = config.root.join("sources/text");
        let pdf = tiny_pdf("Synthetic Attached Paper");
        // A text and its PDF, with no manifest; the registry text for it.
        let attached = |name: &str, layout: bool, mode: Option<registry::Extraction>| {
            let path = dir.join(format!("{name}.pdf"));
            std::fs::write(&path, &pdf).unwrap();
            let body = match layout {
                true => format!("text of UTF-8 with -layout -enc {}\n", path.display()),
                false => format!("text of {} with -enc UTF-8 -\n", path.display()),
            };
            std::fs::write(dir.join(format!("{name}.txt")), &body).unwrap();
            let mut text = registry::Text {
                path: format!("sources/text/{name}.txt"),
                sha256: http::sha256_hex(body.as_bytes()),
                origin: Some(format!("https://example.invalid/{name}.pdf")),
                retrieved: None,
                extra: Default::default(),
            };
            if let Some(mode) = mode {
                text.set_extraction(mode);
            }
            text
        };
        // `m`: layout text, no recorded mode. `p`: plain text, recorded plain.
        let m = attached("m", true, None);
        let p = attached("p", false, Some(Plain));
        // `s`: the registry lists another sha256. `u`: no registry entry.
        let s = registry::Text {
            sha256: "0".repeat(64),
            ..attached("s", false, None)
        };
        attached("u", false, None);
        // `n`: no PDF beside it.
        std::fs::write(dir.join("n.txt"), "text without a PDF\n").unwrap();
        registry::update(&config.registry, |records| {
            for (key, text) in [("12", &m), ("34", &p), ("56", &s)] {
                let mut entry = registry::Reference::new(key.into());
                entry.texts.push(text.clone());
                records.push(entry);
            }
            Ok(())
        })
        .unwrap();
        let registry_before = std::fs::read(&config.registry).unwrap();
        let manifests =
            || ["m", "p", "s", "u", "n"].map(|name| dir.join(format!("{name}.json")).exists());
        let prints = pdf::tests::fake_program("prints");
        let expected = || PdfRecords {
            recorded: vec!["12".into(), "34".into()],
            ..PdfRecords::default()
        };

        // A dry run finds the same and writes nothing.
        assert_eq!(record_pdfs(&config, &dir, true, &prints), Ok(expected()));
        assert_eq!(manifests(), [false; 5]);
        assert_eq!(std::fs::read(&config.registry).unwrap(), registry_before);

        assert_eq!(record_pdfs(&config, &dir, false, &prints), Ok(expected()));
        assert_eq!(manifests(), [true, true, false, false, false]);
        let pdf_sha256 = http::sha256_hex(pdf.as_bytes());
        let mut recorded_m = m.clone();
        recorded_m.set_extraction(Layout);
        recorded_m.set_pdf_sha256(pdf_sha256.clone());
        let mut recorded_p = p.clone();
        recorded_p.set_pdf_sha256(pdf_sha256.clone());
        let manifest = |name: &str| -> registry::Text {
            let json = std::fs::read_to_string(dir.join(format!("{name}.json"))).unwrap();
            serde_json::from_str(&json).unwrap()
        };
        assert_eq!(manifest("m"), recorded_m);
        assert_eq!(manifest("p"), recorded_p);
        let records = registry::load(&config.registry).unwrap().unwrap();
        assert_eq!(records[0].texts, [recorded_m]);
        assert_eq!(records[1].texts, [recorded_p]);
        assert_eq!(records[2].texts, [s]);

        // A second run finds both manifests recorded.
        let again = PdfRecords {
            already: 2,
            ..PdfRecords::default()
        };
        assert_eq!(record_pdfs(&config, &dir, false, &prints), Ok(again));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Layout mode runs `pdftotext -layout` and records the mode; without
    /// pdftotext it writes no text, and never falls back to pdf-extract.
    #[test]
    fn save_pdf_extracts_layout_text_with_pdftotext_only() {
        let dir = std::env::temp_dir().join(format!("papers-save-layout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = config::Config::load(None, &dir).unwrap();
        let prints = pdf::tests::fake_program("prints");
        let target = |program| Target {
            config: &config,
            dir: dir.clone(),
            name: "lay".into(),
            title: String::new(),
            extraction: registry::Extraction::Layout,
            pdftotext: program,
            docling: &[],
        };
        let pdf = tiny_pdf("Synthetic Layout Paper");
        let saved = save_pdf(
            &target(&prints),
            pdf.as_bytes(),
            "https://example.org/lay.pdf",
        );
        let Ok(Saved::Text(saved)) = saved else {
            panic!("expected a text");
        };
        let SavedText {
            text,
            staged_text,
            staged_pdf,
        } = *saved;
        assert_eq!(text.extraction(), Ok(Some(registry::Extraction::Layout)));
        assert!(!dir.join("lay.txt").exists(), "staged until it is recorded");
        let written = std::fs::read_to_string(staged_text.temp_path()).unwrap();
        // The fake echoes its arguments: "text of $3 with $1 $2 $4".
        assert!(
            written.starts_with("text of UTF-8 with -layout -enc "),
            "{written}"
        );
        assert_eq!(text.sha256, http::sha256_hex(written.as_bytes()));

        staged_text.discard();
        if let Some(pdf) = staged_pdf {
            pdf.discard();
        }
        let absent = pdf::tests::fake_program("absent");
        let saved = save_pdf(
            &target(&absent),
            pdf.as_bytes(),
            "https://example.org/lay.pdf",
        );
        assert!(matches!(saved, Ok(Saved::PdfOnly)));
        assert!(!dir.join("lay.txt").exists(), "no pdf-extract fallback");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An extraction with NUL and other control characters gives a text
    /// without them, in plain and layout mode; tab, newline and form feed
    /// stay, and the manifest's sha256 is that of the written text.
    #[test]
    fn save_pdf_drops_control_characters() {
        let dir = std::env::temp_dir().join(format!("papers-save-controls-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = config::Config::load(None, &dir).unwrap();
        let controls = pdf::tests::fake_program("controls");
        let pdf = tiny_pdf("Synthetic Control Paper");
        for extraction in [registry::Extraction::Plain, registry::Extraction::Layout] {
            let target = Target {
                config: &config,
                dir: dir.clone(),
                name: "ctl".into(),
                // Absent from pdf-extract's text, so plain mode uses pdftotext's.
                title: "Which There".into(),
                extraction,
                pdftotext: &controls,
                docling: &[],
            };
            let saved = save_pdf(&target, pdf.as_bytes(), "https://example.org/ctl.pdf");
            let Ok(Saved::Text(saved)) = saved else {
                panic!("expected a text");
            };
            let SavedText {
                text,
                staged_text,
                staged_pdf,
            } = *saved;
            let written = std::fs::read(staged_text.temp_path()).unwrap();
            assert_eq!(
                written, b"whichwhich there\n\tcol\x0cpage two\n",
                "{extraction:?}"
            );
            assert_eq!(text.sha256, http::sha256_hex(&written));
            staged_text.discard();
            if let Some(pdf) = staged_pdf {
                pdf.discard();
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A plain text is staged, then recorded, then moved into place. When
    /// `read` stops before its record is written, no text is left without one.
    #[test]
    fn a_read_text_appears_only_after_its_record() {
        let dir = std::env::temp_dir().join(format!("papers-text-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = config::Config::load(None, &dir).unwrap();
        let target = Target {
            config: &config,
            dir: dir.join("texts"),
            name: "5".into(),
            title: String::new(),
            extraction: registry::Extraction::Plain,
            pdftotext: "papers-no-such-pdftotext",
            docling: &[],
        };
        let pdf = tiny_pdf("Synthetic Order Paper");
        let Ok(Saved::Text(saved)) = save_pdf(&target, pdf.as_bytes(), "https://example.org/5.pdf")
        else {
            panic!("expected a text");
        };
        let SavedText {
            text,
            staged_text,
            staged_pdf,
        } = *saved;
        let txt = dir.join("texts/5.txt");
        let pdf_file = dir.join("texts/5.pdf");
        let sidecar = dir.join("texts/5.json");
        let txt_tmp = staged_text.temp_path().to_path_buf();
        let pdf_tmp = staged_pdf
            .as_ref()
            .expect("PDF staged")
            .temp_path()
            .to_path_buf();
        assert_eq!(
            staged_pdf.as_ref().map(derivative::StagedFile::target),
            Some(pdf_file.as_path())
        );
        assert!(!txt.exists(), "the text waits for its record");
        assert!(txt_tmp.exists());
        assert!(!pdf_file.exists(), "the PDF waits for its record");
        assert!(pdf_tmp.exists());
        let entry = registry::Reference::new("5".into());
        let options = ReadOptions {
            reference: None,
            file: None,
            origin: None,
            key: Some("5".into()),
            out: None,
            record: true,
            force: false,
            extraction: None,
            browser: false,
        };
        // The registry cannot be written: read stops between the writes.
        std::fs::write(&config.registry, "not json\n").unwrap();
        let stopped = finish_text(
            &config,
            &options,
            Some(&entry),
            &sidecar,
            &txt,
            text.clone(),
            Staged {
                text: Some(staged_text),
                pdf: staged_pdf,
            },
        );
        assert!(stopped.is_err());
        assert!(!txt.exists(), "no text without a record");
        assert!(!txt_tmp.exists(), "the staged text is removed");
        assert!(!pdf_file.exists(), "no PDF left after a failed step");
        assert!(!pdf_tmp.exists(), "the staged PDF is removed");
        assert!(!sidecar.exists());

        // An existing PDF stays untouched byte-for-byte when a re-read fails.
        std::fs::write(&pdf_file, b"earlier-pdf-bytes").unwrap();
        let Ok(Saved::Text(retry)) = save_pdf(&target, pdf.as_bytes(), "https://example.org/5.pdf")
        else {
            panic!("expected a text");
        };
        let SavedText {
            text: retry_text,
            staged_text: retry_staged_text,
            staged_pdf: retry_pdf,
        } = *retry;
        let retry_pdf_tmp = retry_pdf
            .as_ref()
            .expect("retry PDF staged")
            .temp_path()
            .to_path_buf();
        assert_eq!(
            retry_pdf.as_ref().map(derivative::StagedFile::target),
            Some(pdf_file.as_path())
        );
        assert_eq!(
            std::fs::read(&pdf_file).unwrap(),
            b"earlier-pdf-bytes",
            "existing PDF must not be overwritten before commit"
        );
        let stopped2 = finish_text(
            &config,
            &options,
            Some(&entry),
            &sidecar,
            &txt,
            retry_text,
            Staged {
                text: Some(retry_staged_text),
                pdf: retry_pdf,
            },
        );
        assert!(stopped2.is_err());
        assert_eq!(
            std::fs::read(&pdf_file).unwrap(),
            b"earlier-pdf-bytes",
            "existing PDF stays intact after failure"
        );
        assert!(!retry_pdf_tmp.exists());

        // A stale `<name>.pdf.*.tmp` (or legacy `<name>.pdf.tmp`) from a prior
        // crash is never committed over an existing PDF when this run did not
        // stage a PDF (neither when reusing a recorded text nor when the PDF is
        // unchanged).
        std::fs::write(
            &config.registry,
            registry::render(std::slice::from_ref(&entry)),
        )
        .unwrap();
        std::fs::write(&pdf_file, pdf.as_bytes()).unwrap();
        let stale_pdf_tmp = dir.join("texts/5.pdf.999999.0.tmp");
        let stale_legacy_tmp = dir.join("texts/5.pdf.tmp");
        std::fs::write(&stale_pdf_tmp, b"stale-crashed-pdf").unwrap();
        std::fs::write(&stale_legacy_tmp, b"stale-legacy-pdf").unwrap();
        assert_eq!(
            finish_text(
                &config,
                &options,
                Some(&entry),
                &sidecar,
                &txt,
                text.clone(),
                Staged::default(),
            ),
            Ok(true)
        );
        assert_eq!(
            std::fs::read(&pdf_file).unwrap(),
            pdf.as_bytes(),
            "reused text must not commit stale .pdf.tmp"
        );
        assert!(stale_pdf_tmp.exists(), "stale .pdf.*.tmp left untouched");
        assert!(stale_legacy_tmp.exists(), "stale .pdf.tmp left untouched");
        let Ok(Saved::Text(same_pdf)) =
            save_pdf(&target, pdf.as_bytes(), "https://example.org/5.pdf")
        else {
            panic!("expected a text");
        };
        let SavedText {
            text: same_pdf_text,
            staged_text: same_pdf_staged_text,
            staged_pdf: same_pdf_staged,
        } = *same_pdf;
        assert!(
            same_pdf_staged.is_none(),
            "unchanged PDF must not be staged"
        );
        assert_eq!(
            finish_text(
                &config,
                &options,
                Some(&entry),
                &sidecar,
                &txt,
                same_pdf_text,
                Staged {
                    text: Some(same_pdf_staged_text),
                    pdf: same_pdf_staged,
                },
            ),
            Ok(true)
        );
        assert_eq!(
            std::fs::read(&pdf_file).unwrap(),
            pdf.as_bytes(),
            "unchanged PDF run must not commit stale .pdf.tmp"
        );
        assert!(stale_pdf_tmp.exists());
        assert!(stale_legacy_tmp.exists());
        std::fs::remove_file(&stale_pdf_tmp).unwrap();
        std::fs::remove_file(&stale_legacy_tmp).unwrap();
        std::fs::remove_file(&pdf_file).unwrap();
        std::fs::remove_file(&txt).unwrap();
        std::fs::remove_file(&sidecar).unwrap();

        let Ok(Saved::Text(saved)) = save_pdf(&target, pdf.as_bytes(), "https://example.org/5.pdf")
        else {
            panic!("expected a text");
        };
        let SavedText {
            text,
            staged_text,
            staged_pdf,
        } = *saved;
        let final_txt_tmp = staged_text.temp_path().to_path_buf();
        let final_pdf_tmp = staged_pdf
            .as_ref()
            .expect("PDF staged")
            .temp_path()
            .to_path_buf();
        assert_eq!(
            staged_pdf.as_ref().map(derivative::StagedFile::target),
            Some(pdf_file.as_path())
        );
        std::fs::write(
            &config.registry,
            registry::render(std::slice::from_ref(&entry)),
        )
        .unwrap();
        assert_eq!(
            finish_text(
                &config,
                &options,
                Some(&entry),
                &sidecar,
                &txt,
                text.clone(),
                Staged {
                    text: Some(staged_text),
                    pdf: staged_pdf,
                },
            ),
            Ok(true)
        );
        assert!(pdf_file.exists(), "staged PDF committed into place");
        assert_eq!(std::fs::read(&pdf_file).unwrap(), pdf.as_bytes());
        assert!(!final_txt_tmp.exists());
        assert!(!final_pdf_tmp.exists());
        assert!(
            !std::fs::read_dir(dir.join("texts"))
                .unwrap()
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().ends_with(".tmp")),
            "no staged temporary files left after commit"
        );
        assert_eq!(
            http::sha256_hex(&std::fs::read(&txt).unwrap()),
            text.sha256,
            "moved into place"
        );
        let recorded = registry::load(&config.registry).unwrap().unwrap();
        assert_eq!(recorded[0].texts[0].path, text.path);
        assert!(sidecar.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `read --key k --record --extraction layout --force` on a text already
    /// recorded as `plain` re-extracts in layout mode and updates both the
    /// manifest and the registry to `layout`.
    #[test]
    fn read_record_extraction_layout_force_overrides_plain() {
        use crate::http::response;
        use registry::Extraction::{Layout, Plain};
        let title = "Synthetic Extraction Override Paper";
        let pdf = tiny_pdf(title);
        let reply = || response("200 OK", &["Content-Type: application/pdf"], &pdf);
        let (base, server) = http::serve(vec![reply(), reply()]);
        let url = format!("{base}/paper.pdf");
        let root = titled_project("extraction-override", title, &url, &[]);
        let config = config::Config::load(None, &root).unwrap();
        let prints = pdf::tests::fake_program("prints");

        // 1. Initial plain read + record.
        let plain_opts = ReadOptions {
            reference: None,
            file: None,
            origin: None,
            key: Some("k".into()),
            out: None,
            record: true,
            force: false,
            extraction: None,
            browser: false,
        };
        assert_eq!(read(&Http::new(), &config, &plain_opts, &prints), Ok(true));
        let texts = texts_of_k(&root);
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0].extraction(), Ok(Some(Plain)));
        assert_eq!(sidecar_of(&root).extraction(), Ok(Some(Plain)));

        // 2. Explicit `--extraction layout --force` overrides the recorded plain mode.
        let layout_opts = ReadOptions {
            force: true,
            extraction: Some(Layout),
            ..plain_opts
        };
        assert_eq!(read(&Http::new(), &config, &layout_opts, &prints), Ok(true));
        let heads = server.join().unwrap();
        assert_eq!(heads.len(), 2, "{heads:?}");
        let texts = texts_of_k(&root);
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0].extraction(), Ok(Some(Layout)));
        assert_eq!(sidecar_of(&root).extraction(), Ok(Some(Layout)));
        let written = std::fs::read_to_string(root.join("sources/text/k.txt")).unwrap();
        assert!(
            written.starts_with("text of UTF-8 with -layout -enc "),
            "{written}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// `read --key k --record` of a URL that redirects to a signed/expiring URL
    /// records the given pre-redirect URL, never the signed redirect target.
    /// A direct signed URL (no clean URL given) is not recorded as origin.
    #[test]
    fn read_record_keeps_given_origin_on_signed_redirect() {
        use crate::http::response;
        let title = "Synthetic Signed Redirect Paper";
        let pdf = tiny_pdf(title);
        let signed_paths = [
            "/storage/ikeda.pdf?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Expires=60&X-Amz-Signature=deadbeef",
            "/storage/nii.pdf?response-content-type=application%2Fpdf&X-Amz-Expires=60&X-Amz-Credential=abc&X-Amz-Signature=beef",
            "/storage/exp.pdf?expires=1799999999&signature=deadbeef",
        ];
        let mut responses = Vec::new();
        for path in &signed_paths {
            let loc = format!("Location: {path}");
            responses.push(response("302 Found", &[&loc], ""));
            responses.push(response("200 OK", &["Content-Type: application/pdf"], &pdf));
        }
        // Plus one direct request to a signed URL without redirect.
        responses.push(response("200 OK", &["Content-Type: application/pdf"], &pdf));
        let (base, server) = http::serve(responses);

        for (i, _) in signed_paths.iter().enumerate() {
            let given = format!("{base}/record/1379/files/paper_{i}.pdf");
            let root = titled_project(&format!("signed-redir-{i}"), title, &given, &[]);
            assert_eq!(record_key(&root, None, false), Ok(true));
            let texts = texts_of_k(&root);
            assert_eq!(texts.len(), 1);
            assert_eq!(texts[0].origin.as_deref(), Some(given.as_str()));
            assert_eq!(sidecar_of(&root).origin.as_deref(), Some(given.as_str()));
            std::fs::remove_dir_all(&root).unwrap();
        }

        // Direct signed URL: origin is omitted rather than recording an expiring URL.
        let direct_signed = format!("{base}/direct.pdf?X-Amz-Expires=60&X-Amz-Signature=abc");
        let root = titled_project("signed-direct", title, &direct_signed, &[]);
        assert_eq!(record_key(&root, None, false), Ok(true));
        let texts = texts_of_k(&root);
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0].origin, None);
        assert_eq!(sidecar_of(&root).origin, None);
        server.join().unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn reads_a_landing_page_through_its_pdf_link() {
        use crate::http::response;
        let html = ["Content-Type: text/html"];
        let pdf = tiny_pdf("Synthetic Bulletin");
        // The server's address is only known once it runs, so the meta tag
        // links the PDF relative to the page.
        let page = r#"<html><head><meta name="citation_doi" content="10.5555/synthetic.1">
            <meta name="citation_pdf_url" content="/bulletin/b90.pdf"></head></html>"#;
        let (base, server) = http::serve(vec![
            response("200 OK", &html, page),
            response("200 OK", &["Content-Type: application/pdf"], &pdf),
        ]);
        let dir = std::env::temp_dir().join(format!("papers-read-landing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let url = format!("{base}/publications/bulletin90");
        assert_eq!(read_url(url.clone(), &dir), Ok(true));
        let heads = server.join().unwrap();
        assert!(heads[1].starts_with("GET /bulletin/b90.pdf "), "{heads:?}");
        assert_eq!(
            manifest(&dir, &url).origin,
            Some(format!("{base}/bulletin/b90.pdf"))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A landing page without a PDF link that names a DOI: `read` falls back
    /// to the DOI's open-access locations. Crossref and OpenAlex answer from a
    /// seeded response cache.
    #[test]
    fn reads_a_landing_page_through_the_doi_it_names() {
        use crate::http::{response, seed_cache};
        let dir = std::env::temp_dir().join(format!("papers-read-page-doi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let page = r#"<html><head><meta name="citation_doi" content="10.5555/synthetic.2">
            </head></html>"#;
        let pdf = tiny_pdf("Synthetic Landing Paper");
        let (base, server) = http::serve(vec![
            response("200 OK", &["Content-Type: text/html"], page),
            response("200 OK", &["Content-Type: application/pdf"], &pdf),
        ]);
        let cache = dir.join("cache");
        seed_cache(
            &cache,
            "https://api.crossref.org/works/10.5555/synthetic.2",
            404,
            "",
        );
        let work = serde_json::json!({
            "id": "https://openalex.org/W9000000002",
            "doi": "https://doi.org/10.5555/synthetic.2",
            "title": "Synthetic Landing Paper",
            "display_name": "Synthetic Landing Paper",
            "publication_year": 2026,
            "type": "article",
            "authorships": [],
            "locations": [{
                "is_oa": true,
                "landing_page_url": format!("{base}/repo/2"),
                "pdf_url": format!("{base}/repo/2/paper.pdf"),
            }],
        });
        seed_cache(
            &cache,
            "https://api.openalex.org/works/doi:10.5555/synthetic.2",
            200,
            &work.to_string(),
        );
        let http = Http::new().with_cache(http::Cache {
            dir: cache,
            refresh: false,
        });
        let config = config::Config::load(None, &dir).unwrap();
        let url = format!("{base}/item/2");
        let read_ok = read(
            &http,
            &config,
            &ReadOptions {
                reference: Some(format!("  {url}\n")),
                file: None,
                origin: None,
                key: None,
                out: Some(dir.clone()),
                record: false,
                force: false,
                extraction: None,
                browser: false,
            },
            &pdf::tests::fake_program("absent"),
        );
        let heads = server.join().unwrap();
        assert_eq!(read_ok, Ok(true), "{heads:?}");
        assert!(heads[0].starts_with("GET /item/2 "), "{heads:?}");
        assert!(heads[1].starts_with("GET /repo/2/paper.pdf "), "{heads:?}");
        let text = manifest(&dir, &url);
        assert_eq!(text.origin, Some(format!("{base}/repo/2/paper.pdf")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A URL's own copy comes first: when its PDF link answers with a
    /// JavaScript check page, the browser retry runs before the DOI that the
    /// landing page names is looked up.
    #[test]
    fn retries_a_urls_challenge_page_before_the_doi_it_names() {
        use crate::http::{response, seed_cache};
        use std::io::{Read, Write};
        let dir = std::env::temp_dir().join(format!("papers-read-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let page = r#"<html><head><meta name="citation_doi" content="10.5555/synthetic.3">
            <meta name="citation_pdf_url" content="/files/paper.pdf"></head></html>"#;
        let html = ["Content-Type: text/html"];
        let (base, server) = http::serve(vec![
            response("200 OK", &html, page),
            response(
                "202 Accepted",
                &html,
                "<html><script src=x></script></html>",
            ),
            // Requested only if the DOI's copy is tried before the browser.
            response(
                "200 OK",
                &["Content-Type: application/pdf"],
                &tiny_pdf("Synthetic DOI Copy"),
            ),
        ]);
        let cache = dir.join("cache");
        seed_cache(
            &cache,
            "https://api.crossref.org/works/10.5555/synthetic.3",
            404,
            "",
        );
        let work = serde_json::json!({
            "id": "https://openalex.org/W9000000003",
            "doi": "https://doi.org/10.5555/synthetic.3",
            "title": "Synthetic Challenged Paper",
            "display_name": "Synthetic Challenged Paper",
            "publication_year": 2026,
            "type": "article",
            "authorships": [],
            "locations": [{
                "is_oa": true,
                "landing_page_url": format!("{base}/repo/3"),
                "pdf_url": format!("{base}/repo/3/paper.pdf"),
            }],
        });
        seed_cache(
            &cache,
            "https://api.openalex.org/works/doi:10.5555/synthetic.3",
            200,
            &work.to_string(),
        );
        let http = Http::new().with_cache(http::Cache {
            dir: cache,
            refresh: false,
        });
        let config = config::Config::load(None, &dir).unwrap();
        let absent = pdf::tests::fake_program("absent");
        let target = Target {
            config: &config,
            dir: dir.clone(),
            name: "order".into(),
            title: String::new(),
            extraction: registry::Extraction::Plain,
            pdftotext: &absent,
            docling: &[],
        };
        let mut retried = Vec::new();
        let mut browse = |pages: &[Candidate], _: &Target, _: &mut Vec<String>| {
            retried.extend_from_slice(pages);
            Ok(Some(Saved::PdfOnly))
        };
        let url = format!("{base}/item/3");
        let saved = download(&http, &url, None, target, &mut browse);
        // The server answers a fixed number of connections. Take its last
        // canned response if nothing did, so it finishes either way; the read
        // timeout covers a server that already has.
        if let Ok(mut s) = std::net::TcpStream::connect(base.trim_start_matches("http://")) {
            s.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let _ = s.write_all(b"GET /done HTTP/1.1\r\n\r\n");
            let _ = s.read_to_end(&mut Vec::new());
        }
        let heads = server.join().unwrap();
        assert!(heads[1].starts_with("GET /files/paper.pdf "), "{heads:?}");
        assert!(heads[2].starts_with("GET /done "), "{heads:?}");
        assert!(matches!(saved, Ok(Some(Saved::PdfOnly))), "{heads:?}");
        assert_eq!(retried, [Candidate::Pdf(format!("{base}/files/paper.pdf"))]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn urls_without_a_paper_id_get_distinct_file_names() {
        let a = url_file_name("https://www.bis.org/publ/bisbull90.pdf").unwrap();
        assert!(a.starts_with("bis.org_bisbull90_"), "{a}");
        assert_eq!(a.len(), "bis.org_bisbull90_".len() + 8);
        // The same URL, written differently, keeps its name; another URL does not.
        assert_eq!(
            url_file_name("https://bis.org/publ/bisbull90.pdf#page=2").unwrap(),
            a
        );
        assert_ne!(
            url_file_name("https://www.bis.org/other/bisbull90.pdf").unwrap(),
            a
        );
        let landing = url_file_name("https://figshare.com/articles/x/25886773/").unwrap();
        assert!(landing.starts_with("figshare.com_25886773_"), "{landing}");
        let bare = url_file_name("https://example.org").unwrap();
        assert!(bare.starts_with("example.org__"), "{bare}");
        assert_eq!(url_file_name("10.1234/abc"), None);
    }

    #[test]
    fn registry_keys_become_safe_file_names() {
        assert_eq!(file_name_key("177"), "177");
        assert_eq!(file_name_key("2026-doe-widgets"), "2026-doe-widgets");
        assert_eq!(file_name_key("a/b c"), "a_b_c");
        assert_eq!(file_name_key(".."), "_..");
    }

    #[test]
    fn recorded_texts_are_reused_only_with_their_hash() {
        let root = std::env::temp_dir().join(format!("papers-read-test-{}", std::process::id()));
        std::fs::create_dir_all(root.join("sources/text")).unwrap();
        std::fs::write(root.join("sources/text/7.txt"), "synthetic text").unwrap();
        std::fs::write(root.join("research.toml"), "").unwrap();
        let config = config::Config::load(None, &root).unwrap();
        let text = |sha: String| registry::Text {
            path: "sources/text/7.txt".into(),
            sha256: sha,
            origin: Some("https://example.org/7.pdf".into()),
            retrieved: None,
            extra: Default::default(),
        };
        let good = text(http::sha256_hex(b"synthetic text"));
        assert_eq!(
            existing_text(&config, std::slice::from_ref(&good)),
            Ok(Some(good))
        );
        assert_eq!(existing_text(&config, &[text("00".into())]), Ok(None));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let p = root.join("sources/text/7.txt");
            let docling_p = root.join("sources/text/7.docling.md");
            std::fs::write(&docling_p, "synthetic docling").unwrap();
            let mut docling_rec = registry::Text {
                path: "sources/text/7.docling.md".into(),
                sha256: http::sha256_hex(b"synthetic docling"),
                origin: Some("https://example.org/7.pdf".into()),
                retrieved: None,
                extra: Default::default(),
            };
            docling_rec.set_extraction(registry::Extraction::Docling);
            let mut entry = registry::Reference::new("7".into());
            entry.ids.url = Some("https://example.org/7.pdf".into());
            entry.texts = vec![text("00".into()), docling_rec];
            std::fs::create_dir_all(config.registry.parent().unwrap()).unwrap();
            std::fs::write(
                &config.registry,
                registry::render(std::slice::from_ref(&entry)),
            )
            .unwrap();

            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
            std::fs::set_permissions(&docling_p, std::fs::Permissions::from_mode(0o000)).unwrap();
            // Probe readability while mode is 0o000 before restoring 0o644.
            let probe_err = std::fs::read(&p).err();
            let docling_probe_err = std::fs::read(&docling_p).err();
            let res = existing_text(&config, &[text("00".into())]);
            let read_plain = read(
                &Http::new(),
                &config,
                &ReadOptions {
                    reference: None,
                    file: None,
                    origin: None,
                    key: Some("7".into()),
                    out: Some(root.join("sources/text")),
                    record: false,
                    force: false,
                    extraction: None,
                    browser: false,
                },
                "papers-no-such-pdftotext",
            );
            let read_docling_res = read(
                &Http::new(),
                &config,
                &ReadOptions {
                    reference: None,
                    file: None,
                    origin: None,
                    key: Some("7".into()),
                    out: Some(root.join("sources/text")),
                    record: false,
                    force: false,
                    extraction: Some(registry::Extraction::Docling),
                    browser: false,
                },
                "papers-no-such-pdftotext",
            );
            let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644));
            let _ = std::fs::set_permissions(&docling_p, std::fs::Permissions::from_mode(0o644));

            if let Some(io_err) = probe_err {
                let cause = io_err.to_string();
                let err = res.expect_err("unreadable recorded text must return Err");
                assert!(err.contains("7.txt"), "{err}");
                assert!(err.contains(&cause), "{err}");

                let read_err = read_plain
                    .as_ref()
                    .expect_err("read must fail on unreadable recorded text");
                assert!(read_err.contains("7.txt"), "{read_err}");
                assert!(read_err.contains(&cause), "{read_err}");
                assert_eq!(exit_code(read_plain), ExitCode::from(2));
                assert_eq!(std::fs::read_to_string(&p).unwrap(), "synthetic text");
            }
            if let Some(io_err) = docling_probe_err {
                let cause = io_err.to_string();
                let docling_err = read_docling_res
                    .as_ref()
                    .expect_err("read --extraction docling must fail on unreadable recorded text");
                assert!(docling_err.contains("7.docling.md"), "{docling_err}");
                assert!(docling_err.contains(&cause), "{docling_err}");
                assert_eq!(exit_code(read_docling_res), ExitCode::from(2));
                assert_eq!(
                    std::fs::read_to_string(&docling_p).unwrap(),
                    "synthetic docling"
                );
            }
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_search_options() {
        let cli = Cli::try_parse_from([
            "papers",
            "search",
            "funding rate",
            "--max",
            "5",
            "--since",
            "2026-01-01",
            "--category",
            "q-fin.TR",
            "--category",
            "q-fin.MF",
            "--sort",
            "relevance",
            "--papers",
            "x",
        ])
        .unwrap();
        assert_eq!(cli.papers, Some(PathBuf::from("x")));
        let Command::Search {
            query,
            max,
            since,
            categories,
            sort,
            ..
        } = cli.command
        else {
            panic!("expected search");
        };
        assert_eq!(
            (query.as_str(), max, sort),
            ("funding rate", 5, Some(Sort::Relevance))
        );
        assert_eq!(since, Date::new(2026, 1, 1).ok());
        assert_eq!(categories, ["q-fin.TR", "q-fin.MF"]);
        assert!(Cli::try_parse_from(["papers", "search", "x", "--max", "201"]).is_err());
        assert!(Cli::try_parse_from(["papers", "search", "x", "--since", "2026-1-1"]).is_err());
        assert!(Cli::try_parse_from(["papers", "fetch"]).is_err());
        let cli = Cli::try_parse_from(["papers", "search", "x", "--source", "s2"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Search {
                source: sources::Source::S2,
                sort: None,
                ..
            }
        ));
    }

    #[test]
    fn parses_fetch_title_and_read() {
        Cli::command().debug_assert();
        let cli = Cli::try_parse_from(["papers", "fetch", "2402.18031"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Fetch {
                no_abstract: false,
                with_abstract: false,
                ..
            }
        ));
        let cli = Cli::try_parse_from(["papers", "fetch", "--abstract", "2402.18031"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Fetch {
                no_abstract: false,
                with_abstract: true,
                ..
            }
        ));
        let cli = Cli::try_parse_from(["papers", "fetch", "--no-abstract", "2402.18031"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Fetch {
                no_abstract: true,
                with_abstract: false,
                ..
            }
        ));
        assert!(
            Cli::try_parse_from([
                "papers",
                "fetch",
                "--abstract",
                "--no-abstract",
                "2402.18031"
            ])
            .is_err()
        );
        let paper = Paper {
            id: "2402.18031".into(),
            version: 1,
            title: "Corpus-Steered Query Expansion".into(),
            authors: vec!["Ada Example".into()],
            published: "2024-02-28".into(),
            updated: "2024-02-28".into(),
            primary_category: "cs.IR".into(),
            categories: vec!["cs.IR".into()],
            journal_ref: None,
            doi: None,
            comment: None,
            abstract_text: "A concrete abstract sentence.".into(),
            abs_url: "https://arxiv.org/abs/2402.18031".into(),
        };
        let text = paper_text(&paper, None, None, true, false);
        assert!(text.contains("A concrete abstract sentence."), "{text}");
        let compact = paper_text(&paper, None, None, false, false);
        assert!(
            !compact.contains("A concrete abstract sentence."),
            "{compact}"
        );
        let json_line: serde_json::Value =
            serde_json::from_str(&paper_text(&paper, None, None, false, true)).unwrap();
        assert_eq!(json_line["abstract"], "A concrete abstract sentence.");
        let cli =
            Cli::try_parse_from(["papers", "fetch", "--title", "Crypto Carry", "--json"]).unwrap();
        let Command::Fetch {
            refs, title, json, ..
        } = cli.command
        else {
            panic!("expected fetch");
        };
        assert!(refs.is_empty() && json);
        assert_eq!(title.as_deref(), Some("Crypto Carry"));
        assert!(Cli::try_parse_from(["papers", "fetch", "10.1/x", "--title", "y"]).is_err());
        let cli = Cli::try_parse_from(["papers", "read", "2208.06046", "--out", "d"]).unwrap();
        assert!(
            matches!(cli.command, Command::Read { ref out, .. } if out.as_deref() == Some(Path::new("d")))
        );
        assert!(Cli::try_parse_from(["papers", "read"]).is_err());
        // cite never rewrites its inputs, so their citation keys survive.
        assert!(Cli::try_parse_from(["papers", "cite", "a.md", "--in-place"]).is_err());
        assert!(Cli::try_parse_from(["papers", "cite", "a.md", "--out", "d"]).is_ok());
        // An explicit REF reads for the entry instead of its own ids.
        let cli = Cli::try_parse_from([
            "papers",
            "read",
            "https://x.org/a.pdf",
            "--key",
            "7",
            "--record",
            "--force",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Read { reference: Some(ref r), key: Some(ref k), record: true, force: true, .. }
                if r == "https://x.org/a.pdf" && k == "7"
        ));
        assert!(Cli::try_parse_from(["papers", "read", "--key", "7", "--record"]).is_ok());
        let cli = Cli::try_parse_from(["papers", "read", "x", "--extraction", "layout"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Read {
                extraction: Some(registry::Extraction::Layout),
                ..
            }
        ));
        assert!(Cli::try_parse_from(["papers", "read", "x", "--extraction", "raw"]).is_err());
        // Local PDF via --file (and --pdf alias) with optional --origin.
        let cli = Cli::try_parse_from([
            "papers",
            "read",
            "--file",
            "/tmp/paper.pdf",
            "--origin",
            "https://example.org/paper.pdf",
            "--key",
            "7",
            "--record",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Read {
                reference: None,
                file: Some(ref f),
                origin: Some(ref o),
                key: Some(ref k),
                record: true,
                ..
            } if f == Path::new("/tmp/paper.pdf")
                && o == "https://example.org/paper.pdf"
                && k == "7"
        ));
        let cli = Cli::try_parse_from(["papers", "read", "--pdf", "local.pdf"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Read {
                reference: None,
                file: Some(ref f),
                ..
            } if f == Path::new("local.pdf")
        ));
        assert!(Cli::try_parse_from(["papers", "read", "2208.06046", "--file", "a.pdf"]).is_err());
        assert!(
            Cli::try_parse_from([
                "papers",
                "read",
                "--key",
                "7",
                "--origin",
                "https://x.org/a.pdf"
            ])
            .is_err()
        );
    }

    #[test]
    fn oa_candidates_order_pdfs_first() {
        let loc = |pdf: Option<&str>, page: Option<&str>| openalex::Location {
            pdf_url: pdf.map(str::to_owned),
            landing_page_url: page.map(str::to_owned),
            version: None,
            source: None,
        };
        let got = oa_candidates(&[
            loc(None, Some("https://doi.org/10.5555/sap-2026-13")),
            loc(Some("https://x.org/a.pdf"), Some("https://x.org/a")),
            loc(Some("https://x.org/a.pdf"), None),
            // Malformed URLs from OpenAlex are dropped.
            loc(None, Some("https://orcid.org/0009-0006-7557-449X>")),
            loc(None, Some("not a url")),
        ]);
        assert_eq!(
            got,
            [
                Candidate::Pdf("https://x.org/a.pdf".into()),
                Candidate::Landing("https://doi.org/10.5555/sap-2026-13".into()),
            ]
        );
    }

    #[test]
    fn osf_candidates_from_urls_oa_locations_and_dois() {
        use crate::http::seed_cache;

        // Direct URLs: OSF landing pages (plain, versioned, preprint provider) try /download/<id>/ first.
        assert_eq!(
            url_candidates("https://osf.io/2dxu5"),
            [
                Candidate::Pdf("https://osf.io/download/2dxu5/".into()),
                Candidate::Landing("https://osf.io/2dxu5".into()),
            ]
        );
        assert_eq!(
            url_candidates("https://osf.io/2dxu5_v1"),
            [
                Candidate::Pdf("https://osf.io/download/2dxu5_v1/".into()),
                Candidate::Landing("https://osf.io/2dxu5_v1".into()),
            ]
        );
        assert_eq!(
            url_candidates("https://osf.io/preprints/psyarxiv/2dxu5_v2/"),
            [
                Candidate::Pdf("https://osf.io/download/2dxu5_v2/".into()),
                Candidate::Landing("https://osf.io/preprints/psyarxiv/2dxu5_v2/".into()),
            ]
        );
        assert_eq!(
            url_candidates("https://osf.io/download/2dxu5/"),
            [Candidate::Landing("https://osf.io/download/2dxu5/".into())]
        );
        assert_eq!(
            url_candidates("https://example.org/paper.pdf"),
            [Candidate::Pdf("https://example.org/paper.pdf".into())]
        );

        // OpenAlex OA locations: explicit PDF URLs stay first; OSF landing pages and OSF DOIs
        // get deduplicated /download/<id>/ candidates ahead of their landing pages.
        let loc = |pdf: Option<&str>, page: Option<&str>| openalex::Location {
            pdf_url: pdf.map(str::to_owned),
            landing_page_url: page.map(str::to_owned),
            version: None,
            source: None,
        };
        let oa = oa_candidates(&[
            loc(None, Some("https://osf.io/2dxu5")),
            loc(None, Some("https://doi.org/10.31219/osf.io/2dxu5")),
            loc(None, Some("https://osf.io/2dxu5_v1")),
            loc(Some("https://journal.org/paper.pdf"), None),
            loc(
                Some("https://osf.io/2dxu5_v2/download"),
                Some("https://osf.io/2dxu5_v2"),
            ),
            loc(
                Some("https://osf.io/preprints/osf/abc12_v1/download"),
                Some("https://osf.io/preprints/osf/abc12_v1"),
            ),
        ]);
        assert_eq!(
            oa,
            [
                Candidate::Pdf("https://journal.org/paper.pdf".into()),
                Candidate::Pdf("https://osf.io/download/2dxu5_v2/".into()),
                Candidate::Pdf("https://osf.io/2dxu5_v2/download".into()),
                Candidate::Pdf("https://osf.io/download/abc12_v1/".into()),
                Candidate::Pdf("https://osf.io/preprints/osf/abc12_v1/download".into()),
                Candidate::Pdf("https://osf.io/download/2dxu5/".into()),
                Candidate::Landing("https://osf.io/2dxu5".into()),
                Candidate::Landing("https://doi.org/10.31219/osf.io/2dxu5".into()),
                Candidate::Pdf("https://osf.io/download/2dxu5_v1/".into()),
                Candidate::Landing("https://osf.io/2dxu5_v1".into()),
            ]
        );

        // DOI lookup: 10.31219/osf.io/<id> (plain and versioned) gets /download/<id>/ even when
        // OpenAlex has no oa_locations.
        let dir = std::env::temp_dir().join(format!("papers-osf-doi-cand-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = dir.join("cache");
        for (doi_str, work_id) in [
            ("10.31219/osf.io/2dxu5", "W9000000101"),
            ("10.31219/osf.io/2dxu5_v1", "W9000000102"),
        ] {
            seed_cache(
                &cache,
                &format!("https://api.crossref.org/works/{doi_str}"),
                404,
                "",
            );
            let work = serde_json::json!({
                "id": format!("https://openalex.org/{work_id}"),
                "doi": format!("https://doi.org/{doi_str}"),
                "title": "Synthetic OSF Preprint",
                "display_name": "Synthetic OSF Preprint",
                "publication_year": 2026,
                "type": "preprint",
                "authorships": [],
                "locations": [],
            });
            seed_cache(
                &cache,
                &format!("https://api.openalex.org/works/doi:{doi_str}"),
                200,
                &work.to_string(),
            );
        }
        let http = Http::new().with_cache(http::Cache {
            dir: cache,
            refresh: false,
        });
        let (title, cands) = doi_candidates(&http, &Doi::parse("10.31219/osf.io/2dxu5").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(title, "Synthetic OSF Preprint");
        assert_eq!(
            cands,
            [Candidate::Pdf("https://osf.io/download/2dxu5/".into())]
        );
        let (_, cands_v1) = doi_candidates(&http, &Doi::parse("10.31219/osf.io/2dxu5_v1").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(
            cands_v1,
            [Candidate::Pdf("https://osf.io/download/2dxu5_v1/".into())]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Non-PDF OSF nodes return 500 JSON or HTML on `/download/<id>/`: they are
    /// cleanly skipped without writing garbage files, and later candidates still
    /// succeed.
    #[test]
    fn try_candidates_skips_non_pdf_osf_download_and_falls_through() {
        use crate::http::response;

        let dir = std::env::temp_dir().join(format!("papers-osf-nonpdf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = config::Config::load(None, &dir).unwrap();
        let absent = pdf::tests::fake_program("absent");
        let make_target = |name: &str| Target {
            config: &config,
            dir: dir.clone(),
            name: name.to_owned(),
            title: "Synthetic Fallback Paper".to_owned(),
            extraction: registry::Extraction::Plain,
            pdftotext: &absent,
            docling: &config.docling,
        };
        let pdf = tiny_pdf("Synthetic Fallback Paper");
        let err_500 = || {
            response(
                "500 Internal Server Error",
                &["Content-Type: application/json", "Retry-After: 0"],
                r#"{"errors":[{"detail":"Server error"}]}"#,
            )
        };
        let html_200 = || {
            response(
                "200 OK",
                &["Content-Type: text/html; charset=utf-8"],
                "<html><body>OSF project page</body></html>",
            )
        };
        let json_200 = || {
            response(
                "200 OK",
                &["Content-Type: application/json"],
                r#"{"detail":"not a file"}"#,
            )
        };

        // Case 1: Only non-PDF responses (500 JSON retried twice, 200 HTML, 200 JSON) -> Ok(None), no files saved.
        let (base, server) = http::serve(vec![err_500(), err_500(), html_200(), json_200()]);
        let http = Http::new();
        let mut tried = Vec::new();
        let mut challenged = Vec::new();
        let mut rejected = Vec::new();
        let saved = try_candidates(
            &http,
            vec![
                Candidate::Pdf(format!("{base}/download/swz75/")),
                Candidate::Pdf(format!("{base}/download/html1/")),
                Candidate::Pdf(format!("{base}/download/json1/")),
            ],
            &mut tried,
            &mut challenged,
            &mut rejected,
            None,
            &make_target("nonpdf_only"),
        )
        .unwrap();
        server.join().unwrap();
        assert!(saved.is_none());
        assert!(challenged.is_empty());
        assert!(!dir.join("nonpdf_only.pdf").exists());
        assert!(!dir.join("nonpdf_only.txt").exists());

        // Case 2: 500 JSON + 200 HTML fall through cleanly to a later candidate (302 -> PDF).
        let (base, server) = http::serve(vec![
            err_500(),
            err_500(),
            html_200(),
            response("302 Found", &["Location: /files/paper.pdf"], ""),
            response("200 OK", &["Content-Type: application/pdf"], &pdf),
        ]);
        let mut tried = Vec::new();
        let mut challenged = Vec::new();
        let mut rejected = Vec::new();
        let saved = try_candidates(
            &http,
            vec![
                Candidate::Pdf(format!("{base}/download/swz75/")),
                Candidate::Pdf(format!("{base}/download/html1/")),
                Candidate::Pdf(format!("{base}/download/2dxu5_v1/")),
            ],
            &mut tried,
            &mut challenged,
            &mut rejected,
            None,
            &make_target("fallthrough"),
        )
        .unwrap();
        let heads = server.join().unwrap();
        assert!(heads.last().unwrap().starts_with("GET /files/paper.pdf "));
        match saved {
            Some(Saved::Text(saved)) => {
                assert_eq!(
                    saved.text.origin.as_deref(),
                    Some(format!("{base}/files/paper.pdf").as_str())
                );
            }
            _ => panic!("expected extracted text from fallback PDF"),
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn schemeless_osf_url_matches_registered_entry_and_unindexed_doi_falls_back() {
        // Scheme-less `osf.io/<id>` normalizes before registry lookup so `read`
        // reuses a recorded text without touching the network.
        assert_eq!(normalize_read_input("osf.io/2dxu5"), "https://osf.io/2dxu5");
        assert_eq!(
            normalize_read_input("10.31219/osf.io/2dxu5"),
            "10.31219/osf.io/2dxu5"
        );
        let dir = std::env::temp_dir().join(format!("papers-osf-reg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("texts")).unwrap();
        std::fs::write(dir.join("research.toml"), "[papers]\n").unwrap();
        std::fs::write(dir.join("texts/osf1.txt"), "recorded osf text").unwrap();
        let mut r = registry::Reference::new("osf1".into());
        r.title = Some("Registered OSF Preprint".into());
        r.ids.url = Some("https://osf.io/2dxu5".into());
        r.texts = vec![registry::Text {
            path: "texts/osf1.txt".into(),
            sha256: http::sha256_hex(b"recorded osf text"),
            origin: Some("https://osf.io/download/2dxu5/".into()),
            retrieved: None,
            extra: serde_json::Map::new(),
        }];
        std::fs::write(dir.join("references.jsonl"), registry::render(&[r])).unwrap();
        let config = config::Config::load(Some(&dir.join("research.toml")), &dir).unwrap();
        let absent = pdf::tests::fake_program("absent");
        let opts = ReadOptions {
            reference: Some("osf.io/2dxu5".into()),
            file: None,
            origin: None,
            key: None,
            out: None,
            record: false,
            force: false,
            extraction: None,
            browser: false,
        };
        assert!(read(&Http::new(), &config, &opts, &absent).unwrap());

        // Unindexed OSF DOIs fall back to `/download/<id>/` while ordinary DOIs do not.
        assert_eq!(
            unindexed_doi_fallback(&Doi::parse("10.31219/osf.io/2dxu5_v1").unwrap()),
            Some(Candidate::Pdf(
                "https://osf.io/download/2dxu5_v1/".to_owned()
            ))
        );
        assert_eq!(
            unindexed_doi_fallback(&Doi::parse("10.5555/not-osf").unwrap()),
            None
        );

        // When both Crossref and OpenAlex return 404, `doi_candidates` returns Ok(None)
        // and the fallback supplies `/download/<id>/`.
        let cache = dir.join("cache");
        http::seed_cache(
            &cache,
            "https://api.crossref.org/works/10.31219/osf.io/2dxu5_v9",
            404,
            "",
        );
        http::seed_cache(
            &cache,
            "https://api.openalex.org/works/doi:10.31219/osf.io/2dxu5_v9",
            404,
            "",
        );
        let cached_http = Http::new().with_cache(http::Cache {
            dir: cache,
            refresh: false,
        });
        let unindexed = Doi::parse("10.31219/osf.io/2dxu5_v9").unwrap();
        assert!(doi_candidates(&cached_http, &unindexed).unwrap().is_none());
        assert_eq!(
            unindexed_doi_fallback(&unindexed),
            Some(Candidate::Pdf(
                "https://osf.io/download/2dxu5_v9/".to_owned()
            ))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stub_fields_come_from_an_openalex_work() {
        let search = include_str!("../tests/fixtures/openalex-search.json");
        let (base, server) = http::serve(vec![
            http::response("200 OK", &["Content-Type: application/json"], search),
            http::response("200 OK", &["Content-Type: application/json"], search),
        ]);
        let endpoint = format!("{base}/works");
        let http = Http::new();
        let client = openalex::Client::at(&http, &endpoint);
        // The second result has the title; the first is not taken for it.
        let w = work_by_title(&client, "wash trading measures for toy markets").unwrap();
        assert_eq!(w.title, "Wash Trading Measures for Toy Markets");
        let fields = work_stub_fields(&w).unwrap();
        assert_eq!(fields.openalex.as_deref(), Some(w.id.as_str()));
        assert_eq!(fields.title, w.title);
        assert_eq!(fields.authors, w.authors);
        assert_eq!(Some(fields.year), w.publication_year);
        let expected = match &w.doi {
            Some(doi) => doi.url(),
            None => format!("https://openalex.org/{}", w.id),
        };
        assert_eq!(fields.url, expected);
        // No result with the title: the error names the candidates by id.
        let e = work_by_title(&client, "Another Title").unwrap_err();
        assert!(e.contains("openalex:W9000000011"), "{e}");
        server.join().unwrap();
        // A work without a year gives no stub.
        let mut undated = w.clone();
        undated.publication_year = None;
        let e = work_stub_fields(&undated).err().unwrap();
        assert!(e.contains("reports no year"), "{e}");
    }

    #[test]
    fn a_title_that_two_works_share_gives_no_stub() {
        let work = |id: &str, year: u32| {
            format!(
                r#"{{"id":"https://openalex.org/{id}","title":"Synthetic Widgets","publication_year":{year},"authorships":[]}}"#
            )
        };
        let body = format!(
            r#"{{"meta":{{"count":2}},"results":[{},{}]}}"#,
            work("W9000000021", 2020),
            work("W9000000022", 2021)
        );
        let (base, server) = http::serve(vec![http::response(
            "200 OK",
            &["Content-Type: application/json"],
            &body,
        )]);
        let endpoint = format!("{base}/works");
        let http = Http::new();
        let e = work_by_title(&openalex::Client::at(&http, &endpoint), "synthetic widgets")
            .unwrap_err();
        server.join().unwrap();
        assert!(
            e.starts_with("several OpenAlex works have the title"),
            "{e}"
        );
        assert!(
            e.contains("openalex:W9000000021") && e.contains("openalex:W9000000022"),
            "{e}"
        );
    }

    #[test]
    fn a_stub_whose_id_needs_romanising_is_not_written() {
        let (dir, config) = registered_project("stub-romanise");
        let fields = notes::StubFields {
            title: "論語集解".into(),
            authors: vec!["何晏".into()],
            year: 2012,
            year_comment: None,
            venue: String::new(),
            url: "https://openalex.org/W1".into(),
            openalex: Some("W1".into()),
        };
        let got = write_stub(&config, &config.notes, &fields, true);
        let listed: Vec<_> = std::fs::read_dir(&config.notes)
            .map(|d| d.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(
            got.as_ref().is_err_and(|e| e.contains("no Latin letters")),
            "{got:?}"
        );
        assert!(
            !listed
                .iter()
                .any(|n| n.to_string_lossy().contains("anonymous")),
            "{listed:?}"
        );
    }

    #[test]
    fn openalex_ids_are_no_other_reference() {
        // `fetch` and `stub` look for an OpenAlex id where `Ref::parse` fails.
        for input in ["openalex:W1", "W1", "https://openalex.org/W1"] {
            assert!(Ref::parse(input).is_err(), "{input}");
            assert_eq!(openalex::parse_id(input).as_deref(), Some("W1"), "{input}");
        }
    }

    #[test]
    fn stub_takes_a_reference_or_a_title() {
        let parse = |args: &[&str]| Cli::try_parse_from(args).map(|_| ());
        assert!(parse(&["papers", "stub", "openalex:W1"]).is_ok());
        assert!(parse(&["papers", "stub", "--title", "A Title"]).is_ok());
        assert!(parse(&["papers", "stub"]).is_err());
        assert!(parse(&["papers", "stub", "openalex:W1", "--title", "A Title"]).is_err());
    }

    #[test]
    fn search_max_accepts_hidden_limit_and_n_aliases() {
        use clap::CommandFactory;
        Cli::command().debug_assert();

        let parse_max = |args: &[&str]| match Cli::try_parse_from(args).map(|c| c.command) {
            Ok(Command::Search { max, .. }) => Ok(max),
            Ok(_) => panic!("expected Command::Search"),
            Err(e) => Err(e),
        };

        assert_eq!(
            parse_max(&["papers", "search", "q", "--max", "5"]).unwrap(),
            5
        );
        assert_eq!(
            parse_max(&["papers", "search", "q", "--limit", "5"]).unwrap(),
            5
        );
        assert_eq!(parse_max(&["papers", "search", "q", "-n", "5"]).unwrap(), 5);

        // Out-of-range values rejected through aliases identically to --max.
        assert!(parse_max(&["papers", "search", "q", "--limit", "0"]).is_err());
        assert!(parse_max(&["papers", "search", "q", "--limit", "201"]).is_err());
        assert!(parse_max(&["papers", "search", "q", "-n", "0"]).is_err());
        assert!(parse_max(&["papers", "search", "q", "-n", "201"]).is_err());

        // Combining an alias with --max is rejected.
        assert!(parse_max(&["papers", "search", "q", "--max", "5", "--limit", "5"]).is_err());
        assert!(parse_max(&["papers", "search", "q", "--max", "5", "-n", "5"]).is_err());

        // Hidden aliases do not alter `papers search -h` or `papers search --help`.
        let mut cmd = Cli::command();
        let search = cmd
            .find_subcommand_mut("search")
            .expect("search subcommand");
        for help in [
            search.render_help().to_string(),
            search.render_long_help().to_string(),
        ] {
            assert!(help.contains("      --max <MAX>"), "{help}");
            assert!(!help.contains("--limit"), "{help}");
            assert!(!help.contains(" -n"), "{help}");
            assert!(!help.contains("alias"), "{help}");
        }
    }

    #[test]
    fn search_repeated_429s_stay_within_max_wait_and_exit_nonzero() {
        let cli_default = Cli::try_parse_from(["papers", "search", "widgets"]).unwrap();
        assert_eq!(
            effective_max_wait(&cli_default),
            Some(http::DEFAULT_SEARCH_MAX_WAIT_S)
        );
        const { assert!(http::DEFAULT_SEARCH_MAX_WAIT_S < 120) };
        let cli_override =
            Cli::try_parse_from(["papers", "search", "widgets", "--max-wait", "15"]).unwrap();
        assert_eq!(effective_max_wait(&cli_override), Some(15));
        let cli_verify = Cli::try_parse_from(["papers", "verify"]).unwrap();
        assert_eq!(effective_max_wait(&cli_verify), None);
        let cli_verify_override =
            Cli::try_parse_from(["papers", "--max-wait", "30", "verify"]).unwrap();
        assert_eq!(effective_max_wait(&cli_verify_override), Some(30));

        let (dir, config) = registered_project("search-429-bound");
        let limited = || http::response("429 Too Many Requests", &["Retry-After: 1"], "");
        let (base, server) = http::serve(vec![limited(), limited()]);
        let endpoint = format!("{base}/api/query");
        let http = Http::new().with_max_wait(std::time::Duration::from_secs(2));
        let start = std::time::Instant::now();
        let err = search(
            &Client::at(&http, &endpoint),
            &config,
            ("widgets", "all:widgets", None),
            Sort::Submitted,
            10,
            serde_json::json!({"arxiv_query": "all:widgets"}),
            Output {
                log: false,
                ..QUIET
            },
        )
        .unwrap_err();
        let elapsed = start.elapsed();
        assert!(elapsed < std::time::Duration::from_secs(4), "{elapsed:?}");
        assert!(http::is_rate_limited(&err), "{err}");
        assert!(err.contains("rate-limited, re-run later"), "{err}");
        assert!(err.contains("--max-wait"), "{err}");
        assert_eq!(exit_code(Err(err)), ExitCode::from(2));
        assert_eq!(server.join().unwrap().len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cache_dir_override_and_no_log_write_nothing_under_project_root() {
        let dir =
            std::env::temp_dir().join(format!("papers-readonly-search-{}", std::process::id()));
        let ext_cache =
            std::env::temp_dir().join(format!("papers-readonly-ext-cache-{}", std::process::id()));
        let flag_cache =
            std::env::temp_dir().join(format!("papers-readonly-flag-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&ext_cache);
        let _ = std::fs::remove_dir_all(&flag_cache);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("research.toml"),
            "[papers]\ncache_dir = \".research/papers/cache\"\n",
        )
        .unwrap();

        let cli_plain = Cli::try_parse_from(["papers", "search", "--no-log", "widgets"]).unwrap();
        let cfg_env = load_config_in(&cli_plain, &dir, Some(ext_cache.as_os_str())).unwrap();
        assert_eq!(cfg_env.cache_dir, ext_cache);

        let cli_flag = Cli::try_parse_from([
            "papers",
            "search",
            "--no-log",
            "--cache-dir",
            flag_cache.to_str().unwrap(),
            "widgets",
        ])
        .unwrap();
        let cfg_flag = load_config_in(&cli_flag, &dir, Some(ext_cache.as_os_str())).unwrap();
        assert_eq!(cfg_flag.cache_dir, flag_cache);

        assert!(Cli::try_parse_from(["papers", "--cache-dir", "", "search", "widgets"]).is_err());
        let cfg_empty_env =
            load_config_in(&cli_plain, &dir, Some(std::ffi::OsStr::new(""))).unwrap();
        assert_eq!(cfg_empty_env.cache_dir, dir.join(".research/papers/cache"));

        // Search with --no-log writes nothing under the project root.
        let (base, server) = http::serve(vec![arxiv_feed()]);
        let endpoint = format!("{base}/api/query");
        let http = Http::new().with_cache(http::Cache {
            dir: cfg_flag.cache_dir.join("http"),
            refresh: false,
        });
        assert_eq!(
            search(
                &Client::at(&http, &endpoint),
                &cfg_flag,
                ("widgets", "all:widgets", None),
                Sort::Submitted,
                3,
                serde_json::json!({"arxiv_query": "all:widgets"}),
                Output {
                    log: false,
                    ..QUIET
                },
            ),
            Ok(true)
        );
        server.join().unwrap();
        let entries: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["research.toml"]);

        // A caching lookup (fetch --no-log) writes its cache only to the override dir.
        let (fetch_base, fetch_server) = http::serve(vec![arxiv_feed()]);
        let fetch_endpoint = format!("{fetch_base}/api/query");
        assert_eq!(
            fetch(
                &Client::at(&http, &fetch_endpoint),
                &http,
                &cfg_flag,
                &["2601.99901".to_owned()],
                Output {
                    log: false,
                    ..QUIET
                },
                false,
            ),
            Ok(true)
        );
        fetch_server.join().unwrap();
        assert!(flag_cache.join("http").is_dir());
        assert!(!dir.join(".research").exists());

        std::fs::remove_dir_all(&dir).unwrap();
        let _ = std::fs::remove_dir_all(&ext_cache);
        let _ = std::fs::remove_dir_all(&flag_cache);
    }

    #[test]
    fn cite_out_stages_atomically_and_cleans_up_temps_on_write_and_rename_errors() {
        let leftover_temps = |dir: &Path| -> Vec<String> {
            std::fs::read_dir(dir)
                .unwrap()
                .filter_map(Result::ok)
                .filter_map(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    (name.ends_with(".tmp") || name.contains(".papers-tmp-")).then_some(name)
                })
                .collect()
        };

        let (dir, config) = registered_project("cite-out-staging");
        let docs_dir = dir.join("docs");
        std::fs::create_dir_all(&docs_dir).unwrap();
        let doc_a = docs_dir.join("a.md");
        let doc_b = docs_dir.join("b.md");
        let doc_c = docs_dir.join("c.md");
        std::fs::write(&doc_a, "First [@87].\n").unwrap();
        std::fs::write(&doc_b, "Second [@87].\n").unwrap();
        std::fs::write(&doc_c, "Third [@87].\n").unwrap();

        let opts = |docs: Vec<PathBuf>, out: PathBuf| CiteOptions {
            docs,
            out: Some(out),
            patterns: Vec::new(),
            replace: None,
            style: cite::Style::Ipsj,
            json: false,
        };

        // Happy path: all outputs written with zero leftover temporary files.
        let out_ok = dir.join("out-ok");
        assert_eq!(
            cite_docs(
                &config,
                &opts(
                    vec![doc_a.clone(), doc_b.clone(), doc_c.clone()],
                    out_ok.clone()
                ),
            ),
            Ok(true)
        );
        assert_eq!(
            std::fs::read_to_string(out_ok.join("a.md")).unwrap(),
            "First [1].\n"
        );
        assert_eq!(
            std::fs::read_to_string(out_ok.join("b.md")).unwrap(),
            "Second [1].\n"
        );
        assert_eq!(
            std::fs::read_to_string(out_ok.join("c.md")).unwrap(),
            "Third [1].\n"
        );
        assert!(
            leftover_temps(&out_ok).is_empty(),
            "{:?}",
            leftover_temps(&out_ok)
        );

        // Rename failure on the middle file must clean up both its own temp file
        // and all remaining uncommitted staged temp files (c.md).
        let out_rename_err = dir.join("out-rename-err");
        std::fs::create_dir_all(out_rename_err.join("b.md")).unwrap();
        std::fs::write(out_rename_err.join("b.md/keep"), b"x").unwrap();
        let err = cite_docs(
            &config,
            &opts(
                vec![doc_a.clone(), doc_b.clone(), doc_c.clone()],
                out_rename_err.clone(),
            ),
        )
        .unwrap_err();
        assert!(err.contains("b.md"), "{err}");
        assert!(!out_rename_err.join("c.md").exists());
        assert!(
            leftover_temps(&out_rename_err).is_empty(),
            "rename failure must not leak staged temp files: {:?}",
            leftover_temps(&out_rename_err)
        );

        // Stage/write failure on the second file must clean up the already-staged
        // first file's temp file and leave zero outputs or temp files.
        let long_doc = docs_dir.join(format!("{}.md", "x".repeat(250)));
        if std::fs::write(&long_doc, "Long [@87].\n").is_ok() {
            let out_stage_err = dir.join("out-stage-err");
            let err = cite_docs(
                &config,
                &opts(vec![doc_a.clone(), long_doc.clone()], out_stage_err.clone()),
            )
            .unwrap_err();
            assert!(!err.is_empty());
            assert!(!out_stage_err.join("a.md").exists());
            assert!(
                leftover_temps(&out_stage_err).is_empty(),
                "stage failure must clean up earlier staged temp files: {:?}",
                leftover_temps(&out_stage_err)
            );
        }

        // Write failure in a read-only output directory leaves zero temp files.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let out_ro = dir.join("out-ro");
            std::fs::create_dir_all(&out_ro).unwrap();
            std::fs::set_permissions(&out_ro, std::fs::Permissions::from_mode(0o555)).unwrap();
            let ro_enforced = std::fs::write(out_ro.join(".probe"), b"").is_err();
            let outcome = if ro_enforced {
                Some(cite_docs(
                    &config,
                    &opts(vec![doc_a.clone()], out_ro.clone()),
                ))
            } else {
                let _ = std::fs::remove_file(out_ro.join(".probe"));
                None
            };
            std::fs::set_permissions(&out_ro, std::fs::Permissions::from_mode(0o755)).unwrap();
            if let Some(res) = outcome {
                let err = res.unwrap_err();
                assert!(!err.is_empty());
                assert!(
                    leftover_temps(&out_ro).is_empty(),
                    "{:?}",
                    leftover_temps(&out_ro)
                );
            }
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn record_text_updates_sidecar_atomically_and_preserves_existing_on_error() {
        let tmp_files = |dir: &Path| -> Vec<String> {
            std::fs::read_dir(dir)
                .unwrap()
                .filter_map(Result::ok)
                .filter_map(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    name.ends_with(".tmp").then_some(name)
                })
                .collect()
        };

        let (dir, config) = registered_project("record-text-atomic");
        let texts_dir = dir.join("texts");
        let text_file = texts_dir.join("87.txt");
        let sidecar = texts_dir.join("87.json");
        let sha = http::sha256_hex(b"the recorded text");

        // Initial sidecar present before `record_text` updates it.
        let initial = registry::Text {
            path: "texts/87.txt".into(),
            sha256: sha.clone(),
            origin: Some("https://example.org/old.pdf".into()),
            retrieved: None,
            extra: serde_json::Map::new(),
        };
        std::fs::write(
            &sidecar,
            format!("{}\n", serde_json::to_string(&initial).unwrap()),
        )
        .unwrap();

        // Atomic overwrite updates the sidecar with zero .tmp leftovers.
        let updated = registry::Text {
            path: "texts/87.txt".into(),
            sha256: sha.clone(),
            origin: Some("https://example.org/new.pdf".into()),
            retrieved: Some("2026-11-07T10:00:00Z".into()),
            extra: serde_json::Map::new(),
        };
        let (recorded, manifest) =
            record_text(&config, "87", updated.clone(), Some(&text_file), || {
                "missing".into()
            })
            .unwrap();
        assert_eq!(recorded, updated);
        assert_eq!(manifest.as_deref(), Some(sidecar.as_path()));
        let on_disk: registry::Text =
            serde_json::from_str(&std::fs::read_to_string(&sidecar).unwrap()).unwrap();
        assert_eq!(on_disk, updated);
        assert!(
            tmp_files(&texts_dir).is_empty(),
            "{:?}",
            tmp_files(&texts_dir)
        );

        // Staging failure in a read-only directory preserves the existing
        // sidecar and registry, and leaves zero .tmp leftovers.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let before_sidecar = std::fs::read_to_string(&sidecar).unwrap();
            let before_registry = std::fs::read_to_string(&config.registry).unwrap();
            let next = registry::Text {
                path: "texts/87.txt".into(),
                sha256: sha,
                origin: Some("https://example.org/failed.pdf".into()),
                retrieved: Some("2026-11-08T10:00:00Z".into()),
                extra: serde_json::Map::new(),
            };
            std::fs::set_permissions(&texts_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let ro_enforced = std::fs::write(texts_dir.join(".probe"), b"").is_err();
            let outcome = if ro_enforced {
                Some(record_text(&config, "87", next, Some(&text_file), || {
                    "missing".into()
                }))
            } else {
                let _ = std::fs::remove_file(texts_dir.join(".probe"));
                None
            };
            std::fs::set_permissions(&texts_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            if let Some(res) = outcome {
                let err = res.unwrap_err();
                assert!(err.contains("87.json"), "{err}");
                assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), before_sidecar);
                assert_eq!(
                    std::fs::read_to_string(&config.registry).unwrap(),
                    before_registry
                );
                assert!(
                    tmp_files(&texts_dir).is_empty(),
                    "{:?}",
                    tmp_files(&texts_dir)
                );
            }
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn record_pdfs_updates_existing_sidecar_atomically_and_preserves_on_error() {
        let tmp_files = |dir: &Path| -> Vec<String> {
            std::fs::read_dir(dir)
                .unwrap()
                .filter_map(Result::ok)
                .filter_map(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    name.ends_with(".tmp").then_some(name)
                })
                .collect()
        };

        let absent = pdf::tests::fake_program("absent");
        let pdf = tiny_pdf("Synthetic Atomic Recorded Paper");
        let (root, _) = unmarked_project("record-pdfs-atomic", "https://example.invalid/k.pdf");
        let dir = root.join("sources/text");
        let config = config::Config::load(None, &root).unwrap();

        std::fs::write(dir.join("k.pdf"), &pdf).unwrap();
        let plain = pdf::extract_text(pdf.as_bytes()).unwrap();
        let text = old_text(&root, "k", &plain, None);
        registry::update(&config.registry, |records| {
            records[0].texts.push(text.clone());
            Ok(())
        })
        .unwrap();
        let sidecar = dir.join("k.json");

        // Staging failure in a read-only directory preserves the existing
        // sidecar and registry, and leaves zero .tmp leftovers.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let before_sidecar = std::fs::read_to_string(&sidecar).unwrap();
            let before_registry = std::fs::read_to_string(&config.registry).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let ro_enforced = std::fs::write(dir.join(".probe"), b"").is_err();
            let outcome = if ro_enforced {
                Some(record_pdfs(&config, &dir, false, &absent))
            } else {
                let _ = std::fs::remove_file(dir.join(".probe"));
                None
            };
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            if let Some(res) = outcome {
                let err = res.unwrap_err();
                assert!(err.contains("k.json"), "{err}");
                assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), before_sidecar);
                assert_eq!(
                    std::fs::read_to_string(&config.registry).unwrap(),
                    before_registry
                );
                assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));
            }
        }

        // Atomic overwrite records pdf_sha256 in the existing sidecar with zero
        // .tmp leftovers.
        let found = record_pdfs(&config, &dir, false, &absent).unwrap();
        assert_eq!(found.recorded, ["k"]);
        let mut expected = text;
        expected.set_extraction(registry::Extraction::Plain);
        expected.set_pdf_sha256(http::sha256_hex(pdf.as_bytes()));
        assert_eq!(sidecar_of(&root), expected);
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));

        std::fs::remove_dir_all(&root).unwrap();
    }
}
