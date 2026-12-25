# DESIGN_125

Built from `AC_125.md`. Each decision: context, problem, decision, why.

## 1. Poll the same http endpoint with the uncommitted tail

**Context.** The `http` STT engine posts a WAV with `prompt` to a Whisper-compatible endpoint (`src/stt/http.rs`). The recorder buffers the take's samples in memory for the whole hold (`src/capture.rs`).

**Problem.** While a key is held nothing is transcribed. Re-transcribing the whole take every poll would cost more each second; a second process, model or thread pool would cost the machine while idle.

**Decision.** A poller thread per take, started when the hold goes `Live`, stopped before `recorder.stop()` and joined after it. Every `poll_ms` (750) it copies the samples from the last commit minus `overlap_ms` (1000) to the live edge (a short copy under the sink lock, P10), encodes a 16 kHz mono WAV in memory and calls the same http engine with `prompt` = the committed text. The window is capped at `tail_ms + overlap_ms` (10 s + 1 s) back from the live edge, and polling starts once the window holds at least 1 s of audio. At most one request in flight; a response slower than `poll_ms` skips the ticks it overran. Each request is bounded at 2 s.

**Why.** No new process, no new model, no thread pool; the endpoint and the audio store are the ones the final transcription already uses.

## 2. Commit, strip, sanitize

**Decision.** A partial is sanitized (control characters and newlines become single spaces, whitespace collapsed, trimmed), its word overlap with the end of the committed text is stripped (longest matching run), and the display text is committed + partial. A sentence-terminated prefix (the longest prefix of the partial ending in `.`, `?` or `!`) commits once unchanged in two consecutive partials; the committed text only grows at its end and the request window moves up.

**Why.** Append-only committed text keeps the prompt stable and makes the display diff cheap; the overlap lets a word split across the commit point be heard in context.

## 3. Erase before the final deliver; verify a kept preview

**Decision.** The display text reaches the box by `herdr pane send-keys <pane> backspace` (one per erased grapheme) and `herdr pane send-text <pane> <suffix>`, from the common grapheme prefix against the last successfully sent text. At final delivery the preview is erased (backspace × the last successfully sent grapheme count) and then the existing `deliver` runs; `cancel` erases only; a failed final transcription leaves the preview and says so, with the toast "the preview was kept in the input box — press cancel to clear it".

A kept preview is never erased by count alone: before erasing one, `herdr pane read <pane> --source recent --lines 80 --format text` is read and the box's tail compared with the sent text — intact → erase the tracked count; a prefix of it (the person deleted by hand) → erase only the matched prefix's graphemes; anything else (typed after, cleared, replaced) → erase nothing and journal one line that the preview was left in place; a read that fails or times out → erase nothing, journal once. Preview sessions are tracked per pane: a hold in another pane keeps pane A's kept preview tracked, `cancel` erases every tracked pane (each verified), and a same-pane take replaces its own preview. Every herdr call is bounded at 10 s.

**Why.** Sent back by the first final review: a blind count into an edited box deletes the person's own text; a single session slot orphaned a kept preview when another pane got a take.

## 4. Configuration

`[preview]` keys in `src/config.rs`: `enabled` (default `false`), `poll_ms` (750, floor 100), `tail_ms` (10_000, floor 1000), `overlap_ms` (1_000, no floor above zero). The preview needs `[stt] engine = "http"` and `[stt] url`; any other engine gives no preview and the daemon says so once at start. A preview change needs a daemon restart (reload reports the section).
