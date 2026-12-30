//! Turning a take into text.
//!
//! One trait, one method: a take's path and its bias string in, a transcript out.
//! Everything an engine needs beyond those two — the model, the language, the
//! argument list — is given to it when it is built, because the path and the bias
//! string are the only things that change between takes. See
//! `tasks/13/DESIGN_13.md`, section 1.

pub mod candle;
pub mod catalogue;
pub mod command;
pub mod fetch;
pub mod http;
pub mod model;

use std::fmt;
use std::path::{Path, PathBuf};

use crate::config::Stt;

pub trait Engine: Send + Sync {
    fn transcribe(&self, audio: &Path, bias: &str) -> Result<String, EngineError>;
}

/// An engine that can transcribe a WAV file already in memory, which is what
/// the live preview posts: the tail of a recording that is still open has no
/// file to point at. Only the `http` engine offers it; a take with another
/// engine runs without a preview and exactly as it did before preview existed.
pub(crate) trait SamplesEngine: Send + Sync {
    /// `wav` is a complete 16-bit mono WAV file. `bound` limits this one
    /// request.
    fn transcribe_wav(
        &self,
        wav: &[u8],
        bias: &str,
        bound: std::time::Duration,
    ) -> Result<String, EngineError>;
}

#[derive(Debug)]
pub enum EngineError {
    /// A name that is none of the three.
    Unknown(String),
    /// An engine with nothing to run: `command` with an empty argument list,
    /// or `http` with an empty `url`.
    NotConfigured {
        engine: &'static str,
        key: &'static str,
        example: &'static str,
    },
    /// Anything the built-in engine could not do: a model that is not there or
    /// not right, a device, a take of the wrong shape, a decode that failed. The
    /// message is carried whole because each of those already names what to do.
    Candle(String),
    Model(model::ModelError),
    Command(command::CommandError),
    Http(http::HttpError),
}

/// The engines this build can be asked for.
pub(crate) const ENGINES: &[&str] = &["candle", "http", "command"];

/// What `[stt] command` might look like, taken from what the prototype ran.
const COMMAND_EXAMPLE: &str = r#"command = ["whisper-cli", "-m", "{model}", "-f", "{audio}", "-l", "{language}", "-np", "-nt"]"#;

