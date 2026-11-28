# AGENTS.md

Looseleaf is a Linux application for installing and managing graphical applications distributed as AppImages or loose directories.

## Repository Rules

- Add, remove, and upgrade dependencies with `cargo add`, `cargo remove`, and `cargo update`, not by hand-editing manifests or lockfiles.
- Prefer well-known crates (such as `thiserror`, `shlex`, `walkdir`, `tempfile`) over hand-rolling standard plumbing like error boilerplate, shell quoting, directory traversal, or binary/format parsers.
- Name module root files `<module>.rs` alongside `<module>/` instead of `<module>/mod.rs`.
- Keep core logic and decisions pure over ordinary values, with I/O and state changes at the edges.
- Prefer concrete named types and explicit variants over positional tuples, untyped maps, or magic strings, and use full-word domain names (with units where they matter).
- Keep abstractions lean: avoid speculative placeholders, unused wrapper types, or cascading per-module error enums when a single unified type suffices.
- Break dense or nested expressions into named intermediate variables so each step is clear in review.
- Separate distinct logical stages inside functions with blank lines.
- Comment only non-obvious constraints, ordering, or surprises instead of narrating what the code already says, and update stale comments when behavior changes.
- Document public and cross-module items with a concise brief, adding `# Errors`, `# Panics`, and `# Safety` sections only when applicable. Omit empty contract sections, redundant prose across levels, and `# Examples` unless they materially clarify use.

## Verification

```bash
# After any change
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```
