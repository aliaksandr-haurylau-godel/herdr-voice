//! The configuration file, and a default for every key.
//!
//! Only the keys this issue needs are read: `doctor` reports on the model and the
//! rewrite engine. Keys belonging to later stages are ignored rather than refused,
//! so a file written for a later version does not stop the daemon. The location is
//! the directory herdr itself computes — `herdr plugin config-dir herdr-voice`
//! prints it even for a plugin that is not installed. See `tasks/3/DESIGN_3.md`,
//! section 4, and `docs/design.md`, section 7.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::transport::PLUGIN_ID;

pub const FILE_NAME: &str = "config.toml";

// `Eq` is absent on purpose: `silence_db` is an `f32`, which has no total
// ordering. Nothing here needs more than `PartialEq`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub audio: Audio,
    pub stt: Stt,
    pub rewrite: Rewrite,
    pub ui: Ui,
    pub delivery: Delivery,
    pub preview: Preview,
    pub context: Context,
    pub ptt: Ptt,
    pub record: Record,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Audio {
    /// The input device's name. Empty means the system default. Never an index:
    /// indices shift when a headset is connected and the recording goes elsewhere
    /// in silence.
    pub input: String,
    /// A take quieter than this, in decibels relative to full scale, is refused as
    /// the wrong input rather than passed on as speech.
    pub silence_db: f32,
}

