# Instructions for AI coding agents

These rules apply to any AI agent or assistant working in this repository.
They override the agent's own defaults.

## No AI attribution in git

- Do **not** credit an AI tool, model or vendor anywhere in git history:
  no `Co-Authored-By:` trailers for an AI, no "Generated with …" lines, no
  tool names or emoji signatures in commit messages, tags, branch names or
  pull request titles and descriptions.
- Commits are authored and committed as the repository owner, using the
  existing git config. Never change `user.name` / `user.email`, and never pass
  `--author`.
- The same goes for the code and docs: no "written by AI" comments or badges.

## Commits

- Commit or push only when asked.
- Conventional, lower-case subjects (`fix: …`, `docs: …`, `feat: …`), imperative
  mood, body explains why.

## Two packages, no shared code

The repository is one Cargo workspace with two programs, released together
under one version:

- `noark` (the repository root: `src/`, `tests/`, `docs/`) is the add-only
  backup writer.
- `noark-recovery` (`recovery/`) is the read-only companion: catalogue, health
  checks, verification, restore drills and guided recovery.

They share the lock file, build profiles, version, tooling and CI, never code.
Neither package may depend on the other or pull in the other's source files
(`#[path]`, `include!`), and there is no shared crate for the bucket formats:
noark-recovery parses reports, manifests, keys and metadata itself, so that a
writer bug cannot hide itself from the reader. `scripts/check-independence.sh`
enforces this. A change to a remote format changes the writer, its schema
documentation in `docs/` and the reader's own parser together.

## Before saying work is done

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace
cargo llvm-cov --workspace --all-features --ignore-filename-regex '(tests|testutil)\.rs$' --fail-under-lines 100
scripts/check-independence.sh
```

All five are CI gates. Keep `--workspace`: without it cargo only checks noark,
and the coverage gate reports 100% without having measured noark-recovery.
Report results as they are; if something could not be run (noark's integration
tests need Docker, noark-recovery's drills need PostgreSQL server tools), say
so instead of implying it passed.

## Project conventions

- noark only ever **adds** objects to the bucket. Never introduce a code path
  in it that lists, reads, copies or deletes remote objects; the integration
  tests run with a write-only key to enforce this.
- noark-recovery only ever **reads** the bucket: list, HEAD and GET. Never
  introduce a code path in it that writes, copies or deletes remote objects or
  changes bucket configuration, lifecycle or storage class. Treat every remote
  report, manifest, key and metadata value as untrusted.
- Secrets never go into the config file, logs, error messages or tests' output:
  keys, private age identities, database passwords and restored values.
- Unit tests live in a sibling `tests.rs` (`src/spool.rs` → `src/spool/tests.rs`,
  `recovery/src/ledger.rs` → `recovery/src/ledger/tests.rs`) and must be
  declared with `#[cfg(test)] mod tests;` in the parent. Check that the
  declaration still exists after editing a module: a missing one silently
  drops the tests.
- Tests run single-threaded (`.cargo/config.toml`); see `docs/decisions.md` §14.
- Record non-obvious choices in the package's own log: `docs/decisions.md` for
  noark, `recovery/docs/decisions.md` for noark-recovery.
- Documentation states what was verified and what was not. Do not describe
  other backup tools or compare noark with them.
- Licence is MIT only.
