//! Audio in and out of a satellite: 16-bit mono PCM, whatever the hardware.
//!
//! An [`AudioSource`] gives the audio to send to the core (the microphone); an [`AudioSink`] plays
//! what the core says (the speaker). Both work at one of the rates Opus encodes natively (8, 12,
//! 16, 24 or 48 kHz), so the link never resamples. `nestor_satellite::devices` (feature `audio`)
//! implements both with cpal; the doubles here serve tests and devices without one or the other.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use thiserror::Error;

/// The rate of the core's audio, and the default of sources and sinks.
pub const SAMPLE_RATE: u32 = 48_000;
/// The rates Opus encodes and decodes natively.
pub const OPUS_RATES: [u32; 5] = [8_000, 12_000, 16_000, 24_000, 48_000];
/// The length of an audio frame on the wire.
pub const FRAME: Duration = Duration::from_millis(20);

/// The number of samples in one [`FRAME`] at `sample_rate`.
pub fn frame_samples(sample_rate: u32) -> usize {
    (sample_rate / 50) as usize
}

/// An audio device failed, or does not exist.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("audio: {0}")]
pub struct AudioError(pub String);

/// Where the satellite's audio comes from (a microphone).
#[async_trait]
pub trait AudioSource: Send + 'static {
    /// Its rate, one of [`OPUS_RATES`].
    fn sample_rate(&self) -> u32 {
        SAMPLE_RATE
    }

    /// Open the device; nothing to open by default.
    async fn start(&mut self) -> Result<(), AudioError> {
        Ok(())
    }

    /// The next audio, mono, as soon as it is captured; 20 ms chunks are best, any length works.
    async fn read(&mut self) -> Result<Vec<i16>, AudioError>;

    /// Release the device.
    async fn close(&mut self) {}
}

/// Where the core's voice goes (a speaker).
#[async_trait]
pub trait AudioSink: Send + 'static {
    /// Its rate, one of [`OPUS_RATES`].
    fn sample_rate(&self) -> u32 {
        SAMPLE_RATE
    }

    /// Open the device; nothing to open by default.
    async fn start(&mut self) -> Result<(), AudioError> {
        Ok(())
    }

    /// Play mono audio as it arrives; must not block for long.
    async fn write(&mut self, pcm: &[i16]) -> Result<(), AudioError>;

    /// Release the device.
    async fn close(&mut self) {}
}

pub(crate) fn check_rate(rate: u32) -> Result<u32, AudioError> {
    if OPUS_RATES.contains(&rate) {
        Ok(rate)
    } else {
        Err(AudioError(format!("{rate} Hz is not an Opus rate ({OPUS_RATES:?})")))
    }
}

/// A microphone that hears nothing, in real time like any other: a device without one still sends a
/// (silent) stream, the core's turn taking expects one.
#[derive(Debug, Clone)]
pub struct SilenceSource {
    sample_rate: u32,
    clock: Clock,
}

impl SilenceSource {
    /// Silence at 48 kHz.
    pub fn new() -> Self {
        Self { sample_rate: SAMPLE_RATE, clock: Clock::default() }
    }
}

impl Default for SilenceSource {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl AudioSource for SilenceSource {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    async fn read(&mut self) -> Result<Vec<i16>, AudioError> {
        self.clock.tick().await;
        Ok(vec![0; frame_samples(self.sample_rate)])
    }
}

/// A microphone in a room where something always sounds: a steady 480 Hz tone, in real time. For
/// tests and conformance runs, where what is sent must be told from silence (the core expects sound
/// once it asked the device to listen).
#[derive(Debug, Clone)]
pub struct ToneSource {
    clock: Clock,
}

impl ToneSource {
    /// A tone at 48 kHz, a tenth of full scale.
    pub fn new() -> Self {
        Self { clock: Clock::default() }
    }
}

impl Default for ToneSource {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl AudioSource for ToneSource {
    async fn read(&mut self) -> Result<Vec<i16>, AudioError> {
        self.clock.tick().await;
        // 100 samples a period at 48 kHz: 480 Hz, a whole number of periods in 20 ms.
        Ok((0..frame_samples(SAMPLE_RATE)).map(|i| if i % 100 < 50 { 3_000 } else { -3_000 }).collect())
    }
}

/// Frames handed from where they are heard to where they are read, the freshest `capacity` kept
/// when nobody reads, until where they are heard fails.
pub(crate) struct Frames {
    queue: Mutex<Queue>,
    ready: tokio::sync::Notify,
    capacity: usize,
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<Vec<i16>>,
    failed: Option<AudioError>,
}

impl Frames {
    pub(crate) fn new(capacity: usize) -> Self {
        Self { queue: Mutex::default(), ready: tokio::sync::Notify::new(), capacity }
    }

