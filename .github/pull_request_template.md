## What and why

<!-- The change, the reason for it, and the issue it closes (Closes #...). -->

## Checklist

- [ ] `cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`, and `cargo test --locked` pass.
- [ ] Unit or integration tests (`tests/*.rs`) cover the changed behavior using synthetic fixtures only (no live network requests).
- [ ] Any `rf.reference/1`, `rf.paper-structure/1`, `rf.paper-card/1`, `rf.search/1`, or `rf.finding/1` contract changes remain backward compatible within `/1` and update `docs/interfaces.md`.
- [ ] `Cargo.toml` and `Cargo.lock` version is bumped if tool behavior changed.
- [ ] No private documents, personal paths, or secrets in code, fixtures, tests, or this description.
