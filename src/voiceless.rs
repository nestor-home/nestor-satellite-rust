//! Without the `voice` feature, `voice` is this module: no audio device to open, no device code said,
//! so the link and pairing hold no WebRTC nor Opus and no `cfg` of their own.

use std::sync::Arc;

use tokio::sync::mpsc;

use crate::client::{Backoff, Given, Outlet};
use crate::error::Result;
use crate::i18n::Language;
use crate::sessions::{Hear, Means, MediaLink};
use crate::wire::IceServer;

/// Nothing to talk aloud with.
#[derive(Default)]
pub(crate) struct VoiceSetup {}

impl VoiceSetup {
    /// No microphone, no speaker, no camera.
    pub(crate) fn given(&self) -> Given {
        Given::default()
    }

    /// Nothing listens to a microphone.
    pub(crate) fn check(&self) -> Result<()> {
        Ok(())
    }

    /// No speaker to say the device code through.
    pub(crate) fn audible(&self) -> bool {
        false
    }

    pub(crate) async fn open(&mut self, _language: Language) -> Result<(Audio, Option<Hearing>)> {
        Ok((Audio { gate: None, words: None, ice: Ice {} }, None))
    }
}

/// No WebRTC: no ICE server to keep.
pub(crate) struct Ice {}

impl Ice {
    pub(crate) fn set(&self, _given: Vec<IceServer>, _language: Language) {}
}

/// No audio device is open.
pub(crate) struct Audio {
    /// No microphone.
    pub(crate) gate: Option<Arc<Gate>>,
    /// No word to listen for.
    pub(crate) words: Option<Arc<Words>>,
    /// No server to connect through.
    pub(crate) ice: Ice,
}

impl Audio {
    pub(crate) fn recorded(&self) -> Option<Arc<RecordedVoice>> {
        None
    }

    /// No voice.
    pub(crate) fn hear(
        &self,
        _link: &MediaLink,
        _microphone: bool,
        _refused: mpsc::UnboundedSender<()>,
    ) -> Option<Hear> {
        None
    }

    /// Nothing to film or call with.
    pub(crate) fn media(&self, _link: &MediaLink, _films: bool, _calls: bool) -> Means {
        Means { films: false, calls: false, connect: None, still: None }
    }

    pub(crate) async fn close(&self) {}
}

/// The device code is never said with the bundled voice: no value of this type exists.
pub(crate) enum RecordedVoice {}

impl RecordedVoice {
    pub(crate) fn say_code(&self, _code: &str) {
        match *self {}
    }

    pub(crate) fn say(&self, _sentence: &str) {
        match *self {}
    }

    pub(crate) fn speaking(&self) -> bool {
        match *self {}
    }

    pub(crate) fn cue(&self, _meaning: crate::protocol::Meaning) {
        match *self {}
    }

    pub(crate) async fn hush_code(&self) {
        match *self {}
    }
}

/// No microphone to hear: no value of this type exists.
pub(crate) enum Hearing {}

/// Where the core's wake word models would be fetched from: nothing fetches them.
#[allow(dead_code)] // built by the link, read only with `voice`
pub(crate) struct Fetch {
    pub(crate) http: reqwest::Client,
    pub(crate) core: String,
    pub(crate) device_id: String,
    pub(crate) token: String,
}

/// No word to listen for: no value of this type exists.
pub(crate) enum Words {}

impl Words {
    pub(crate) fn ask(&self, _setting: crate::wire::WakeSetting, _fetch: Fetch) {
        match *self {}
    }

    pub(crate) async fn run(&self, _gate: &Gate, _outlet: &dyn Outlet) {
        match *self {}
    }
}

/// No microphone to wake: no value of this type exists.
pub(crate) enum Gate {}

impl Gate {
    pub(crate) fn new(hearing: &Hearing, _outlet: Arc<dyn Outlet>, _language: Language) -> Arc<Self> {
        match *hearing {}
    }

    pub(crate) async fn run(self: &Arc<Self>, _hearing: Hearing, _backoff: Backoff) -> Result<()> {
        match **self {}
    }

    pub(crate) fn stop(&self) {
        match *self {}
    }

    pub(crate) fn wake(&self) -> bool {
        match *self {}
    }

    pub(crate) fn cancel(&self) -> bool {
        match *self {}
    }

    pub(crate) fn handle(&self, _intent: crate::wire::WakeIntent) {
        match *self {}
    }
}
