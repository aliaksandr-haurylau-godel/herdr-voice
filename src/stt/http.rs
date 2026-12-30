//! Transcribing by posting a take to a Whisper-compatible endpoint.
//!
//! Mirrors `src/rewrite/http.rs`'s shape: a dedicated `ureq::Agent` per
//! request, pooling disabled, a fixed timeout. Two differences the wire
//! contract requires: the request body is `multipart/form-data`, not JSON,
//! and the error says which of four causes failed (`src/http_failure.rs`;
//! `tasks/16/DESIGN_16.md`, section 1).

use std::io::Read;
use std::path::Path;
use std::time::Duration;

use super::{Engine, EngineError};
use crate::http_failure::{body_note, Cause};

/// A bound turns a hang into a message rather than a leaked thread — the same
/// reason `src/rewrite/http.rs`'s own `TIMEOUT` exists.
const TIMEOUT: Duration = Duration::from_secs(30);

/// The fixed boundary string for the request's `multipart/form-data` body.
const BOUNDARY: &str = "----herdr-voice-boundary";

pub struct HttpEngine {
    url: String,
    token: String,
    model: String,
    language: String,
    /// The bound `transcribe` gives the take's request. `new` passes
    /// `TIMEOUT`; a test passes a shorter one.
    timeout: Duration,
}

impl HttpEngine {
    pub fn new(url: String, token: String, model: String, language: String) -> HttpEngine {
        HttpEngine::with_timeout(url, token, model, language, TIMEOUT)
    }

    pub fn with_timeout(
        url: String,
        token: String,
        model: String,
        language: String,
        timeout: Duration,
    ) -> HttpEngine {
        HttpEngine {
            url,
            token,
            model,
            language,
            timeout,
        }
    }

    /// Posts one WAV, header and all, to the endpoint and reads `text` out of
    /// the answer. `bound` limits this request; on a timeout the message names
    /// it.
    fn post(&self, wav: &[u8], bias: &str, bound: Duration) -> Result<String, EngineError> {
        let body = build_body(wav, &self.model, &self.language, bias);

        // A dedicated agent for this bound, pooling disabled, as rewrite::http
        // does: ureq's 30-second connect timeout outranks `.timeout()`.
        let agent = ureq::AgentBuilder::new()
            .timeout(bound)
            .timeout_connect(bound)
            .max_idle_connections_per_host(0)
            .build();
        let mut request = agent.post(&self.url).set(
            "Content-Type",
            &format!("multipart/form-data; boundary={BOUNDARY}"),
        );
        if !self.token.is_empty() {
            request = request.set("Authorization", &format!("Bearer {}", self.token));
        }

        let response = request.send_bytes(&body).map_err(|e| {
            EngineError::Http(HttpError::Failed {
                url: self.url.clone(),
                cause: Cause::from_ureq(e, bound),
            })
        })?;

        // Unbounded, as `into_json` was: `into_string` would stop at 10 MB.
        let mut text = String::new();
        response
            .into_reader()
            .read_to_string(&mut text)
            .map_err(|e| {
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) {
                    // The headers arrived but the body ran out the request's
                    // bound: a timeout like any other.
                    EngineError::Http(HttpError::Failed {
                        url: self.url.clone(),
                        cause: Cause::TimedOut { bound },
                    })
                } else {
                    EngineError::Http(HttpError::Unreadable {
                        url: self.url.clone(),
                        detail: e.to_string(),
                    })
                }
            })?;
        let parsed: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
            EngineError::Http(HttpError::Unreadable {
                url: self.url.clone(),
                detail: format!("{e}; {}", body_note(&text)),
            })
        })?;

        match parsed.get("text").and_then(|t| t.as_str()) {
            Some(transcript) => Ok(transcript.to_string()),
            None => Err(EngineError::Http(HttpError::Unreadable {
                url: self.url.clone(),
                detail: format!("no text string in the response body; {}", body_note(&text)),
            })),
        }
    }
}

