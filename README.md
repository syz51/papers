# papers

`papers` is a literature CLI for agent-driven research archives: it queries arXiv, Crossref, OpenAlex, Semantic Scholar, DBLP and CiNii Research, maintains a locked `rf.reference/1` registry, verifies metadata against primary indexes, extracts open-access full texts with SHA-256 manifests and structure sidecars, and exports BibTeX, CSL-JSON, or renumbered citations. Every network call goes through one cross-process rate-limited client with shared 429 cooldowns, 7-day lookup caching, credential redaction, and automatic arXiv OAI-PMH fallback.

```sh
$ papers fetch 2601.00001
registered: key 87 · depth full · A Synthetic Title
text: sources/text/87.txt
```

## Install

Download a prebuilt binary (Linux `x86_64`/`aarch64`, macOS Apple Silicon/Intel) and verify `SHA256SUMS` from [GitHub Releases](https://github.com/syz51/papers/releases), or install from source with Rust 1.89 or later:

```sh
cargo install --git https://github.com/syz51/papers --locked
```

From a local clone:

```sh
cargo install --path . --locked
```

> **Warning:** `papers` on `crates.io` is an unrelated crate — do not run `cargo install papers`.

Optional runtime helpers for `papers read`: Poppler's `pdftotext` (`--extraction layout` and plain-text fallback), [Docling](https://github.com/docling-project/docling) (`--extraction docling`), and Playwright's `chromium-headless-shell` or `PAPERS_CHROME` (browser retry on JS check pages).

## Quickstart

```sh
# Search an index and log the query to .research/papers/search.jsonl
papers search --source openalex "retrieval evaluation" --since 2024-01-01

# Create a paper note from the project template and rebuild the registry
papers stub 2601.00001 --write
papers registry build

# Check registry integrity and verify metadata against arXiv / Crossref / OpenAlex
papers registry check --format jsonl
papers verify --unverified --record

# Download an open-access PDF, extract text + structure sidecar, and record its SHA-256
papers read --key 12 --record --extraction layout

# Export BibTeX / CSL-JSON or number Markdown citations in order of first appearance
papers bib 12 --format csl-json
papers cite intro.md method.md --out build/
```

## Running in CI

```yaml
- name: Check reference registry
  run: |
    version="0.25.8"
    archive="papers-${version}-x86_64-unknown-linux-gnu.tar.gz"
    mkdir -p "$RUNNER_TEMP/papers"
    curl -fsSL -o "$RUNNER_TEMP/papers/${archive}" "https://github.com/syz51/papers/releases/download/v${version}/${archive}"
    curl -fsSL -o "$RUNNER_TEMP/papers/SHA256SUMS" "https://github.com/syz51/papers/releases/download/v${version}/SHA256SUMS"
    (cd "$RUNNER_TEMP/papers" && sha256sum --check --ignore-missing SHA256SUMS && tar -xzf "${archive}")
    "$RUNNER_TEMP/papers/papers-${version}-x86_64-unknown-linux-gnu/papers" registry check --format jsonl
```

## Core commands

Run `papers <command> --help` for all flags. Global options: `--config <PATH>`, `--papers <DIR>`, and `--refresh`. Paths printed by `papers` are relative to the project root (the directory holding `research.toml`).

| Command | What it does | Example |
| --- | --- | --- |
| `fetch` | Look up metadata by arXiv id, DOI, SSRN/NBER URL, OpenAlex id (`openalex:W…`), or `--title` | `papers fetch 2601.00001 10.1234/abc` |
| `search` | Search arXiv (default), OpenAlex, DBLP, Semantic Scholar, or CiNii Research | `papers search --source openalex "retrieval evaluation" --since 2024-01-01` |
| `seen` | Check whether a work is already in the registry, notes, or another git worktree's registry | `papers seen 10.1234/abc` |
| `next` | Print and reserve the next free numeric catalogue number across the default branch and all worktrees | `papers next --count 2` |
| `stub` | Print or `--write` a paper note from the project template | `papers stub 2601.00001 --write` |
| `registry build` | Parse a Markdown catalogue or paper notes into `references.jsonl`, preserving tool state | `papers registry build` |
| `registry check` | Check duplicates, ids, dates, parse issues, cross-worktree clashes, and stale derivatives (`rf.finding/1`) | `papers registry check --format jsonl` |
| `registry remove` | Delete registry entries whose key is no longer in the source (refuses keys still in the source) | `papers registry remove <key>` |
| `registry merge` | Three-way by-key merge of `rf.reference/1` registries for Git (`%O %A %B`) | `papers registry merge %O %A %B` |
| `registry attach` | Record a local text file in an entry's `texts` with its SHA-256 and manifest | `papers registry attach --key 12 --text sources/text/12.txt` |
| `registry record-pdfs` | Backfill `pdf_sha256` from saved PDFs without network requests | `papers registry record-pdfs --dry-run` |
| `registry abstracts` | Fill missing `abstract` fields from arXiv and OpenAlex by id | `papers registry abstracts --dry-run` |
| `setup` | Configure `.gitattributes` and Git merge driver rules for the registry and search log | `papers setup` |
| `verify` | Compare registry entries (or notes) against arXiv, Crossref, and OpenAlex | `papers verify --keys 12,40 --format jsonl` |
| `read` | Download an open-access PDF and extract text (`plain`, `layout`, or `docling`) | `papers read --key 12 --record --extraction layout` |
| `structure` | Write `rf.paper-structure/1` sidecars (pages, sections, references, citation edges, tables) | `papers structure --all` |
| `card` | Generate a quote-checked `rf.paper-card/1` (off unless `[papers] cards = true`) | `papers card --key 12` |
| `refs` / `cited-by` | Traverse citation graphs via OpenAlex (fallback: Semantic Scholar) | `papers cited-by 10.1234/abc --since 2025-01-01 --sort date` |
| `bib` | Export registry entries as BibTeX or CSL-JSON | `papers bib 12 40 --format csl-json` |
| `cite` | Number Markdown citations by first appearance and print the reference list | `papers cite intro.md method.md --out build/` |
| `config` | Print the resolved configuration | `papers config --json` |

## Merging across branches

Parallel branches or worktrees that add paper notes, attach texts, or log searches otherwise conflict on `references.jsonl` and `.research/papers/search.jsonl` (and resolving a registry conflict by taking one side and rerunning `papers registry build` loses the other branch's `texts[]`). Before appending new numbered catalogue entries in a worktree, check `papers seen <doi|arxiv>` (which scans other worktrees' registries too) and reserve numbers with `papers next` (which skips keys on the default branch, in every `git worktree list` checkout, and in `.research/papers/reserved-keys.json`). `papers registry check` also flags DOIs, arXiv ids, and key-title clashes against other worktrees. `papers` also provides two Git merge rules:

- **Reference registry (`[papers] registry`):** custom merge driver `merge=papers-registry` (`papers registry merge %O %A %B`), which merges entries three-way by key, keeps the union of `texts[]` by path, combines field edits on the same key, and emits conflict markers only on irreconcilable scalar conflicts.
- **Search log (`[papers] search_log`):** Git's built-in `merge=union`, which keeps every line from both branches of the append-only log.

To enable both rules in a repository, run `papers setup` and commit `.gitattributes`:

```sh
# In a project repository: updates .gitattributes for [papers] registry and
# [papers] search_log and registers the merge driver in local .git/config.
papers setup

# Optional, once per machine: register the merge driver in ~/.gitconfig so
# fresh clones that already track .gitattributes use it automatically.
papers setup --global
```

`papers setup` writes the configured paths to `.gitattributes` (for the defaults: `/references.jsonl merge=papers-registry` and `.research/papers/search.jsonl merge=union`) and sets `merge.papers-registry.driver = papers registry merge %O %A %B`. See [docs/commands.md](docs/commands.md#registry-merge) for full merge semantics.

## Exit codes

| Code | Meaning |
| --- | --- |
| `0` | Success. For `seen`, the work is in the archive. For `registry merge`, the merge was clean. |
| `1` | A finding at error severity (`registry check`, `verify`, a parse issue in `registry build`, or `cite` with an unknown key), a refusal in `registry remove` (key still in source), or a merge conflict in `registry merge`. For `card`, the card kept under 80% of its items and was not stored. For `seen`, the work is not in the archive. |
| `2` | Usage error, I/O error, or a failed lookup. |

## Documentation

| Document | Covers |
| --- | --- |
| [docs/commands.md](docs/commands.md) | Full subcommand details: registered-first output, `registry build`/`check`/`remove`/`record-pdfs`/`abstracts`, `verify` rules, `read` & Docling second text, `card`, `bib`, and `cite` |
| [docs/configuration.md](docs/configuration.md) | `research.toml` keys and defaults, environment variables, HTTP lookup cache, and turning cards off |
| [docs/schemas.md](docs/schemas.md) | `rf.reference/1`, `rf.paper-structure/1`, `rf.paper-card/1`, and `rf.papers-search/1` |
| [docs/sources-and-citations.md](docs/sources-and-citations.md) | Network client, cross-process 429 cooldowns, arXiv OAI-PMH fallback, provider rate limits, and `ipsj` citation style |
| [docs/interfaces.md](docs/interfaces.md) | Normative cross-tool output and sidecar contracts |

## Development

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

Tests use synthetic records and public metadata fixtures only and make no network requests (a shell script stands in for Docling and `agy`). Every pull request that changes the tool's behaviour raises the version in `Cargo.toml` and `Cargo.lock`. See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md).

## Licence

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT licence](LICENSE-MIT), at your option.
