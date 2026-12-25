# PLAN_125

Built from `DESIGN_125.md`. Work on branch `feat/125-live-preview` (in the fork this was rows `preview-poll` and `preview-deliver` of the live-preview group; two commits per row: docs then code). Each task: write the failing test first, see it fail, make it pass.

## Group A — the poller (`src/preview/`, `src/capture.rs`, `src/stt.rs`, `src/stt/http.rs`, `src/config.rs`, `src/daemon.rs`)

1. `[preview]` keys in `src/config.rs` (defaults, floors) and their settings rows; `src/main.rs` declares `mod preview;`.
2. `capture::Snapshot`: a time-ranged copy of the take's samples under the sink lock only (P10, P11).
3. `stt::http`: transcribe from in-memory samples as well as a file path, with the prompt; the 2 s preview bound (P1–P2).
4. `preview::poller`: the tick loop, one request in flight, overrun skips, stop/join (P1, P6); `preview::sanitize` (P5); `preview::commit` (P3, P4, P9); start/stop with the hold, only for `engine = "http"` and `enabled` (P7); error journal once per take (P8).
5. Daemon tests through the fake engine and fake clock for P1–P11; `docs/design.md` §4 Preview, §6, §7, the bounds table.

## Group B — the deliverer (`src/delivery.rs`, `src/daemon.rs`, `src/preview/mod.rs`, `Cargo.toml`)

1. `Cargo.toml`: declare `unicode-segmentation` (already in `Cargo.lock` as a transitive dependency) as a direct dependency.
2. `delivery::PreviewDeliverer`: `show(text)` from the common grapheme prefix (`send-keys` backspaces then `send-text` suffix), `erase_all`, only successful sends counted (D1–D3, D9, D11); grapheme counting (D3).
3. `preview::Runtime::begin` takes `on_display: Box<dyn Fn(String) + Send>` invoked after `display.set`; the daemon drives the deliverer from the poller thread (D12).
4. Daemon wiring: erase at the `Ending` path before the final deliver (D4, D12), `cancel` erase-only (D5), kept preview on failed final transcription (D6), `min_hold_ms` gate (D7), preview-off no-op (D8), pinned pane (D10), 10 s bounds (D13).
5. Kept-preview verification: `herdr pane read` + tail match (D14, D15, D16, D20), toast/journal wording (D17), per-pane session map (D18, D19).
6. `docs/design.md` §4 Delivery and the bounds table; `README.md` live-preview sentence.

## Checks

`cargo test` (1144 → 1168 tests over the two groups), `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`, `python3 scripts/check_manifest.py`. The gate's `audit` leg is red on `Cargo.lock` advisories this change does not touch.
