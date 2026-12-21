# PLAN_124

Built from `DESIGN_124.md`. Work on branch `feat/124-sentence-case` (in the fork this was row `casing` of the live-preview group). Each task: write the failing test first, see it fail, make it pass.

## Task 1 — the pass (`src/rewrite/case.rs`)

1. Unit tests for C2, C3, C4 and the colon rule: sentence starts after `.` `?` `!` and closing quotes/brackets; standalone `i` and its contractions; protected tokens (`iPhone`, `HTTP/2`, `github.com/foo`, `http://example.com`, `tel:+123`, `file:// /tmp`); colon followed by whitespace or end vs non-whitespace; `.i` and `x .i`; idempotence.
2. Add `pub(crate) fn sentence_case(text: &str) -> String` (pure; no I/O, no clock, no config) and its doc comment.

## Task 2 — the key (`[rewrite] sentence_case`)

1. `config::Rewrite` gains `pub sentence_case: bool`, default `true`, with a doc comment; a config test pins the default and that `[rewrite]\nengine = "off"\n` keeps it.
2. The settings popup derives its rows from `Config` serialization, so the key appears with its default without an edit.

## Task 3 — the apply site (`src/daemon.rs`)

1. Daemon tests through the recorded delivery call and the fake rewrite engines pin C1, C5, C6, C7 and C8: `off` → cased; `Ran` → untouched; skipped-as-plain and `Unavailable` → cased; `sentence_case = false` → raw; the unavailable notice fires once and the pass adds no notice.
2. Apply `sentence_case` after `resolve_rewrite` and before delivery, on every outcome except `Ran`.

## Task 4 — the wording (`src/rewrite.rs`, `src/rewrite/command.rs`, `src/doctor.rs`, `src/record.rs`, docs, README)

1. Reword the four "unrewritten" sites to "delivered without the engine's rewrite (sentence-cased when `[rewrite] sentence_case` is on)"; keep the notice's firing (C8).
2. `src/record.rs` `document()` doc comment: the delivered text is `Ran`'s text, or the cased transcript (`sentence_case = false`: the raw transcript).
3. `docs/design.md` §4 and §7, `README.md` (C11 and review-only rows).

## Checks

`cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`, `python3 scripts/check_manifest.py`. The gate's `audit` leg is red on `Cargo.lock` advisories this change does not touch.