/// What `[stt] url` might look like for `engine = "http"`.
const HTTP_EXAMPLE: &str = r#"url = "http://127.0.0.1:8080/v1/audio/transcriptions""#;

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EngineError::Unknown(name) => write!(
                f,
                "unknown [stt] engine {name:?}; it is one of {}",
                ENGINES
                    .iter()
                    .map(|e| format!("{e:?}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            EngineError::NotConfigured {
                engine,
                key,
                example,
            } => write!(
                f,
                "[stt] engine is {engine:?} but [stt] {key} is empty, so there is nothing \
                 to run. For example:\n  {example}"
            ),
            EngineError::Candle(why) => write!(f, "{why}"),
            EngineError::Model(e) => write!(f, "{e}"),
            EngineError::Command(e) => write!(f, "{e}"),
            EngineError::Http(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for EngineError {}

impl EngineError {
    /// Whether this failure is a request running out of its own bound. A
    /// preview raises its next bound only for this failure, never for a
    /// refused connection or a bad status.
    pub(crate) fn timed_out(&self) -> bool {
        matches!(
            self,
            EngineError::Http(http::HttpError::Failed {
                cause: crate::http_failure::Cause::TimedOut { .. },
                ..
            })
        )
    }
}

/// Whether a command's argument list asks this plugin for a model. One that does
/// not brings its own, and demanding ours would refuse a working setup.
pub fn wants_our_model(argv: &[String]) -> bool {
    argv.iter().any(|argument| argument.contains("{model}"))
}

/// What the configured engine wants from the models directory, and whether it is
/// there. One value, looked up once, read by both `check_with` and `doctor` — the
/// property PR #20 gave `doctor` when it stopped reading a model twice per run.
#[derive(Debug)]
pub enum ModelState {
    /// Nothing in this configuration would ever look for a model: the engine is
    /// `http`, or `command` with no `{model}` placeholder.
    NotUsed,
    /// The ggml file `[stt] command` asks for, unchanged in every respect.
    Ggml(Result<PathBuf, model::ModelError>),
    /// The directory `[stt] engine = "candle"` loads.
    Candle(Result<candle::store::Found, candle::store::StoreError>),
}

/// Everything that can be decided without reading weights.
#[derive(Debug)]
pub enum Ready {
    /// The ggml path when the argument list has a `{model}` placeholder, and
    /// `None` when it brings its own. Carried because `check_with` consumes the
    /// lookup and `resolve_with` builds only from what `check_with` returned.
    ///
    /// No `program` field: nothing reads one. `resolve_with` takes the whole
    /// argument list from the configuration, and giving `doctor` a program name
    /// to print would change the `command` engine's report, which is not this
    /// issue's to change.
    Command { model: Option<PathBuf> },
    /// The endpoint engine. `check_with` establishes that the url is set; nothing
    /// else about it can be judged without a request, which it does not make.
    Http,
    Candle {
        device: candle::device::Selection,
        model: candle::store::Found,
    },
}

/// The model this configuration would use, if it asks for one at all. Exposed so
/// that a caller who needs both the engine's readiness and the model's own state
/// — `doctor`, in particular — can locate it once and derive both from that
/// single result, instead of asking twice for the same read.
pub fn locate_configured_model(stt: &Stt, models: &Path) -> ModelState {
    match stt.engine.as_str() {
        "candle" => ModelState::Candle(candle::store::locate(
            models,
            &stt.model,
            catalogue::get(&stt.model),
        )),
        "command" if wants_our_model(&stt.command) => {
            ModelState::Ggml(model::locate(models, &stt.model))
        }
        _ => ModelState::NotUsed,
    }
}

/// Every check the daemon makes before it loads anything, and every check
/// `doctor` makes at all. Takes the lookup by reference so the caller keeps it:
/// `doctor` reports on the model separately from the engine, out of this one
/// value. Reads no weights, which is the whole reason it exists apart from
/// `resolve_with` (`tasks/15/DESIGN_15.md`, section 2c).
pub fn check_with(stt: &Stt, state: &ModelState) -> Result<Ready, EngineError> {
    match stt.engine.as_str() {
        "candle" => match state {
            ModelState::Candle(Ok(found)) => {
                // Every check that needs no weights, so `doctor` and the daemon
                // cannot disagree about a configuration the daemon will refuse.
                candle::precheck(found, &stt.language)?;
                Ok(Ready::Candle {
                    device: candle::device::select(),
                    model: found.clone(),
                })
            }
            ModelState::Candle(Err(why)) => Err(EngineError::Candle(why.to_string())),
            // Only reachable if a caller pairs a configuration with a lookup made
            // for a different one, which is a programming error rather than a
            // state a person can reach. Reported, never panicked on.
            other => Err(EngineError::Candle(format!(
                "the model was looked up for a different engine ({other:?}); this is \
                 a defect in the plugin, not in your configuration"
            ))),
        },
        "http" if stt.url.is_empty() => Err(EngineError::NotConfigured {
            engine: "http",
            key: "url",
            example: HTTP_EXAMPLE,
        }),
        "http" => Ok(Ready::Http),
        "command" => {
            if stt.command.is_empty() {
                return Err(EngineError::NotConfigured {
                    engine: "command",
                    key: "command",
                    example: COMMAND_EXAMPLE,
                });
            }
            let model = match state {
                ModelState::Ggml(Ok(path)) => Some(path.clone()),
                ModelState::Ggml(Err(e)) => return Err(EngineError::Model(e.clone())),
                _ => None,
            };
            Ok(Ready::Command { model })
        }
        other => Err(EngineError::Unknown(other.to_string())),
    }
}

/// `check_with`, and then build what it approved. Defined this way on purpose:
/// every error `doctor` prints is produced by the code the daemon runs, and the
/// only thing this adds is the load itself.
pub fn resolve_with(
    stt: &Stt,
    state: ModelState,
) -> Result<Box<dyn Engine + Send + Sync>, EngineError> {
    match check_with(stt, &state)? {
        Ready::Command { model } => Ok(Box::new(
            command::CommandEngine::new(stt.command.clone(), model, stt.language.clone())
                .with_bound(std::time::Duration::from_secs(stt.command_timeout_seconds)),
        )),
        Ready::Http => Ok(Box::new(http::HttpEngine::new(
            stt.url.clone(),
            stt.token.clone(),
            stt.http_model.clone(),
            stt.language.clone(),
        ))),
        Ready::Candle { device, model } => Ok(Box::new(candle::CandleEngine::new(
            &model,
            &stt.language,
            &device,
        )?)),
    }
}

/// The engine the live preview posts to, resolved once at daemon start from
/// `[stt]`. `Ok(None)` when preview is off; `Err` when it is on and the
/// configured engine cannot transcribe from memory, naming what to change.
pub(crate) fn preview_engine(
    stt: &Stt,
    enabled: bool,
) -> Result<Option<std::sync::Arc<dyn SamplesEngine>>, String> {
    if !enabled {
        return Ok(None);
    }
    if stt.engine != "http" {
        return Err(format!(
            "[preview] enabled needs [stt] engine = \"http\", and [stt] engine is {:?}; the \
             take runs without a preview. Set [stt] engine to \"http\", or set [preview] \
             enabled = false",
            stt.engine
        ));
    }
    if stt.url.is_empty() {
        return Err(
            "[stt] engine is \"http\" but [stt] url is empty, so the preview has nothing to \
             post to. Set [stt] url, or set [preview] enabled = false"
                .to_string(),
        );
    }
    Ok(Some(std::sync::Arc::new(http::HttpEngine::new(
        stt.url.clone(),
        stt.token.clone(),
        stt.http_model.clone(),
        stt.language.clone(),
    ))))
}

#[cfg(test)]
pub mod tests_support {
    use super::{Engine, EngineError};
    use std::path::Path;

    /// An engine that says whatever it was told to say.
    pub struct Fake(pub Result<String, String>);

    impl Engine for Fake {
        fn transcribe(&self, _audio: &Path, _bias: &str) -> Result<String, EngineError> {
            match &self.0 {
                Ok(text) => Ok(text.clone()),
                Err(why) => Err(EngineError::Unknown(why.clone())),
            }
        }
    }

    /// An engine that stops inside `transcribe` until the test lets it
    /// through, so the seconds a take spends in the pipeline become a window a
    /// test can act in. What arrives at the daemon while a take is being
    /// transcribed is the whole subject of several of them.
    pub struct BlockingFake {
        pub gate: std::sync::Arc<crate::gate::Gate>,
        pub text: String,
    }

    impl Engine for BlockingFake {
        fn transcribe(&self, _audio: &Path, _bias: &str) -> Result<String, EngineError> {
            self.gate.enter();
            Ok(self.text.clone())
        }
    }

    /// An engine that records the bias string it was called with, so a test can
    /// assert on it, alongside a canned result it returns the way `Fake` does.
    pub struct CapturingFake {
        result: Result<String, String>,
        received_bias: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    }

    impl CapturingFake {
        pub fn new(
            result: Result<String, String>,
        ) -> (Self, std::sync::Arc<std::sync::Mutex<Option<String>>>) {
            let received = std::sync::Arc::new(std::sync::Mutex::new(None));
            (
                CapturingFake {
                    result,
                    received_bias: received.clone(),
                },
                received,
            )
        }
    }

    impl Engine for CapturingFake {
        fn transcribe(&self, _audio: &Path, bias: &str) -> Result<String, EngineError> {
            *self.received_bias.lock().unwrap() = Some(bias.to_string());
            match &self.result {
                Ok(text) => Ok(text.clone()),
                Err(why) => Err(EngineError::Unknown(why.clone())),
            }
        }
    }

    /// One preview request as a fake saw it: how many 16 kHz samples the WAV
    /// carried, the prompt (the committed text), and the bound the poller
    /// handed the request.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct PreviewCall {
        pub samples: usize,
        pub prompt: String,
        pub bound: std::time::Duration,
    }

    /// The number of 16-bit samples in the WAV `audio::wav::encode` writes:
    /// the `data` chunk size at bytes 40..44, halved.
    fn wav_data_samples(wav: &[u8]) -> usize {
        match wav.get(40..44) {
            Some(bytes) => {
                let data = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                usize::try_from(data / 2).unwrap_or(0)
            }
            None => 0,
        }
    }

    /// A samples engine for the preview tests: records every call's audio
    /// length and prompt, and answers from a script in order, repeating the
    /// last answer once the script is spent.
    pub(crate) struct ScriptedSamples {
        script: Vec<Result<String, String>>,
        next: std::sync::atomic::AtomicUsize,
        calls: std::sync::Arc<std::sync::Mutex<Vec<PreviewCall>>>,
    }

    impl ScriptedSamples {
        pub(crate) fn new(
            script: &[Result<&str, &str>],
        ) -> (Self, std::sync::Arc<std::sync::Mutex<Vec<PreviewCall>>>) {
            let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let script = script
                .iter()
                .map(|answer| {
                    answer
                        .as_ref()
                        .map(|text| (*text).to_string())
                        .map_err(|why| (*why).to_string())
                })
                .collect();
            (
                Self {
                    script,
                    next: std::sync::atomic::AtomicUsize::new(0),
                    calls: std::sync::Arc::clone(&calls),
                },
                calls,
            )
        }
    }

    impl super::SamplesEngine for ScriptedSamples {
        fn transcribe_wav(
            &self,
            wav: &[u8],
            bias: &str,
            bound: std::time::Duration,
        ) -> Result<String, EngineError> {
            let samples = wav_data_samples(wav);
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(PreviewCall {
                    samples,
                    prompt: bias.to_string(),
                    bound,
                });
            }
            let at = self
                .next
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                .min(self.script.len().saturating_sub(1));
            match self.script.get(at) {
                Some(Ok(text)) => Ok(text.clone()),
                Some(Err(why)) => Err(EngineError::Unknown(why.clone())),
                None => Ok(String::new()),
            }
        }
    }

    /// A samples engine that stops inside the request until a gate is opened,
    /// so a test can act while a request is in flight.
    pub(crate) struct BlockingSamples {
        pub gate: std::sync::Arc<crate::gate::Gate>,
        pub text: String,
        calls: std::sync::Arc<std::sync::Mutex<Vec<PreviewCall>>>,
    }

    impl BlockingSamples {
        pub(crate) fn new(
            gate: std::sync::Arc<crate::gate::Gate>,
            text: &str,
        ) -> (Self, std::sync::Arc<std::sync::Mutex<Vec<PreviewCall>>>) {
            let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            (
                Self {
                    gate,
                    text: text.to_string(),
                    calls: std::sync::Arc::clone(&calls),
                },
                calls,
            )
        }
    }

    impl super::SamplesEngine for BlockingSamples {
        fn transcribe_wav(
            &self,
            wav: &[u8],
            bias: &str,
            bound: std::time::Duration,
        ) -> Result<String, EngineError> {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(PreviewCall {
                    samples: wav_data_samples(wav),
                    prompt: bias.to_string(),
                    bound,
                });
            }
            self.gate.enter();
            Ok(self.text.clone())
        }
    }

    /// An engine that records the bytes of the audio file it was asked to
    /// transcribe, so a test can compare what recognition saw.
    pub(crate) struct CapturingAudio {
        pub text: String,
        pub audio: std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    }

    impl Engine for CapturingAudio {
        fn transcribe(&self, audio: &Path, _bias: &str) -> Result<String, EngineError> {
            let bytes = std::fs::read(audio).unwrap_or_default();
            if let Ok(mut seen) = self.audio.lock() {
                seen.push(bytes);
            }
            Ok(self.text.clone())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stt(engine: &str, command: &[&str]) -> Stt {
        Stt {
            engine: engine.to_string(),
            command: command.iter().map(|s| s.to_string()).collect(),
            ..Stt::default()
        }
    }

    /// What `resolve` used to be. The daemon looks the model up itself now, so
    /// it can report the device before loading, and the one-line wrapper stopped
    /// having a caller outside these tests.
    fn resolve(stt: &Stt, models: &Path) -> Result<Box<dyn Engine + Send + Sync>, EngineError> {
        resolve_with(stt, locate_configured_model(stt, models))
    }

    fn nowhere() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("stt-resolve-{}", std::process::id()))
    }

    #[test]
    fn http_with_an_empty_url_names_the_key() {
        let error = match resolve(&stt("http", &[]), &nowhere()) {
            Err(error) => error,
            Ok(_) => panic!("an empty url must not resolve"),
        };
        let message = error.to_string();
        assert!(message.contains("[stt] url"), "got {message}");
    }

    #[test]
    fn http_with_a_url_resolves() {
        let mut config = stt("http", &[]);
        config.url = "http://127.0.0.1:1234/v1/audio/transcriptions".to_string();
        assert!(resolve(&config, &nowhere()).is_ok());
    }

    #[test]
    fn no_engine_reports_itself_unbuilt_any_more() {
        // #16 built http and #15 built candle, so nothing is left to be
        // "not built". Every engine now fails for a reason about this machine
        // rather than a reason about this build.
        for name in ["candle", "http", "command"] {
            if let Err(error) = resolve(&stt(name, &[]), &nowhere()) {
                let message = error.to_string();
                assert!(!message.contains("not built"), "{name}: {message}");
            }
        }
    }

    #[test]
    fn candle_no_longer_reports_itself_unbuilt() {
        let error = match resolve(&stt("candle", &[]), &nowhere()) {
            Err(error) => error,
            Ok(_) => panic!("with no model at all it cannot resolve"),
        };
        // candle is built; it fails for want of a model, not for want of code.
        let message = error.to_string();
        assert!(!message.contains("not built"), "got {message}");
        assert!(
            message.contains("large-v3-turbo"),
            "it must name the model: {message}"
        );
        assert!(
            message.contains("model --choose"),
            "it must say what to do: {message}"
        );
    }

    #[test]
    fn the_lookup_answers_for_the_engine_that_is_configured() {
        let models = nowhere();

        // http asks for nothing of ours.
        assert!(matches!(
            locate_configured_model(&stt("http", &[]), &models),
            ModelState::NotUsed
        ));
        // command with no placeholder brings its own.
        assert!(matches!(
            locate_configured_model(&stt("command", &["prog", "{audio}"]), &models),
            ModelState::NotUsed
        ));
        // command with a placeholder asks for the ggml file.
        assert!(matches!(
            locate_configured_model(&stt("command", &["prog", "-m", "{model}"]), &models),
            ModelState::Ggml(Err(_))
        ));
        // candle asks for its own directory — this is what changed.
        assert!(matches!(
            locate_configured_model(&stt("candle", &[]), &models),
            ModelState::Candle(Err(_))
        ));
    }

    #[test]
    fn check_with_approves_a_command_engine_and_keeps_its_model_path() {
        // Ready::Command carries the path because check_with consumed the lookup
        // and resolve_with builds only from what check_with returned.
        let path = std::path::PathBuf::from("/models/ggml-tiny.bin");
        let ready = check_with(
            &stt("command", &["prog", "-m", "{model}"]),
            &ModelState::Ggml(Ok(path.clone())),
        )
        .expect("must approve");
        match ready {
            Ready::Command { model } => assert_eq!(model, Some(path)),
            other => panic!("expected Command, got {other:?}"),
        }
    }

    #[test]
    fn check_with_refuses_an_empty_command_and_an_unknown_engine_as_before() {
        assert!(matches!(
            check_with(&stt("command", &[]), &ModelState::NotUsed),
            Err(EngineError::NotConfigured { .. })
        ));
        assert!(matches!(
            check_with(&stt("vosk", &[]), &ModelState::NotUsed),
            Err(EngineError::Unknown(_))
        ));
    }

    #[test]
    fn check_with_passes_a_store_failure_through_with_its_own_words() {
        let state = ModelState::Candle(Err(candle::store::StoreError::DigestMismatch {
            path: std::path::PathBuf::from("/models/candle/tiny/model.safetensors"),
        }));
        let error = check_with(&stt("candle", &[]), &state).expect_err("must refuse");
        let message = error.to_string();
        assert!(message.contains("digest"), "got {message}");
        assert!(message.contains("model --choose"), "got {message}");
    }

    #[test]
    fn resolve_with_never_disagrees_with_check_with() {
        // The property that makes the split safe. Everything check_with refuses,
        // resolve_with must refuse with the same words — it is defined as
        // check_with plus construction.
        let cases = [
            (stt("command", &[]), ModelState::NotUsed),
            (stt("vosk", &[]), ModelState::NotUsed),
            (stt("http", &[]), ModelState::NotUsed),
            (
                stt("candle", &[]),
                ModelState::Candle(Err(candle::store::StoreError::Missing {
                    dir: std::path::PathBuf::from("/models/candle/tiny"),
                    identifier: "tiny".to_string(),
                    absent: "model.safetensors",
                })),
            ),
        ];
        for (config, state) in cases {
            let checked = check_with(&config, &state).err().map(|e| e.to_string());
            let resolved = resolve_with(&config, state).err().map(|e| e.to_string());
            assert_eq!(checked, resolved, "for engine {:?}", config.engine);
            assert!(checked.is_some(), "for engine {:?}", config.engine);
        }
    }

    #[test]
    fn an_unknown_engine_lists_the_three() {
        let error = match resolve(&stt("vosk", &[]), &nowhere()) {
            Err(error) => error,
            Ok(_) => panic!("an unknown engine must not resolve"),
        };
        let message = error.to_string();
        for name in ENGINES {
            assert!(message.contains(name), "got {message}");
        }
    }

    #[test]
    fn a_command_engine_with_nothing_to_run_names_the_key_and_shows_one() {
        let error = match resolve(&stt("command", &[]), &nowhere()) {
            Err(error) => error,
            Ok(_) => panic!("an empty command must not resolve"),
        };
        let message = error.to_string();
        assert!(message.contains("[stt] command"), "got {message}");
        assert!(
            message.contains("whisper-cli"),
            "an example helps: {message}"
        );
    }

    #[test]
    fn a_command_that_asks_for_our_model_fails_when_there_is_none() {
        let error = match resolve(&stt("command", &["prog", "-m", "{model}"]), &nowhere()) {
            Err(error) => error,
            Ok(_) => panic!("a missing model must not resolve"),
        };
        assert!(matches!(error, EngineError::Model(_)), "got {error:?}");
    }

    #[test]
    fn a_command_that_brings_its_own_model_needs_none_of_ours() {
        assert!(!wants_our_model(&[
            "prog".to_string(),
            "{audio}".to_string()
        ]));
        assert!(resolve(&stt("command", &["prog", "{audio}"]), &nowhere()).is_ok());
    }

    #[test]
    fn only_a_timeout_counts_as_a_preview_timeout() {
        let failed = |cause| {
            EngineError::Http(http::HttpError::Failed {
                url: "http://h/v1".to_string(),
                cause,
            })
        };
        assert!(failed(crate::http_failure::Cause::TimedOut {
            bound: std::time::Duration::from_secs(2),
        })
        .timed_out());
        for cause in [
            crate::http_failure::Cause::ConnectionRefused,
            crate::http_failure::Cause::Answered {
                status: 503,
                explanation: "busy".to_string(),
            },
            crate::http_failure::Cause::Other {
                detail: "dns error".to_string(),
            },
        ] {
            assert!(!failed(cause).timed_out());
        }
        assert!(!EngineError::Http(http::HttpError::Unreadable {
            url: "http://h/v1".to_string(),
            detail: "no text".to_string(),
        })
        .timed_out());
        assert!(!EngineError::Unknown("timeout".to_string()).timed_out());
    }

    #[test]
    fn preview_resolves_only_for_http_and_only_when_switched_on() {
        let mut http = stt("http", &[]);
        http.url = "http://127.0.0.1:1234/v1/audio/transcriptions".to_string();
        assert!(
            matches!(preview_engine(&http, false), Ok(None)),
            "off asks for nothing, whatever the engine"
        );
        assert!(
            preview_engine(&http, true).is_ok_and(|engine| engine.is_some()),
            "the http engine can transcribe from memory"
        );
        for name in ["command", "candle", "vosk"] {
            let config = stt(name, &["prog", "{audio}"]);
            let why = preview_engine(&config, true)
                .err()
                .unwrap_or_else(|| panic!("{name} must not resolve a preview engine"));
            assert!(why.contains("[preview] enabled"), "{name}: {why}");
            assert!(why.contains("[stt] engine"), "{name}: {why}");
            assert!(why.contains("\"http\""), "{name}: {why}");
            assert!(why.contains("enabled = false"), "{name}: {why}");
        }
        let why = preview_engine(&stt("http", &[]), true)
            .err()
            .unwrap_or_else(|| panic!("an empty url must not resolve"));
        assert!(why.contains("[stt] url"), "{why}");
        assert!(why.contains("enabled = false"), "{why}");
    }

    #[cfg(unix)]
    #[test]
    fn command_timeout_seconds_reaches_the_engine_it_builds() {
        let config = Stt {
            engine: "command".to_string(),
            command: vec!["sh".to_string(), "-c".to_string(), "sleep 30".to_string()],
            command_timeout_seconds: 1,
            ..Stt::default()
        };
        let engine = resolve_with(&config, ModelState::NotUsed).expect("a command engine");
        let started = std::time::Instant::now();
        let message = engine
            .transcribe(Path::new("/takes/one.wav"), "")
            .expect_err("must time out")
            .to_string();
        assert!(started.elapsed() < std::time::Duration::from_secs(4));
        assert!(message.contains("within 1 second,"), "got {message}");
    }
}
