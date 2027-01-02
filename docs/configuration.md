# Configuration

`papers` looks for the first `research.toml` found walking up from the current directory; `--config` overrides that search. Relative paths in the file resolve against the file's directory. Without a file, the defaults apply relative to the current directory.

Run `papers config` (or `papers config --json`) to inspect the resolved configuration.

## `research.toml`

`papers` reads only the shared `[project]` table and its own `[papers]` table. It rejects unknown keys in `[papers]`.

```toml
[project]
state_dir = ".research"             # default

[papers]
notes = "research/papers"           # one Markdown note per paper (default)
template = "research/_templates/paper.md"  # default: <notes>/../_templates/paper.md
registry = "references.jsonl"       # default
catalogue = "docs/references.md"    # numbered Markdown catalogue; none by default
search_log = ".research/papers/search.jsonl"  # default: <state_dir>/papers/search.jsonl
cache_dir = ".research/papers/cache"          # default: <state_dir>/papers/cache
docling = ["uv", "run", "--quiet", "--no-project", "--with", "docling==2.150.0", "python", "-I"]  # default: the command that runs Python with Docling
cards = false                       # default; `true` turns on `papers card`
card_dir = "sources/cards"          # default: where cards are stored, one <key>.json each
card_command = ["agy"]              # default: official Antigravity CLI (falls back to ~/.local/bin/agy; legacy alias: claude, untested)
card_model = "gemini-4-neon"        # default: the model a card is made with
status_depth = { read = "full" }    # note status -> registry depth; default read = "method", skimmed = "abstract"
cite_patterns = ['\[@(?P<key>[\w.-]+)\]']    # default: the two patterns under "cite"
cite_replace = "[{n}]"              # default
structure_headings = ['^論語.{2,4}第[一二三四五六七八九十]+\s']  # none by default: regexes for the body headings of plain texts (see schemas.md)
```

`[papers] claude` is accepted only as a legacy alias for `card_command` (setting both is an error). The maintainer does not use Claude and does not intend to test anything using Claude; legacy Claude support is untested, and users or contributors may use or adapt it as they see fit.

For details on `docling`, `card_command`, `status_depth`, `cite_patterns`, and `structure_headings`, see [commands.md](commands.md) and [schemas.md](schemas.md#structure-sidecars-rfpaper-structure1).

## Environment variables

| Variable | Use |
| --- | --- |
| `OPENALEX_API_KEY` | OpenAlex API key. On macOS, it falls back to the login Keychain item `papers-openalex-api-key`. The key is sent in the `Authorization` header and is never printed, logged or cached. |
| `S2_API_KEY` | Optional Semantic Scholar key, sent as `x-api-key`. |
| `CINII_APPID` | CiNii Research application id, required by `search --source cinii`. It is redacted from error messages. |
| `PAPERS_CACHE_DIR` | Overrides the HTTP response cache directory (`[papers] cache_dir`, default `<state_dir>/papers/cache`). `--cache-dir` overrides this variable. |
| `PAPERS_LOCK_DIR` | Folder for the per-host throttle lock files and `.cooldown` files. The default is `~/Library/Caches/papers-research-tool` on macOS, or the XDG cache folder elsewhere. |
| `PAPERS_CHROME` | Chromium binary for `read`'s browser retry. |

## Cache

`verify`, `fetch` and the citation-graph commands cache successful API lookups under `<cache_dir>/http/<host>/<sha256 of URL>.json` for 7 days. `--refresh` bypasses the cache. `--cache-dir <DIR>` (or `PAPERS_CACHE_DIR`) redirects the cache outside a repository checkout; combined with `--no-log`, read-only runs write nothing under the project root.

Searches and PDF downloads are never cached. API keys travel in headers and never appear in cached URLs.

## Turning cards off

Paper cards (`papers card`) are off by default (`[papers] cards = false`). To turn them off after enabling them:

1. Set `cards = false` under `[papers]`, or remove the line.
2. Delete the generated cards in `card_dir` and the saved replies in `<state_dir>/papers/card-replies/`.
3. Supersede DR043 with a decision record that says why.
