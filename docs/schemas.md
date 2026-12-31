# Schemas

This page summarises the four JSON / JSONL schemas that `papers` writes. For the normative cross-tool interface contracts (exact stdout/stderr lines, line-numbering rules, section detection heuristics, derivative staleness, and search-index consumption), see [interfaces.md](interfaces.md).

## The registry: `rf.reference/1`

The registry has one JSON object per line, ordered by key. `papers` owns the file; other tools only read it. Unknown values are `null`, never guessed.

The base fields are `schema`, `key`, `type`, `title`, `authors`, `year`, `venue`, `ids{doi, arxiv, dblp, openalex, url}`, `version`, `accessed`, `depth`, `texts[{path, sha256, origin}]`, `duplicate_of`, `source{path}` (an optional legacy `source.line` is still accepted on read, but `registry build` omits it so edits to one entry do not rewrite later entries) and `verified{at, against, status}`.

Optional fields that `papers` adds to the contract:

| Field | Meaning |
| --- | --- |
| `authors_truncated` | `true` when the source lists only the first authors ("et al."). It is omitted when false. `verify` then skips the author count, and exports end the list with "and others" or "et al.". |
| `checked` | The date the metadata was confirmed by hand, for a work that no index lists, such as an edition of a classical text. Copied from a note's frontmatter. It is omitted when the note has none. `registry check` reports a value that is not a calendar date as `malformed-date`. A changed or removed date clears a `verified` record with the status `manual`. |
| `author_variants` | Other spellings of the first author that an index uses when its metadata misspells the name; `verify` accepts any of them. Copied from a note's frontmatter. It is omitted when empty. |
| `citekey` | A citation key that overrides the generated one in `bib` and `cite`. It is set by hand and kept when the registry is rebuilt. |
| `texts[].retrieved` | When `read` downloaded the text, as a UTC RFC 3339 time. It is omitted for texts attached by hand without `--retrieved` and for texts recorded before `papers` added it. |
| `texts[].extraction` | How the text was extracted from its PDF: `plain`, `layout` (`pdftotext -layout`) or `docling` (Docling's Markdown, the entry's second text). It is omitted for texts attached by hand without `--extraction` and for texts recorded before `papers` added it; `read` treats those as `plain`. Another value, such as one a later version writes, is kept as it is; `read` does not re-extract such a text without `--extraction`. |
| `texts[].pdf_sha256` | The sha256 of the PDF that `read` extracted the text from, saved beside the text as `<name>.pdf`. It is omitted for texts attached by hand and for texts recorded before `papers` added it; `registry record-pdfs` adds it to those whose saved PDF reproduces the text. |
| `texts[].extractor` | For a Docling text: `docling <version>`, the Docling version that converted the PDF. |
| `abstract`, `abstract_source` | The work's abstract as one string with single spaces, and where it is from (`arxiv:<id>v<n>`, `openalex:<W id>`, or `bibtex`, emitted by `claimcheck init --bib` since claimcheck 0.17.0). Both are absent when no abstract is recorded. [`registry abstracts`](commands.md#registry-abstracts) adds them. |

Fields that `papers` does not know are kept when it rewrites the registry, in entries and in `texts` objects.