#[derive(Debug)]
pub enum HttpError {
    /// The request failed; `cause` says how (`src/http_failure.rs`).
    Failed { url: String, cause: Cause },
    /// A 2xx response whose body could not be read or does not parse as the
    /// expected JSON shape.
    Unreadable { url: String, detail: String },
    /// The take's own audio file could not be read, so no request was made.
    AudioUnreadable { path: String, detail: String },
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpError::Failed { url, cause } => write!(f, "{}", cause.describe(url)),
            HttpError::Unreadable { url, detail } => write!(
                f,
                "{url:?} answered with something this could not read: {detail}"
            ),
            HttpError::AudioUnreadable { path, detail } => {
                write!(f, "cannot read the recording {path:?}: {detail}")
            }
        }
    }
}

impl std::error::Error for HttpError {}

/// One `multipart/form-data` field: a name, its bytes, and whether it needs a
/// filename and content type (the `file` field) or not (every text field).
fn push_field(body: &mut Vec<u8>, name: &str, value: &[u8], as_file: bool) {
    body.extend_from_slice(format!("--{BOUNDARY}\r\n").as_bytes());
    if as_file {
        body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{name}\"; filename=\"take.wav\"\r\n\
                 Content-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
    } else {
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
        );
    }
    body.extend_from_slice(value);
    body.extend_from_slice(b"\r\n");
}

