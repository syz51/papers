# papers

- **Archetype:** `cli-library-plugin` (Rust CLI/library: `papers`, edition `2024`, MSRV `1.89`)
- **Board:** `research-factory` (track all work on the board, not ad-hoc TODO lists)
- **Day-0 `$0` Oracle:** Format, lint (`-D warnings`), locked offline unit/integration tests, and Tier-1 public-repository structural hygiene
- **Harness:** `AGENTS.md` + SHA-pinned PR CI (`.github/workflows/ci.yml`, `.github/workflows/release.yml`)

## Verification (`$0` Offline Floor)

Run these deterministic offline checks before committing or requesting review:

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked --quiet
uv run --no-project python -B scripts/check_public_hygiene.py
```

CI runs these checks on stable Rust and runs `cargo test --locked` on MSRV `1.89.0` on every pull request.

## Conventions

- Keep tests deterministic and offline: use synthetic records and public metadata fixtures only, with no live network requests (shell scripts stand in for Docling and `agy`; see [CONTRIBUTING.md](CONTRIBUTING.md)).
- Preserve backward compatibility within major versions of shared schemas (`rf.reference/1`, `rf.paper-structure/1`, `rf.paper-card/1`, `rf.papers-search/1`, and `rf.finding/1`) documented in [docs/schemas.md](docs/schemas.md) and [docs/interfaces.md](docs/interfaces.md).
- Raise the version in `Cargo.toml` and `Cargo.lock` for pull requests that change tool behavior.
- Keep credentials out of logs, cache keys, and error messages, and keep GitHub Actions workflows pinned to full 40-character commit SHAs with minimal `permissions`.

## Public-Repository Hygiene

- Keep `scripts/check_public_hygiene.py` free of personal hostnames, domains, usernames, or private repo names (Tier-1 generic structural regexes only).
- Avoid absolute local home directory paths, Tailscale hostnames, CGNAT IPs, PEM private keys, and secret token prefixes in source, tests, and docs; use neutral fixture paths such as `/tmp/...` or `/nonexistent/...`.
- Host-local Tier-2 deny-patterns stay off Git in `~/.local/state/agents/public-hygiene-deny.json`.
