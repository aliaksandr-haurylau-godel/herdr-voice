//! Live preview: the text a take is producing, shown while the key is still
//! held.
//!
//! A poller thread of its own re-transcribes the uncommitted tail of the
//! recording through the configured `[stt] engine = "http"` endpoint every
//! `poll_ms`, cleans the answer and leaves out ellipses, commits
//! sentence-terminated prefixes once they stop changing, and commits the words
//! still open before a request would have to leave out audio, then publishes
//! the committed text with the current tail.
//! Only a hold starts one, and only when `[preview] enabled` is on; every
//! other take runs exactly as it did without this module.

pub(crate) mod commit;
pub(crate) mod poller;
pub(crate) mod sanitize;

use std::sync::{Arc, Mutex};

use crate::capture::Snapshot;
use crate::config::Preview;
use crate::daemon::Journal;
use crate::ptt::{Clock, SystemClock};
use crate::stt::SamplesEngine;

/// The live display text a take has published: the committed text plus the
/// uncommitted tail.
///
/// Written by the poller on its own thread and read by whoever shows the text.
/// One per daemon, because one take records at a time.
#[derive(Debug, Clone, Default)]
pub(crate) struct Display {
    text: Arc<Mutex<String>>,
}

impl Display {
    /// Replaces the published text.
    pub(crate) fn set(&self, text: String) {
        let mut held = self
            .text
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *held = text;
    }

    /// The text published most recently, or empty before the first
    /// publication and while no take previews.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "test-only: production receives the published display through the begin hook's on_display callback"
        )
    )]
    pub(crate) fn get(&self) -> String {
        self.text
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Forgets the last take's text before a new take publishes.
    pub(crate) fn clear(&self) {
        self.set(String::new());
    }
}

/// The preview side of the daemon's runtime, resolved once at start.
pub(crate) struct Runtime {
    /// The `[preview]` keys.
    pub keys: Preview,
    /// The engine previews post to. `None` when preview is switched off or
    /// the configured recognition engine cannot transcribe from memory.
    pub engine: Option<Arc<dyn SamplesEngine>>,
    /// The clock the poller waits on between requests. Separate from the
    /// watcher's clock: `Clock` consumes a wake with the return it causes, so
    /// two waiters on one clock steal each other's wakes.
    pub clock: Arc<dyn Clock>,
    /// Where the published display text goes.
    pub display: Display,
    /// Where the poller's one failure line is written. Separate from the
    /// daemon runtime's journal because the poller's thread outlives a borrow
    /// of the runtime.
    pub journal: Arc<dyn Journal>,
}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            keys: Preview::default(),
            engine: None,
            clock: Arc::new(SystemClock::default()),
            display: Display::default(),
            journal: Arc::new(crate::daemon::StderrJournal),
        }
    }
}

impl Runtime {
    /// Whether a take beginning now would start a poller.
    pub(crate) fn wanted(&self) -> bool {
        self.keys.enabled && self.engine.is_some()
    }

    /// Starts the poller for a take that just began, or returns `None` when
    /// preview is off or cannot run on the configured engine. `on_display` is
    /// called on the poller's thread after each published text reaches
    /// `display`.
    pub(crate) fn begin(
        &self,
        snapshot: Snapshot,
        on_display: Box<dyn Fn(String) + Send>,
    ) -> Option<poller::Poller> {
        if !self.keys.enabled {
            return None;
        }
        let engine = Arc::clone(self.engine.as_ref()?);
        self.display.clear();
        let display = self.display.clone();
        let journal = Arc::clone(&self.journal);
        Some(poller::Poller::start(
            snapshot,
            engine,
            poller::Options {
                poll_ms: self.keys.poll_ms,
                tail_ms: self.keys.tail_ms,
                overlap_ms: self.keys.overlap_ms,
            },
            Arc::clone(&self.clock),
            Box::new(move |text| {
                display.set(text.clone());
                on_display(text);
            }),
            Box::new(move |why| journal.write(&crate::daemon::preview_failed_line(&why))),
        ))
    }
}