/// Builds the request body: `file` always present, `model`/`language`/
/// `prompt` only when the design's own presence rules say so
/// (`tasks/16/DESIGN_16.md`, section 2).
fn build_body(audio_bytes: &[u8], model: &str, language: &str, bias: &str) -> Vec<u8> {
    let mut body = Vec::new();
    push_field(&mut body, "file", audio_bytes, true);
    if !model.is_empty() {
        push_field(&mut body, "model", model.as_bytes(), false);
    }
    if language != "auto" {
        push_field(&mut body, "language", language.as_bytes(), false);
    }
    if !bias.is_empty() {
        push_field(&mut body, "prompt", bias.as_bytes(), false);
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
}

impl Engine for HttpEngine {
    fn transcribe(&self, audio: &Path, bias: &str) -> Result<String, EngineError> {
        let audio_bytes = std::fs::read(audio).map_err(|e| {
            EngineError::Http(HttpError::AudioUnreadable {
                path: audio.display().to_string(),
                detail: e.to_string(),
            })
        })?;
        self.post(&audio_bytes, bias, self.timeout)
    }
}

impl super::SamplesEngine for HttpEngine {
    fn transcribe_wav(
        &self,
        wav: &[u8],
        bias: &str,
        bound: Duration,
    ) -> Result<String, EngineError> {
        self.post(wav, bias, bound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    /// Accepts exactly one connection, reads the whole request (headers and,
    /// per `Content-Length`, the body), writes back a fixed HTTP response,
    /// then returns. Runs on a background thread so the test can drive a real
    /// `ureq` call against `http://127.0.0.1:<port>`.
    ///
    /// Draining the request fully before closing matters: a stream dropped
    /// while the kernel still holds unread bytes for it can turn the close
    /// into a reset instead of an orderly shutdown, which showed up as an
    /// intermittent, unrelated-looking read failure on the client side when
    /// this used to read a single fixed-size chunk and stop (`src/rewrite/
    /// http.rs`, and issue #36).
    fn respond_once(response_body: &'static str) -> (String, std::thread::JoinHandle<String>) {
        respond_once_with_status("200 OK", response_body)
    }

    /// The same double as `respond_once`, with the status line as a
    /// parameter — so a test can drive `ureq::Error::Status` without a
    /// second, near-duplicate listener implementation.
    fn respond_once_with_status(
        status_line: &'static str,
        response_body: &'static str,
    ) -> (String, std::thread::JoinHandle<String>) {
        serve_once(format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            response_body.len(),
            response_body
        ))
    }

    /// Serves one fixed, complete HTTP response text to one connection.
    fn serve_once(response: String) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let url = format!("http://{addr}/v1/audio/transcriptions");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let request = String::from_utf8_lossy(&read_request(&mut stream)).to_string();
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
            request
        });
        (url, handle)
    }

    /// Reads one whole HTTP request off `stream`: headers and, per
    /// `Content-Length`, the body.
    fn read_request(stream: &mut TcpStream) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                break pos + 4;
            }
            let n = stream.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                break buf.len();
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        let headers = String::from_utf8_lossy(&buf[..header_end.min(buf.len())]).to_string();
        let content_length: usize = headers
            .lines()
            .find_map(|line| {
                line.to_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().to_string())
            })
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        while buf.len() < header_end + content_length {
            let n = stream.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        buf
    }

    fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    /// Accepts one connection and reads it until the client gives up and
    /// closes: the server that never answers.
    fn never_answers() -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let url = format!("http://{addr}/v1/audio/transcriptions");
        let handle = std::thread::spawn(move || {
            // Polled with a deadline: a timeout that fires before the client
            // connects must end this thread, not hang the suite at `join`.
            listener.set_nonblocking(true).expect("nonblocking");
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(_) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => return,
                }
            };
            stream.set_nonblocking(false).expect("blocking stream");
            let mut chunk = [0u8; 4096];
            while matches!(stream.read(&mut chunk), Ok(n) if n > 0) {}
        });
        (url, handle)
    }

    /// The message of the failure a transcription produced.
    fn failure_of(engine: &HttpEngine, tag: &str) -> String {
        engine
            .transcribe(&wav_path(tag), "")
            .expect_err("must fail")
            .to_string()
    }

    fn wav_path(tag: &str) -> std::path::PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!("stt-http-test-{tag}-{}.wav", std::process::id()));
        std::fs::write(&path, b"RIFF....WAVEfmt ").expect("write fixture wav");
        path
    }

    #[test]
    fn the_transcript_is_read_back() {
        let (url, handle) = respond_once(r#"{"text":"pull request, not \"pulley quest\""}"#);
        let engine = HttpEngine::new(url, String::new(), String::new(), "auto".to_string());
        let text = engine
            .transcribe(&wav_path("the_transcript_is_read_back"), "")
            .expect("text");
        assert_eq!(text, "pull request, not \"pulley quest\"");
        let request = handle.join().expect("server thread");
        assert!(request.contains("multipart/form-data"), "got {request}");
        assert!(
            request.contains("name=\"file\""),
            "the file field must be present: {request}"
        );
    }

    /// The other tests in this module only check for substrings
    /// (`request.contains("name=\"model\"")` and similar), which cannot tell
    /// a well-formed multipart part from one missing its blank line or using
    /// a bare `\n` instead of the required `\r\n` — every substring still
    /// appears either way. This test captures one representative request
    /// (every optional field present) and compares its body byte-for-byte
    /// against the exact sequence the multipart spec requires, so a missing
    /// blank line or a wrong line ending fails the comparison.
    #[test]
    fn the_full_multipart_body_matches_the_spec_byte_for_byte() {
        let (url, handle) = respond_once(r#"{"text":"x"}"#);
        let engine = HttpEngine::new(
            url,
            String::new(),
            "whisper-1".to_string(),
            "ru".to_string(),
        );
        engine
            .transcribe(
                &wav_path("the_full_multipart_body_matches_the_spec_byte_for_byte"),
                "recent terms: pull request",
            )
            .expect("text");
        let request = handle.join().expect("server thread");
        let body = request
            .split_once("\r\n\r\n")
            .map(|(_, body)| body)
            .expect("a blank line must separate the request headers from the body");
        let expected = format!(
            "--{BOUNDARY}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"take.wav\"\r\n\
             Content-Type: application/octet-stream\r\n\r\n\
             RIFF....WAVEfmt \r\n\
             --{BOUNDARY}\r\n\
             Content-Disposition: form-data; name=\"model\"\r\n\r\n\
             whisper-1\r\n\
             --{BOUNDARY}\r\n\
             Content-Disposition: form-data; name=\"language\"\r\n\r\n\
             ru\r\n\
             --{BOUNDARY}\r\n\
             Content-Disposition: form-data; name=\"prompt\"\r\n\r\n\
             recent terms: pull request\r\n\
             --{BOUNDARY}--\r\n"
        );
        assert_eq!(body, expected);
    }

    #[test]
    fn the_model_field_is_sent_when_configured() {
        let (url, handle) = respond_once(r#"{"text":"x"}"#);
        let engine = HttpEngine::new(
            url,
            String::new(),
            "whisper-1".to_string(),
            "auto".to_string(),
        );
        engine
            .transcribe(&wav_path("the_model_field_is_sent_when_configured"), "")
            .expect("text");
        let request = handle.join().expect("server thread");
        assert!(
            request.contains("name=\"model\"") && request.contains("whisper-1"),
            "got {request}"
        );
    }

    #[test]
    fn the_model_field_is_absent_when_not_configured() {
        let (url, handle) = respond_once(r#"{"text":"x"}"#);
        let engine = HttpEngine::new(url, String::new(), String::new(), "auto".to_string());
        engine
            .transcribe(
                &wav_path("the_model_field_is_absent_when_not_configured"),
                "",
            )
            .expect("text");
        let request = handle.join().expect("server thread");
        assert!(!request.contains("name=\"model\""), "got {request}");
    }

    #[test]
    fn the_language_field_is_sent_unless_auto() {
        let (url, handle) = respond_once(r#"{"text":"x"}"#);
        let engine = HttpEngine::new(url, String::new(), String::new(), "ru".to_string());
        engine
            .transcribe(&wav_path("the_language_field_is_sent_unless_auto"), "")
            .expect("text");
        let request = handle.join().expect("server thread");
        assert!(
            request.contains("name=\"language\"") && request.contains("\r\nru\r\n"),
            "got {request}"
        );
    }

    #[test]
    fn the_language_field_is_absent_when_auto() {
        let (url, handle) = respond_once(r#"{"text":"x"}"#);
        let engine = HttpEngine::new(url, String::new(), String::new(), "auto".to_string());
        engine
            .transcribe(&wav_path("the_language_field_is_absent_when_auto"), "")
            .expect("text");
        let request = handle.join().expect("server thread");
        assert!(!request.contains("name=\"language\""), "got {request}");
    }

    #[test]
    fn the_prompt_field_carries_the_bias_string_when_non_empty() {
        let (url, handle) = respond_once(r#"{"text":"x"}"#);
        let engine = HttpEngine::new(url, String::new(), String::new(), "auto".to_string());
        engine
            .transcribe(
                &wav_path("the_prompt_field_carries_the_bias_string_when_non_empty"),
                "recent terms: pull request",
            )
            .expect("text");
        let request = handle.join().expect("server thread");
        assert!(
            request.contains("name=\"prompt\"") && request.contains("recent terms: pull request"),
            "got {request}"
        );
    }

    #[test]
    fn an_empty_bias_sends_no_prompt_field() {
        let (url, handle) = respond_once(r#"{"text":"x"}"#);
        let engine = HttpEngine::new(url, String::new(), String::new(), "auto".to_string());
        engine
            .transcribe(&wav_path("an_empty_bias_sends_no_prompt_field"), "")
            .expect("text");
        let request = handle.join().expect("server thread");
        assert!(!request.contains("name=\"prompt\""), "got {request}");
    }

    #[test]
    fn an_empty_token_sends_no_authorization_header() {
        let (url, handle) = respond_once(r#"{"text":"x"}"#);
        let engine = HttpEngine::new(url, String::new(), String::new(), "auto".to_string());
        engine
            .transcribe(
                &wav_path("an_empty_token_sends_no_authorization_header"),
                "",
            )
            .expect("text");
        let request = handle.join().expect("server thread");
        assert!(
            !request.to_lowercase().contains("authorization"),
            "got {request}"
        );
    }

    #[test]
    fn a_token_is_sent_as_a_bearer_header() {
        let (url, handle) = respond_once(r#"{"text":"x"}"#);
        let engine = HttpEngine::new(
            url,
            "secret-token".to_string(),
            String::new(),
            "auto".to_string(),
        );
        engine
            .transcribe(&wav_path("a_token_is_sent_as_a_bearer_header"), "")
            .expect("text");
        let request = handle.join().expect("server thread");
        assert!(request.contains("Bearer secret-token"), "got {request}");
    }

    #[test]
    fn a_non_2xx_response_is_a_failure_naming_the_status() {
        let (url, handle) = respond_once_with_status(
            "500 Internal Server Error",
            r#"{"error":"model not loaded"}"#,
        );
        let engine = HttpEngine::new(
            url.clone(),
            String::new(),
            String::new(),
            "auto".to_string(),
        );
        let error = engine
            .transcribe(
                &wav_path("a_non_2xx_response_is_a_failure_naming_the_status"),
                "",
            )
            .expect_err("must fail");
        assert!(
            matches!(
                &error,
                EngineError::Http(HttpError::Failed {
                    cause: Cause::Answered { status: 500, .. },
                    ..
                })
            ),
            "got {error:?}"
        );
        let message = error.to_string();
        assert!(message.contains("model not loaded"), "got {message}");
        assert!(message.contains(&url), "got {message}");
        handle.join().expect("server thread");
    }

    /// A different status than `a_non_2xx_response_is_a_failure_naming_the_status`'s
    /// fixture: that test alone would still pass against a `status: 500`
    /// hardcoded into `HttpError::Failed`, since its own fixture happens to
    /// answer with 500. This one proves the real code path — the status
    /// carried through from `ureq::Error::Status`, not a fixed value.
    #[test]
    fn a_different_non_2xx_status_is_carried_through_unchanged() {
        let (url, handle) =
            respond_once_with_status("503 Service Unavailable", r#"{"error":"overloaded"}"#);
        let engine = HttpEngine::new(
            url.clone(),
            String::new(),
            String::new(),
            "auto".to_string(),
        );
        let error = engine
            .transcribe(
                &wav_path("a_different_non_2xx_status_is_carried_through_unchanged"),
                "",
            )
            .expect_err("must fail");
        assert!(
            matches!(
                &error,
                EngineError::Http(HttpError::Failed {
                    cause: Cause::Answered { status: 503, .. },
                    ..
                })
            ),
            "got {error:?}"
        );
        let message = error.to_string();
        assert!(message.contains("status 503"), "got {message}");
        assert!(message.contains("overloaded"), "got {message}");
        assert!(message.contains(&url), "got {message}");
        handle.join().expect("server thread");
    }

    #[test]
    fn a_response_with_no_readable_text_is_unreadable() {
        let (url, handle) = respond_once(r#"{"choices":[]}"#);
        let engine = HttpEngine::new(url, String::new(), String::new(), "auto".to_string());
        let error = engine
            .transcribe(
                &wav_path("a_response_with_no_readable_text_is_unreadable"),
                "",
            )
            .expect_err("must fail");
        assert!(
            matches!(error, EngineError::Http(HttpError::Unreadable { .. })),
            "got {error:?}"
        );
        handle.join().expect("server thread");
    }

    #[test]
    fn a_connection_that_refuses_is_named_by_address() {
        let engine = HttpEngine::new(
            "http://127.0.0.1:1/v1/audio/transcriptions".to_string(),
            String::new(),
            String::new(),
            "auto".to_string(),
        );
        let error = engine
            .transcribe(
                &wav_path("a_connection_that_refuses_is_named_by_address"),
                "",
            )
            .expect_err("must fail");
        let message = error.to_string();
        assert!(
            matches!(
                &error,
                EngineError::Http(HttpError::Failed {
                    cause: Cause::ConnectionRefused,
                    ..
                })
            ),
            "got {error:?}"
        );
        assert!(message.contains("127.0.0.1:1"), "got {message}");
        assert!(message.contains("refused the connection"), "got {message}");
        assert!(!message.contains("answered with status"), "got {message}");
    }

    /// `std::fs::read` failing (a missing path) must be reported through
    /// `HttpError::AudioUnreadable`, not a panic. No listener is started: the read
    /// fails before any connection would be attempted.
    #[test]
    fn a_missing_wav_file_is_named_as_the_file_not_as_the_server() {
        let mut missing = std::env::temp_dir();
        missing.push(format!("stt-http-test-missing-{}.wav", std::process::id()));
        let _ = std::fs::remove_file(&missing);

        let engine = HttpEngine::new(
            "http://127.0.0.1:1/v1/audio/transcriptions".to_string(),
            String::new(),
            String::new(),
            "auto".to_string(),
        );
        let error = engine.transcribe(&missing, "").expect_err("must fail");
        let message = error.to_string();
        assert!(
            matches!(&error, EngineError::Http(HttpError::AudioUnreadable { .. })),
            "got {error:?}"
        );
        assert!(message.contains("stt-http-test-missing-"), "got {message}");
        // The file first, then the operating system's reason, in that order.
        assert!(
            message.starts_with(&format!(
                "cannot read the recording {:?}: ",
                missing.display().to_string()
            )),
            "got {message}"
        );
        assert!(message.contains("os error 2"), "got {message}");
        assert!(
            message.contains("cannot read the recording"),
            "got {message}"
        );
        assert!(!message.contains("cannot reach"), "got {message}");
        assert!(
            !message.contains("check the server is running"),
            "got {message}"
        );
    }

    #[test]
    fn a_reply_that_never_comes_is_a_timeout_naming_the_bound() {
        let (url, handle) = never_answers();
        let engine = HttpEngine::with_timeout(
            url.clone(),
            String::new(),
            String::new(),
            "auto".to_string(),
            Duration::from_millis(200),
        );
        let started = std::time::Instant::now();
        let message = failure_of(&engine, "a_reply_that_never_comes");
        // The bound reaches the socket, not only the message.
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
        assert!(message.contains(&url), "got {message}");
        assert!(
            message.contains("did not reply within 200 milliseconds"),
            "got {message}"
        );
        assert!(message.contains("wait and try again"), "got {message}");
        assert!(
            !message.contains("check the server is running"),
            "got {message}"
        );
        handle.join().expect("server thread");
    }

    #[test]
    fn the_shipped_engine_holds_the_thirty_second_bound() {
        let engine = HttpEngine::new(
            "http://h/v1".to_string(),
            String::new(),
            String::new(),
            "auto".to_string(),
        );
        assert_eq!(engine.timeout, TIMEOUT);
        assert_eq!(TIMEOUT, Duration::from_secs(30));
        let message = Cause::TimedOut {
            bound: engine.timeout,
        }
        .describe("http://h/v1");
        assert!(message.contains("within 30 seconds"), "got {message}");
    }

    #[test]
    fn samples_in_memory_are_posted_as_the_file_field_with_the_prompt() {
        let (url, handle) = respond_once(r#"{"text":"partial text"}"#);
        let engine = HttpEngine::new(
            url,
            String::new(),
            "whisper-1".to_string(),
            "en".to_string(),
        );
        let wav = b"RIFF-in-memory-wav-bytes";
        let text = super::super::SamplesEngine::transcribe_wav(
            &engine,
            wav,
            "committed text",
            Duration::from_secs(2),
        )
        .expect("text");
        assert_eq!(text, "partial text");
        let request = handle.join().expect("server thread");
        assert!(
            request.contains("RIFF-in-memory-wav-bytes"),
            "the in-memory WAV is the file field: {request}"
        );
        assert!(
            request.contains("name=\"prompt\"\r\n\r\ncommitted text\r\n"),
            "the prompt field carries the committed text: {request}"
        );
        assert!(
            request.contains("name=\"language\"\r\n\r\nen\r\n"),
            "the configured language is sent: {request}"
        );
    }

    #[test]
    fn a_400_with_a_body_keeps_the_servers_explanation() {
        let (url, handle) = respond_once_with_status(
            "400 Bad Request",
            r#"{"error":"unknown model: no-such-model"}"#,
        );
        let engine = HttpEngine::new(
            url.clone(),
            String::new(),
            String::new(),
            "auto".to_string(),
        );
        let message = failure_of(&engine, "a_400_with_a_body");
        assert!(message.contains(&url), "got {message}");
        assert!(
            message.contains("answered with status 400"),
            "got {message}"
        );
        assert!(
            message.contains("unknown model: no-such-model"),
            "got {message}"
        );
        assert!(!message.contains("cannot reach"), "got {message}");
        assert!(
            !message.contains("check the server is running"),
            "got {message}"
        );
        handle.join().expect("server thread");
    }

    #[test]
    fn a_refusal_with_no_body_says_the_server_gave_no_explanation() {
        let (url, handle) = respond_once_with_status("400 Bad Request", "");
        let engine = HttpEngine::new(
            url.clone(),
            String::new(),
            String::new(),
            "auto".to_string(),
        );
        let message = failure_of(&engine, "a_refusal_with_no_body");
        assert!(message.contains("status 400"), "got {message}");
        assert!(
            message.contains("the server gave no explanation"),
            "got {message}"
        );
        assert!(message.contains(&url), "got {message}");
        handle.join().expect("server thread");
    }

    #[test]
    fn a_long_body_reaches_the_message_cut_to_its_bound() {
        // Leaked so the test double, which takes a `'static` body, can serve it.
        let body: &'static str = Box::leak("x".repeat(5000).into_boxed_str());
        let (url, handle) = respond_once_with_status("404 Not Found", body);
        let engine = HttpEngine::new(
            url.clone(),
            String::new(),
            String::new(),
            "auto".to_string(),
        );
        let message = failure_of(&engine, "a_long_body");
        assert!(
            message.contains(&format!("{}...", "x".repeat(300))),
            "got {message}"
        );
        assert!(!message.contains(&"x".repeat(301)), "got {message}");
        assert_eq!(
            message.matches(&"x".repeat(300)).count(),
            1,
            "got {message}"
        );
        assert!(message.contains("status 404"), "got {message}");
        assert!(message.contains(&url), "got {message}");
        handle.join().expect("server thread");
    }

    /// The message of a 2xx response whose body the engine could not use.
    fn unreadable_message(body: &'static str, tag: &str) -> (String, String) {
        let (url, handle) = respond_once(body);
        let engine = HttpEngine::new(
            url.clone(),
            String::new(),
            String::new(),
            "auto".to_string(),
        );
        let error = engine
            .transcribe(&wav_path(tag), "")
            .expect_err("must fail");
        assert!(
            matches!(&error, EngineError::Http(HttpError::Unreadable { .. })),
            "got {error:?}"
        );
        handle.join().expect("server thread");
        (url, error.to_string())
    }

    #[test]
    fn a_2xx_error_object_reaches_the_message() {
        let (url, message) = unreadable_message(
            r#"{"error":"Unexpected endpoint or method. (POST /v1/audio/transcriptionz)"}"#,
            "a_2xx_error_object",
        );
        assert!(message.contains(&url), "got {message}");
        assert!(
            message.contains("answered with something this could not read"),
            "got {message}"
        );
        assert!(
            message.contains("no text string in the response body"),
            "got {message}"
        );
        assert!(message.contains("the server said:"), "got {message}");
        assert!(
            message.contains("Unexpected endpoint or method."),
            "got {message}"
        );
    }

    #[test]
    fn a_2xx_body_that_is_not_json_is_quoted() {
        let (_, message) = unreadable_message("not json at all", "a_2xx_not_json");
        assert!(message.contains("line 1 column"), "got {message}");
        assert!(
            message.contains("the server said: not json at all"),
            "got {message}"
        );
    }

    #[test]
    fn a_2xx_body_that_is_empty_is_noted_as_empty() {
        let (_, message) = unreadable_message("", "a_2xx_empty");
        assert!(message.contains("the body was empty"), "got {message}");
        assert!(!message.contains("the server said"), "got {message}");
    }

    #[test]
    fn a_long_2xx_body_is_cut_to_its_bound() {
        // Leaked so the test double, which takes a `'static` body, can serve it.
        let body: &'static str = Box::leak("x".repeat(5000).into_boxed_str());
        let (_, message) = unreadable_message(body, "a_2xx_long");
        assert!(
            message.contains(&format!("{}...", "x".repeat(300))),
            "got {message}"
        );
        assert_eq!(
            message.matches(&"x".repeat(300)).count(),
            1,
            "got {message}"
        );
        assert!(!message.contains(&"x".repeat(301)), "got {message}");
    }

    #[test]
    fn a_successful_transcript_longer_than_the_excerpt_is_read_whole() {
        let answer = "y".repeat(5000);
        let body: &'static str = Box::leak(format!(r#"{{"text":"{answer}"}}"#).into_boxed_str());
        let (url, handle) = respond_once(body);
        let engine = HttpEngine::new(url, String::new(), String::new(), "auto".to_string());
        let text = engine
            .transcribe(&wav_path("a_successful_transcript_longer"), "")
            .expect("text");
        assert_eq!(text, answer);
        handle.join().expect("server thread");
    }

    #[test]
    fn a_refusal_body_is_read_only_up_to_its_byte_bound() {
        // 2040 blanks, then ten letters: a read of 2048 bytes reaches the first
        // eight and no more. Leaked so the test double can serve it.
        let body: &'static str =
            Box::leak(format!("{}abcdefghij", " ".repeat(2040)).into_boxed_str());
        let (url, handle) = respond_once_with_status("400 Bad Request", body);
        let engine = HttpEngine::new(url, String::new(), String::new(), "auto".to_string());
        let message = failure_of(&engine, "a_refusal_body_is_read_only_up_to");
        assert!(message.contains("abcdefgh"), "got {message}");
        assert!(!message.contains("abcdefghi"), "got {message}");
        handle.join().expect("server thread");
    }

    #[test]
    fn a_body_cut_off_mid_read_names_the_read_failure() {
        let (url, handle) =
            serve_once("HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n0123456789".to_string());
        let engine = HttpEngine::new(url, String::new(), String::new(), "auto".to_string());
        let error = engine
            .transcribe(&wav_path("a_body_cut_off_mid_read"), "")
            .expect_err("must fail");
        assert!(
            matches!(&error, EngineError::Http(HttpError::Unreadable { .. })),
            "got {error:?}"
        );
        let message = error.to_string();
        assert!(!message.ends_with("could not read: "), "got {message}");
        handle.join().expect("server thread");
    }

    /// Accepts one connection, reads the request, writes `200 OK` headers and
    /// the first byte of the JSON body at once, then waits `stall` before
    /// sending the rest: a server that sends its headers in time and stalls
    /// while the body is read.
    fn headers_then_stall(stall: Duration) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let url = format!("http://{addr}/v1/audio/transcriptions");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = read_request(&mut stream);
            let body = r#"{"text":"late"}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{{",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.flush();
            std::thread::sleep(stall);
            let _ = stream.write_all(&body.as_bytes()[1..]);
            let _ = stream.flush();
        });
        (url, handle)
    }

    /// Check 8: a response whose headers arrive at once but whose body stalls
    /// past the bound is a timeout naming the bound, so a preview raises its
    /// next bound and tells the failure as a timeout.
    #[test]
    fn a_timeout_while_the_body_is_read_is_a_timeout_naming_the_bound() {
        let (url, handle) = headers_then_stall(Duration::from_millis(600));
        let bound = Duration::from_millis(200);
        let engine = HttpEngine::with_timeout(
            url.clone(),
            String::new(),
            String::new(),
            "auto".to_string(),
            Duration::from_millis(800),
        );
        let error = super::super::SamplesEngine::transcribe_wav(
            &engine,
            b"RIFF-in-memory-wav-bytes",
            "",
            bound,
        )
        .expect_err("must time out");
        assert!(
            matches!(
                &error,
                EngineError::Http(HttpError::Failed {
                    cause: Cause::TimedOut { bound: failed_bound },
                    ..
                }) if *failed_bound == bound
            ),
            "got {error:?}"
        );
        assert!(error.timed_out(), "a body timeout counts as a timeout");
        let message = error.to_string();
        assert!(message.contains(&url), "got {message}");
        assert!(
            message.contains("did not reply within 200 milliseconds"),
            "got {message}"
        );
        handle.join().expect("server thread");
    }

    /// A preview request is bounded by the bound handed in with it, not by
    /// the engine's own timeout, and a timeout's message names that bound.
    #[test]
    fn a_preview_request_uses_the_bound_its_caller_hands_it() {
        let (url, handle) = never_answers();
        let engine = HttpEngine::with_timeout(
            url.clone(),
            String::new(),
            String::new(),
            "auto".to_string(),
            Duration::from_millis(800),
        );
        let started = std::time::Instant::now();
        let error = super::super::SamplesEngine::transcribe_wav(
            &engine,
            b"RIFF-in-memory-wav-bytes",
            "",
            Duration::from_millis(200),
        )
        .expect_err("must time out");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
        let message = error.to_string();
        assert!(message.contains(&url), "got {message}");
        assert!(
            message.contains("did not reply within 200 milliseconds"),
            "got {message}"
        );
        assert!(
            !message.contains("800 milliseconds"),
            "the engine's own bound must not be named: {message}"
        );
        handle.join().expect("server thread");
    }
}
