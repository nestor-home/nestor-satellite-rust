//! The level of the device's speaker (feature `voice`): a software gain on everything it plays (the
//! core's voice, a call, the chime, the recorded clips), kept next to the token across restarts.
//!
//! A device that plays audio offers the assistant the built-in tool `volume`, the same in every Nestor
//! SDK; the application reads and changes the level through [`Volume`] (hardware buttons).

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tracing::warn;

use crate::audio::{AudioError, AudioSink};
use crate::pairing::TokenStore;
use crate::protocol::ProtocolError;
use crate::tools::{BUILT_IN_VOLUME, Risk, Tool};

/// How much `up` and `down` move the level.
pub const VOLUME_STEP: u8 = 15;
/// The level of a device that was never turned down: the sound unchanged.
pub const DEFAULT_VOLUME: u8 = 100;

/// The level of the device's speaker, from 0 (silence) to 100 (the sound unchanged). Cloned handles
/// share it; get one with [`Satellite::volume`](crate::Satellite::volume).
#[derive(Clone)]
pub struct Volume {
    level: Arc<AtomicU8>,
    kept: Arc<Kept>,
}

/// Where the level is kept: the device's state file.
struct Kept {
    tokens: TokenStore,
    core: String,
    device: String,
}

impl std::fmt::Debug for Volume {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Volume").field(&self.level()).finish()
    }
}

impl Volume {
    /// The level kept for `device` of `core` in `tokens`, else [`DEFAULT_VOLUME`].
    pub(crate) fn load(tokens: TokenStore, core: &str, device: &str) -> Self {
        let level = tokens.volume(core, device).unwrap_or(DEFAULT_VOLUME);
        let kept = Kept { tokens, core: core.to_owned(), device: device.to_owned() };
        Self { level: Arc::new(AtomicU8::new(level)), kept: Arc::new(kept) }
    }

    /// The level now, 0 to 100.
    pub fn level(&self) -> u8 {
        self.level.load(Ordering::SeqCst)
    }

    /// Play at `level` (above 100 is 100) from now on, and keep it for the next start: the level
    /// set. Heard at once even when it cannot be kept (logged).
    pub fn set(&self, level: u8) -> u8 {
        let level = level.min(100);
        self.level.store(level, Ordering::SeqCst);
        let Kept { tokens, core, device } = &*self.kept;
        if let Err(error) = tokens.set_volume(core, device, level) {
            warn!(%error, path = %tokens.path().display(), "the volume could not be kept");
        }
        level
    }

    /// `sink`, playing at this level.
    pub(crate) fn applied(&self, sink: Box<dyn AudioSink>) -> Box<dyn AudioSink> {
        Box::new(Gained { sink, level: self.level.clone(), scaled: Vec::new() })
    }

    /// The built-in tool `volume`, changing this level.
    pub(crate) fn tool(&self) -> Result<Tool, ProtocolError> {
        let parameters = json!({
            "type": "object",
            "properties": {
                "change": {"type": "string", "enum": ["up", "down", "set"]},
                "level": {"type": "integer", "minimum": 0, "maximum": 100},
            },
            "required": ["change"],
            "additionalProperties": false,
        });
        let volume = self.clone();
        Tool::built_in(
            BUILT_IN_VOLUME,
            "Turn this device's sound up or down, or set it to a level from 0 to 100.",
            parameters,
            Risk::Write,
            move |arguments| {
                let changed = volume.change(&arguments);
                async move { changed }
            },
        )
    }

    /// Carry out a call of the tool, its arguments already checked by its schema.
    fn change(&self, arguments: &Map<String, Value>) -> Result<String, String> {
        let level = self.level();
        let level = match arguments.get("change").and_then(Value::as_str) {
            Some("up") => level.saturating_add(VOLUME_STEP),
            Some("down") => level.saturating_sub(VOLUME_STEP),
            _ => match arguments.get("level").and_then(Value::as_u64) {
                Some(level) => u8::try_from(level).unwrap_or(100),
                None => return Err("invalid arguments: set needs a level".into()),
            },
        };
        Ok(format!("The volume is now {}.", self.set(level)))
    }
}

/// A sink playing at the level of a [`Volume`]: the one way into the speaker.
struct Gained {
    sink: Box<dyn AudioSink>,
    level: Arc<AtomicU8>,
    scaled: Vec<i16>,
}

#[async_trait]
impl AudioSink for Gained {
    fn sample_rate(&self) -> u32 {
        self.sink.sample_rate()
    }

    async fn start(&mut self) -> Result<(), AudioError> {
        self.sink.start().await
    }

    async fn write(&mut self, pcm: &[i16]) -> Result<(), AudioError> {
        let level = i32::from(self.level.load(Ordering::SeqCst));
        if level >= 100 {
            return self.sink.write(pcm).await;
        }
        self.scaled.clear();
        // Within i16: |sample| × level / 100 is at most |sample|.
        self.scaled.extend(pcm.iter().map(|&sample| (i32::from(sample) * level / 100) as i16));
        self.sink.write(&self.scaled).await
    }

    async fn close(&mut self) {
        self.sink.close().await;
    }
}
