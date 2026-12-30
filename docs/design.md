# herdr-voice — design

Voice dictation for [herdr](https://github.com/SuperCodeAgents/herdr-terminal): hold
a key, speak, and the text lands in the input box of the agent you are looking at.
The plugin corrects the transcript against what that agent is actually working on
before inserting it, and never presses Enter on your behalf.

This document states how the plugin is built. Measurements that back the numbers
live in `docs/evidence.md`.

## 1. What the plugin does

### Context

herdr runs several coding agents side by side in panes. Typing long prompts into
them is slow, and dictation tools that exist today either live outside the
terminal or transcribe word for word without knowing what is on screen.

### Problem

Two things are missing at once. First, a way to speak into the pane that is in
focus without touching the mouse or opening another window. Second, a transcript
that survives technical speech: file names, flags, English terms inside another
language. Plain speech recognition turns `worklog` into an unrelated word, and a
wrong word inside a prompt costs more than typing it would have.

### Decision

A herdr plugin that records while a key is held, transcribes locally, repairs the
transcript using the target agent's own conversation and repository as context,
and inserts the result into that agent's input box without submitting it.

### Why

The multiplexer already knows everything the correction needs: which agent owns
the pane, its working directory, its git branch, and its conversation. No external
dictation tool has access to that. Insertion without submission lets several takes
be stacked and edited before sending.

## 2. Structure

### Context

Holding a key produces key auto-repeat, and herdr invokes a bound command on every
repeat: measured at roughly twelve invocations per second, with 44–99 milliseconds
before the second event and a median of 85 milliseconds after that.

### Problem

At twelve invocations a second, any real work performed per keypress is wasted
twelve times over, and process startup alone would dominate.

### Decision

A daemon plus a thin client. The manifest's `startup` entry launches the daemon,
which owns the model, the recording and the whole pipeline. Every plugin action is
a short run of the same binary that writes to the daemon's socket and exits: a
Unix domain socket on macOS and Linux, a named pipe on Windows.

Manifest actions: `dictate` (toggle for long takes), `ptt` (one keypress of
hold-to-talk), `cancel`, `setup`, `settings`. Manifest panes: `status`,
`setup`, `model`, `settings`. Each manifest entry carries a `platforms` list, so platform
differences are declared rather than branched in code.

### Why

The daemon keeps the speech model resident, which removes the model load from
every dictation, and it turns each keypress into a socket write of a few bytes.

### The daemon outlives its herdr

#### Context

herdr starts the daemon from the manifest's `startup` entry and connects its
standard error to a pipe that herdr reads. When herdr exits it does not stop the
daemon: the daemon is re-parented to the init process and keeps the socket, with
nobody on the read end of that pipe. The next herdr runs `startup` again, finds the
socket held, and its own daemon exits at once.

#### Problem

Every write to standard error fails once the pipe has no reader, and `eprintln!`
panics on a failed write. The panic happened on the connection thread before the
reply was written, so every action after a herdr restart failed with an empty reply
while `doctor`, which only connected and closed, said the daemon was fine. Either the
daemon has to keep answering after its herdr has gone, or it has to notice and exit
so the next `startup` owns the socket. Noticing needs a signal that exists on every
platform: a broken standard error is seen only when something is written, and means
nothing where the address is a named pipe.

#### Decision

The daemon keeps serving. It does not look for its herdr and does not exit because
it has gone. All standard error output goes through `src/stderr.rs`, which drops a
failed write, and lines written while serving go through the runtime's journal, so a
dead pipe cannot stop a reply. `doctor` sends a `ping` request, which the daemon
answers `pong` without reading a context or touching a take, and reports the daemon
as `ok` only when that answer arrives; otherwise it says the daemon did not answer
and names how to end it.

#### Why

The daemon keeps the speech model resident, and ending it because its herdr
restarted would throw that away and lose a take that was being recorded. With
standard error unable to stop a reply, the daemon the new herdr finds answers. A
`ping` reaches the same reading, writing and journal lines a keypress does, so the
probe fails where a keypress would; a bare connect could not.

## 3. Target pane

### Context

herdr passes an invocation context to every plugin command: `focused_pane_id`,
`focused_pane_agent`, `focused_pane_cwd`, `focused_pane_status`, `tab_id`,
`tab_label`, `workspace_id`, `selected_text`.

### Problem

Deriving the target from `herdr agent list` requires guessing between the focused
pane, the calling tab and the workspace, and the guess fails silently as soon as
two agents are live in the same place.

### Decision

The target is the pane herdr names in the invocation context. Nothing is inferred.
An explicit target may still be passed for scripted use.

### Why

The multiplexer knows the answer exactly; recomputing it can only introduce a
disagreement between what the user is looking at and where the text is delivered.

## 4. Pipeline

Four stages, each with an interface and more than one implementation, and a
live preview that reads the same recording while a hold is down.

### Capture

Audio comes from `cpal`, which covers the three platforms with one interface. The
input device is selected **by name**, never by index: device indices shift as soon
as a headset is connected or removed, and a shifted index sends the recording to a
different input in silence.

Recorded audio is 16 kHz mono. After each take the mean volume is checked; below
the configured threshold the take is rejected as "wrong input" rather than passed
to recognition, because a silent recording otherwise reaches the transcriber and
comes back as a single punctuation mark.

### Transcription

Three interchangeable engines:

- `command` — an arbitrary external program that reads audio and prints text.
  The default, because it is the fast path: `whisper-cli` transcribes a
  70-second take in 1.65 seconds against the built-in engine's 12 to 14 seconds
  for 66 seconds of the same speech with the same model.
- `candle` — the built-in engine, pure Rust, no external toolchain. Not the
  default, and fully supported: set `[stt] engine` to choose it. The model is
  chosen from a list with sizes and downloaded by `herdr-voice model --choose`.
  Models live in `<state>/models/candle/<identifier>/`, three files each, and a
  download is verified against a pinned byte count and SHA-256 before anything
  loads it: a truncated or substituted file is a named failure at that point
  rather than a confusing one later.
- `http` — any Whisper-compatible endpoint, cloud or a local server.

The model name and the spoken language are configuration, not code.

### Context

Assembled from herdr and from the repository the target agent works in:

- The last turns of that agent's conversation, read from its session transcript,
  each turn cut to its first 300 characters. Machine turns — task notifications,
  system reminders, cross-session messages — are filtered out; they carry nothing
  about speech.
- Recently touched file and directory names, taken from `git status` and the last
  commits, from the repository root rather than the agent's subdirectory.

Those two are the whole of it. The git branch, the pane title and the agent kind
are not collected.

Where the conversation comes from is `[context] source`. `transcript` reads the
session transcript and nothing else: when none is found, the take is biased on
file names alone. `pane` reads the pane's screen through `herdr pane read` and
never looks for a transcript. `auto`, the default, reads the transcript and
falls back to the pane's screen when it finds none.

The visible screen of a pane running a full-screen agent is deliberately **not**
the main source: it is mostly frame. The conversation transcript carries the
content instead.

### Rewrite

Fixes form only — file and directory names, flags, commands, foreign technical
terms, punctuation and capitalization — and never meaning, length or intent. Three
interchangeable engines:

- `agent` — a coding-agent command-line tool found in `PATH`, run in one-shot
  mode. Which agent, which model and which flags are configuration.
- `http` — an OpenAI-compatible endpoint, cloud or local server.
- `command` — an arbitrary external program.

A short phrase containing neither foreign terms nor names from the context skips
this stage, so trivial dictation is not delayed by a round trip.

When no engine produced the text — `engine = "off"`, no engine available, the phrase skipped as plain, or the engine failing — a deterministic sentence-case pass runs before delivery (section 7, `[rewrite] sentence_case`). When the text starts with a plain lowercase word (after leading whitespace and opening quotes or brackets), or the text after a sentence terminator (`.`, `?`, `!`, with any closing quotes or brackets and whitespace after it) starts with one, its first letter is uppercased. A leading token that is not a plain word (an interior capital, a digit or a connector, as in `iPhone`, `2nd`, `HTTP/2`, `github.com/foo` or `http://example.com`) is left alone, and no later word in that sentence is raised. A `:` is a connector only when the character directly after it is not whitespace and not an opening, closing or terminator character: `http://example.com`, `tel:+123` and `c:\x` stay one token, while a `:` followed by whitespace or at the end of the text is punctuation and the word ends before it (`hello:` and `hello: world` are capitalized as `Hello:` and `Hello: world`). It also turns a standalone `i` and its contractions (`i've`, `i'll`, `i'm`, `i'd`) into `I`/`I've`; a single-letter `i` inside a flag, path, dotted name or identifier (`-i`, `i/o`, `foo.i`, `i.example.com`, `.i`) is not standalone. Nothing else changes, and `sentence_case = false` delivers the raw transcript. It never touches text an engine returned.

If no engine is available, the transcript is delivered through that pass and the
user is told once, not on every take.

### Delivery

The text is **inserted** into the pane's input box and not submitted, which allows
several takes to be stacked and edited before sending. Submitting is opt-in.

One space goes ahead of what is typed into an input box, the live preview and an inserted final text alike, when the text in front of the cursor calls for it: `NOTE` becomes `NOTE fix the header`. What stands behind the cursor changes nothing about it, and where a look decides it, whitespace that the recognizer put at the beginning of the final text is left out.

| The text in front of the cursor | Space ahead | Example |
|---|---|---|
| is empty, or ends in whitespace or a line break | no | `NOTE ` becomes `NOTE fix the header` |
| ends in an opening bracket or quote mark, one of `([{“‘«‹„‚「『（［｛【〈《` | no | `NOTE (` becomes `NOTE (fix the header` |
| ends in a `"`, a `'` or a backtick that opens: at the start, behind whitespace, behind a mark of the row above, or behind another of these three that opens | no | `say "` becomes `say "fix the header` |
| ends in anything else | yes | `"NOTE"` becomes `"NOTE" fix the header` |

When the cursor stands at the start of a line and one single word fills the line above to its last column, the box does not tell whether a space or a line break stands between them, and the space is typed.

The space ahead is part of the preview: an update keeps it, and an erase takes it out with the rest. An erase counts none where the box may have cut a word at the end of the line above, because a hidden space and one the person took out look the same there. A preview that began in a pane without a box has no space ahead: an erase by its count leaves none out. For a final text the last look at the box decides, so what the person typed meanwhile counts. No space goes ahead of a submitted text, of a preview that began in a pane without a box, or of a final text whose look found no box, failed, or was disturbed by the person typing behind the marker.

A take that was delivered keeps neither its recording nor what the two text
stages produced, unless `[record] transcripts` says so. A take that ended some
other way keeps its recording either way — section 7. So does a take whose
transcript is one phrase repeated three or more times, the shape a transcriber
gives silence: it is delivered as usual, its recording is kept, and the reply, the
journal and, with `[ui] toasts` on, a toast say that it is probably not speech
and where the recording is.

With preview on, the display text is typed into the hold's pinned pane as it changes. An update sends only the difference: the graphemes behind the common beginning of the old and the new text are erased and the new ones typed after them, in one `herdr pane send-text <pane> <text>` call. An update types at most 700 new characters, the bound from which a final text goes in pieces: what does not fit is not tracked as typed and comes with the next answers, or with the final text. Unchanged text sends nothing, an empty answer from the server sends and reads nothing and leaves the last words in the box, and a last word the new text extends is erased and typed again whole, unless the call's 700 new characters cannot type past the word as it stands: then what fits is added behind it. The preview types no carriage return, newline or tab. A failed call is journaled once per take and the take goes on; only what herdr accepted counts as standing in the box.

The person can type into the same box, so the daemon looks at it before every erase, and one rule decides: a preview that stands whole right in front of the cursor is erased, by the characters that stand there, as far as the box tells; everything else is left alone. It reads the pane's bottom screen with `herdr pane read <pane> --source detection --format text`: `recent` lines beyond the screen would make herdr scroll an idle agent up and down in front of the person. The box is what stands between the last two frame lines, when its first line starts with the prompt `❯` and everything under the lower frame line is indented; a shell that printed a line of `─` has none.

The cursor is found with a marker: one character that stands neither in the box nor in the preview. herdr's queue keeps its order, so once the box shows it (read every 50 ms, at most 30 seconds, or 5 for a final text with no preview text in its pane), everything sent earlier has arrived, and what stands ahead of the marker stands ahead of the cursor. The first characters of a take's preview wait for such a marker, which shows the text on either side; the call that types them takes the marker off. So a preview goes into the middle of a sentence as well as behind it.

The comparison (`src/delivery/input_box.rs`) goes by the characters that are no whitespace, composed and decomposed letters alike, because the box hides spaces at the end of a line and the person may add or drop one. The count goes by what stands there: inside a line the spaces that show, at a line break the whitespace the preview has at that place. Where a break may cut a word longer than a line, none is counted, ahead of the preview or inside it. Elsewhere, while its place is in sight, the space ahead of the preview is counted only if the box shows one there or a wrap can hide it: with a full stop typed in its place, as in `NOTE.fix the header`, the erase leaves `NOTE.`. A space whose place has scrolled out of sight counts as it was typed.

| In front of the marker | The live preview before the final text | A preview kept from an earlier take, before a take's text or a new hold's first update | `cancel` of a kept preview |
|---|---|---|---|
| the whole preview; in a box that has scrolled, the end of the text ahead and the preview, at one place only | erased and checked, then the final text is typed | erased, then the new text is typed | erased |
| behind the text ahead, the first 24 characters or half of the preview, in a box that has not scrolled | the same | as the next row: the person has corrected it | as the next row |
| anything else with 24 characters in a row of the preview, or all of a shorter one as whole words, and any other box that has scrolled | the final text is not typed: `the input box changed during dictation` | the same, and the new text goes behind what is there | the same |
| nothing of the preview | the final text is typed | the new text is typed | nothing to erase |
| no box: the read failed, or the pane shows none | seen live preview: waits up to 5 seconds for a box, one read every 100 ms, the time of the first read included; if none shows, nothing is erased and the final text is not typed (`the live preview could not be erased`; a preview that had stopped: not typed, as above). Unseen live preview: erased by the count of graphemes sent, then the final text is typed; one that had stopped: not typed, as above | seen live preview: waits the same way; if none shows, left alone with a journal line and it stays tracked. Unseen live preview: erased by that count; one that had stopped is left alone | left alone with a journal line; it stays tracked, except that a new hold's first update forgets it | left alone, stays tracked |

One erase takes what stands there and the marker with it. When nothing is erased, the marker alone comes off. A marker the person typed behind stays where it is, and one that does not show in time, or a read that fails meanwhile, ends the erase as failed: nothing is sent, because nobody knows what stands in front of the cursor.

An update of a preview that has text in the box and is seen types no marker. It reads the box every 100 ms until it shows the text ahead, the preview and the text behind, and erases and types the difference; from then on the preview is tracked with the spaces it stands there with, as far as the box tells. Spaces typed at the box's end do not show, so the next look also allows for up to eight of them. While the pane shows no box, an update of a seen preview sends nothing and changes nothing tracked: the next update compares again. After 1 second, or when a read fails after one that did not match, nothing is sent and the preview stops for this take. The end of the take then looks with the marker. A preview that began in a pane without a box is unseen until a read finds it whole in one: its updates, its erase before a final text and `cancel` go by the count of what was typed. A preview is seen once a marker showed what stands around it when it began, or the look of an erase right before it did, or a later read found it whole. An empty answer from the server sends nothing, reads nothing and changes nothing, in a pane without a box too: the last words stay in the box, a tracked marker stays tracked, and the preview does not stop; only the first update of a hold still replaces a preview kept from an earlier take.

Backspaces are sent as U+007F characters. An update that erases and types sends both in one `send-text` call, the backspaces first; with more than 256 graphemes to erase, the earlier calls hold 256 backspaces each and nothing else, and the last one holds the remaining 1 to 256 and at most 700 new characters. An update that only adds characters goes as one call of the new characters. herdr queues the text of a call as one entry, so it takes a call whole or refuses it whole: a refused call leaves the box and what is tracked as the calls before it left them, and the update ends there. A call refused because the pane's queue is full is tried again every 100 ms until 5 seconds have passed since the erase began or since the last accepted call. Any other failure ends the erase. After a call that timed out the box may be as before that call or as after it, and the call may still arrive later: nothing more is sent for this preview, no further update either, until a look with a marker tells which of the two texts stands there: the erase at the end of the take, or `cancel`. Where both texts fit what a scrolled box shows, the erase takes the shorter one. An unseen preview has no look, so its erase by count takes no more than the shorter of the two texts. An update that only adds characters goes as today.

What stands in the box because of the preview stays tracked until it is gone: the preview with the space ahead of it, the spaces behind it and every marker but one the person typed behind. So a `cancel` after a failed erase finds and clears all of it, but for a space ahead that an erase does not count.

An accepted backspace is not yet worked off. Before a final text the box is read until it no longer shows the preview, for 60 seconds at most, and then a second marker behind the backspaces shows that all of them are done. When the whole preview or 24 characters of its beginning still stand there, the box ignored them and the erase has failed. Anything less is the person's, who may type meanwhile, or a letter left over by a space that could not be seen: the final text goes behind it. The second marker comes off right before the final text. It is typed only once the preview looks gone, because words typed behind it would keep it in the box. For `cancel` and a new hold's first update the daemon waits only until the box loses the first marker, for 5 seconds.

A pane that has had a preview keeps one deliverer with one lock for as long as the daemon runs, held from the wait for a box and the look to the last call that follows from it, the final text included. A new hold, `cancel` and a delivery in the same pane wait for each other there, and no other lock of the daemon is held meanwhile. A pane that never had one needs no lock, because the daemon refuses a new recording and `cancel` while a take is delivered.

After a failed erase the final text is not typed, because it would land in the middle of the preview: the reason is `the live preview could not be erased`, the preview stays tracked, and the toast says that `cancel` clears it. A seen live preview whose box stays hidden for the whole wait fails the same way, after its journal line that the preview was not erased names why there was no box. A final text that is not typed is a failed delivery like any other: the `delivery failed` journal line, a reply with the text, the toast, the take kept, and nothing submitted.

An inserted final text over 700 characters goes into a framed box in pieces of at most 256 graphemes and 700 characters, the space ahead typed with the first and each sent once the box shows the one before, because Claude Code folds more than about 800 characters that arrive at once into `[Pasted text]`. When a piece does not show within 5 seconds, or the pane shows no box any more, the rest goes in one call. A submitted text always goes in one call.

When a take fails before its delivery, the preview stays in the box, and the journal line and, with `[ui] toasts` on, the toast say that it was kept and that `cancel` clears it. A preview that had stopped gets the plain failure message, because `cancel` leaves that box alone. Previews are tracked per pane, so a kept one stays tracked across a take in another pane.

`cancel` goes through every tracked preview, by the columns above. One whose erase fails stays tracked for the next `cancel`, and one that a newer hold took over is left to that hold.

With no preview text and no marker of one in its pane (`dictate` without a kept preview, preview off, a hold too short to show any), an inserted final text gets a look of its own, because the box hides the spaces at the end of a line until a marker stands behind them. The call that types the text, or its first piece, takes the marker off. This look never keeps the text out of the box: when herdr refuses the marker, the marker does not show in time, the box goes away meanwhile, or the person types more than whitespace behind the marker, the text is typed without the space ahead, and one journal line says why: `typing without a look at the input box ahead: pane=<pane>; <why>`. A marker left in the box this way stays there, and `cancel` does not clear it. A pane that shows no box gets no marker and no such line.

When the call that types a preview's first characters or a final text takes the marker off, a character typed since the read that showed the marker is lost to the backspace and the marker stays, and a Backspace pressed then costs the character in front of the marker. An arrow key pressed while the marker is awaited, or a space, a line break or a character that repeats the end of the box typed then, goes unnoticed, because the box looks as if the text behind the marker had always stood there. An input box that ignores backspaces keeps the marker.

A hold shorter than `min_hold_ms` never writes into the box, never reads it for a kept preview and never erases.

### Preview

While a key is held with `[preview] enabled`, the input box shows the live
transcript, and the batch transcript replaces it when the key comes up. Only
`[stt] engine = "http"` offers a preview: the endpoint already configured for
the take is polled with the uncommitted tail of the recording, and every other
engine runs the take exactly as without the key. When preview is switched on
with another engine, or with an empty `[stt] url`, the daemon says so once at
start and runs the take without a preview.

A poller thread of its own serves one hold, started when the hold goes live. `end_take` asks it to stop before stopping the recorder, so the take ends where the key came up and not where a slow preview request returned, and joins its thread after the recorder has stopped and before the take is transcribed. It waits `poll_ms` between requests and sends nothing until its window holds a second of audio. It copies the window's samples out of the recorder's buffer under the buffer's lock and encodes a 16 kHz mono WAV in memory after releasing it, so the callback that delivers audio never waits on a request. The request's prompt is the committed text.

The window reaches from its start to the live edge. It starts at the take's beginning, and after a commit `overlap_ms` before the end of the audio the committed words came from. An answer carries no times, so that end is estimated: the words it left open, as a share of all its words, times the length of the audio it was given for, is how far it lies before the live edge. One request carries at most `tail_ms + overlap_ms`. When the window has grown past that, the words the last answer left open are committed first and the window moves up behind them, because the audio cut off its front would take their words out of the preview. So speech without a sentence end, a late answer or a failed request costs no word while the last answer is at most `tail_ms` of audio old.

The answer is one line: control characters and newlines become single spaces, whitespace runs collapse and the ends are trimmed. Then it loses its ellipses, three or more dots or U+2026, because a recognizer writes one at every pause and it ends no sentence. A space takes the place of one, a mark behind it moves up to the word (`wait...?` shows as `wait?`), and quotation marks or brackets with nothing else between them go too. The final transcript keeps its ellipses.

The words of the answer that repeat the end of the committed text are removed, compared without sentence punctuation, quote marks, brackets or case, because the window begins before the end of that text's audio and the engine hears those words again. The display text is the committed text followed by what is left of the partial. When the longest prefix of the partial ending in a sentence terminator — a `.`, `?` or `!` followed by whitespace, the end, or a closing quote or bracket, which the prefix includes — is the same in two consecutive partials, that prefix is appended to the committed text, which only ever grows at its end. One request is in flight at a time, and an answer slower than `poll_ms` skips the ticks it overran.

A request that fails or exceeds its bound leaves the display on its last text and the take goes on; the failure is written to the journal once per take. An answer that cleans to nothing sends nothing and reads nothing: the box keeps the last words and the preview goes on.

Nothing polls while no take is recording, and a preview adds no long-lived process and no thread beyond the one poller of a live hold; its keystrokes reach the pane through the same bounded herdr calls as delivery (section 4, "Delivery").

### Bounds on outward calls

Every program the daemon waits for has a bound, so a program that stops answering
becomes a message and not a thread that never returns.

| Call | Bound | What the person gets after it |
|---|---|---|
| `herdr pane send-text` with the final text, `agent prompt`, `notification show` | 10 seconds; a piece of a long text that the pane's full queue refuses is tried again for 5 seconds | The `delivery failed` journal line and a reply naming herdr; the take is kept |
| `herdr pane read`, before recognition | 5 seconds | The take goes on with file names alone; the failure is in the bias journal line |
| `herdr pane read`, for a look at the input box | 5 seconds | A look that finds none counts as a pane without a box (section 4, "Delivery") |
| the transcriber command | 60 seconds, `[stt] command_timeout_seconds` | The take is reported as failed, naming the program, the bound and the key; the take is kept |
| the rewrite command | 30 seconds | The transcript is delivered without the engine's rewrite (through the sentence-case pass when `[rewrite] sentence_case` is on) and the failure is told once |
| the preview request, while a hold records | 2 seconds; 16 seconds for the rest of the take once one timed out, so a slow server gets to answer | The display keeps its last text and the take goes on; the first failure is in the journal once per take |
| `herdr pane send-text` with the preview's text, its backspaces or the marker | 10 seconds; a call with backspaces, the marker, or a piece of a long text, when the pane's full queue refuses it, is tried again for 5 seconds | During the take, one journal line per take, and the take goes on; after a call that timed out, nothing more is sent for that preview, no further update either, until the erase at the end of the take or `cancel` looks with a marker (an unseen preview's erase by count takes no more than the shorter of the two texts). Before the final text, the text is not typed and the delivery fails; with no preview text in the pane, a refused marker costs only the space ahead, with one journal line, and one that timed out is waited for as if herdr had taken it. A call refused because the queue is full leaves the box and what is tracked as the calls before it left them. On `cancel`, a journal line, and the preview stays tracked |
| a marker showing in the box | 30 seconds; 5 seconds before a final text with no preview text in its pane | The erase has failed, as in the row above; at a take's start the preview types nothing and the next update tries again; with no preview text in the pane, the final text is typed without the space ahead, with one journal line |
| an erase waiting for a box a seen live preview should be erased from | 5 seconds, one read every 100 ms, the time of the first read included, and a read under way when they end is waited for | No box: nothing is erased. Before the final text, the delivery fails with `the live preview could not be erased`; on `cancel`, one journal line, and the preview stays tracked |
| the preview leaving the box after an erase | 60 seconds before a final text, 5 seconds otherwise | The erase has failed |

On the `dictate` path the pane read, transcription, rewrite and delivery run in turn inside the client's 120-second wait, so the message that arrives names the program and not the daemon. With a herdr that does not answer at all, the bounds add up to these seconds:

| Take | Sum | With two toasts of 10 |
|---|---|---|
| no preview in the pane | read 5 + transcription 60 + rewrite 30 + look 5 + text 10 = 110 | 130 |
| `dictate` into a pane with a kept preview | read 5 + transcription 30 + rewrite 30 + look 5 + text 10 = 80 | 100 |
| a hold with a live preview | preview request 16 + read 5 + transcription 30 + rewrite 30 + erase read 5 = 86 | 106 |

A final text over 700 characters adds one read of 5 where it is typed. These sums take the transcription as one request of 30 seconds or a command of 60; a preview exists only with `http`. With herdr wedged as well, each failure also raises a toast through it, bounded at 10 seconds: a take without a preview then reaches 130 seconds, past the client's 120-second wait, so the client's report can come first and the take still finishes and is journaled. On a hold there is no client waiting; the watcher is back within the same sum and the report is the journal line.

A herdr that answers but refuses or lags as long as it may takes longer, because each step then uses its whole time:

| Step | Longest, in seconds |
|---|---|
| a call that types backspaces, a marker, or one piece of a long text | refusals 5 + the call after them 10 = 15 |
| waiting for a marker, a final text with no preview text in its pane aside | 30 + the last read 5 = 35 |
| waiting for a piece to show | 5 + the last read 5 = 10 |
| a look before a final text with no preview text in its pane | read 5 + marker 15 + its wait 5 + the last read 5 = 30 |
| a take's first update | read 5 + marker 15 + its wait 35 + text 10 = 65 |
| waiting for a box before an erase | 5 + the last read 5 = 10 |
| a further update that erases one batch | waiting for the box 1 + the last read 5 + the one call 15 = 21 |
| erasing a preview of one batch before the final text | waiting for a box 10 + marker 15 + its wait 35 + the one call 15 + waiting for the box 65 + the second marker 15 + its wait 35 + taking it off 15 = 205 |
| the same for `cancel` or a new hold's first update | waiting for a box 10 + marker 15 + its wait 35 + the one call 15 + waiting for the box 10 = 85 |

The end of a hold waits for the preview request or the update in flight, whichever it is, and then runs the take: update 21 + read 5 + transcription 30 + rewrite 30 + erase 205 + text 10 = 301 seconds for a preview of up to 255 graphemes and a text of up to 700 characters, toasts aside. A hold that ends in its first update adds 44, or 69 when the first one replaces a kept preview, and one that finds a `cancel` at work in its pane waits for that first. Every further 256 graphemes add 15. A take with no preview in its pane takes at most read 5 + transcription 60 + rewrite 30 + look 30 + text 10 = 135 seconds on the same terms. `cancel` waits for its erase too, so its client gets the 120-second wait of `dictate`.

The toast of a delivery failure goes through the same herdr and has its own 10-second bound, so when herdr is the program that wedged, the journal line is the report to rely on and the toast is best effort.

## 5. Push-to-talk

### Context

Key release is not available. herdr's keybindings fire on press only, and the
terminal keyboard protocol that reports releases depends on the outer terminal
supporting it, which Terminal.app and others do not.

### Problem

Hold-to-talk needs to know when the key was released.

### Decision

Release is inferred from the absence of auto-repeat. Each repeat stamps the
current time; the daemon records while stamps keep arriving and stops when none
has arrived for `release_ms`, one second by default. A hold shorter than
`min_hold_ms` (default 300 milliseconds) is a stray tap: its recording is
discarded without transcription.

### Why

Auto-repeat is produced by the operating system on all three platforms and reaches
the plugin through herdr's ordinary keybindings. It needs no accessibility
permission, no additional program and no terminal-specific protocol.

A gap in the stream of repeats is not proof that the key came up. It is equally
what a busy machine produces while the key is still down, and the daemon cannot
tell the two apart. One second is about twelve times the 85 millisecond median
repeat interval recorded in `docs/evidence.md`, and about ten times the largest
gap observed there at the start of a hold, 99 milliseconds. It therefore absorbs
a stall an order of magnitude worse than anything that has been measured.

The price is a tail on every hold: recording runs for a second after the key
comes up, and the text arrives that much later. A shorter gap buys that second
back and risks the opposite failure — one hold split into two takes, the second
of which can fall below `min_hold_ms` and be discarded without transcription, so
the end of what was said disappears. The value is a configuration key rather
than a constant because the measurement that would settle it, the worst gap
inside a hold on a loaded machine, is issue #56 and has not been made.

A toggle action remains for long dictation, where holding a key for a minute is
worse than pressing it twice.

## 6. Indicators

While a take runs, three surfaces say what it is doing. Three because the
sidebar can be collapsed, and then only the tab bar is left; two mechanisms,
because one rename paints two of them. While a hold records with preview on,
the input box shows the live text described in section 4 "Preview" while the
token shows REC; the batch transcript replaces it when the key comes up.

| surface | painted by |
|---|---|
| the tab bar at the top | the tab's label |
| the sidebar's tab row | the tab's label — the same rename paints both |
| the sidebar's agent row | a token on the pane |

There are three states, each shown as a word and the time spent in it, and two
looks, chosen by `[ui] style`:

| state | glyphs: token | glyphs: tab | text: token | text: tab |
|---|---|---|---|---|
| recording | `● 0:05` ↔ `○ 0:05` | `● 0:05` | `REC 0:05` ↔ `REC 0 05` | `REC 0:05` |
| transcribing | `✎ 0:03` ↔ `✐ 0:03` | `✎ 0:03` | `TRANSCR 0:03` ↔ `TRANSCR 0 03` | `TRANSCR 0:03` |
| fixing | `✦ 0:02` ↔ `✧ 0:02` | `✦ 0:02` | `FIX 0:02` ↔ `FIX 0 02` | `FIX 0:02` |

The glyph look says the state with a mark instead of the word: a dot while
recording, a pencil while transcribing, a star while fixing, each followed by the
clock. On the token the mark alternates with its hollow twin — `●`/`○`, `✎`/`✐`,
`✦`/`✧` — so the row shows that the take is alive; the tab carries the filled mark.
These are marks of the kind the herdr-radar plugin draws in front of an agent's
title, and none of them has an emoji presentation: an emoji is drawn in its own
colours, two cells wide, while these take the colour the row gives them. The text
look is the word and the clock alone. Its blink is the colon turning into a space,
so no form begins or ends with a blank — herdr trims whitespace off either end of
a token value, and the width would change with it.

Each animation changes one character for another of the same width: a filled mark
for its hollow twin, or the colon for a space. By East Asian Width the colon and
the space are Narrow and `✎ ✐ ✦ ✧` are Neutral, all drawn one cell wide; `●` and
`○` are Ambiguous, which a terminal draws one cell wide unless it is
set to draw Ambiguous characters wide, in which case both widen together. The text
after the mark never moves.

The clock is minutes and seconds with the minutes uncapped, so a take nobody
ended reads as `43:11` instead of reading as though it had just begun. Recording
counts from the start of the recording; transcribing and fixing count from the
moment that stage began, because each publication of a stage carries its own
time stamp. Transcribing begins when the recording stops, so its clock includes
collecting the context that recognition is given.

**`auto` is the default.** It gives the glyph look when herdr's configuration file
contains the line herdr-radar opens its managed sidebar block with,
`# >>> herdr-radar sidebar block`, and the text look otherwise — including when
the file cannot be found or read. The block is there exactly while the radar draws
the agents panel: the radar's own switch back to herdr's panel removes it. The file
is found the way `doctor` finds it, and it is read once per take, before the take's
first paint; the take keeps that look to its end.

The radar's rows have no cell for this plugin's token, so beside the radar the
visible part is the tab suffix, which the radar prints in front of each title when
its `show_tab` setting is on. On herdr's own panel the token is shown by the
person's sidebar rows, and its colour comes from their `rules`, for example:

```toml
[ui.sidebar.agents]
rows = [["state_icon", "workspace", "tab"], [
  "agent",
  { token = "$voice", rules = [
    { starts_with = "●", fg = "#c04a4a" },
    { starts_with = "○", fg = "#c04a4a" },
    { starts_with = "REC", fg = "#c04a4a" },
    { starts_with = "✎", fg = "#c78a1f" },
    { starts_with = "✐", fg = "#c78a1f" },
    { starts_with = "TRANSCR", fg = "#c78a1f" },
    { starts_with = "✦", fg = "#907aa9" },
    { starts_with = "✧", fg = "#907aa9" },
    { starts_with = "FIX", fg = "#907aa9" },
  ] },
]]
```

A thread of its own does all the drawing. It wakes every `blink_ms`, reads what
the take path published, and paints; nothing that runs herdr sits between the
key and the recording. The token is written on every tick, and every tick of a
take advances its frame by one: the marks and the colon alternate on it, so the
alternation's speed is `blink_ms` too. The tab is renamed
only when its steady form differs from the one last written there, which, with a
clock in every state, is once a second.

**The token is never cleared.** It is written with a time to live of three
renewals and stays alive only because it keeps being renewed, so when a take
ends the thread stops renewing and the token is gone within 1.8 seconds at the
default. A daemon that finishes, wedges or is killed leaves no token behind, and
there is no exit path on which a clearing call could be missed.

**The tab label is the half that has to be put back.** A rename has no time to
live, so the thread reads the label before it decorates anything, keeps that
value, and writes it back when the take ends. If the label is by then not what
the thread last wrote, somebody renamed the tab during the take: it is left as
it is, and that is recorded.

A daemon that was killed puts nothing back, and the label would otherwise keep a
recording suffix forever. At start the next daemon lists every tab and takes off
any suffix this plugin can have written. No form carries a marker, so a suffix is
recognised by its shape, which is closed: one of the words `REC`, `TRANSCR`,
`FIX` or one of the filled marks `●`, `✎`, `✦`, then a space and a clock, at the
very end of the label and either the whole label or after a space. Labels left by
older daemons, whose forms all began with `🎙️`, are cut from that marker. The
price of having no marker is that a tab a person named so that it ends that way —
say `release FIX 1:00` or `notes ● 1:00` — is cleaned up once at daemon start as
though a take had left it. The start-up sweep runs whether or not
the tab indicator is switched on: the key says that this plugin does not decorate,
and it cannot mean that decorations it left earlier stay forever.

A draw that fails — herdr absent, slow, or refusing — is recorded once per take,
and drawing carries on being attempted; the take itself is untouched, and the
restore at the end is attempted regardless. Giving up for the rest of the take
would be worse than a missing indicator: the token lives by being renewed, so a
thread that stopped renewing would let it lapse and the sidebar would say the
take was over while the person was still speaking.

Toasts announce completion and errors. They go through `herdr notification show`,
which answers that it showed the message whether or not anyone could see it, and
which cannot be asked where notifications go: herdr's `[ui.toast] delivery`
decides that, and the default is `off`.

`doctor` reports what is missing: microphone permission, model, rewrite engine,
herdr version, and where herdr is configured to send notifications. It reads that
setting from herdr's configuration file, since herdr offers no other way to learn
it, and says what is configured there rather than what is in effect. `terminal`
and `system` are reported as a warning, `off` and an unreadable file as missing
(`docs/evidence.md`, "Where herdr sends notifications").

## 7. Configuration

A TOML file in the plugin's configuration directory. Every key has a default, so
an absent file means the defaults.

```toml
[audio]
input = ""                # device name; empty means the system default
silence_db = -60

[stt]
engine = "command"        # command | candle | http
model  = "large-v3-turbo"
language = "auto"
command_timeout_seconds = 60   # stop a command transcriber after this long

[rewrite]
engine = "agent"          # agent | http | command | off
agent  = "auto"
model  = "sonnet"
args   = []
skip_if_plain = true
thinking = true           # http only; false sends "reasoning_effort": "none" so a
                          # reasoning model answers at once
sentence_case = true      # sentence-case text no rewrite engine returned
prompt_file = ""

[context]
source = "auto"            # auto | transcript | pane
conversation_turns = 6
file_names = 40
prompt_chars = 600

[ptt]
release_ms = 1000
min_hold_ms = 300

[ui]
sidebar_token = true      # the token on the sidebar's agent row
tab_indicator = true      # the suffix on the tab label
blink_ms = 600            # the renewal interval, and so the animation rate; floor 100
style = "auto"            # auto | glyphs | text; auto means glyphs beside herdr-radar
toasts = true

[delivery]
submit = false

[preview]
enabled = false           # poll the [stt] http endpoint while a hold records
poll_ms = 750             # request interval; floor 100
tail_ms = 10000           # uncommitted audio per request, capped with overlap; floor 1000
overlap_ms = 1000         # audio before the last commit re-sent for context

[record]
transcripts = false       # keep each take's transcript and rewrite on disk
```

`[stt] command_timeout_seconds` is read only by `engine = "command"`. A transcriber
that is still running after it is stopped together with what it started, and the
take is reported as failed, naming the program, the bound and this key. A value
under 1 is raised to 1. It is a key because a slower transcriber on a long take is a
legitimate reason to wait longer; the other bounds in the table under "Bounds on
outward calls" are not keys.

`blink_ms` is raised to 100 ms when a configuration file asks for less. Every
tick runs up to three herdr subprocesses — a listing, a rename and a token — so
the interval is a rate limit on child processes and not only a blink rate, and a
value of a few milliseconds turns the drawing thread into a spin competing with
the take for the machine. A hundred milliseconds is ten ticks a second, slower
than the twelve-a-second keypress path the plugin already sustains. It is a
floor rather than a refusal: an out-of-range value is not a reason to stop the
daemon starting.

`[preview] enabled` defaults to `false`. Switched on, a held key polls the
uncommitted tail of the recording through the `[stt] engine = "http"` endpoint
every `poll_ms` and shows the live text in the input box (section 4, "Preview");
`[stt] url` must be set as well. Any other configured engine gives no preview:
the daemon says so once at start and runs the take as though the key were off.
`tail_ms` is how much audio past the last commit a request carries before the
words still open are committed too (section 4, "Preview"), and `overlap_ms` the
audio before a commit re-sent with it so a word split across the commit point is
heard in context; a request never carries more than `tail_ms + overlap_ms`.
`poll_ms` is raised to 100 ms and `tail_ms` to 1000 ms when a
configuration file asks for less; `overlap_ms` has no floor above zero, and zero re-sends none of the committed audio. The preview request's
2-second bound in the table under "Bounds on outward calls" is not a key.

`[rewrite] sentence_case` defaults to `true`. Whenever no rewrite engine produced the text — `engine = "off"`, no engine available, the phrase skipped as plain, or the engine failing — the transcript goes through the sentence-case pass described in section 4 "Rewrite" before delivery. Text an engine returned is delivered exactly as returned and is never changed by this key. Setting it to `false` delivers the raw transcript in every one of those cases. An unavailable engine is told once, not on every take; its notice says the transcript is delivered without the engine's rewrite.

`[record] transcripts` is off, and with it off a take leaves nothing behind, with
one exception: a take whose transcript is one phrase repeated keeps its recording
(section 4, "Delivery"). Otherwise its recording is removed once the text has been
delivered, and no transcript is written anywhere. Switched on, each finished take keeps its recording and writes
one file beside it — `<state>/takes/<the take's name>.json`, the same name the
recording already has — holding the transcript recognition returned, the text the
rewrite returned, and which of five things the rewrite did: ran, was switched off,
was skipped as a plain phrase, was unavailable, or was called and failed.

A take that ended some other way keeps its recording whatever the key says: when
recognition is unavailable, when it fails, when herdr refuses the delivery, and
when the daemon stops with the key still down. Each of those says where the file
is, in the reply or in the plugin's own output, so that it can be recovered by
hand.

The last fifty takes are kept, counted by take rather than by file, so a recording
and its record go together. `doctor` names the directory. Nothing is sent
anywhere: what is written is written and read on the machine that made it, and
deleting the file, or the directory, is what removes it.

**`transcripts` here and `transcript` under `[context]` are two different
things.** This key is about what *you* said: the words recognition made of your
speech. `[context] source = "transcript"` is about what the *agent* said — the
session transcript of the conversation in the pane, read to bias recognition
towards terms already on screen. Switching this key on keeps your speech; that
one has never written anything.

Keybindings are **not** part of this file. A herdr plugin manifest cannot declare
keys, so they live in the user's herdr configuration; the `setup` action prints
the exact snippet and offers to append it, and repairs bindings left by the
plugin's previous id — see section 7a.

## 7a. The id, and what a machine carries from before it changed

The plugin's id is `herdr-voice`. It was `haurylau.voice` until issue #73, and the
id is not internal: a keybinding names it, herdr names a configuration directory
after it, and the socket and the state directory are derived from it.

A machine that had the plugin under the old id therefore carries three things the
rename leaves behind, and each is answered rather than left:

- **Keybindings that name an id herdr no longer knows.** `setup` reports each one,
  offers in one question to rewrite those blocks and append whatever is missing,
  and does both in one write. A question that nobody could answer — standard
  input ended or could not be read — is reported as such and exits 1; a declined
  offer exits 0. The rewrite replaces the quoted value on the `command` line
  and nothing else, so the block does not move, the key does not change, and a
  comment above it goes on describing the binding under it. What was written is
  read back before it is written: a value spelled some other way that TOML
  allows is reported as left alone, with the line to change, and the run exits
  non-zero. A key that is still dead is a failure, whatever else landed.
- **A configuration file in a directory nothing reads.** `setup` names it, names
  the directory the plugin reads now, and gives the command that moves it. It does
  not move it: one question, one action.
- **A daemon from the old build, holding the old socket.** It is reparented to the
  init process, so no herdr restart ends it. `setup` connects to the old socket and,
  when something answers, names it and how to end it. On Windows the address is a
  name in the pipe namespace with no path, and that sentence is not printed.

Nothing of this reaches a person who does not run `setup`, so the daemon reads the
herdr configuration once at start and, when a binding still names the old id,
raises one notice saying how many keys, which ones, and that `setup` repairs them.
The trigger is the dead bindings themselves, so it stops when they are repaired.
It is raised on a thread of its own: the call it makes has no timeout, and it is
the one notice raised before the daemon is serving.

The old id lives in one constant. The old locations are found as siblings of the
ones in use rather than derived a second time — herdr hands a plugin its
directories in environment variables that end in the id herdr knows it by, so the
second derivation would answer with the paths in use today.

## 8. Distribution

Installed with `herdr plugin install aliaksandr-haurylau-godel/herdr-voice`. A
tagged release publishes archives for macOS on arm64 and x86_64, Linux on x86_64
and arm64, and Windows on x86_64, each with a `.sha256` beside it. The manifest's
`build` entries call `scripts/install.sh` on macOS and Linux and
`scripts/install.ps1` on Windows, which work out the archive for the running
platform from the manifest's own `version`, fetch it, refuse it if its bytes do
not match the published digest, and unpack it to `target/release`. Where no
archive is published for the platform they compile instead, saying so; where the
archive cannot be reached at all they stop rather than compiling unasked. A tag
`vX.Y.Z` therefore has to be cut from a commit whose manifest says `X.Y.Z`: the
installed checkout is a shallow clone with no tags, so the manifest is the only
place the script can learn what to ask for.

The digest comes from the same release as the archive, so it establishes that
what arrived is what was published — a truncated download, a damaged one, an
archive swapped in transit. It does not establish who published it: anyone able
to rewrite a release asset can rewrite the digest beside it. Signing is what
would carry that, and it is out of scope here.

A fork installs the upstream archives. Both scripts name this repository, so
`herdr plugin install <fork>/herdr-voice` fetches from here for the matching tag
rather than from the fork. A fork that publishes its own releases has to change
that constant.

The repository is public, and the author works on client projects. A leak gate
runs in two places on the same rule set: a pre-commit hook and a CI job. It blocks
ordinary secrets plus employer, client and internal-system identifiers, and
absolute home paths that expose an account name.

## 9. Open questions

1. Whether `herdr plugin install` can fetch from a repository that is not public.
   The herdr binary contains no GitHub token handling and does contain `rev-parse`,
   which suggests a git clone; this only matters if the repository is ever closed.
2. How the built-in `candle` engine compares with whisper.cpp in speed and
   accuracy on the same recordings. One number exists now and it is not
   flattering: on a 66-second take with `large-v3-turbo` on Metal, the built-in
   engine took 12 to 14 seconds against `whisper-cli`'s 1.65 seconds for 70
   seconds of speech — roughly eight times slower with the same model. Two
   reasons are known and both are upstream: the weights cannot be loaded as F16,
   because `candle-transformers` 0.11 mixes F32 constants into the Whisper graph,
   and its decoder derives positional embeddings from the whole prefix on every
   step, so it must be re-fed each time and decoding is quadratic in the tokens
   generated. The model chosen matters more than either: `tiny` transcribes the
   same take in about a second. A proper comparison, on the same recordings and
   for accuracy as well as speed, is still open.
3. Windows as a whole: key auto-repeat through herdr, the named pipe, audio
   capture. Tracked as a separate issue for someone with a Windows machine.
4. The built-in engine's decoder has no floor on how far a window advances. A
   model that emits a timestamp one step past the window's start moves the seek
   by two frames, so a thirty-second window can take some fifteen hundred passes
   to cross. This matches the reference implementation and is not a hang, but
   with no temperature fallback there is one fewer thing stopping a degenerate
   window.
5. Recording starts with a short delay while the capture device opens, so the
   first fraction of a second of speech can be lost. A permanently open capture
   stream would remove it at the cost of holding the microphone open.
6. Whether the environment a daemon was started with, the `HERDR_*` variables it
   uses to reach herdr for indicators, notifications and delivery, still reaches the
   herdr that replaced the one that started it. A daemon left behind by a restart
   answers requests, but if those variables name something that went with the old
   herdr, its calls to herdr fail. Not yet measured.
