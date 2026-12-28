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
/// reason `src/rewrite/http.rs`'s own `TIMEOUT` exists. Each piece of a split
/// take gets this bound of its own; a whole take (`[stt] whole_takes`) gets it
/// for each started 28 s of the recording. Nothing bounds the pieces together.
const TIMEOUT: Duration = Duration::from_secs(30);

/// The fixed boundary string for the request's `multipart/form-data` body.
const BOUNDARY: &str = "----herdr-voice-boundary";

pub struct HttpEngine {
    url: String,
    token: String,
    model: String,
    language: String,
    /// The bound `transcribe` gives each request: a split piece, or for a
    /// whole take each started 28 s of the recording. `new` passes `TIMEOUT`;
    /// a test passes a shorter one.
    timeout: Duration,
    /// Whether `transcribe` sends the take as one request instead of cutting
    /// it at pauses (`[stt] whole_takes`).
    whole_takes: bool,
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
            whole_takes: false,
        }
    }

    /// Sends the whole take as one request, whatever its length; `false` keeps
    /// the cut at pauses.
    pub fn with_whole_takes(mut self, whole_takes: bool) -> HttpEngine {
        self.whole_takes = whole_takes;
        self
    }

    /// The bound for a whole take: `timeout` (30 s shipped) for each started
    /// 28 s of the recording, and at least one period. A 60 s recording gets
    /// 90 s.
    fn whole_take_bound(&self, samples: usize, rate: u32) -> Duration {
        let period = u64::from(rate).saturating_mul(super::split::MAX_SECONDS as u64);
        let periods = if period == 0 || samples == 0 {
            1
        } else {
            u64::try_from(samples)
                .unwrap_or(u64::MAX)
                .div_ceil(period)
                .max(1)
        };
        let periods = u32::try_from(periods).unwrap_or(u32::MAX);
        self.timeout.saturating_mul(periods)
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

/// A piece as a 16-bit mono WAV: `audio::wav::encode`'s header with the two
/// length fields filled in, then the samples scaled back by 32768. `wav::read`
/// divides by 32768 on the way in, so every sample returns unchanged; scaling
/// by `wav::encode`'s 32767 would shift loud samples by one step.
fn piece_wav(samples: &[f32], rate: u32) -> Vec<u8> {
    let mut out = crate::audio::wav::encode(&[], rate);
    let data_bytes = (samples.len() * 2) as u32;
    out[4..8].copy_from_slice(&(36 + data_bytes).to_le_bytes());
    out[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    out.reserve(data_bytes as usize);
    for sample in samples {
        let scaled = (sample.clamp(-1.0, 1.0) * 32_768.0)
            .round()
            .clamp(f32::from(i16::MIN), f32::from(i16::MAX));
        out.extend_from_slice(&(scaled as i16).to_le_bytes());
    }
    out
}

impl Engine for HttpEngine {
    fn transcribe(&self, audio: &Path, bias: &str) -> Result<String, EngineError> {
        let audio_bytes = std::fs::read(audio).map_err(|e| {
            EngineError::Http(HttpError::AudioUnreadable {
                path: audio.display().to_string(),
                detail: e.to_string(),
            })
        })?;
        let Ok((samples, rate)) = crate::audio::wav::read(audio) else {
            return self.post(&audio_bytes, bias, self.timeout);
        };
        if self.whole_takes {
            let bound = self.whole_take_bound(samples.len(), rate);
            return self.post(&audio_bytes, bias, bound);
        }
        let pieces = super::split::pieces(&samples, rate);
        if pieces.len() == 1 {
            return self.post(&audio_bytes, bias, self.timeout);
        }
        let mut answers = Vec::with_capacity(pieces.len());
        for (range, posted) in pieces {
            if !posted {
                continue;
            }
            let wav = piece_wav(&samples[range], rate);
            answers.push(self.post(&wav, bias, self.timeout)?);
        }
        Ok(answers
            .iter()
            .map(|answer| answer.trim())
            .filter(|answer| !answer.is_empty())
            .collect::<Vec<_>>()
            .join(" "))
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

    /// Accepts one connection per response, in order, records each whole
    /// request, and answers it with that status line and JSON body. Gives up
    /// on a request that does not come within two seconds, so a test that
    /// expects more requests than the code makes fails rather than hangs.
    fn respond_many(
        responses: Vec<(&'static str, &'static str)>,
    ) -> (String, std::thread::JoinHandle<Vec<Vec<u8>>>) {
        respond_many_after(Duration::ZERO, responses)
    }

    /// `respond_many`, waiting `delay` after reading each request before
    /// answering it. A response the client stopped waiting for is dropped
    /// instead of panicking the thread, so a timed-out client still joins.
    fn respond_many_after(
        delay: Duration,
        responses: Vec<(&'static str, &'static str)>,
    ) -> (String, std::thread::JoinHandle<Vec<Vec<u8>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let url = format!("http://{addr}/v1/audio/transcriptions");
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for (status_line, response_body) in responses {
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(_) if std::time::Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => return requests,
                    }
                };
                stream.set_nonblocking(false).expect("blocking stream");
                requests.push(read_request(&mut stream));
                std::thread::sleep(delay);
                let response = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{response_body}",
                    response_body.len()
                );
                drop(stream.write_all(response.as_bytes()));
                drop(stream.flush());
            }
            requests
        });
        (url, handle)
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

    const RATE: u32 = 16_000;
    const SECOND: usize = 16_000;

    /// One sample of the take's 400 Hz tone: 8 whole cycles in each 20 ms
    /// frame, so every frame of an undisturbed tone has the same level.
    fn tone_sample(index: usize, amplitude: f32) -> f32 {
        // 400 Hz at 16 kHz repeats every 40 samples exactly; reducing the
        // index first keeps every frame bit-identical instead of drifting
        // with f32 rounding far from zero.
        amplitude * (2.0 * std::f32::consts::PI * (index % 40) as f32 / 40.0).sin()
    }

    /// A 16 kHz take of `seconds` seconds: a 400 Hz tone scaled to
    /// `amplitude`, silent over each `(from_ms, to_ms)` pause. Every boundary
    /// is a multiple of 20 ms, so each frame is pure tone or pure silence.
    fn tone_with_pauses(seconds: usize, amplitude: f32, pauses: &[(usize, usize)]) -> Vec<f32> {
        let mut samples: Vec<f32> = (0..seconds * SECOND)
            .map(|index| tone_sample(index, amplitude))
            .collect();
        for &(from_ms, to_ms) in pauses {
            for sample in &mut samples[from_ms * 16..to_ms * 16] {
                *sample = 0.0;
            }
        }
        samples
    }

    /// Writes a 16 kHz take and returns its path.
    fn write_take(tag: &str, samples: &[f32]) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("stt-http-test-{tag}-{}.wav", std::process::id()));
        crate::audio::wav::write(&path, samples, RATE).expect("write take");
        path
    }

    /// The bytes of the `file` part of one request the listener read.
    fn file_part(request: &[u8]) -> Vec<u8> {
        let marker =
            b"name=\"file\"; filename=\"take.wav\"\r\nContent-Type: application/octet-stream\r\n\r\n";
        let start = find_subslice(request, marker).expect("a file part") + marker.len();
        let end_marker = format!("\r\n--{BOUNDARY}");
        let end = find_subslice(&request[start..], end_marker.as_bytes())
            .expect("the file part ends at the boundary");
        request[start..start + end].to_vec()
    }

    /// The value of one non-file part in a request the listener read.
    fn field_value(request: &[u8], name: &str) -> Option<String> {
        let marker = format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n");
        let start = find_subslice(request, marker.as_bytes())? + marker.len();
        let end = find_subslice(&request[start..], format!("\r\n--{BOUNDARY}").as_bytes())?;
        String::from_utf8(request[start..start + end].to_vec()).ok()
    }

    /// The samples of one WAV piece off a request, read the way the server
    /// reads them.
    fn piece_samples(tag: &str, index: usize, wav: &[u8]) -> Vec<f32> {
        let path = std::env::temp_dir().join(format!(
            "stt-http-test-{tag}-piece-{index}-{}.wav",
            std::process::id()
        ));
        std::fs::write(&path, wav).expect("write piece");
        let (samples, rate) = crate::audio::wav::read(&path).expect("a readable piece");
        std::fs::remove_file(&path).expect("remove piece");
        assert_eq!(rate, RATE, "a piece keeps the take's rate");
        samples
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

    /// A response whose headers arrive at once but whose body stalls past the
    /// bound is a timeout naming the bound, not an unreadable body.
    #[test]
    fn a_timeout_while_the_body_is_read_is_a_timeout_naming_the_bound() {
        let (url, handle) = headers_then_stall(Duration::from_millis(600));
        let bound = Duration::from_millis(200);
        let engine = HttpEngine::with_timeout(
            url.clone(),
            String::new(),
            String::new(),
            "auto".to_string(),
            bound,
        );
        let error = engine
            .transcribe(&wav_path("a_timeout_while_the_body_is_read"), "")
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
        let message = error.to_string();
        assert!(message.contains(&url), "got {message}");
        assert!(
            message.contains("did not reply within 200 milliseconds"),
            "got {message}"
        );
        handle.join().expect("server thread");
    }

    /// Check 1: a 70 s take with clear pauses makes at least 3 requests, each
    /// piece at most 28 s, the joined pieces hold the file's samples, and the
    /// answers are joined in order with one space. The pauses are 100 ms
    /// multiples, so every 20 ms frame is pure tone or pure silence; the
    /// longest pause in each search range is 12.0-13.0 s, 34.0-35.0 s and
    /// 52.0-53.0 s, so the cuts fall at 12.5 s, 34.5 s and 52.5 s.
    #[test]
    fn a_long_take_is_cut_at_its_longest_pauses_and_joined_whole() {
        let pauses = [
            (4_000, 4_500),
            (12_000, 13_000),
            (17_000, 17_400),
            (21_000, 21_600),
            (26_000, 26_300),
            (34_000, 35_000),
            (39_000, 39_400),
            (44_000, 44_500),
            (52_000, 53_000),
            (57_000, 57_400),
            (63_000, 63_800),
            (67_500, 68_000),
        ];
        let samples = tone_with_pauses(70, 0.5, &pauses);
        let path = write_take("a_long_take_is_cut", &samples);
        let (url, handle) = respond_many(vec![
            ("200 OK", r#"{"text":" first "}"#),
            ("200 OK", r#"{"text":""}"#),
            ("200 OK", r#"{"text":"middle"}"#),
            ("200 OK", r#"{"text":"last"}"#),
        ]);
        let engine = HttpEngine::new(
            url,
            String::new(),
            "whisper-1".to_string(),
            "en".to_string(),
        );
        let text = engine.transcribe(&path, "recent terms").expect("text");
        assert_eq!(text, "first middle last");
        let requests = handle.join().expect("server thread");
        assert_eq!(requests.len(), 4, "one request per piece");
        let mut joined = Vec::new();
        let mut lengths = Vec::new();
        for (index, request) in requests.iter().enumerate() {
            assert_eq!(
                field_value(request, "model").as_deref(),
                Some("whisper-1"),
                "piece {index} carries the model"
            );
            assert_eq!(
                field_value(request, "language").as_deref(),
                Some("en"),
                "piece {index} carries the language"
            );
            assert_eq!(
                field_value(request, "prompt").as_deref(),
                Some("recent terms"),
                "piece {index} carries the bias"
            );
            let piece = piece_samples("a_long_take_is_cut", index, &file_part(request));
            lengths.push(piece.len());
            joined.extend(piece);
        }
        assert_eq!(lengths, vec![200_000, 352_000, 288_000, 280_000]);
        for len in lengths {
            assert!(len <= 28 * SECOND, "a piece is over 28 s: {len} samples");
            assert!(len >= 5 * SECOND, "a piece is under 5 s: {len} samples");
        }
        let (original, _) = crate::audio::wav::read(&path).expect("the take reads back");
        assert_eq!(joined.len(), original.len());
        assert!(
            joined == original,
            "the pieces do not hold the take's samples"
        );
    }

    /// Check 2: a take of exactly 28 s makes one request whose `file` part is
    /// byte-identical to the file. A loud tone makes a re-encode through `f32`
    /// and back visible in the bytes.
    #[test]
    fn a_take_of_exactly_twenty_eight_seconds_posts_the_files_own_bytes() {
        let samples = tone_with_pauses(28, 0.9, &[]);
        let path = write_take("a_take_of_exactly_twenty_eight_seconds", &samples);
        let file_bytes = std::fs::read(&path).expect("read take");
        let (url, handle) = respond_many(vec![("200 OK", r#"{"text":"whole take"}"#)]);
        let engine = HttpEngine::new(url, String::new(), String::new(), "auto".to_string());
        let text = engine.transcribe(&path, "").expect("text");
        assert_eq!(text, "whole take");
        let requests = handle.join().expect("server thread");
        assert_eq!(requests.len(), 1);
        assert!(
            file_part(&requests[0]) == file_bytes,
            "a take of 28 s or less is posted as the file's own bytes"
        );
    }

    /// Check 3: a 29 s take makes two requests and neither piece is under
    /// 5 s. The longest pause between 10 s and 24 s (5 s before the end) is
    /// 14.0-14.6 s, whose middle is 14.3 s.
    #[test]
    fn a_twenty_nine_second_take_is_cut_in_two_with_neither_piece_under_five_seconds() {
        let pauses = [
            (3_000, 4_000),
            (11_000, 11_500),
            (14_000, 14_600),
            (18_000, 18_400),
            (21_000, 21_500),
            (23_000, 23_400),
            (26_000, 27_000),
        ];
        let samples = tone_with_pauses(29, 0.5, &pauses);
        let path = write_take("a_twenty_nine_second_take", &samples);
        let (url, handle) = respond_many(vec![
            ("200 OK", r#"{"text":"one"}"#),
            ("200 OK", r#"{"text":"two"}"#),
        ]);
        let engine = HttpEngine::new(url, String::new(), String::new(), "auto".to_string());
        let text = engine.transcribe(&path, "").expect("text");
        assert_eq!(text, "one two");
        let requests = handle.join().expect("server thread");
        assert_eq!(requests.len(), 2);
        let mut lengths = Vec::new();
        for (index, request) in requests.iter().enumerate() {
            let piece = piece_samples("a_twenty_nine_second_take", index, &file_part(request));
            lengths.push(piece.len());
        }
        assert_eq!(lengths, vec![228_800, 235_200]);
        for len in lengths {
            assert!(len >= 5 * SECOND, "a piece is under 5 s: {len} samples");
            assert!(len <= 28 * SECOND, "a piece is over 28 s: {len} samples");
        }
    }

    /// Check 4: a 70 s take with no pause at all (a steady tone, every frame
    /// at the same level) is still cut into pieces of at most 28 s and
    /// transcribed. The quietest-300-ms fallback then takes the first spot of
    /// the range, 10 s after the previous cut.
    #[test]
    fn a_steady_tone_with_no_pause_is_still_cut_and_transcribed() {
        let samples = tone_with_pauses(70, 0.5, &[]);
        let path = write_take("a_steady_tone", &samples);
        let (url, handle) = respond_many(vec![
            ("200 OK", r#"{"text":"a"}"#),
            ("200 OK", r#"{"text":"b"}"#),
            ("200 OK", r#"{"text":"c"}"#),
            ("200 OK", r#"{"text":"d"}"#),
            ("200 OK", r#"{"text":"e"}"#),
            ("200 OK", r#"{"text":"f"}"#),
        ]);
        let engine = HttpEngine::new(url, String::new(), String::new(), "auto".to_string());
        let text = engine.transcribe(&path, "").expect("text");
        assert_eq!(text, "a b c d e f");
        let requests = handle.join().expect("server thread");
        assert_eq!(requests.len(), 6);
        let mut lengths = Vec::new();
        for (index, request) in requests.iter().enumerate() {
            let piece = piece_samples("a_steady_tone", index, &file_part(request));
            lengths.push(piece.len());
        }
        assert_eq!(
            lengths,
            vec![160_000, 160_000, 160_000, 160_000, 160_000, 320_000]
        );
        for len in lengths {
            assert!(len <= 28 * SECOND, "a piece is over 28 s: {len} samples");
        }
    }

    /// Check 5: the second of three requests answering HTTP 500 gives that
    /// error and no text; the take stops at the failed piece.
    #[test]
    fn a_failed_middle_piece_fails_the_whole_take_and_yields_no_text() {
        let samples = tone_with_pauses(70, 0.5, &[]);
        let path = write_take("a_failed_middle_piece", &samples);
        let (url, handle) = respond_many(vec![
            ("200 OK", r#"{"text":"first piece text"}"#),
            ("500 Internal Server Error", r#"{"error":"model crashed"}"#),
        ]);
        let engine = HttpEngine::new(
            url.clone(),
            String::new(),
            String::new(),
            "auto".to_string(),
        );
        let error = engine.transcribe(&path, "").expect_err("must fail");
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
        assert!(message.contains("model crashed"), "got {message}");
        assert!(message.contains(&url), "got {message}");
        let requests = handle.join().expect("server thread");
        assert_eq!(requests.len(), 2, "the take stops at the failed piece");
    }

    /// When no pause reaches 200 ms, the cut goes at the quietest 300 ms in
    /// the range. Two 160 ms dips sit in the first range: a deep one at
    /// 20.0-20.16 s and a shallower one at 15.0-15.16 s. Neither is a 200 ms
    /// pause, and the deep one wins the quietest window: every centre whose
    /// 300 ms window holds the whole deep dip ties, so the cut falls in
    /// 20.0-20.14 s, not at the shallow one.
    #[test]
    fn with_no_qualifying_pause_the_cut_goes_at_the_quietest_three_hundred_milliseconds() {
        let mut samples = tone_with_pauses(70, 0.5, &[]);
        for (from_ms, to_ms, amplitude) in [(15_000, 15_160, 0.2), (20_000, 20_160, 0.05)] {
            for (sample, index) in samples[from_ms * 16..to_ms * 16]
                .iter_mut()
                .zip(from_ms * 16..)
            {
                *sample = tone_sample(index, amplitude);
            }
        }
        let path = write_take("a_quietest_cut", &samples);
        let (url, handle) = respond_many(vec![
            ("200 OK", r#"{"text":"a"}"#),
            ("200 OK", r#"{"text":"b"}"#),
            ("200 OK", r#"{"text":"c"}"#),
            ("200 OK", r#"{"text":"d"}"#),
            ("200 OK", r#"{"text":"e"}"#),
        ]);
        let engine = HttpEngine::new(url, String::new(), String::new(), "auto".to_string());
        let text = engine.transcribe(&path, "").expect("text");
        assert_eq!(text, "a b c d e");
        let requests = handle.join().expect("server thread");
        assert_eq!(requests.len(), 5);
        let mut lengths = Vec::new();
        for (index, request) in requests.iter().enumerate() {
            let piece = piece_samples("a_quietest_cut", index, &file_part(request));
            lengths.push(piece.len());
        }
        assert!(
            (320_000..=322_240).contains(&lengths[0]),
            "the first cut must land in the deep dip: {lengths:?}"
        );
        assert_eq!(lengths[1..4], [160_000, 160_000, 160_000]);
        assert_eq!(lengths.iter().sum::<usize>(), 70 * SECOND);
    }

    /// A 33 s take: tone for 27 s, then 6 s of silence, cut into 0-27.5 s and
    /// 27.5-33 s. Each `(from_ms, to_ms)` burst puts tone back into the
    /// silent piece.
    fn take_ending_in_silence(tag: &str, bursts: &[(usize, usize)]) -> std::path::PathBuf {
        let mut samples = tone_with_pauses(33, 0.5, &[(27_000, 33_000)]);
        for &(from_ms, to_ms) in bursts {
            for (sample, index) in samples[from_ms * 16..to_ms * 16]
                .iter_mut()
                .zip(from_ms * 16..)
            {
                *sample = tone_sample(index, 0.5);
            }
        }
        write_take(tag, &samples)
    }

    /// Accepts one connection per entry in `delays`, reads each whole
    /// request, answers a `Some(delay)` after waiting that long, and on
    /// `None` waits for the client to give up and close instead of answering.
    /// Returns the requests read.
    fn respond_each_after(
        delays: Vec<Option<Duration>>,
        response_body: &'static str,
    ) -> (String, std::thread::JoinHandle<Vec<Vec<u8>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let url = format!("http://{addr}/v1/audio/transcriptions");
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for delay in delays {
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(_) if std::time::Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => return requests,
                    }
                };
                stream.set_nonblocking(false).expect("blocking stream");
                requests.push(read_request(&mut stream));
                match delay {
                    Some(delay) => {
                        std::thread::sleep(delay);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{response_body}",
                            response_body.len()
                        );
                        drop(stream.write_all(response.as_bytes()));
                        drop(stream.flush());
                    }
                    None => {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .expect("read timeout");
                        let mut chunk = [0u8; 64];
                        while matches!(stream.read(&mut chunk), Ok(n) if n > 0) {}
                    }
                }
            }
            requests
        });
        (url, handle)
    }

    /// Four pieces, each answered in 150 ms with a 500 ms bound: no piece is
    /// near its own bound, but the four together take 600 ms, more than one
    /// bound. Nothing bounds the pieces together, so the whole take arrives.
    #[test]
    fn a_split_take_gives_each_piece_its_own_full_bound_with_no_total_budget() {
        // Pauses at 12.0-13.0 s, 34.0-35.0 s and 52.0-53.0 s cut a 70 s take
        // into four pieces.
        let samples = tone_with_pauses(
            70,
            0.5,
            &[(12_000, 13_000), (34_000, 35_000), (52_000, 53_000)],
        );
        let path = write_take("a_split_take_gives_each_piece_its_own_full_bound", &samples);
        let (url, handle) = respond_many_after(
            Duration::from_millis(150),
            vec![
                ("200 OK", r#"{"text":"a"}"#),
                ("200 OK", r#"{"text":"b"}"#),
                ("200 OK", r#"{"text":"c"}"#),
                ("200 OK", r#"{"text":"d"}"#),
            ],
        );
        let engine = HttpEngine::with_timeout(
            url,
            String::new(),
            String::new(),
            "auto".to_string(),
            Duration::from_millis(500),
        );
        let text = engine.transcribe(&path, "").expect("text");
        assert_eq!(text, "a b c d");
        let requests = handle.join().expect("server thread");
        assert_eq!(requests.len(), 4, "one request per piece");
    }

    /// The first piece is answered in time; the second needs longer than its
    /// bound, so the take fails naming the address and that bound (500 ms),
    /// not an aggregate budget.
    #[test]
    fn a_later_piece_that_needs_longer_than_its_bound_fails_naming_that_bound() {
        let samples = tone_with_pauses(
            70,
            0.5,
            &[(12_000, 13_000), (34_000, 35_000), (52_000, 53_000)],
        );
        let path = write_take("a_later_piece_that_needs_longer_than_its_bound", &samples);
        let (url, handle) = respond_each_after(
            vec![Some(Duration::from_millis(150)), None],
            r#"{"text":"a"}"#,
        );
        let bound = Duration::from_millis(500);
        let engine = HttpEngine::with_timeout(
            url.clone(),
            String::new(),
            String::new(),
            "auto".to_string(),
            bound,
        );
        let error = engine.transcribe(&path, "").expect_err("must fail");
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
        let message = error.to_string();
        assert!(message.contains(&url), "got {message}");
        assert!(
            message.contains("did not reply within 500 milliseconds"),
            "got {message}"
        );
        let requests = handle.join().expect("server thread");
        assert_eq!(requests.len(), 2, "the slow piece's request was read");
    }

    /// With the key on, a 60 s take is one request whose `file` part
    /// is the recorded file byte for byte, and its answer is delivered whole.
    /// A loud tone makes a re-encode through `f32` and back visible in the
    /// bytes. With the key off the same take is split as before (the split
    /// tests above).
    #[test]
    fn a_whole_take_is_one_request_carrying_the_files_own_bytes() {
        let samples = tone_with_pauses(
            60,
            0.9,
            &[(12_000, 13_000), (34_000, 35_000), (52_000, 53_000)],
        );
        let path = write_take("a_whole_take_is_one_request", &samples);
        let file_bytes = std::fs::read(&path).expect("read take");
        let (url, handle) = respond_many(vec![("200 OK", r#"{"text":"whole take"}"#)]);
        let engine = HttpEngine::new(url, String::new(), String::new(), "auto".to_string())
            .with_whole_takes(true);
        let text = engine.transcribe(&path, "recent terms").expect("text");
        assert_eq!(text, "whole take");
        let requests = handle.join().expect("server thread");
        assert_eq!(requests.len(), 1, "a whole take is one request");
        assert!(
            file_part(&requests[0]) == file_bytes,
            "the whole take's file part is the recorded file byte for byte"
        );
        assert_eq!(
            field_value(&requests[0], "prompt").as_deref(),
            Some("recent terms"),
            "the whole request carries the bias"
        );
    }

    /// The shipped bound, scaled down: it is 30 s for each started 28 s of
    /// the recording, so a 60 s take gets 90 s. A server answering after 35 s
    /// (scaled: 250 ms after a 200 ms base, giving a 600 ms bound) is
    /// delivered with the key on; with it off each piece keeps the 200 ms
    /// base and times out.
    #[test]
    fn a_whole_take_gets_thirty_seconds_for_each_started_twenty_eight() {
        let samples = tone_with_pauses(
            60,
            0.5,
            &[(12_000, 13_000), (34_000, 35_000), (52_000, 53_000)],
        );
        let path = write_take("a_whole_take_bound", &samples);
        let base = Duration::from_millis(200);
        let delay = Duration::from_millis(250);

        let (url, handle) = respond_each_after(vec![Some(delay)], r#"{"text":"delivered"}"#);
        let engine =
            HttpEngine::with_timeout(url, String::new(), String::new(), "auto".to_string(), base)
                .with_whole_takes(true);
        let text = engine
            .transcribe(&path, "")
            .expect("the answer arrives inside the whole take's bound");
        assert_eq!(text, "delivered");
        let requests = handle.join().expect("server thread");
        assert_eq!(requests.len(), 1, "one request for the whole take");

        let (url, handle) = respond_each_after(vec![Some(delay)], r#"{"text":"piece"}"#);
        let engine =
            HttpEngine::with_timeout(url, String::new(), String::new(), "auto".to_string(), base);
        let error = engine
            .transcribe(&path, "")
            .expect_err("with the key off a piece keeps the base bound");
        assert!(
            matches!(
                &error,
                EngineError::Http(HttpError::Failed {
                    cause: Cause::TimedOut { bound },
                    ..
                }) if *bound == base
            ),
            "got {error:?}"
        );
        let message = error.to_string();
        assert!(
            message.contains("did not reply within 200 milliseconds"),
            "got {message}"
        );
        let requests = handle.join().expect("server thread");
        assert_eq!(
            requests.len(),
            1,
            "the take stops at the first timed-out piece"
        );
    }

    /// The whole take's bound, hand-computed from the rule "30 s for each
    /// started 28 s of the recording": 28 s is one start, 29 s is two, 57 s is
    /// three, and an empty take or unknown rate still gets one period.
    #[test]
    fn the_whole_take_bound_counts_started_twenty_eight_second_periods() {
        let engine = HttpEngine::new(
            "http://h/v1".to_string(),
            String::new(),
            String::new(),
            "auto".to_string(),
        )
        .with_whole_takes(true);
        for (seconds, expected) in [
            (0, 30),
            (1, 30),
            (28, 30),
            (29, 60),
            (56, 60),
            (57, 90),
            (60, 90),
            (84, 90),
            (85, 120),
        ] {
            assert_eq!(
                engine.whole_take_bound(seconds * SECOND, RATE),
                Duration::from_secs(expected),
                "{seconds} s"
            );
        }
        assert_eq!(
            engine.whole_take_bound(SECOND, 0),
            Duration::from_secs(30),
            "a zero rate still gets one period"
        );
    }

    /// A timed-out whole take names the address and the scaled bound
    /// it used (600 ms for a 60 s take with a 200 ms base) and leaves the
    /// recording on disk unchanged.
    #[test]
    fn a_timed_out_whole_take_names_the_address_and_the_scaled_bound_and_keeps_the_recording() {
        let samples = tone_with_pauses(60, 0.5, &[]);
        let path = write_take("a_timed_out_whole_take", &samples);
        let before = std::fs::read(&path).expect("read take");
        let (url, handle) = never_answers();
        let engine = HttpEngine::with_timeout(
            url.clone(),
            String::new(),
            String::new(),
            "auto".to_string(),
            Duration::from_millis(200),
        )
        .with_whole_takes(true);
        let started = std::time::Instant::now();
        let error = engine.transcribe(&path, "").expect_err("must time out");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
        assert!(
            matches!(
                &error,
                EngineError::Http(HttpError::Failed {
                    cause: Cause::TimedOut { bound },
                    ..
                }) if *bound == Duration::from_millis(600)
            ),
            "got {error:?}"
        );
        let message = error.to_string();
        assert!(message.contains(&url), "got {message}");
        assert!(
            message.contains("did not reply within 600 milliseconds"),
            "got {message}"
        );
        assert!(
            std::fs::read(&path).expect("the recording is kept") == before,
            "the recording is unchanged"
        );
        handle.join().expect("server thread");
    }

    /// A piece of a split take is posted only with at least 100 ms of frames
    /// at or above the take's quiet threshold, counted together: a silence
    /// piece is not posted and adds no text, a key click alone is not sound,
    /// sound in scattered clicks does add up, and one short word is posted.
    #[test]
    fn a_piece_with_too_little_sound_is_not_posted() {
        for (index, (name, bursts, expected)) in [
            ("silence", &[][..], 1),
            ("click", &[(29_000, 29_040)][..], 1),
            (
                "scattered clicks",
                &[(28_400, 28_440), (29_000, 29_040), (30_000, 30_040)][..],
                2,
            ),
            ("short word", &[(29_000, 29_100)][..], 2),
        ]
        .into_iter()
        .enumerate()
        {
            let tag = format!("a_piece_with_too_little_sound_{index}");
            let path = take_ending_in_silence(&tag, bursts);
            let (url, handle) = respond_many(vec![("200 OK", r#"{"text":"one"}"#); expected]);
            let engine = HttpEngine::new(url, String::new(), String::new(), "auto".to_string());
            let text = engine.transcribe(&path, "").expect("text");
            let requests = handle.join().expect("server thread");
            assert_eq!(
                requests.len(),
                expected,
                "{name}: every posted piece is one request"
            );
            assert_eq!(
                text,
                vec!["one"; expected].join(" "),
                "{name}: answers joined in order"
            );
        }
    }
}
