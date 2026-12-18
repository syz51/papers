# Contributing to papers

Thanks for helping. The project is pre-1.0, so open an issue before starting anything larger
than a focused fix so we can agree on the approach first.

## Set up

You need Rust 1.89 or later (`rustup` installs the stable toolchain).

```sh
git clone https://github.com/syz51/papers
cd papers
cargo test --locked
```

## Before you push

Run the checks in [README.md](README.md#development):

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

CI runs these checks on stable Rust and runs `cargo test --locked` on the MSRV (`1.89.0`) on
every pull request.

## Conventions

- Keep tests deterministic and offline: use synthetic records and public metadata fixtures
  only, with no live network requests (a shell script stands in for Docling and `agy`).
- Every pull request that changes the tool's behaviour raises the version in `Cargo.toml`
  and `Cargo.lock`.
- Changes to `rf.reference/1`, `rf.paper-structure/1`, `rf.paper-card/1`, `rf.search/1`, or
  `rf.finding/1` must stay backward compatible within `/1` and update
  [docs/interfaces.md](docs/interfaces.md).
- Keep credentials out of logs, cache keys, and error messages, and never commit private
  documents or personal paths.