See [commands.md](commands.md#registry-build) for how `registry build` parses catalogues and notes, and [interfaces.md](interfaces.md#the-abstract-field-of-rfreference1) for the `abstract` and Docling `texts` contracts.

## Structure sidecars: `rf.paper-structure/1`

`papers structure <key|path>…` writes `<text file name>.structure.json` beside each text: `sources/text/87.txt.structure.json` for `sources/text/87.txt`, and `sources/text/87.docling.md.structure.json` for its Docling text. `papers structure --all` does so for every text the registry records. `papers read` writes it for the text it saves or finds unchanged in `--out`, and prints `structure: <path>`.

The sidecar holds, as raw line ranges of the text:

- the pages, from the form feeds the extractor wrote, or a Markdown text's `<!-- page -->` lines;
- the section spans: `front`, `abstract`, `body`, `references`, `appendix` or `unknown`, each with its heading and level;
- the reference list, divided into references where they are numbered, separated by blank lines or Markdown list items, or start with authors' names and hold a year. A long paragraph of a blank-line list also divides at authors' names;
- for each reference, the registry key it cites, matched by DOI, arXiv id or normalised title;
- in a Markdown text, each pipe table with its header row's line and column labels. A plain text gives `unknown`.

The command reads only the text and the registry. It makes no network request, never changes a text, and works for a text of any `extraction` value and for Markdown texts. What detection does not find is `unknown` or a warning, never a guess. It prints one line per text, then the text's warnings, then the counts of texts with a reference list and with an abstract span. Texts without a reference heading are counted in two groups: short texts, under 2000 words, and paper-length texts, which it names. A Chinese or Japanese character (Han, kana) counts as one word, as for a card's quote; `papers read` counts the words of the text it prints the same way. A paper-length text in that group is worth a look: its heading may have a form that detection misses. `--dry-run` prints the same and writes nothing. A sidecar is rewritten only when its content changes. It records its text's sha256; `registry check` reports `derivative-stale` when the text no longer has it.

### Chinese and classical texts

- A line that starts with `摘要：`, `摘 要：`, `内容提要：` or `【摘要】` starts the abstract span, with the heading `摘要`. A keywords line (`关键词：`) ends it; the lines from there to the next heading are `unknown`.
- `一 引言` and `二、方法` are level 1 headings, and `（一）材料` is a level 2 heading under one. The numbers must come in order, and the title must not read as a sentence. They count only in a text with no Arabic or Roman section numbers before them, and Arabic numbers under them are no headings.
- A classical text has headings of its own form. `[papers] structure_headings` lists regexes for them: in a plain text, a line that one of them matches is a level 1 `body` heading, and the section numbers start again under it. With `structure_headings = ['^論語.{2,4}第[一二三四五六七八九十]+\s']`, the line `論語學而第一 何晏集解` starts a section. A pattern that is no regex is an error. Run `papers structure --all` after a change of the patterns.

[interfaces.md](interfaces.md#paper-structure-rfpaper-structure1) defines the full JSON object, line numbering, section heuristics, citation edges, and what a search index does with the sidecar.

## Paper cards: `rf.paper-card/1`

A paper card lists what a paper claims, each item with a verbatim quote from the paper's local text and the quote's raw line range. A search index can rank a paper by its card when the full text is too long or too noisy to index. A card is class `generated`: it is never a source, and a citation goes to the paper.

```json
{
  "schema": "rf.paper-card/1",
  "key": "87",
  "class": "generated",
  "text": {"path": "sources/text/87.txt", "sha256": "…"},
  "model": "gemini-4-neon",
  "created": "2026-11-29T03:00:00Z",
  "prompt_sha256": "…",
  "checker": "claimcheck 0.16.3",
  "usage": {"input_tokens": 24564, "output_tokens": 2107},
  "items": [
    {"field": "result", "value": "…", "quote": "…", "lines": [120, 122]}
  ],
  "written": 14,
  "dropped": 1,
  "dropped_by": {"field": 0, "short": 0, "not_found": 1, "number": 0}
}
```

- `text` is the text the card was made from and its sha256 at that time. `registry check` reports `derivative-stale` when the text no longer has it.
- `lines` are 1-based and inclusive, in the raw text, as in `rf.paper-structure/1`.
- `field` is one of `task`, `dataset`, `method`, `metric`, `result` and `limit`.
- `prompt_sha256`, `checker`, `usage`, `written`, `dropped` and `dropped_by` are added to the shared fields (`key`, `text`, `model`, `created`, `items`).

See [commands.md](commands.md#paper-cards-card) for card generation, item-keeping rules, the 80% gate, and `--preflight`; [configuration.md](configuration.md#turning-cards-off) for turning cards off; and [interfaces.md](interfaces.md#paper-cards-rfpaper-card1) for the normative contract.

## Search log: `rf.papers-search/1`

Every `search`, `fetch`, `refs` and `cited-by` appends one JSON line per query to `[papers] search_log`. `--no-log` turns this off. The log means a literature review can show what was searched, when, and what came back, without reconstructing it later. `search` reads it (accepting both `rf.papers-search/1` and legacy `rf.search/1` lines emitted before `papers` 0.25.0): a query that was already run on the same source is reported with the time and result count of its last run. A `fetch` of a registered paper makes no request and adds no line.

```json
{"schema":"rf.papers-search/1","at":"2026-11-07T03:00:00Z","source":"arxiv","query":"retrieval evaluation","params":{"max":20,"since":"2024-01-01","categories":[],"sort":"relevance","arxiv_query":"all:retrieval AND all:evaluation","total":130},"results":[{"id":"arxiv:2601.00001v2","title":"…","year":2026}],"seen":["12"]}
```

| Field | Meaning |
| --- | --- |
| `at` | RFC 3339 UTC. |
| `source` | `arxiv`, `crossref`, `openalex`, `dblp`, `s2` or `cinii`. |
| `query` | The user's words, or the work for `refs` and `cited-by`. |
| `params` | Source-specific options. `fetch`, `refs` and `cited-by` record `{"command": …}`; `cited-by` also records `since`, `since_applied` and `sort`. A DBLP search that ran on the SPARQL fallback records `fallback`. |
| `results[].id` | Source-prefixed: `arxiv:IDvN`, `doi:…`, `openalex:W…`, `dblp:…`, `s2:…` or `cinii:…`. |
| `seen` | Archive keys (registry or notes) among the results. |