    pub(crate) fn push(&self, frame: Vec<i16>) {
        if let Ok(mut queue) = self.queue.lock() {
            bounded_push(&mut queue.frames, frame, self.capacity);
        }
        self.ready.notify_one();
    }

    /// No frame will come any more: once the queue is read, [`next`](Self::next) returns `error`.
    #[cfg_attr(not(feature = "audio"), allow(dead_code))] // the machine's microphone, once unplugged
    pub(crate) fn fail(&self, error: AudioError) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.failed.get_or_insert(error);
        }
        self.ready.notify_one();
    }

    /// The next frame, once there is one; the failure once there is none left.
    pub(crate) async fn next(&self) -> Result<Vec<i16>, AudioError> {
        loop {
            {
                let mut queue = self.queue.lock().map_err(|_| AudioError("the audio queue is poisoned".into()))?;
                if let Some(frame) = queue.frames.pop_front() {
                    return Ok(frame);
                }
                if let Some(error) = &queue.failed {
                    return Err(error.clone());
                }
            }
            self.ready.notified().await;
        }
    }
}

/// Add `item` to `queue`, dropping the oldest beyond `capacity`.
pub(crate) fn bounded_push<T>(queue: &mut VecDeque<T>, item: T, capacity: usize) {
    queue.push_back(item);
    while queue.len() > capacity {
        queue.pop_front();
    }
}

/// Paces a source that has nothing to wait for: one 20 ms frame every 20 ms, and no burst after a
/// pause (a late reader is not owed the frames it missed).
#[derive(Debug, Clone, Default)]
struct Clock {
    next: Option<tokio::time::Instant>,
}

impl Clock {
    async fn tick(&mut self) {
        let now = tokio::time::Instant::now();
        let next = self.next.map_or(now, |next| next.max(now - FRAME)) + FRAME;
        self.next = Some(next);
        tokio::time::sleep_until(next).await;
    }
}

/// Keeps what was played, e.g. to check a device received the core's voice.
#[derive(Debug, Clone, Default)]
pub struct RecordingSink {
    played: Arc<Mutex<Vec<i16>>>,
}

impl RecordingSink {
    /// An empty recording.
    pub fn new() -> Self {
        Self::default()
    }

    /// Everything played so far (clones of the sink share the recording).
    pub fn played(&self) -> Vec<i16> {
        self.played.lock().map(|p| p.clone()).unwrap_or_default()
    }
}

#[async_trait]
impl AudioSink for RecordingSink {
    async fn write(&mut self, pcm: &[i16]) -> Result<(), AudioError> {
        let mut played = self.played.lock().map_err(|_| AudioError("recording poisoned".into()))?;
        played.extend_from_slice(pcm);
        Ok(())
    }
}

/// No speaker: received audio is decoded (so the link stays healthy) and dropped.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Drain;

#[async_trait]
impl AudioSink for Drain {
    async fn write(&mut self, _pcm: &[i16]) -> Result<(), AudioError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn silence_and_a_tone_come_in_20_ms_frames_in_real_time() {
        let started = tokio::time::Instant::now();
        let mut silence = SilenceSource::new();
        let mut tone = ToneSource::new();
        for _ in 0..50 {
            assert_eq!(silence.read().await.unwrap(), vec![0; 960]);
        }
        for _ in 0..50 {
            assert!(tone.read().await.unwrap().iter().all(|&sample| sample.abs() == 3_000));
        }
        assert_eq!(started.elapsed(), Duration::from_secs(2), "50 frames of each, one second each");
        tokio::time::sleep(Duration::from_secs(5)).await;
        silence.read().await.unwrap();
        silence.read().await.unwrap();
        assert_eq!(started.elapsed(), Duration::from_millis(7_020), "no burst after a pause");
    }

    #[tokio::test]
    async fn clones_of_a_recording_sink_share_what_was_played() {
        let sink = RecordingSink::new();
        let mut writer = sink.clone();
        writer.write(&[1, 2]).await.unwrap();
        writer.write(&[3]).await.unwrap();
        assert_eq!(sink.played(), [1, 2, 3]);
    }

    #[tokio::test]
    async fn frames_nobody_reads_keep_the_freshest_and_a_failure_comes_after_them() {
        let frames = Frames::new(50);
        for i in 0..60 {
            frames.push(vec![i]);
        }
        frames.fail(AudioError("unplugged".into()));
        assert_eq!(frames.next().await, Ok(vec![10]));
        for _ in 11..60 {
            frames.next().await.unwrap();
        }
        assert_eq!(frames.next().await, Err(AudioError("unplugged".into())));
    }

    #[test]
    fn only_opus_rates_are_accepted() {
        assert!(check_rate(16_000).is_ok());
        assert!(check_rate(44_100).is_err());
    }
}
