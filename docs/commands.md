# Commands

Paths that `papers` prints (a result's `note`, a written stub, and registry `texts`) are relative to the project root, the directory holding `research.toml`.

`papers <command> --help` lists every option. The global options are:

- `--config <PATH>`: use this `research.toml`.
- `--papers <DIR>`: the notes directory.
- `--cache-dir <DIR>`: HTTP response cache directory (overrides `PAPERS_CACHE_DIR` and `[papers] cache_dir`).
- `--max-wait <SECONDS>`: maximum seconds to wait on rate limits, retries, and slow requests (default: `90` for `search`, unlimited for other commands).
- `--refresh`: ignore cached API responses, and fetch a registered paper too.

## Subcommand reference

| Command | What it does | Example |
| --- | --- | --- |
| `fetch` | Metadata and abstract for arXiv ids, DOIs, SSRN/NBER URLs, OpenAlex work ids (`openalex:W…`), or `--title` | `papers fetch 2601.00001 10.1234/abc` |
| `search` | Search arXiv (default), OpenAlex, DBLP, Semantic Scholar, or CiNii Research | `papers search --source openalex "retrieval evaluation" --since 2024-01-01` |
| `seen` | Is a work already in the registry, notes, or another git worktree's registry? Prints matching keys (resolving unmatched arXiv ids via arXiv metadata) | `papers seen 10.1234/abc` |
| `next` | Print and reserve the next free numeric catalogue reference number across this checkout, the default branch, and every other `git worktree list` checkout | `papers next --count 2` |
| `registry build` | Parse the catalogue or notes into the registry, keeping tool-added state | `papers registry build` |
| `registry check` | Duplicates, missing ids, bad dates, parse problems, as `rf.finding/1` | `papers registry check --format jsonl` |
| `registry remove` | Delete registry entries whose key is no longer in the source (refuses keys still in the source) | `papers registry remove <key>` |
| `registry merge` | Three-way by-key merge of `rf.reference/1` registries (`%O %A %B`) for Git | `papers registry merge %O %A %B` |
| `registry attach` | Record a text file already in the project in an entry's `texts`, with its sha256, and update its manifest | `papers registry attach --key 12 --text sources/text/12.txt --origin <url> --extraction layout` |
| `registry record-pdfs` | Record `pdf_sha256` for texts saved before `read` recorded it, when the saved PDF reproduces the text; no network request | `papers registry record-pdfs --dry-run` |
| `registry abstracts` | Fill the `abstract` field of entries that have none, from arXiv and OpenAlex by id; no PDF download | `papers registry abstracts --dry-run` |
| `setup` | Write `.gitattributes` merge rules and register the `papers-registry` Git merge driver | `papers setup` |
| `card` | Make a paper card (`rf.paper-card/1`) from an entry's local text with one headless model call (default: Gemini 4 Neon via official Antigravity CLI `agy`); keep only items whose quotes check. Off unless `[papers] cards = true` | `papers card --key 12` |
| `structure` | Write the `rf.paper-structure/1` sidecar of texts: pages, section spans, the reference list, the registry entries it cites and Markdown tables | `papers structure --all` |
| `verify` | Compare registry entries (or notes) with arXiv, Crossref, OpenAlex | `papers verify --keys 12,40 --format jsonl` |
| `read` | Download an open-access PDF and extract its text (plain or layout), with a sha256 manifest; or convert the saved PDF with Docling as a second text | `papers read --key 12 --record --extraction layout` |
| `refs` | Works a paper cites (OpenAlex, else Semantic Scholar, else a registered paper's local text); takes a paper id, a registry key, or `--key <KEY>` | `papers refs 2601.00001 --max 50` |
| `cited-by` | Works citing a paper (`--since`, `--sort date\|cited`) | `papers cited-by 10.1234/abc --since 2025-01-01 --sort date` |
| `bib` | Export registry entries as BibTeX or CSL-JSON | `papers bib 12 40 --format csl-json` |
| `cite` | Number citations in Markdown by first appearance and print the reference list | `papers cite intro.md method.md --out build/` |
| `stub` | Print, or `--write`, a paper note from the archive's template, for an arXiv id, a DOI, an OpenAlex work id (`openalex:W…`), or `--title` | `papers stub 2601.00001 --write` |
| `config` | Show the resolved configuration | `papers config --json` |

## Registered papers first

`fetch`, `read` and `search` report a paper that the registry already holds before anything else, so that nobody fetches or reads it twice. [interfaces.md](interfaces.md#registered-papers-first) defines the exact lines.

- `papers fetch <ref>` for a registered paper prints its key, depth, title and each recorded text path, makes no request, and exits 0. `--refresh` fetches the metadata too. For fetched papers, text output includes the abstract by default (`--no-abstract` omits it; `--json` always includes `abstract`).

  ```text
  registered: key 87 · depth full · A Synthetic Title
  text: sources/text/87.txt
  ```

- `papers seen <ref>` checks the registry and notes locally and every other `git worktree list` checkout's registry (`doi`, `arxiv`, `openalex`, `url`, or `title`). Matches registered in another worktree are printed with origin `worktree:<branch>` (and `"branch": "<branch>"` in `--json`); worktree hits on a key already matched in the local registry are suppressed so shared history does not repeat. A worktree whose registry is missing or unreadable is skipped with a notice on stderr. When an arXiv id (or `10.48550/arXiv.<id>` DOI) has no direct match, `seen` fetches the paper's arXiv metadata (cached for 7 days, with OAI-PMH fallback) and matches by its journal DOI (`arxiv->doi`) or normalized title (`arxiv->title`).

- `papers read <ref>` prints the same block. When a recorded text still has its recorded sha256, `read` prints its path and manifest and downloads nothing (if `--out` was passed, it notes that `--out` was not used and names the recorded text path). `--force` downloads.
- `papers fetch` and `papers stub` take an OpenAlex work id as `openalex:W2345273518`, as its `https://openalex.org/…` URL, or as a bare `W2345273518`, for a work that has no DOI or arXiv id. `papers stub --title "<title>"` takes the OpenAlex work whose title is equal after normalisation; when none is, it lists the closest works by id and writes nothing. When several works have that title, it lists them too. Such a stub holds the id in an `openalex` line, and its `url` is the DOI, else the OpenAlex page. When the first author's name or the title has no Latin letters, the stub's `id` line carries a TODO, because the note id needs a romanisation by hand; `--write` then refuses, so print the stub and save it under the id you choose.
- `papers search`, `refs` and `cited-by` start each result that the archive holds with `seen: key 87`. They match by DOI, arXiv id, OpenAlex id, URL and normalised title.
- `papers refs` accepts a registry key (as `--key <KEY>` or a positional key) and `--source local`. For a registry key, or when OpenAlex and Semantic Scholar both return no references for a registered paper, `refs` reads the structure sidecar's reference list (building it first if missing or stale), prints each entry with `local:<path>:<lines>` and the same `seen:` marking, and names the local text on stderr. When OpenAlex answers with 0 references or citing works and Semantic Scholar cannot be tried (no DOI or arXiv id) or has no record of the paper, `refs` (after any local text fallback) and `cited-by` print the 0-count summary naming the skipped or missing source on stderr and exit 0; missing works and failed requests still exit 2.
- `papers search` prints the time and result count of the last run of the same search, from the search log, on stderr. The same search has the same source, query and `--since`, and for arXiv the same `--category`: `papers: searched before: last run 2026-11-07T03:00:00Z, 20 results (1 run of this arxiv query in .research/papers/search.jsonl)`.
- `papers search` on arXiv AND-s plain words. When such a search of two or more words finds nothing, it says so on stderr and names the retries: fewer words, `ti:`/`abs:` field syntax, or `--source openalex` (with `--since` or `--category`, it names those filters too).
- `papers search` bounds its total retry, cooldown, throttle, and request wait to 90 seconds by default (`--max-wait <SECONDS>` overrides it, and also works on other commands). When a rate limit or retry would exceed that limit, `papers` exits 2 with a message saying it is rate-limited and to re-run later. When an arXiv search page returns 0 results after an HTTP 429 retry, `papers` retries that page once within the wait bound; if it is still 0, it warns on stderr that the zero may be false, skips logging the run, and exits 1. Pass `--no-log` with `--cache-dir <DIR>` or `PAPERS_CACHE_DIR` to keep `papers` from writing inside a repository checkout.

## `next`

`papers next [--count N] [--peek] [--catalogue <path>] [--registry <path>]` prints the next free numeric catalogue reference number (`max + 1`, or `1` when none exists yet) across:

- this checkout's registry and catalogue (when configured),
- the default branch (and its `origin/` or local counterpart when distinct),
- every other checkout listed by `git worktree list` (skipping any worktree whose registry file is missing or unreadable with a notice on stderr, not an error), and
- numbers previously reserved in the main checkout's ignored state directory (`<state_dir>/papers/reserved-keys.json`).

By default `papers next` acquires an exclusive lock on `reserved-keys.json.lock` in the main checkout's state directory, records the highest returned number, and prints the reserved number(s), one per line, so concurrent worktrees do not take the same key even before writing to the catalogue or registry. Pass `--count N` (1–1000) to reserve `N` consecutive numbers at once, or `--peek` to print the next free number(s) without recording a reservation.

## `registry build`

`registry build` reads one of two sources into the [`rf.reference/1`](schemas.md#the-registry-rfreference1) registry:

- **A catalogue.** A numbered Markdown file with one `## Reference N` section per work. The entry line reads `[N] Authors. **Title**. Venue … [Original](url). Accessed <date>.`
  An entry's reading depth comes from a line `Inspection depth: <level>`, where the level is one of `metadata`, `abstract`, `method`, `full`, `artifact` or `reproduced`. That line wins over any prose in the entry. Without one, the depth comes from `Inspection:` lines that name exactly one level in plain words, such as "abstract only" or "read in full"; when they name none or several, it stays `null`. `Inspection depth: unknown` followed by a reason, such as `Inspection depth: unknown. Reason: only a historical record is kept.`, records that the depth is not known: the depth is `null` and nothing is reported. The reason starts with the word `Reason`, in any letter case, and has words after it; a note in parentheses, such as a date, may follow the label. Other text after `unknown`, as in `unknown; abstract only`, contradicts it: the line gives no level and is reported as `depth-unparsed`. To record a level, write `Inspection depth: <level>`. Any other entry left with a `null` depth is reported as `depth-missing`, unless it is a duplicate of another entry.
- **Notes.** One Markdown file per paper, with YAML frontmatter.
  An entry's reading depth comes from the note's `status`: `read` gives `method` and `skimmed` gives `abstract`. `read` does not give `full`, because the status does not show that the whole text was read. `[papers] status_depth` replaces these values or maps other statuses. A `depth` field in the frontmatter wins over the status. It must be one of `metadata`, `abstract`, `method`, `full`, `artifact` or `reproduced`; otherwise the parse issue `depth-invalid` is reported and the entry keeps the depth already in the registry. A note with another status or no status keeps the depth already in the registry, or `null`.

Every value comes from the text. When the text does not settle a value, it stays `null` and is reported as a parse issue. `registry build` prints each parse issue at error severity as `file:line: rule key: message`. It still writes the registry, so one bad entry does not hold back the others, and then exits 1. When an entry's main text cannot be read (`entry-missing`, `frontmatter-invalid`), each field the text no longer gives keeps its recorded value. Values the text still gives, such as a section's labelled lines, are updated. Warnings alone leave the exit code at 0. `--dry-run` reports the same issues and exit code without writing. A rebuild keeps tool-added state (`texts`, `verified`, and fields `papers` does not know) and warns about keys that have disappeared (naming `papers registry remove`). Keys are never renumbered.

Every write (`registry build`, `registry remove`, `registry attach`, `registry record-pdfs`, `registry abstracts`, `verify --record`, `read --record`) takes an exclusive lock on `<registry>.lock` next to the registry, reads the registry afresh, applies its change, and replaces the file atomically. Long runs apply their results at the end, so concurrent runs do not overwrite each other's changes. The lock file holds no data; keep it out of version control.

## `registry remove`

`papers registry remove <key>... [--from catalogue|notes] [--catalogue <path>] [--registry <path>] [--dry-run]` deletes one or more entries whose keys are no longer given by the source (notes or catalogue), leaving every other entry and its `texts` unchanged.

- If any named key is still present in the source, `registry remove` refuses with exit 1 and a message on stderr and writes nothing; delete or rename the note or catalogue section first.
- If a named key is not in the registry, it exits 2 and writes nothing.
- `--dry-run` prints what would be removed without writing.
- Files on disk (saved texts, PDFs, manifests, cards) are not deleted.

## `registry check` rules

| Rule | Severity | Meaning |
| --- | --- | --- |
| `duplicate-doi`, `duplicate-arxiv`, `duplicate-url`, `duplicate-title` | warn; info when annotated | Keys share a DOI, an arXiv id (any version), a normalized URL, or a normalized title plus first-author surname. arXiv ids and DOIs also come from arxiv.org, doi.org, SSRN and NBER URLs, and an arXiv DOI (`10.48550/arXiv.<id>`) counts as the arXiv id; such URLs are not compared as URLs. |
| `duplicate-target-missing` | error | `duplicate_of` names a key the registry lacks. |
| `duplicate-cycle` | error | Following `duplicate_of` from a key comes back to it, such as `1 → 2 → 1`. It is reported once, at the cycle's least key. |
| `duplicate-chain` | warn | `duplicate_of` names a key that is itself a duplicate. The message names the key the chain ends at, which `duplicate_of` should name. |
| `verified-mismatch` | warn | `verify --record` recorded `mismatch` or `not-found` in `verified.status`; `match` and `manual` give no finding. Check the entry, then run `verify --keys <key> --record` again. |
| `malformed-doi` | warn | The `doi` does not parse as a DOI, or ends in a character other than an ASCII letter, an ASCII digit or `)`, such as a stray backtick. A few valid DOIs, such as old SICI DOIs ending in `#`, also get it. |
| `year-id-mismatch` | warn | The entry's `year` differs widely from a year embedded in its DOI (`> 10` years) or arXiv id (`> 10` years earlier or `> 15` years later), catching stale or misparsed years such as a page number read as a publication year. |
| `no-identifier` | warn | The entry has no DOI, arXiv id or URL. |
| `malformed-date` | error (warn for reported dates) | An access date, a reported date, `checked` or `verified.at` is not a calendar date. |
| `invalid-value` | error | `type` or `depth` is outside the `rf.reference/1` vocabulary, `verified.status` is not `match`, `mismatch`, `not-found` or `manual`, or `ids.openalex` is not an OpenAlex work id. |
| `key-mismatch` | error | The heading number and the `[N]` entry number differ, or a note's id and its file name differ. |
| `text-sha256-conflict` | error | Two or more `texts[]` records share a normalized relative path (such as `./a//b.txt` and `a/b.txt`) with distinct non-empty `sha256` hashes (compared ASCII case-insensitively). |
| `key-missing-from-source` | warn | A registry key is no longer in the source. |
| `registry-stale` | warn | The registry differs from a fresh parse of the source. |
| `derivative-stale` | warn | A file made from a text or PDF records an input sha256 that the input no longer has: a structure sidecar whose text changed, a Docling text whose `<name>.pdf` changed, or a paper card whose text changed. The message names the command that makes it again. Inputs that are not in the checkout, such as git-ignored texts in a worktree, are skipped. |
| `worktree-duplicate-doi`, `worktree-duplicate-arxiv` | warn | Another `git worktree list` checkout's registry already registers the same DOI or arXiv id under a different key (not already duplicated locally or annotated via `duplicate_of`). The finding names the other worktree's branch. |
| `worktree-key-conflict` | warn | Another `git worktree list` checkout's registry uses the same key for a different normalized title. The finding names the other worktree's branch. |

Worktrees whose registry file is missing or unreadable are skipped with a notice on stderr rather than failing `registry check`.

These parse issues are also reported:

| Rule | Severity | Meaning |
| --- | --- | --- |
| `entry-unnumbered` | warn | The section has no `[N]` line, so its first paragraph was read instead. |
| `entry-missing` | error | The section has no entry line at all. Fields only the entry line gave keep their recorded values. |
| `duplicate-key` | error | Two sections share a number. |
| `duplicate-annotation-conflict` | error | An entry's duplicate annotations name different keys. |
| `ambiguous-id` | info | The entry names several DOIs or arXiv ids, so none is recorded. |
| `authors-unparsed` | info | The author text does not split into names unambiguously. |
| `depth-unparsed` | warn | An `Inspection depth:` line names a single word outside the vocabulary, or says `unknown` and then gives text that is not a `Reason`; that line gives no level. Two `Inspection depth: <level>` lines that name different levels also leave the depth `null`. A longer value that does not start with `unknown` is read as prose. |
| `depth-missing` | warn | A catalogue entry that is not a duplicate has no depth and does not state `Inspection depth: unknown. Reason: …`. It is reported at a bare `Inspection depth: unknown` line or a `Reason` without text, or else at the heading. Notes are not checked: a note's depth comes from its status. |
| `frontmatter-invalid` | error | A note's frontmatter does not parse. The entry keeps its recorded values. |
| `depth-invalid` | error | A note's `depth` field is outside the vocabulary. The entry keeps the depth already in the registry. |

## `verify` rules

`verify` checks every registry entry, or the notes when there is no registry. Use `--keys`, `--unverified` or `--limit` to choose fewer. Responses are cached, so a rerun costs no requests. `--record` writes `verified{at, against, status}` back to the registry: `at` is the date, `against` the index (or `note` for a hand check), and `status` is `match`, `mismatch`, `not-found` or `manual`. `manual` is recorded for an entry without a DOI or arXiv id whose note has a `checked` date: `verify` reports `verify-manual` and makes no title search for it. Only `verify --record` sets the field, and `registry build` keeps it while the checked metadata is unchanged. `registry check` checks its values and reports a recorded `mismatch` or `not-found` as `verified-mismatch`. An entry never checked has `verified: null`. An entry whose only DOI is an arXiv DOI is checked against arXiv. An entry with neither a title nor authors is skipped: there is nothing to compare, so it is never recorded as a match.

Withdrawal and retraction findings are notices about the work, not metadata differences: they leave `verified.status` as `match`. The registry has no field for them; each `verify` run reports them again. Only a paper with more than one arXiv version can have a withdrawn version, so `verify` reads the version history (one request to `oaipmh.arxiv.org`, cached like the others) only for those papers.

| Rule | Severity | Meaning |
| --- | --- | --- |
| `verify-title` | error | No source title equals ours; case, accents and punctuation are ignored. |
| `verify-first-author` | error | Our first author lacks the source's first surname. |
| `verify-author-script` | info | Our first author's name and the source's surname are in different scripts: one in Latin letters and one not, such as a name in Chinese characters against a romanised name. The two names are not compared, and the entry can still be a `match`; for an entry found by title search, the match then rests on the title, the year and the number of authors. Add the source's spelling to `author_variants` to compare the names. |
| `verify-author-count` | error | The author counts differ. Skipped for "et al." lists. |
| `verify-year` | error | For notes: not the arXiv v1 year, or after the earliest Crossref/OpenAlex date. For the registry: outside the years the source reports. |
| `verify-venue` | warn | Our venue does not name the source's journal. Journal articles only. |
| `verify-withdrawn` | warn | arXiv withdrew a version of the paper, such as `arXiv v2 withdrawn 2025-11-12; ours pins v1`. arXiv's OAI-PMH version history marks it; the Atom API does not. Or the arXiv comment says the paper is withdrawn. |
| `verify-retracted` | warn | Crossref lists a retraction, withdrawal or removal notice for the DOI (`updated-by`), from the publisher or Retraction Watch. |
| `verify-notice` | warn | The DOI is itself a notice, such as a retraction (`update-to`). Cite the work it changes. |
| `verify-updated` | info | Crossref lists another notice for the DOI, such as a correction or an expression of concern. |
| `verify-not-found` | error (warn for title searches) | The source has no record for our identifier. |
| `verify-failed` | error | A lookup failed, including the arXiv version history; the run exits 2. |
| `verify-manual` | info | No index lists the work, and a note's `checked` date records a hand check. `registry build` copies the date into the entry's `checked` field, so the rule holds for registry entries too. |
| `verify-skipped` | info | There is nothing to look up or compare: a duplicate, a non-paper without a DOI or arXiv id, or an entry with neither title nor authors. |

A note's frontmatter can set two more registry fields. `type` gives the entry's `type` (`paper`, `dataset`, `software`, `web`, `standard` or `other`); a note without it is a `paper`. `openalex` gives `ids.openalex`, written as `W…`, `openalex:W…` or the work's URL. `registry check` reports another `type`, or an `openalex` value that is no work id, as `invalid-value`. A note's own `kind` field is not read. A note's `openalex` value replaces the recorded one. A note without the field keeps a recorded work id, which another tool may have added; a recorded value that is no work id is dropped at the next build.

When an index's metadata is wrong rather than the note, record why in the note's frontmatter instead of copying the error: `former_titles` lists earlier titles an index may still show, `author_variants` lists other spellings of the first author that an index uses (for example a name arXiv lists with a letter missing; `papers registry build` copies it into the registry), and `checked: <date>` marks a work no index lists whose metadata was confirmed by hand. `former_titles` and `author_variants` take a list or a single string.

## `read`

`papers read <ref>`, `papers read --key <key>`, `papers read <ref> --key <key>`, or `papers read --file <path> [--origin <url>] [--key <key>]` downloads an open-access PDF (or copies a local PDF) into `--out` and extracts its text. Without `--out`, the directory is that of the texts of the paper's registry entry (the one `--key` names, else the first that lists the reference), else the directory that holds most of the registry's texts, else `<root>/sources/text`. A project that keeps its texts in `docs/research/sources/text` needs no `--out`. With `--key`, files are named after the key, unless the entry's only plain or layout text in that directory has another name and no file named after the key is there. Then `--extraction docling` names its files after that text: `coral.txt` gives `coral.pdf` and `coral.docling.md`. A plain or layout read does so only when `coral.json`, the manifest `read` writes, is there, so it never overwrites a text attached by hand. The last stdout line is the manifest `{path, sha256, origin, retrieved, extraction, pdf_sha256}`, and a `<name>.json` sidecar keeps a copy. `read` also writes the text's [structure sidecar](schemas.md#structure-sidecars-rfpaper-structure1) and prints `structure: <path>` before the manifest. The sha256 is of the text file, `retrieved` is the UTC time of the download (RFC 3339), `extraction` is the extraction mode, and `pdf_sha256` is the sha256 of the PDF, which is saved as `<name>.pdf` beside the text. Texts attached by hand have no `retrieved` unless `--retrieved` gives one.

`--extraction` chooses how the text is extracted:

- `plain`, the default, gives the text in reading order, as described below.
- `layout` runs `pdftotext -layout`, which keeps columns and table alignment. It needs Poppler's `pdftotext` on `PATH`; without it, `read` stops with an error before it downloads or extracts anything. When `pdftotext` fails on the PDF, the PDF is kept and no text is written. There is no fallback to `pdf-extract`.
- `docling` converts the PDF with [Docling](#docling-a-second-text) into a second text, `<name>.docling.md`. The plain or layout text stays as it is.

Write order: a plain or layout text is first written to a per-process unique sibling temporary file (`<name>.txt.<pid>.<seq>.tmp`). `read` then records it in the registry (with `--record`), writes the `<name>.json` manifest, and only then renames the text into place. When a step fails, the steps before it are undone, as for a [Docling text](#docling-a-second-text): a reader never finds a new text without its record.

Before a text is written and hashed, `read` drops the C0 control characters that an extractor can emit, such as NUL (U+0000) from duplicated glyph runs; `grep` treats a file with NUL as binary and prints no match. Tab, newline and form feed (U+000C, a page end) stay. Texts written by `papers` before 0.12.2 keep their bytes and recorded sha256, because quote checks match against them; search those with `grep -a`, or extract them again with `--force --record`, which records the new sha256.

Without `--extraction`, `read` uses the mode recorded for the text it would replace: the stored text that still has its recorded hash, else a text recorded at the same path in the sidecar or the registry entry. So a layout text stays layout when it is extracted again. Other texts of the entry do not set the mode. In plain mode the text comes from the `pdf-extract` crate. When it fails, panics or finds no text, `papers read` runs Poppler's `pdftotext` on the saved PDF, if it is on `PATH`. It also runs `pdftotext` when the paper's title is missing from `pdf-extract`'s text, as when that text is garbled. It then keeps `pdftotext`'s text only if that text contains the title; otherwise it keeps `pdf-extract`'s text and prints the title warning. A `pdftotext` run that takes longer than 60 seconds, or prints more than 64 MiB, is stopped and reported. The `text:` line names the extractor that produced the text. When neither extractor gives text, the PDF is kept, no text is written, and the `text:` line gives both reasons, such as `pdftotext is not on PATH`.

`<ref>` can also be the http(s) URL of a PDF or of a landing page, for open copies that have no arXiv id or DOI, such as a central bank's bulletin or a university repository's file:

- A URL ending in `.pdf` is downloaded directly.
- Any other URL is read as a landing page. Its `citation_pdf_url` meta tag and same-host PDF links are tried in order.
- OSF landing pages (`osf.io/<id>`, `osf.io/preprints/<provider>/<id>`) and OSF DOIs (`10.<reg>/osf.io/<id>`, including versioned ids such as `2dxu5_v1`) also try `https://osf.io/download/<id>/`; non-PDF OSF nodes returning HTML or an error are skipped cleanly.
- A same-host PDF link can be any of the site's PDFs, such as a help sheet. So a PDF from such a link is taken only when the text of its first page holds the paper's title (from `pdf-extract`, else from `pdftotext`). The `citation_pdf_url` PDF needs no such check. When the title is unknown, as for a URL read without `--key` before a DOI names it, every PDF is taken. The browser retry checks such links the same way. When the only PDFs found are linked ones without the title, `read` fails with an error that names their URLs and saves nothing.
- The files are named after the URL's host and last path segment, plus 8 hex digits of its hash, such as `bis.org_bisbull90_1a2b3c4d`.
- When the landing page names a DOI in its metadata (`citation_doi`, `dc.identifier`, `prism.doi`), the DOI's own open-access locations are tried next, then other versions with the same title. This happens only when the page and its links yield no PDF, including after the browser retry described below.
- The manifest's `origin` is the URL the PDF came from.
- A reply counts as a PDF when its body starts with `%PDF-` and its content type names PDF, is a plain-download type such as `application/octet-stream`, or is missing. Some journal sites send their open PDFs as `application/octet-stream`. A reply of such a type with another body is skipped with `not a PDF (content type …)`.

Running it again skips the download when the stored text still has the recorded hash. `--force` downloads anyway, and extracts in the recorded mode. An explicit `--extraction` that differs from the stored text's mode extracts the text again; this is the only way `read` replaces a layout text with plain text. When the stored text's record, in its sidecar or the registry entry, has a `pdf_sha256` and `<name>.pdf` in `--out` still has it, `read` extracts from that PDF and makes no network request; the manifest keeps the PDF's `origin` and `retrieved`. Without `--key`, there is then no title for plain mode's title check. Otherwise, as for manifests written before `papers` recorded `pdf_sha256`, it downloads the PDF again; [`registry record-pdfs`](#registry-record-pdfs) records `pdf_sha256` for those manifests when the saved PDF reproduces the text. Either way it says which. An explicit mode that matches a stored text without a recorded mode (plain) is recorded for it. `--record` (with `--key`) adds the manifest to the entry's `texts`.

With `--key`, an explicit `<ref>` is read instead of the entry's own arXiv id, DOI or URL; the files are still named for the entry and the title check uses its title. Such a read always downloads `<ref>`, as `--force` does, so a stored text does not answer it. So `papers read <URL> --key <key> --record` replaces the entry's text with the PDF at a URL you checked, in one command; `--force` may be given too. The text keeps its path and place in the entry's `texts`.

For a PDF already saved locally (such as a purchased copy or an attachment), `papers read --file <path> [--origin <url>] [--key <key>] [--record]` (alias `--pdf`) copies the PDF into `--out`, extracts its text in the chosen mode (`plain`, `layout`, or `docling`), writes the manifest and structure sidecar, and records `pdf_sha256` and `origin` without making any network request. With `--key`, the entry does not need a DOI, arXiv id, or URL.

On every extraction mode (`plain`, `layout`, and `docling`), `read` prints `warning:` lines when:

- The PDF carries a `GlyphLessFont` or invisible-text (`3 Tr`) layer, noting that the extracted text is OCR of unknown quality.
- The extracted text contains Unicode private-use code points (unmapped font glyphs), reporting their count.

### Attaching a local text (`registry attach`)

For a text obtained another way (by hand, or listed in an existing manifest), `papers registry attach --key <key> --text <path> [--origin <url>] [--retrieved <time>] [--extraction plain|layout|docling]` records it the same way:

- The file must be non-empty UTF-8 text, and its path must be inside the project root. The path is taken as written, after `.` and `..` are removed. It is inside the project when one of its directories is the project root, under any name.
- Directories below the root may be symlinks. A `sources` directory linked to shared storage is accepted, and the text is recorded under its path in the project.
- A symlinked file must point into the project or into its own directory; a link to a file elsewhere is refused. A `..` after a symlinked directory is refused when it leads to another file than the path without it.
- A text already recorded at that path is replaced. It keeps the replaced text's origin when `--origin` is not given.
- When the file is unchanged, the recorded `retrieved`, `extraction`, `pdf_sha256` and unknown fields are kept too, unless `--retrieved` or `--extraction` gives new values. They come from the manifest beside the text first, then from the replaced text. When the file changed, they are dropped, and `attach` prints a note for `retrieved` and `extraction`; pass the options to record them.
- `--retrieved` takes an RFC 3339 time and records it in UTC, to the second.
- `attach` reads the manifest `read` left beside the text: `<name>.json` beside `<name>.txt` (in any case), or `<name>.docling.json` beside the Docling text `<name>.docling.md`, whose `extractor` and `pdf_sha256` are kept. When that manifest names the same path, `attach` rewrites it with the recorded text, so its sha256, origin, `retrieved` and `extraction` match the registry. It does so under the registry's lock; when the manifest cannot be read or written, `attach` fails and leaves the registry unchanged. Another JSON file there is left alone.

### Browser retry

Unless `--no-browser` is given, a candidate retries in headless Chromium only when its plain-HTTP reply was a JavaScript check page: a 202 HTML reply (how AWS WAF serves its challenge, as on figshare) or a small 200 HTML page with a challenge marker. A 403, a 429, any other refusal, and transport errors are reported and never retried in the browser. When a host blocks automated browsers, `papers` reports the block. It does no CAPTCHA solving or fingerprint spoofing. It uses Playwright's `chromium-headless-shell`, or the binary in `PAPERS_CHROME`.

### Docling: a second text

`papers read --key <key> --extraction docling [--record]` (or `papers read <ref> --extraction docling`) converts the PDF with [Docling](https://github.com/docling-project/docling) into Markdown. Headings are `#` lines, tables are Markdown tables, and pages are separated by `<!-- page -->` lines. OCR is off and table structure is on, as measured in the extractor comparison of November 2026.

- It writes `<name>.docling.md` and its manifest `<name>.docling.json` beside `<name>.txt`, and the text's structure sidecar. `<name>.txt`, `<name>.json` and the entry's plain or layout text are not changed.
- It converts the saved `<name>.pdf` when its sha256 is the `pdf_sha256` recorded for one of the paper's texts, and makes no network request. The manifest keeps that text's `origin` and `retrieved`. A saved PDF with no recorded sha256 is not converted; `registry record-pdfs` records it when it reproduces the text, or `--force` downloads the PDF again. Only when no PDF is saved does `read` download it.
- The manifest is `{path, sha256, origin, retrieved, extraction: "docling", pdf_sha256, extractor: "docling <version>"}`. Control characters in Docling's output are dropped as for a plain text.
- `--record` adds it to the entry's `texts` as a second text. An entry keeps one Docling text: running it again replaces that text in place, and the plain text keeps its place too.
- Running it again does nothing when the Docling text still has its recorded sha256 and the saved PDF, if any, its `pdf_sha256`. `--force` converts again.
- A run without `--extraction` never reads, replaces or records the Docling text.

Docling runs as an external program, like `pdftotext`. `[papers] docling` is the command that runs Python with Docling importable; `papers` appends `-c <script> <pdf> <out>`. The default runs Docling 2.150.0 through `uv`, which installs it on first use; Docling then downloads its layout and table models (about 0.5 GB). Without a working command, `read` stops with an error that names Docling before it downloads anything. A conversion that takes longer than 30 minutes is stopped. Docling is MIT-licensed; its models are Apache-2.0 and CDLA-Permissive-2.0.

Write order: Docling writes to a per-process unique sibling temporary file (`<name>.docling.md.<pid>.<seq>.tmp`). `read` then records the text in the registry (with `--record`), writes the manifest, and only then renames the text into place. When a step fails, the steps before it are undone: the temporary file is removed, the old manifest is put back, and the entry gets back the Docling text it had. Structure sidecars are written the same way, through a unique sibling temporary file and a rename.

## `registry record-pdfs`

`papers registry record-pdfs [--dir <dir>] [--dry-run] [--registry <path>]` records `pdf_sha256` for texts that `read` saved before it recorded that field, and for texts attached by hand beside their PDF. After it, `papers read --extraction <mode>` extracts such a text again from the saved PDF and makes no download. The command makes no network request.

It looks at each `<name>.json` manifest in `--dir`, which defaults to the directory that holds most of the registry's texts, else `<root>/sources/text`, that names `<name>.txt`, has no `pdf_sha256` and has `<name>.pdf` beside it.

It also looks at each `<name>.txt` that has `<name>.pdf` beside it and no `<name>.json`, such as a text attached by hand. Its manifest is the registry text that lists its path with the file's sha256: path, sha256, origin and recorded fields. When no registry entry lists the path, or none lists it with the file's sha256, it prints a `skipped:` line and writes no manifest.

It extracts the PDF in the text's recorded mode with the extractors `read` uses:

- Plain: `pdf-extract` first, then `pdftotext` if it is on `PATH`. `read` kept one or the other, depending on the title it knew then, so the text may have come from either.
- Layout: `pdftotext -layout` only.
- No recorded mode: plain, then layout.

It records the PDF's sha256 only when an extractor gives a text with the recorded text sha256:

- It writes `pdf_sha256` to the manifest and to each registry text with the same path and sha256, under the registry's lock. It prints a `recorded:` line that names the extractor.
- A text with no recorded mode also gets the mode that reproduced it, `plain` or `layout`, in the manifest and in each such registry text without a mode.
- A text without a manifest gets a new `<name>.json`. A `read` that writes the manifest during the run wins: the text is listed as not reproduced.
- Any other text is left unchanged. It prints a `not reproduced:` line with the reason, such as `pdftotext is not on PATH`. `read` downloads again for a mode change of such a text.
- A text is not reproduced when another version of an extractor wrote it and that version's output differs. Installing Poppler can reproduce more plain and layout texts; run the command again then.

A text is named by the keys of the registry entries that list its path, else by `<name>`. The last lines give the counts and the names of the texts that were not reproduced. `--dry-run` prints the same and writes nothing. The exit code is 0 also when texts were not reproduced.

## `registry abstracts`

`papers registry abstracts [--key <key>]… [--limit <n>] [--dry-run] [--registry <path>]` fills the `abstract` field of entries that have none. A search index can then find a paper by its abstract when no text is saved.

- An entry with an arXiv id gets the abstract from arXiv, in the entry's recorded `version` when it has one. Any other entry with a DOI or an OpenAlex id gets it from OpenAlex. An entry with none of these is counted and skipped.
- The command sends only those public ids, in batches for arXiv and one work per request for OpenAlex. It uses the response cache and downloads no PDF.
- It writes `abstract` and `abstract_source` and changes nothing else, under the registry's lock. An entry that has an abstract is never changed.
- After 3 OpenAlex failures in a row, it does not attempt the rest and reports each as failed. Run it again later; entries that got an abstract are not asked again.
- The last lines give the counts and the keys whose source has no abstract. `--dry-run` prints the same and writes nothing. The exit code is 1 when a lookup failed, else 0.

[interfaces.md](interfaces.md#the-abstract-field-of-rfreference1) defines the two fields.

## `registry merge`

`papers registry merge <BASE> <OURS> <THEIRS>` is a Git custom merge driver (`papers registry merge %O %A %B`) for `rf.reference/1` registries. It does not read `research.toml`, so a mid-merge config conflict never stops it.

- Entries are matched by `key` across base (`%O`), ours (`%A`), and theirs (`%B`) and written back to `<OURS>` sorted by registry key order. An empty base file (such as an add/add merge when two branches create the registry independently) is handled cleanly.
- Keys added on either branch are kept with all their fields and `texts[]`.
- When both branches modify the same key, fields merge three-way:
  - `texts[]` merges by `path`, keeping the union of texts added on either side. When both sides modify metadata on the same text `path` with the same `sha256` (for example `pdf_sha256` on one branch and `extraction` on the other), those fields merge too.
  - `ids` fields, `extra` fields (such as `abstract` and `abstract_source`), and `author_variants` merge per field/item.
  - When both branches shift `source.line` in the same catalogue file by different amounts, the two line deltas combine (`base + (ours - base) + (theirs - base)`).
  - `verified` is cleared if the other branch changed bibliographic metadata (`title`, `authors`, `year`, `venue`, `ids.doi`, `ids.arxiv`, or `checked` for `manual`), matching `registry build`.
- Exit codes: `0` when every key merged cleanly; `1` when one or more keys have irreconcilable conflicts (clean keys are still written in key order, conflicted keys are wrapped in `<<<<<<< ours` / `=======` / `>>>>>>> theirs` markers, and each conflicted key and field is printed to stderr); `2` on I/O, JSON parse, or duplicate-key errors (leaving `<OURS>` unchanged).

## `setup`

`papers setup [--dry-run]` configures a Git repository so parallel branches merge the registry and search log without spurious conflicts:

1. Resolves `[papers] registry` and `[papers] search_log` relative to the Git repository root and idempotently adds or updates their rules in `.gitattributes`:
   - `<registry> merge=papers-registry` (root-level single-segment paths are anchored with a leading `/`, such as `/references.jsonl`)
   - `<search_log> merge=union`
2. Registers the `papers-registry` merge driver in the repository's local Git config (`merge.papers-registry.name` and `merge.papers-registry.driver = papers registry merge %O %A %B`), which all worktrees of the repository share.

`papers setup --global [--dry-run]` registers the `papers-registry` merge driver in `~/.gitconfig` without touching `.gitattributes`, so any fresh clone that already commits `.gitattributes` uses the driver automatically. `--dry-run` prints what would change without writing.

## Paper cards (`card`)

Cards are off by default. `[papers] cards = true` turns them on (decision record DR043 of the masters project). See [schemas.md](schemas.md#paper-cards-rfpaper-card1) for the `rf.paper-card/1` JSON format and [configuration.md](configuration.md#turning-cards-off) for turning cards off.

`papers card --key <key> [--docling] [--force] [--reply <file>]` makes the card of one entry:

1. It reads the entry's first plain or layout text, or its Docling text with `--docling`, and checks the text's sha256 against the registry.
2. It runs the official Antigravity CLI once in headless `stream-json` mode: `<[papers] card_command> --input-format stream-json --output-format stream-json --model <card_model> --disable-slash-commands --print-timeout 1200s --settings <settings> --json-schema <schema>`. By default this invokes `agy` (falling back to `~/.local/bin/agy` if not on `PATH`) with `gemini-4-neon` (DR051), using `agy`'s own native sign-in. The card prompt and the paper text inside `<paper_text>...</paper_text>` go on standard input as one `user` NDJSON event, `--settings` denies all file, URL, shell and MCP tools (`toolPermission: "strict"`), and `papers` rejects any reply that attempts a subagent or a tool other than `finish`. The call runs in an empty directory, `<state_dir>/papers/card-cwd`, and is stopped after 20 minutes.
3. It saves the raw reply as `<state_dir>/papers/card-replies/<key>-<time>.jsonl`.
4. It checks every item and drops those that fail. The kept items, the dropped counts and the tokens are printed.
5. It stores the card as `<card_dir>/<key>.json` through a temporary file and a rename.

An item is kept only when all of these hold:

- its `field` is one of the prompt's fields;
- its quote has at least 8 words, where each Chinese or Japanese character (Han, kana) counts as a word, as word processors count them. Korean is counted by its spaces, like English. Punctuation, full-width or not, is no word;
- its quote occurs in the text as one contiguous passage, after claimcheck's normalisation (case, ligatures, quote and dash variants, hyphenation at line ends, white space and punctuation). The match gives the item's `lines`;
- every number in its `value` also occurs in its quote, as claimcheck matches numbers (`92.4` matches `92.40`, `1,200` matches `1200`). A number that is part of a name is not checked: one in a word that starts with a letter (`F1`, `GPT-4o`, `Llama-2`, `recall@5`, `top-1`), one followed by `-` and a capital (`10-K`), one joined to a capitalised word of at least five letters (`2WikiMultiHopQA`), and a dotted identifier. A word here is a run of letters, digits, `.`, `-` and `@`. Figures joined to a word, such as `7-point`, `5-fold` and `200ms`, or to a unit, such as `200MB`, `3D`, `50Hz` and `10Mbps`, are checked. A number the quote lacks is also kept when it forms a name with the word before it and the paper text has that phrase as written, apart from white space (`S&P 500`, `Stage 3`, `Claude 3.5`, `Qwen 2.5 7B`, `ViT-B/32`, `DEF 14A`), or when it is joined to `-gram` (`3-gram`). The word must hold a capital or a mark such as `&` or `/`, and no digit; a lowercase or common word (`top 20`, `zero-shot 45`, `In 2020`), one that ends a clause (`Accuracy: 81`) or one glued by `=` or `$` (`N=128`, `US$5`) is no name, nor is a metric word such as `BLEU`, `ROUGE-L`, `chrF++`, `Accuracy`, `EM` or `PSNR` (`BLEU 28`). A percentage, or a decimal with two or more digits before the point (`BLEU 28.4`), is never a name's number. The prompt asks the model to take figures only from the quote.

The gate: when fewer than 80% of the written items are kept, or none were written, the card is not stored. The command prints `not stored`, names the main cause, and exits 1. An earlier card of the entry is left as it was.

- When the reply has no items, the reply is at fault. Try `papers card --key <key> --force`.
- When quotes not found in the text are fewer than the other drops (numbers not in the quote, short quotes, unknown fields), the reply is at fault, not the text. The message gives the counts. Try `papers card --key <key> --force` (with `--docling` for a card from the Docling text).
- Otherwise the text is named as a suspected text-extraction fault (such as mixed PDF columns). Try the Docling text: `papers read --key <key> --extraction docling --record`, then `papers card --key <key> --docling`. When the card was already made from the Docling text, the message asks you to check that its PDF is the paper instead.

Running it again does nothing when the stored card has the text's sha256, the prompt's sha256 and the model. `--force` calls the model again. `--reply <file>` checks a saved reply again without a call, for example after the checks change. It prints the kept and dropped items and stores nothing, because a saved reply does not record the prompt it answered.

`[papers] card_command` (default `["agy"]`; legacy alias `claude` is still accepted, but setting both is an error) names the command and optional leading arguments. The maintainer does not use Claude and does not intend to test anything using Claude; legacy Claude support is untested, and users or contributors may use or adapt it as they see fit. A leading `~/` expands against `$HOME`, and when the default `agy` is not on `PATH`, `papers` falls back to `~/.local/bin/agy`. Authenticate `agy` once interactively (`agy`); `papers` never reads OAuth tokens or wraps unofficial endpoints, and runs directly through official `agy` headless mode (`https://antigravity.google/docs/cli/headless`). Send published papers only.

`papers card --preflight [--cap N]` makes no card. It sends a minimal canary prompt through `[papers] card_command` with the card call's exact strict `--settings`, `--json-schema`, `--disable-slash-commands`, and empty `card-cwd` directory, verifying that `agy` authenticates, reaches `<card_model>`, calls no disallowed tool or subagent, reports nonzero input token usage, and returns valid schema JSON within the prompt-token cap (default 20000; on 2026-11-29 a clean `agy` 1.5.19 preflight on `gemini-4-neon` used ~13,921 input tokens). When the preflight fails or takes over 5 minutes, `papers` prints the reason and exits 2. A batch runner runs it once before its first card and stops on a nonzero exit.

## Export: `bib`

`papers bib [KEY…] --format bibtex|csl-json` prints entries in the order given. With no keys, it prints every entry that is not a duplicate. A key marked `duplicate_of` exports its canonical entry, following the chain to its end; a cycle or a missing target is an error.

Citation keys are `<first author's surname><year><first significant title word>`, in lowercase ASCII:

- Without authors the surname part is `anon`; without a year, the year part is `nd`.
- A first author whose name has no Latin letters, such as a name in Chinese characters, gives the surname of the first `author_variants` spelling that has some (`author_variants: [Yun Chen]` gives `chen`; the spelling is read given name first, as OpenAlex writes it). Without such a spelling, the name's own characters are the author part (`陈赟2012…`). To get an ASCII key, add the spelling or set `citekey`.
- A title with no Latin word gives its first 4 characters as the title part.
- When keys collide, they take `a`, `b`, … in registry key order across the whole registry, so a subset export never changes a key.
- A `citekey` field overrides the generated key. Generated keys skip every pinned key, taking the next suffix instead. Two entries that pin the same `citekey` are an error in `bib` and `cite`.

How entries map:

| Registry entry | BibTeX | CSL-JSON |
| --- | --- | --- |
| Venue with conference words (Proceedings, Conference, Workshop, Symposium…) | `@inproceedings`, `booktitle` | `paper-conference` |
| DOI and a venue | `@article`, `journal` | `article-journal` |
| arXiv only | `@misc` with `eprint` and `archiveprefix` | `article`, publisher arXiv |
| `web`, `software`, `dataset` or `standard` | `@misc`, `howpublished`, `url`, `urldate` | `webpage`, `software`, `dataset` or `standard` |
| Other | `@misc` (venue as `note`) | `document` |

CSL items carry the registry key in `custom.registry_key`.

## Citations: `cite`

`papers cite DOC… [--out DIR]` works in four steps:

1. It scans the documents in the order given, skipping fenced code blocks and inline code.
2. It numbers the cited works by first appearance.
3. It rewrites each citation with `--replace`, which defaults to `[{n}]`. The template can use `{n}`, `{key}` and `{citekey}`.
4. It prints the reference list. `--json` prints one `{n, key, citekey, text}` object per line instead.

`cite` never rewrites its input documents: they keep their citation keys, so it can run again after every edit. `--out DIR` writes the renumbered copies into `DIR` under their file names; a copy that would replace its own input, and two inputs with the same file name, are refused. All copies are written to temporary files first and only then moved into place. Without `--out`, nothing is written. If any citation key is unknown, `cite` lists each one as `file:line:column`, writes nothing, and exits 1.

The default patterns are:

- `[N](references.md#reference-KEY)`, a link to a catalogue entry (any path ending in `#reference-KEY`);
- `[@KEY]`, where KEY is a registry key or a citation key.

`--pattern` (repeatable) or `[papers] cite_patterns` replaces the defaults. Each pattern is a regex with a `(?P<key>…)` group.

For the `ipsj` reference-list style rules and known gaps, see [sources-and-citations.md](sources-and-citations.md#citation-style-ipsj).
