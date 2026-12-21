# DESIGN_124

Built from `AC_124.md`. Each decision: context, problem, decision, why.

## 1. A deterministic pass behind a key

**Context.** `resolve_rewrite` (`src/daemon.rs`) returns one outcome per take: `Ran { text }`, `Off`, `Skipped` (plain phrase), `Unavailable { why }` or `Failed { why }`. Today the delivered text is `Ran`'s text or the transcript in every other case (`src/record.rs`, `document()`).

**Problem.** On every non-`Ran` outcome the sentence start stays as recognition returned it, usually lowercase, and nothing in the plugin raises it.

**Decision.** A pure function `rewrite::case::sentence_case(&str) -> String` runs at the single apply site after `resolve_rewrite` and before delivery, on every outcome except `Ran`, when `[rewrite] sentence_case` (default `true`) is on. `Ran`'s text is delivered untouched: the engine owns form when it ran.

**Why.** One site, one key, one pure function keeps the pass testable without a daemon, a microphone or an engine, and leaves the engines' contract unchanged.

## 2. What the pass does and does not touch

**Decision.** The pass raises the first letter of the text and of every sentence after `.`, `?` or `!` (through closing quotes and brackets and whitespace), and a standalone lowercase `i` (and `i've`, `i'll`, `i'm`, `i'd`). Nothing else changes. A leading token that is not a plain lowercase word (an interior capital, a digit, a connector: `iPhone`, `2nd`, `github.com/foo`, `http://`) is left alone, and no later word of that sentence is raised. A standalone `i` inside a flag, path, dotted name or identifier (`-i`, `i/o`, `foo.i`, `.i`, `i.example.com`) is not standalone.

**Colon rule.** A `:` is a connector only when followed directly by non-whitespace (`http://`, `tel:+123`, `c:\x`). Otherwise it is punctuation: the word ends before it and the next word is not raised by it (`hello: world` → `Hello: world`).

**Why.** The job is sentence casing, not title casing: proper-noun and technical-term correction belong to the rewrite engines. Leaving non-plain tokens alone fails closed on names it cannot know.

## 3. Wording made false by the pass

**Context.** Four user-visible strings say the transcript is delivered "unrewritten" (`src/rewrite.rs:81-85` agent-unavailable notice, `src/rewrite/command.rs:92-97` timeout message, `src/doctor.rs:414,421` doctor detail, `README.md:83`).

**Decision.** Each says the transcript is delivered without the engine's rewrite (sentence-cased when `[rewrite] sentence_case` is on). The agent-unavailable notice still fires once per daemon as before. `src/record.rs`'s `document()` doc comment says the delivered text is `Ran`'s text or the cased transcript; the JSON shape is unchanged.

**Why.** With the key default true, the old sentence is false on every non-`Ran` path.
