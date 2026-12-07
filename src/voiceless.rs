//! Without the `voice` feature, `voice` is this module: no audio device to open, no device code said,
//! so the link and pairing hold no WebRTC nor Opus and no `cfg` of their own.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;

use crate::error::Result;
use crate::i18n::Language;
use crate::protocol::Waking;
use crate::sessions::{Hear, Means, MediaLink};

/// Nothing to talk aloud with.
#[derive(Default)]
pub(crate) struct VoiceSetup {}

/// Nothing given.
#[derive(Default)]
pub(crate) struct Given {
    pub(crate) microphone: bool,
    pub(crate) speaker: bool,
    pub(crate) camera: bool,
    pub(crate) detectors: bool,
    pub(crate) speech_activity: bool,
}

/// What waking would tell the link: never, without a microphone.
#[allow(dead_code)] // the gate calls it, and there is none
pub(crate) trait Outlet: Send + Sync + 'static {
    fn offer(&self, capability: &'static str, message: serde_json::Value) -> bool;
    fn refuses_microphone(&self) -> bool;
    fn changed(&self, state: Waking);
}

impl VoiceSetup {
    /// No microphone, no speaker, no camera.
    pub(crate) fn given(&self) -> Given {
        Given::default()
    }

    /// No speaker to say the device code through.
    pub(crate) fn audible(&self) -> bool {
        false
    }

    pub(crate) async fn open(
        &mut self,
        _outlet: Arc<dyn Outlet>,
        _language: Language,
        _backoff: (Duration, Duration),
    ) -> Result<Audio> {
        Ok(Audio { gate: None })
    }
}

/// No audio device is open.
pub(crate) struct Audio {
    /// No microphone.
    pub(crate) gate: Option<Arc<Gate>>,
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

    pub(crate) async fn hush(&self) {
        match *self {}
    }
}

/// No microphone to wake: no value of this type exists.
pub(crate) enum Gate {}

impl Gate {
    pub(crate) fn waking(&self) -> Waking {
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