impl Default for Audio {
    fn default() -> Self {
        Audio {
            input: String::new(),
            silence_db: -60.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Stt {
    /// A model identifier, not a file name: the file is `ggml-<model>.bin`.
    pub model: String,
    /// `candle`, `http` or `command`. All three are built; `command` is the
    /// default.
    pub engine: String,
    /// The spoken language, or `auto` to let the engine decide.
    pub language: String,
    /// The program and its arguments for `engine = "command"`, with `{audio}`,
    /// `{model}` and `{language}` replaced before it runs. Provisional name.
    pub command: Vec<String>,
    /// The endpoint address for `engine = "http"`. Empty means unconfigured.
    pub url: String,
    /// An optional bearer token for `engine = "http"`. Empty means no
    /// `Authorization` header is sent.
    pub token: String,
    /// The model name sent in the request for `engine = "http"`. Separate
    /// from `model`, which stays a local-model identifier for `engine =
    /// "command"` and is not read by the http engine.
    pub http_model: String,
    /// How long `engine = "command"` lets the program run before it is stopped
    /// and the take is reported as failed. Not a cap on work somebody wants to
    /// wait for: it exists so a program that hangs becomes a message. Read through
    /// `load`, which raises anything under `MIN_COMMAND_TIMEOUT_SECONDS` to it.
    pub command_timeout_seconds: u64,
}

impl Stt {
    /// A bound of zero would stop every program the moment it started.
    pub const MIN_COMMAND_TIMEOUT_SECONDS: u64 = 1;
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Rewrite {
    pub engine: String,
    pub agent: String,
    /// The address for `engine = "http"`. Empty means unconfigured.
    /// Provisional name (`docs/decisions.md`, 2026-09-04, #36).
    pub url: String,
    /// An optional bearer token for `engine = "http"`. Empty means no
    /// `Authorization` header is sent.
    pub token: String,
    /// Sent as the request body's `model` field for `engine = "http"`.
    /// May be empty; some local servers accept that and pick their own.
    pub model: String,
    /// The program and its arguments for `engine = "command"`, with
    /// `{transcript}` and `{bias}` replaced before it runs. `{transcript}`
    /// is force-appended when absent; `{bias}` never is.
    pub command: Vec<String>,
    /// Whether a short transcript with no foreign term and no name from the
    /// collected bias string skips the engine entirely.
    pub skip_if_plain: bool,
    /// For `engine = "http"`: `false` sends `"reasoning_effort": "none"` so a
    /// model that reasons by default answers at once. `true`, the default,
    /// sends no such field and the server decides.
    pub thinking: bool,
    /// Whether delivered text that no rewrite engine produced gets the
    /// deterministic sentence-case pass (`rewrite::case`). Text an engine
    /// returned is never changed by it.
    pub sentence_case: bool,
}

impl Default for Stt {
    fn default() -> Self {
        Stt {
            model: "large-v3-turbo".to_string(),
            // `command` — whisper-cli — is the default because it is the fast
            // path: measured at 1.65 s for a 70-second take against the
            // built-in engine's 12-14 s for 66 seconds with the same model
            // (`docs/evidence.md`). `candle` is fully supported and needs no
            // external program; it is chosen by setting this key.
            engine: "command".to_string(),
            language: "auto".to_string(),
            command: Vec::new(),
            url: String::new(),
            token: String::new(),
            http_model: String::new(),
            // Sixty seconds is about thirty-six times the 1.65 seconds a
            // 70-second take needed (`docs/evidence.md`), and under the client's
            // two-minute wait for `dictate`, so a timeout is reported by name
            // rather than as a daemon that did not answer.
            command_timeout_seconds: 60,
        }
    }
}

impl Default for Rewrite {
    fn default() -> Self {
        Rewrite {
            engine: "agent".to_string(),
            agent: "auto".to_string(),
            url: String::new(),
            token: String::new(),
            model: String::new(),
            command: Vec::new(),
            skip_if_plain: true,
            thinking: true,
            sentence_case: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Ui {
    pub toasts: bool,
    /// The token on the pane's row in the sidebar.
    pub sidebar_token: bool,
    /// The suffix on the tab's label, which paints the tab bar and the
    /// sidebar's tab row at once.
    pub tab_indicator: bool,
    /// How often the token is rewritten, which is also how fast it blinks. The
    /// token's time to live is three times this and is not configurable, so the
    /// two cannot be set into a combination that makes the token lapse between
    /// renewals.
    ///
    /// Read through `load`, which raises anything under `MIN_BLINK_MS` to it.
    pub blink_ms: u64,
    /// How the indicator looks: one-cell marks in front of the word, or the
    /// word and the clock alone. `auto` picks the marks when herdr's agents
    /// panel is drawn by the herdr-radar plugin, whose rows use marks of the
    /// same kind, and the text otherwise (`indicator::resolve`).
    pub style: Style,
}

/// The values of `[ui] style`. A value outside these fails the file, the way
/// any other value of the wrong shape does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Style {
    #[default]
    Auto,
    Glyphs,
    Text,
}

impl Style {
    /// The spellings the file accepts, for the settings popup's list.
    pub const VALUES: &'static [&'static str] = &["auto", "glyphs", "text"];
}

impl Ui {
    /// The smallest renewal interval a configuration file can ask for.
    ///
    /// Every tick runs up to three herdr subprocesses — a listing, a rename and
    /// a token — so the interval is a rate limit on child processes, not only a
    /// blink rate. A hundred milliseconds is ten ticks a second, which is
    /// slower than the twelve-a-second keypress path this plugin already
    /// sustains and so is certainly affordable; anything much under it turns
    /// the drawing thread into a spin that competes with the take for the
    /// machine. It is a floor rather than a refusal because an out-of-range
    /// value is not a reason to stop the daemon starting.
    pub const MIN_BLINK_MS: u64 = 100;
}
impl Default for Ui {
    fn default() -> Self {
        Ui {
            toasts: true,
            sidebar_token: true,
            tab_indicator: true,
            blink_ms: 600,
            style: Style::Auto,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Ptt {
    /// How long after the last keypress a hold counts as released.
    ///
    /// One second, derived from the auto-repeat measurements in
    /// `docs/evidence.md`: an 85 ms median repeat interval and a largest
    /// observed start-of-hold gap of 99 ms, so this survives a stall an order
    /// of magnitude worse than anything measured. It is a default rather than a
    /// constant because the case it exists to survive — the worst gap inside a
    /// hold on a loaded machine — has not been measured (issue #56).
    pub release_ms: u64,
    /// Shorter than this is a tap, not a hold: the recording is discarded
    /// without transcription and the person is told it was a tap.
    pub min_hold_ms: u64,
    /// Tap to toggle: one press starts a recording with its live preview and
    /// the next press ends it and delivers. Off keeps hold-to-talk.
    pub toggle: bool,
}

impl Default for Ptt {
    fn default() -> Self {
        Ptt {
            release_ms: 1000,
            min_hold_ms: 300,
            toggle: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Delivery {
    pub submit: bool,
}

/// The live preview: while a key is held, the uncommitted tail of the
/// recording is re-transcribed through the `[stt] engine = "http"` endpoint
/// every `poll_ms` and the text is shown in the input box.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Preview {
    /// Whether a hold polls at all. Off by default: a preview sends requests
    /// to the recognition endpoint while somebody is still speaking.
    pub enabled: bool,
    /// How often the uncommitted tail is sent, in milliseconds. Read through
    /// `load`, which raises anything under `MIN_POLL_MS` to it.
    pub poll_ms: u64,
    /// How much uncommitted audio past the last commit one request carries
    /// before the window is trimmed, in milliseconds: once the uncommitted
    /// audio exceeds this, the request carries the last `tail_ms + overlap_ms`
    /// of it instead, and never more than `tail_ms + overlap_ms` back from the
    /// live edge. Read through `load`, which raises anything under
    /// `MIN_TAIL_MS` to it.
    pub tail_ms: u64,
    /// How much audio before the last commit a request re-sends with the
    /// tail, so a word split across the commit point is heard in context, in
    /// milliseconds.
    pub overlap_ms: u64,
}

impl Preview {
    /// The shortest interval between two preview requests. A zero interval
    /// would be a loop with no wait in it, and ten requests a second is
    /// already more than the endpoint needs.
    pub(crate) const MIN_POLL_MS: u64 = 100;
    /// The shortest tail worth sending: less than a second of audio is what
    /// polling waits for before the first request.
    pub(crate) const MIN_TAIL_MS: u64 = 1_000;
}

impl Default for Preview {
    fn default() -> Self {
        Self {
            enabled: false,
            poll_ms: 750,
            tail_ms: 10_000,
            overlap_ms: 1_000,
        }
    }
}

/// What the plugin keeps of a take's words. Off, because a transcript is what
/// somebody said in their own room and keeping it is their decision, not the
/// plugin's.
///
/// `transcripts` here and `[context] source = "transcript"` are different things:
/// this is what the person said, and that is what the agent said. See
/// `docs/design.md` section 7.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Record {
    pub transcripts: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Context {
    /// `auto`, `transcript` or `pane`. Kept as a plain string here, the same
    /// permissive way `Stt::engine` is read; `bias::source::resolve` is where
    /// this becomes a checked `Source` or an error, once, at daemon start.
    pub source: String,
    /// How many of the target agent's conversation turns to keep, after the
    /// service-turn filter.
    pub conversation_turns: usize,
    /// How many recently touched file and directory names to keep.
    pub file_names: usize,
    /// The character cap on the finished bias string.
    pub prompt_chars: usize,
}

impl Default for Context {
    fn default() -> Self {
        Context {
            source: "auto".to_string(),
            conversation_turns: 6,
            file_names: 40,
            prompt_chars: 600,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Vars {
    pub config_dir: Option<String>,
    pub xdg_config_home: Option<String>,
    pub home: Option<String>,
}

impl Vars {
    pub fn from_env() -> Vars {
        Vars {
            config_dir: std::env::var("HERDR_PLUGIN_CONFIG_DIR").ok(),
            xdg_config_home: std::env::var("XDG_CONFIG_HOME").ok(),
            home: std::env::var("HOME").ok(),
        }
    }
}

pub fn directory(vars: &Vars) -> Option<PathBuf> {
    if let Some(given) = &vars.config_dir {
        return Some(PathBuf::from(given));
    }
    if let Some(xdg) = &vars.xdg_config_home {
        return Some(
            PathBuf::from(xdg)
                .join("herdr/plugins/config")
                .join(PLUGIN_ID),
        );
    }
    vars.home.as_ref().map(|home| {
        PathBuf::from(home)
            .join(".config/herdr/plugins/config")
            .join(PLUGIN_ID)
    })
}

#[derive(Debug)]
pub enum Source {
    File(PathBuf),
    Defaults(Option<PathBuf>),
    Invalid { path: PathBuf, why: String },
}

#[derive(Debug)]
pub struct Loaded {
    pub config: Config,
    pub source: Source,
}

/// Why a file does not load, with its position and without the line it is about.
///
/// The parser's own text quotes the offending line, and a value written without its
/// quotes (`token = some-plain-value`) is then printed back, on a screen or into a
/// log. A line that sets a token is therefore named by its position only.
pub fn parse_failure(error: &toml::de::Error, text: &str) -> String {
    let Some(span) = error.span() else {
        return "the parser gave no position; check the file's syntax".to_string();
    };
    let before = &text[..span.start.min(text.len())];
    let line = before.matches('\n').count() + 1;
    let column = before
        .rsplit('\n')
        .next()
        .map_or(0, |last| last.chars().count())
        + 1;
    let source_line = text.lines().nth(line - 1).unwrap_or("");
    if source_line.to_ascii_lowercase().contains("token") {
        return format!(
            "line {line}: this line sets a token, so the parser's message is not shown; check \
             that the value is in quotes"
        );
    }
    format!("line {line}, column {column}: {}", error.message())
}

pub fn load(directory: Option<&Path>) -> Loaded {
    let Some(directory) = directory else {
        return Loaded {
            config: Config::default(),
            source: Source::Defaults(None),
        };
    };
    let path = directory.join(FILE_NAME);
    match std::fs::read_to_string(&path) {
        Err(_) => Loaded {
            config: Config::default(),
            source: Source::Defaults(Some(path)),
        },
        Ok(text) => match toml::from_str::<Config>(&text) {
            Ok(mut config) => {
                // Clamped here rather than where the value is used: a floor
                // applied at the point of use is a floor every future reader of
                // the key has to remember, and the drawing loop's own `.max(1)`
                // only keeps the loop from having no wait in it at all.
                config.ui.blink_ms = config.ui.blink_ms.max(Ui::MIN_BLINK_MS);
                config.stt.command_timeout_seconds = config
                    .stt
                    .command_timeout_seconds
                    .max(Stt::MIN_COMMAND_TIMEOUT_SECONDS);
                config.preview.poll_ms = config.preview.poll_ms.max(Preview::MIN_POLL_MS);
                config.preview.tail_ms = config.preview.tail_ms.max(Preview::MIN_TAIL_MS);
                Loaded {
                    config,
                    source: Source::File(path),
                }
            }
            Err(e) => Loaded {
                config: Config::default(),
                source: Source::Invalid {
                    path,
                    why: parse_failure(&e, &text),
                },
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!("herdr-voice-config-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create scratch");
        path
    }

    #[test]
    fn recording_transcripts_is_off_when_nothing_says_otherwise() {
        assert!(!Config::default().record.transcripts);
    }

    #[test]
    fn recording_transcripts_is_read_from_the_file() {
        let directory = scratch("record-on");
        std::fs::write(
            directory.join("config.toml"),
            "[record]\ntranscripts = true\n",
        )
        .unwrap();
        let loaded = load(Some(&directory));
        assert!(loaded.config.record.transcripts);
    }

    #[test]
    fn an_stt_table_with_only_engine_set_to_http_keeps_the_other_defaults() {
        let toml = r#"
            [stt]
            engine = "http"
        "#;
        let config: Config = toml::from_str(toml).expect("parse");
        assert_eq!(config.stt.engine, "http");
        assert_eq!(config.stt.url, "");
        assert_eq!(config.stt.token, "");
        assert_eq!(config.stt.http_model, "");
    }

    #[test]
    fn every_key_has_a_default() {
        let defaults = Config::default();
        assert_eq!(defaults.audio.input, "");
        assert_eq!(defaults.audio.silence_db, -60.0);
        assert_eq!(defaults.stt.model, "large-v3-turbo");
        assert_eq!(defaults.stt.engine, "command");
        assert_eq!(defaults.stt.language, "auto");
        assert!(defaults.stt.command.is_empty());
        assert_eq!(defaults.stt.url, "");
        assert_eq!(defaults.stt.token, "");
        assert_eq!(defaults.stt.http_model, "");
        assert_eq!(defaults.rewrite.engine, "agent");
        assert_eq!(defaults.rewrite.agent, "auto");
        assert!(defaults.rewrite.sentence_case);
    }

    #[test]
    fn a_rewrite_table_with_only_engine_set_keeps_the_other_defaults() {
        let toml = r#"
            [rewrite]
            engine = "http"
        "#;
        let config: Config = toml::from_str(toml).expect("parse");
        assert_eq!(config.rewrite.engine, "http");
        assert_eq!(config.rewrite.agent, "auto");
        assert_eq!(config.rewrite.url, "");
        assert_eq!(config.rewrite.token, "");
        assert_eq!(config.rewrite.model, "");
        assert!(config.rewrite.command.is_empty());
        assert!(config.rewrite.skip_if_plain);
        assert!(config.rewrite.thinking);
        assert!(config.rewrite.sentence_case);
    }

    #[test]
    fn sentence_case_is_on_by_default_and_can_be_switched_off() {
        assert!(Rewrite::default().sentence_case);
        let directory = scratch("sentence-case-off");
        std::fs::write(
            directory.join("config.toml"),
            "[rewrite]\nsentence_case = false\n",
        )
        .unwrap();
        let loaded = load(Some(&directory));
        assert!(!loaded.config.rewrite.sentence_case);
        assert!(
            matches!(loaded.source, Source::File(_)),
            "got {:?}",
            loaded.source
        );
    }

    #[test]
    fn the_ui_and_delivery_defaults_are_set() {
        let defaults = Config::default();
        assert!(defaults.ui.toasts);
        assert!(!defaults.delivery.submit);
    }

    #[test]
    fn a_file_that_sets_neither_table_keeps_both_defaults() {
        let directory = scratch("ui-delivery-absent");
        std::fs::write(directory.join("config.toml"), "[stt]\nmodel = \"small\"\n").unwrap();
        let loaded = load(Some(&directory));
        assert!(loaded.config.ui.toasts);
        assert!(!loaded.config.delivery.submit);
    }

    #[test]
    fn the_ui_and_delivery_tables_are_read_when_present() {
        let directory = scratch("ui-delivery-set");
        std::fs::write(
            directory.join("config.toml"),
            "[ui]\ntoasts = false\n\n[delivery]\nsubmit = true\n",
        )
        .unwrap();
        let loaded = load(Some(&directory));
        assert!(!loaded.config.ui.toasts);
        assert!(loaded.config.delivery.submit);
    }

    #[test]
    fn no_file_is_a_valid_state() {
        let directory = scratch("absent");
        let loaded = load(Some(&directory));
        assert_eq!(loaded.config, Config::default());
        match loaded.source {
            Source::Defaults(Some(path)) => assert_eq!(path, directory.join("config.toml")),
            other => panic!("expected defaults with a path, got {other:?}"),
        }
    }

    #[test]
    fn a_partial_file_keeps_the_other_defaults() {
        let directory = scratch("partial");
        std::fs::write(directory.join("config.toml"), "[stt]\nmodel = \"small\"\n").unwrap();
        let loaded = load(Some(&directory));
        assert_eq!(loaded.config.stt.model, "small");
        assert_eq!(loaded.config.rewrite.engine, "agent");
        assert!(
            matches!(loaded.source, Source::File(_)),
            "got {:?}",
            loaded.source
        );
    }

    #[test]
    fn a_key_of_a_later_stage_is_ignored_rather_than_fatal() {
        let directory = scratch("future");
        // The section has to be one no `Config` field claims, or this test
        // silently stops testing anything. `[ptt]` was that section until
        // issue #17 gave it fields, and `[indicator]` was it until issue #40
        // landed the indicator's keys under `[ui]`. `[keys]` is the next one:
        // keybindings live in herdr's own configuration today, and a section
        // for them here is claimed by nothing.
        std::fs::write(
            directory.join("config.toml"),
            "[keys]\ndictate = \"ctrl+d\"\n\n[stt]\nmodel = \"small\"\n",
        )
        .unwrap();
        let loaded = load(Some(&directory));
        assert_eq!(loaded.config.stt.model, "small");
        assert!(
            matches!(loaded.source, Source::File(_)),
            "got {:?}",
            loaded.source
        );
    }

    #[test]
    fn the_audio_table_is_read_now_that_capture_uses_it() {
        let directory = scratch("audio");
        std::fs::write(
            directory.join("config.toml"),
            "[audio]\ninput = \"Headset\"\nsilence_db = -55.5\n",
        )
        .unwrap();
        let loaded = load(Some(&directory));
        assert_eq!(loaded.config.audio.input, "Headset");
        assert_eq!(loaded.config.audio.silence_db, -55.5);
        // The rest still comes from the defaults.
        assert_eq!(loaded.config.stt.model, "large-v3-turbo");
    }

    #[test]
    fn an_unknown_key_inside_audio_is_ignored() {
        let directory = scratch("audio-unknown");
        std::fs::write(
            directory.join("config.toml"),
            "[audio]\ninput = \"Headset\"\nchannels = 2\n",
        )
        .unwrap();
        let loaded = load(Some(&directory));
        assert_eq!(loaded.config.audio.input, "Headset");
        assert!(
            matches!(loaded.source, Source::File(_)),
            "an unknown key must not make the file invalid, got {:?}",
            loaded.source
        );
    }

    #[test]
    fn a_broken_file_is_reported_and_the_defaults_are_used() {
        let directory = scratch("broken");
        std::fs::write(directory.join("config.toml"), "[stt\nmodel =").unwrap();
        let loaded = load(Some(&directory));
        assert_eq!(loaded.config, Config::default());
        match loaded.source {
            Source::Invalid { why, .. } => assert!(!why.is_empty()),
            other => panic!("expected invalid, got {other:?}"),
        }
    }

    #[test]
    fn the_recognition_keys_are_read() {
        let directory = scratch("stt");
        std::fs::write(
            directory.join("config.toml"),
            "[stt]\nengine = \"command\"\nlanguage = \"en\"\n\
             command = [\"whisper-cli\", \"-m\", \"{model}\", \"-f\", \"{audio}\"]\n",
        )
        .unwrap();
        let loaded = load(Some(&directory));
        assert_eq!(loaded.config.stt.engine, "command");
        assert_eq!(loaded.config.stt.language, "en");
        assert_eq!(loaded.config.stt.command.len(), 5);
        assert_eq!(loaded.config.stt.command[0], "whisper-cli");
        // The rest still comes from the defaults.
        assert_eq!(loaded.config.stt.model, "large-v3-turbo");
    }

    #[test]
    fn an_unknown_key_inside_stt_is_ignored() {
        let directory = scratch("stt-unknown");
        std::fs::write(
            directory.join("config.toml"),
            "[stt]\nengine = \"command\"\nbeam_size = 5\n",
        )
        .unwrap();
        let loaded = load(Some(&directory));
        assert_eq!(loaded.config.stt.engine, "command");
        assert!(
            matches!(loaded.source, Source::File(_)),
            "an unknown key must not make the file invalid, got {:?}",
            loaded.source
        );
    }

    #[test]
    fn the_context_table_defaults() {
        let defaults = Config::default();
        assert_eq!(defaults.context.source, "auto");
        assert_eq!(defaults.context.conversation_turns, 6);
        assert_eq!(defaults.context.file_names, 40);
        assert_eq!(defaults.context.prompt_chars, 600);
    }

    #[test]
    fn a_partial_context_table_keeps_the_other_defaults() {
        let directory = scratch("context-partial");
        std::fs::write(
            directory.join("config.toml"),
            "[context]\nsource = \"pane\"\n",
        )
        .unwrap();
        let loaded = load(Some(&directory));
        assert_eq!(loaded.config.context.source, "pane");
        assert_eq!(loaded.config.context.conversation_turns, 6);
        assert_eq!(loaded.config.context.file_names, 40);
        assert_eq!(loaded.config.context.prompt_chars, 600);
    }

    #[test]
    fn a_file_without_a_context_table_yields_all_four_defaults() {
        let directory = scratch("context-absent");
        std::fs::write(directory.join("config.toml"), "[stt]\nmodel = \"small\"\n").unwrap();
        let loaded = load(Some(&directory));
        assert_eq!(loaded.config.context, Context::default());
    }

    #[test]
    fn the_directory_herdr_gives_wins_then_xdg_then_home() {
        let given = Vars {
            config_dir: Some("/tmp/from-herdr".into()),
            xdg_config_home: Some("/tmp/xdg".into()),
            home: Some("/tmp/home".into()),
        };
        assert_eq!(directory(&given).unwrap(), PathBuf::from("/tmp/from-herdr"));

        let xdg = Vars {
            config_dir: None,
            ..given.clone()
        };
        assert_eq!(
            directory(&xdg).unwrap(),
            PathBuf::from("/tmp/xdg/herdr/plugins/config/herdr-voice")
        );

        let home = Vars {
            config_dir: None,
            xdg_config_home: None,
            home: Some("/tmp/home".into()),
        };
        assert_eq!(
            directory(&home).unwrap(),
            PathBuf::from("/tmp/home/.config/herdr/plugins/config/herdr-voice")
        );

        let nothing = Vars {
            config_dir: None,
            xdg_config_home: None,
            home: None,
        };
        assert_eq!(directory(&nothing), None);
    }

    #[test]
    fn the_ptt_table_has_defaults_and_is_read() {
        let directory = scratch("ptt");
        std::fs::write(directory.join("config.toml"), "[ptt]\nrelease_ms = 2500\n").unwrap();
        let loaded = load(Some(&directory));
        assert_eq!(loaded.config.ptt.release_ms, 2500);
        // The key the file did not name keeps its default.
        assert_eq!(loaded.config.ptt.min_hold_ms, 300);
    }

    #[test]
    fn the_ptt_defaults_are_the_documented_ones() {
        let config = Config::default();
        assert_eq!(config.ptt.release_ms, 1000);
        assert_eq!(config.ptt.min_hold_ms, 300);
    }

    #[test]
    fn the_ptt_toggle_key_defaults_false_and_is_read() {
        assert!(!Config::default().ptt.toggle);
        let directory = scratch("ptt-toggle");
        std::fs::write(directory.join("config.toml"), "[ptt]\ntoggle = true\n").unwrap();
        let loaded = load(Some(&directory));
        assert!(loaded.config.ptt.toggle);
    }

    #[test]
    fn the_indicator_keys_have_defaults_and_are_read() {
        let directory = scratch("indicator");
        std::fs::write(
            directory.join("config.toml"),
            "[ui]\nblink_ms = 250\ntab_indicator = false\n",
        )
        .unwrap();
        let loaded = load(Some(&directory));
        assert_eq!(loaded.config.ui.blink_ms, 250);
        assert!(!loaded.config.ui.tab_indicator);
        // The keys the file did not name keep their defaults.
        assert!(loaded.config.ui.sidebar_token);
        assert!(loaded.config.ui.toasts);
    }

    #[test]
    fn a_blink_interval_under_the_floor_is_raised_to_it_rather_than_obeyed() {
        let directory = scratch("blink-floor");
        std::fs::write(directory.join("config.toml"), "[ui]\nblink_ms = 5\n").unwrap();
        let loaded = load(Some(&directory));
        assert_eq!(
            loaded.config.ui.blink_ms,
            Ui::MIN_BLINK_MS,
            "five milliseconds is two hundred ticks a second, each of them up to three \
             herdr subprocesses"
        );
        // A value over the floor is left exactly as it was asked for.
        std::fs::write(directory.join("config.toml"), "[ui]\nblink_ms = 250\n").unwrap();
        assert_eq!(load(Some(&directory)).config.ui.blink_ms, 250);
    }

    #[test]
    fn the_transcriber_bound_defaults_to_sixty_seconds() {
        assert_eq!(Stt::default().command_timeout_seconds, 60);
        let directory = scratch("command-timeout-absent");
        std::fs::write(
            directory.join("config.toml"),
            "[stt]\nengine = \"command\"\n",
        )
        .unwrap();
        assert_eq!(
            load(Some(&directory)).config.stt.command_timeout_seconds,
            60
        );
    }

    #[test]
    fn the_transcriber_bound_is_read_from_the_file() {
        let directory = scratch("command-timeout-set");
        std::fs::write(
            directory.join("config.toml"),
            "[stt]\ncommand_timeout_seconds = 300\n",
        )
        .unwrap();
        assert_eq!(
            load(Some(&directory)).config.stt.command_timeout_seconds,
            300
        );
    }

    #[test]
    fn a_transcriber_bound_of_zero_is_raised_to_the_floor_rather_than_obeyed() {
        let directory = scratch("command-timeout-zero");
        std::fs::write(
            directory.join("config.toml"),
            "[stt]\ncommand_timeout_seconds = 0\n",
        )
        .unwrap();
        let loaded = load(Some(&directory));
        assert_eq!(Stt::MIN_COMMAND_TIMEOUT_SECONDS, 1);
        assert_eq!(loaded.config.stt.command_timeout_seconds, 1);
        std::fs::write(
            directory.join("config.toml"),
            "[stt]\ncommand_timeout_seconds = 1\n",
        )
        .unwrap();
        assert_eq!(load(Some(&directory)).config.stt.command_timeout_seconds, 1);
        assert!(
            matches!(loaded.source, Source::File(_)),
            "the file still loads"
        );
    }

    #[test]
    fn the_indicator_defaults_are_the_documented_ones() {
        let ui = Ui::default();
        assert!(ui.sidebar_token);
        assert!(ui.tab_indicator);
        assert_eq!(ui.blink_ms, 600);
        assert_eq!(ui.style, Style::Auto);
    }

    #[test]
    fn the_preview_defaults_are_off_and_the_documented_intervals() {
        let preview = Preview::default();
        assert!(!preview.enabled);
        assert_eq!(preview.poll_ms, 750);
        assert_eq!(preview.tail_ms, 10_000);
        assert_eq!(preview.overlap_ms, 1_000);
        assert_eq!(Config::default().preview, preview);
    }

    #[test]
    fn a_partial_preview_table_keeps_the_other_defaults() {
        let directory = scratch("preview-partial");
        std::fs::write(
            directory.join("config.toml"),
            "[preview]\nenabled = true\npoll_ms = 500\n",
        )
        .unwrap();
        let loaded = load(Some(&directory));
        assert!(loaded.config.preview.enabled);
        assert_eq!(loaded.config.preview.poll_ms, 500);
        assert_eq!(loaded.config.preview.tail_ms, 10_000);
        assert_eq!(loaded.config.preview.overlap_ms, 1_000);
        assert!(matches!(loaded.source, Source::File(_)));
    }

    #[test]
    fn preview_intervals_under_their_floors_are_raised_rather_than_obeyed() {
        let directory = scratch("preview-floors");
        std::fs::write(
            directory.join("config.toml"),
            "[preview]\npoll_ms = 0\ntail_ms = 5\noverlap_ms = 0\n",
        )
        .unwrap();
        let loaded = load(Some(&directory));
        assert_eq!(loaded.config.preview.poll_ms, Preview::MIN_POLL_MS);
        assert_eq!(Preview::MIN_POLL_MS, 100);
        assert_eq!(loaded.config.preview.tail_ms, Preview::MIN_TAIL_MS);
        assert_eq!(Preview::MIN_TAIL_MS, 1_000);
        assert_eq!(
            loaded.config.preview.overlap_ms, 0,
            "zero overlap is a valid choice, not a floor case"
        );
        std::fs::write(
            directory.join("config.toml"),
            "[preview]\npoll_ms = 300\ntail_ms = 4_000\noverlap_ms = 250\n",
        )
        .unwrap();
        let loaded = load(Some(&directory));
        assert_eq!(loaded.config.preview.poll_ms, 300);
        assert_eq!(loaded.config.preview.tail_ms, 4_000);
        assert_eq!(loaded.config.preview.overlap_ms, 250);
        assert!(matches!(loaded.source, Source::File(_)));
    }

    #[test]
    fn the_style_key_takes_its_three_values_and_refuses_any_other() {
        for (text, style) in [
            ("auto", Style::Auto),
            ("glyphs", Style::Glyphs),
            ("text", Style::Text),
        ] {
            let directory = scratch(&format!("style-{text}"));
            std::fs::write(
                directory.join("config.toml"),
                format!("[ui]\nstyle = \"{text}\"\n"),
            )
            .unwrap();
            assert_eq!(load(Some(&directory)).config.ui.style, style, "{text}");
        }
        let directory = scratch("style-absent");
        std::fs::write(directory.join("config.toml"), "[ui]\ntoasts = true\n").unwrap();
        assert_eq!(load(Some(&directory)).config.ui.style, Style::Auto);
        let directory = scratch("style-wrong");
        std::fs::write(directory.join("config.toml"), "[ui]\nstyle = \"neon\"\n").unwrap();
        assert!(
            matches!(load(Some(&directory)).source, Source::Invalid { .. }),
            "a value outside the three must not load"
        );
    }

    #[test]
    fn the_defaults_serialise_with_every_section_and_a_value_for_every_key() {
        let value = toml::Value::try_from(Config::default()).expect("the defaults serialise");
        let table = value.as_table().expect("a table");
        let mut names: Vec<&str> = table.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            ["audio", "context", "delivery", "preview", "ptt", "record", "rewrite", "stt", "ui"]
        );
        assert_eq!(table["audio"]["silence_db"].as_float(), Some(-60.0));
        assert_eq!(table["stt"]["engine"].as_str(), Some("command"));
        assert!(table["stt"]["command"].is_array());
        assert_eq!(table["stt"]["token"].as_str(), Some(""));
    }

    #[test]
    fn a_file_that_does_not_load_never_has_its_token_printed_in_the_reason() {
        for (tag, text) in [
            ("unquoted", "[rewrite]\ntoken = some-plain-value\n"),
            ("number", "[rewrite]\ntoken = 12345\n"),
        ] {
            let directory = scratch(&format!("token-in-reason-{tag}"));
            std::fs::write(directory.join("config.toml"), text).unwrap();
            let Source::Invalid { why, .. } = load(Some(&directory)).source else {
                panic!("{tag}: the file must not load");
            };
            assert!(
                !why.contains("some-plain-value") && !why.contains("12345"),
                "{tag}: {why}"
            );
            assert!(why.contains("line 2"), "{tag}: {why}");
            assert!(why.contains("token"), "{tag}: it says what to check: {why}");
        }
    }

    #[test]
    fn a_file_that_does_not_load_for_another_reason_keeps_the_parsers_words_and_the_position() {
        let directory = scratch("reason-position");
        std::fs::write(directory.join("config.toml"), "[ui]\nblink_ms = \"fast\"\n").unwrap();
        let Source::Invalid { why, .. } = load(Some(&directory)).source else {
            panic!("the file must not load");
        };
        assert!(why.contains("line 2"), "{why}");
        assert!(why.contains("invalid type"), "{why}");
        let directory = scratch("reason-syntax");
        std::fs::write(directory.join("config.toml"), "[audio\ninput = \"x\"\n").unwrap();
        let Source::Invalid { why, .. } = load(Some(&directory)).source else {
            panic!("the file must not load");
        };
        assert!(
            why.contains("line 1") && why.contains("expected `]`"),
            "{why}"
        );
    }

    #[test]
    fn a_failure_with_no_position_gives_no_message_of_the_parsers() {
        use serde::de::Error as _;
        let error = toml::de::Error::custom("token = 12345");
        let said = parse_failure(&error, "");
        assert!(!said.contains("12345"), "{said}");
        assert!(said.contains("no position"), "{said}");
    }

    #[test]
    fn the_position_is_the_line_and_the_column_of_the_value_and_never_the_line_itself() {
        let text = "[ui]\nblink_ms = \"fast\"\n";
        let error = toml::from_str::<Config>(text).unwrap_err();
        let said = parse_failure(&error, text);
        assert!(said.starts_with("line 2, column 12: "), "{said}");
        assert!(!said.contains('\n'), "{said}");
        assert!(!said.contains("blink_ms = "), "{said}");
    }

    #[test]
    fn the_column_is_counted_in_characters_not_bytes() {
        let text = "[audio]\ninput = \"ййй\" junk\n";
        let error = toml::from_str::<Config>(text).unwrap_err();
        let said = parse_failure(&error, text);
        assert!(said.contains("line 2, column 15"), "{said}");
    }

    #[test]
    fn only_the_line_that_sets_a_token_is_hidden() {
        let text = "[rewrite]\ntoken = \"ok\"\n[ui]\nblink_ms = \"fast\"\n";
        let error = toml::from_str::<Config>(text).unwrap_err();
        let said = parse_failure(&error, text);
        assert!(
            said.contains("line 4") && said.contains("invalid type"),
            "{said}"
        );
        assert!(!said.contains("sets a token"), "{said}");
    }

    #[test]
    fn a_token_key_in_capitals_is_hidden_too() {
        let text = "[rewrite]\nTOKEN = plain-value\n";
        let error = toml::from_str::<Config>(text).unwrap_err();
        let said = parse_failure(&error, text);
        assert!(
            said.contains("sets a token") && !said.contains("plain-value"),
            "{said}"
        );
    }
}
