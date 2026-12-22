//! Waking, rules W1 to W7 of `nestor.satellite/1` (feature `voice`): the microphone goes to the core
//! only between a trigger and the end the core decides, whatever the driver does. The gate stands
//! between the microphone and the audio connection:
//!
//! - W1. Asleep, only silence goes out. The microphone still feeds the device's own detection (its
//!   [`WakeWord`], its [`VoiceActivity`]); what it heard lives in a short ring in memory, never sent
//!   nor written.
//! - W2. It wakes on its word (`by: word`) or on [`Observer::wake`](crate::Observer::wake) (a
//!   button, a touch, its program); with neither, never.
//! - W3. On waking it sends `observation.wake` and its microphone at once, never waiting for the core:
//!   woken by its word, first the word whole (what it heard for the engine's [`WakeWord::span`],
//!   [`word_span`]: where a word ends cannot be told from when it is detected, so the word is sent
//!   and the core takes it off the start of what it hears); its silent frames, told by the
//!   [`VoiceActivity`] a wake word needs, are skipped until the stream is back to real time (down to
//!   the voice activity's own delay).
//! - W4. Awake until `intent.sleep`, [`Observer::cancel`](crate::Observer::cancel)
//!   (`observation.wake.cancelled`), or the loss of the link or of the audio. Its word said again
//!   while awake changes nothing.
//! - W5. `intent.listen` wakes it only if it played the core's voice in the last 3 s: it confirms
//!   with `observation.wake` (`by: listen`) and sends its microphone at once; otherwise it sends
//!   nothing (the ack only).
//! - W6. Asleep, with a [`VoiceActivity`], it reports when people speak in the room
//!   (`observation.speech.activity`).
//! - W7. With [`WakeEngines`], it listens for the household's word and its variants as the core last
//!   gave them, at their sensitivity: by the household's model when it has an engine for its format
//!   (fetched from the core and checked), else by keyword spotting (`crate::words`).
//!
//! The microphone is open for the satellite's whole life ([`Gate::run`]), listened to on the device
//! only, its detectors on a thread of their own; the audio connection reads the gate
//! ([`Gate::reader`]), and a call reads the microphone whole ([`Gate::tap`]). Woken while Nestor
//! cannot be reached, it stays asleep, and the link says so ([`Outlet::unreachable`]).
//!
//! The ports here need nothing; `nestor_satellite::detectors` (feature `wake`) implements them.

use std::collections::{BTreeMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use fluent_bundle::FluentValue;
use serde_json::Value;
use thiserror::Error;
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;
use tracing::{error, info, warn};

use crate::audio::{AudioError, AudioSource, FRAME, Frames, Reframer, Resampler, bounded_push, frame_samples};
use crate::client::{Backoff, Outlet};
use crate::error::Result;
use crate::i18n::Language;
use crate::protocol::{AUDIO_CAPTURE, SPEECH_ACTIVITY, Waking};
use crate::wire::{self, WakeIntent};

/// W5: how recently the core's voice must have been played for `intent.listen` to open.
const LISTEN_AFTER: Duration = Duration::from_secs(3);
/// Awake, what waits for the audio connection at most (the oldest is dropped), in frames: 5 s.
const BACKLOG: usize = 250;
/// W6: frames of speech before saying people speak (0.2 s)…
const SPEECH_ON: u32 = 10;
/// …and of silence before saying they stopped (1 s).
const SPEECH_OFF: u32 = 50;
/// Frames a voice activity may take to tell speech began: never skipped before speech.
const ONSET: usize = 5;
/// A frame of the core's voice louder than this (of 32767) is its voice, not silence.
const VOICED_PEAK: i16 = 256;

/// A wake word heard on the device.
#[derive(Debug, Clone, PartialEq)]
pub struct Detection {
    /// The word as people say it, e.g. "hey jarvis": 1 to 64 characters.
    pub word: String,
    /// How sure, from 0 to 1.
    pub score: f64,
}

/// How long a keyword spotter takes to tell the word once it ends ("Hey Jarvis": 0.42 s), with some
/// margin: [`word_span`].
pub const KEYWORDS_DELAY: Duration = Duration::from_millis(500);
/// How long a trained model takes to tell the word once it ends (0.16 s before to 0.33 s after):
/// [`word_span`].
pub const TRAINED_DELAY: Duration = Duration::from_millis(350);
/// A slow speaker's time for a letter: "Hey Jarvis" took 0.82 s for 9 letters, "Richie" 0.51 to
/// 0.63 s for 6.
const LETTER: Duration = Duration::from_millis(130);

/// How far before its detection the word of `spec` may begin, the same in every Nestor SDK: the
/// engine's `delay` plus 130 ms a letter of its longest spelling (word or variant; only letters are
/// said). A little long is fine: the core takes off what was said before the word.
pub fn word_span(spec: &WakeWordSpec, delay: Duration) -> Duration {
    let letters = std::iter::once(&spec.word)
        .chain(&spec.variants)
        .map(|said| said.chars().filter(|c| c.is_alphabetic()).count())
        .max()
        .unwrap_or(0);
    delay + LETTER * u32::try_from(letters).unwrap_or(u32::MAX)
}

/// Listens for a word in the microphone's frames, on the device.
pub trait WakeWord: Send + 'static {
    /// How far before its detection its word may begin ([`word_span`]): that much audio is sent
    /// first (W3).
    fn span(&self) -> Duration {
        Duration::ZERO
    }

    /// The next 20 ms of the microphone (mono, at `sample_rate`); the word if it just ended. Returns
    /// at once.
    fn hear(&mut self, pcm: &[i16], sample_rate: u32) -> Option<Detection>;

    /// Forget what was heard: the device woke, fell asleep or opened its microphone again.
    fn reset(&mut self) {}
}

/// A wake word that cannot be listened for.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct WakeWordError(pub String);

/// What to listen for (W7): the household's word, its written variants, how easily to wake, and
/// for a dedicated model's engine, the model.
#[derive(Debug, Clone, PartialEq)]
pub struct WakeWordSpec {
    /// The word as people say it ("Nestor"): what [`Detection::word`] says, whichever spelling was
    /// heard.
    pub word: String,
    /// Other spellings that should wake the device too ("Nester").
    pub variants: Vec<String>,
    /// From 0 to 1: higher wakes more easily (and more often by mistake); 0.5 by default.
    pub sensitivity: f64,
    /// The dedicated model, for the engine of its format only; `None` for keyword spotting.
    pub model: Option<ModelFile>,
}

/// A dedicated model of the household's word, fetched from the core: its size and SHA-256 were
/// checked before it was handed over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelFile {
    /// Its format, as declared when it was uploaded (`livekit-v2`).
    pub format: String,
    /// Where it is kept on the device.
    pub path: PathBuf,
}

/// Builds what listens for a word: keyword spotting, or the engine of a model format. Building may
/// take a while (a model loaded, fetched once): run it off the runtime's workers
/// ([`tokio::task::spawn_blocking`]).
#[async_trait]
pub trait WakeWordEngine: Send + Sync + 'static {
    /// The detector of `spec`.
    async fn build(&self, spec: &WakeWordSpec) -> Result<Box<dyn WakeWord>, WakeWordError>;
}

/// The engines a device listens for the household's word with (W7): keyword spotting for any word,
/// and one engine per dedicated model format. A model of a format without an engine is not fetched:
/// the device says so and listens by keywords.
#[derive(Clone, Default)]
pub struct WakeEngines {
    keywords: Option<Arc<dyn WakeWordEngine>>,
    models: BTreeMap<String, Arc<dyn WakeWordEngine>>,
}

impl WakeEngines {
    /// No engine yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Any word by keyword spotting (`nestor_satellite::detectors::KeywordEngine`, feature `wake`).
    pub fn keywords(mut self, engine: impl WakeWordEngine) -> Self {
        self.keywords = Some(Arc::new(engine));
        self
    }

    /// Dedicated models of `format` (as the core names it: `livekit-v2`) by `engine`.
    pub fn model(mut self, format: impl Into<String>, engine: impl WakeWordEngine) -> Self {
        self.models.insert(format.into(), Arc::new(engine));
        self
    }

    /// The keyword spotting engine, if any.
    pub(crate) fn keyword_engine(&self) -> Option<&Arc<dyn WakeWordEngine>> {
        self.keywords.as_ref()
    }

    /// The engine of models of `format`, if any.
    pub(crate) fn model_engine(&self, format: &str) -> Option<&Arc<dyn WakeWordEngine>> {
        self.models.get(format)
    }
}

/// Tells speech from silence in the microphone's frames, on the device.
pub trait VoiceActivity: Send + 'static {
    /// Whether someone speaks in these 20 ms (mono, at `sample_rate`). Returns at once.
    fn speech(&mut self, pcm: &[i16], sample_rate: u32) -> bool;

    /// Forget what was heard (as [`WakeWord::reset`]).
    fn reset(&mut self) {}
}

/// What the microphone is heard with: the source stays with [`Gate::run`], the voice activity goes
/// to the detection thread, the word comes later ([`Gate::listen_for`]).
pub(crate) struct Hearing {
    pub(crate) source: Box<dyn AudioSource>,
    pub(crate) vad: Option<Box<dyn VoiceActivity>>,
}

/// What listens to each frame, on the detection thread.
struct Detectors {
    word: Option<Box<dyn WakeWord>>,
    vad: Option<Box<dyn VoiceActivity>>,
}

/// One 20 ms frame of the microphone, and whether it is speech (`None`: no voice activity to tell).
struct Heard {
    pcm: Vec<i16>,
    /// The rate the microphone was open at.
    rate: u32,
    speech: Option<bool>,
}

/// Add a frame to `heard`, keeping `capacity` at most; speech heard now began a little earlier than
/// the voice activity could tell (its onset).
fn keep(heard: &mut VecDeque<Heard>, frame: Heard, capacity: usize) {
    if frame.speech == Some(true) {
        for earlier in heard.iter_mut().rev().take(ONSET) {
            earlier.speech = Some(true);
        }
    }
    bounded_push(heard, frame, capacity);
}

#[derive(Default)]
struct State {
    waking: Waking,
    /// What was heard since a word may have ended (W1): never sent unless it wakes.
    ring: VecDeque<Heard>,
    /// Awake, heard and not yet read by the audio connection.
    pending: VecDeque<Heard>,
    /// The microphone is open and read.
    open: bool,
    /// The audio connections reading the gate (an ended one may let go after the next began).
    readers: usize,
    /// A call has the microphone whole.
    tap: Option<Arc<Frames>>,
    /// When the core's voice was last played.
    played_at: Option<Instant>,
    /// W6: what was said of the room, and for how many frames it differs.
    speaking: bool,
    streak: u32,
    /// The detectors forget what they heard before the next frame.
    fresh: bool,
    /// The word's detector to listen with from the next frame (`Some(None)`: none any more).
    word: Option<Option<Box<dyn WakeWord>>>,
    /// What the word's span keeps, in frames.
    lookback: usize,
    /// How many times it fell asleep or woke: the body hears the last turn, whatever order two
    /// threads tell it in.
    turns: u64,
}

impl State {
    /// Nothing heard before carries over to what comes next: the ring, the backlog, the detectors'
    /// state.
    fn forget(&mut self) {
        self.ring.clear();
        self.pending.clear();
        self.fresh = true;
    }

    /// The new state; whether it changed. Falling asleep, what was heard is forgotten; waking, the
    /// voice activity keeps what it heard (the words right after the wake word are speech it has
    /// begun to hear).
    fn set(&mut self, waking: Waking) -> bool {
        if self.waking == waking {
            return false;
        }
        self.waking = waking;
        self.turns += 1;
        match waking {
            Waking::Asleep => self.forget(),
            Waking::Awake => self.pending.clear(),
        }
        true
    }
}

/// A trigger, as it turned out.
enum Trigger {
    /// Awake, at this turn.
    Woke(u64),
    /// A call has the microphone.
    InCall,
    /// The microphone is not open (it failed: the log says so).
    Closed,
    /// Nobody to wake for.
    Unreachable,
}

/// The microphone between the device and the core: silence asleep, the microphone awake.
pub(crate) struct Gate {
    /// The microphone's rate, known once it is open (a device may open at another rate than asked).
    sample_rate: AtomicU32,
    state: StdMutex<State>,
    /// A frame arrived awake, or the state changed.
    arrived: Notify,
    stop: Notify,
    outlet: Arc<dyn Outlet>,
    language: Language,
}

impl Gate {
    /// The gate of `hearing`'s microphone, which tells `outlet` what it does; it hears once
    /// [`run`](Self::run).
    pub(crate) fn new(hearing: &Hearing, outlet: Arc<dyn Outlet>, language: Language) -> Arc<Self> {
        Arc::new(Self {
            sample_rate: AtomicU32::new(hearing.source.sample_rate()),
            state: StdMutex::new(State::default()),
            arrived: Notify::new(),
            stop: Notify::new(),
            outlet,
            language,
        })
    }

    /// Stop hearing: [`run`](Self::run) closes the microphone and returns.
    pub(crate) fn stop(&self) {
        self.stop.notify_one();
    }

    fn rate(&self) -> u32 {
        self.sample_rate.load(Ordering::SeqCst)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Asleep or awake.
    #[cfg(test)]
    pub(crate) fn waking(&self) -> Waking {
        self.state().waking
    }

    /// For the satellite's life: the microphone open and each frame heard by the detectors on a
    /// thread of their own, opened again `backoff` apart when it fails (asleep meanwhile), until
    /// [`stop`](Self::stop); dropped, it stops hearing all the same. An error when the detection
    /// thread cannot run.
    pub(crate) async fn run(self: &Arc<Self>, hearing: Hearing, mut backoff: Backoff) -> Result<()> {
        let Hearing { mut source, vad } = hearing;
        let mut listener = Listener::start(self.clone(), Detectors { word: None, vad })?;
        loop {
            let mut heard = false;
            let failure = match source.start().await {
                Err(error) => error,
                Ok(()) => {
                    let rate = source.sample_rate();
                    self.sample_rate.store(rate, Ordering::SeqCst);
                    let mut frames = Reframer::new(rate);
                    {
                        let mut state = self.state();
                        state.open = true;
                        state.forget();
                    }
                    let ended = 'open: loop {
                        tokio::select! {
                            read = source.read() => match read {
                                Ok(pcm) => {
                                    heard = true; // a later failure starts over from the shortest delay
                                    frames.push(pcm);
                                    while let Some(frame) = frames.pop() {
                                        if let Err(error) = listener.hear(frame, rate).await {
                                            break 'open Err(error);
                                        }
                                    }
                                }
                                Err(error) => break Ok(Some(error)),
                            },
                            () = self.stop.notified() => break Ok(None),
                        }
                    };
                    let why = match &ended {
                        Ok(Some(error)) | Err(error) => error.clone(),
                        Ok(None) => AudioError("the microphone is closed".into()),
                    };
                    self.deafened(why);
                    source.close().await;
                    match ended? {
                        Some(error) => error,
                        None => return Ok(()),
                    }
                }
            };
            let delay = backoff.next(heard);
            let args = [("error", FluentValue::from(failure.0)), ("seconds", delay.as_secs_f64().into())];
            warn!("{}", self.language.say("microphone-failed", &args));
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = self.stop.notified() => return Ok(()),
            }
        }
    }

    /// The microphone as the voice's audio connection reads it, while it lives (W1, W4), at the
    /// rate it is open at now.
    pub(crate) fn reader(self: &Arc<Self>) -> Reader {
        self.state().readers += 1;
        Reader { gate: self.clone(), rate: AtRate::new(self.rate()) }
    }

    /// The microphone whole, for a call a person opened: the voice stepped aside, nothing is listened
    /// to for waking meanwhile.
    pub(crate) fn tap(self: &Arc<Self>) -> Tap {
        let frames = Arc::new(Frames::new(BACKLOG));
        let mut state = self.state();
        state.tap = Some(frames.clone());
        self.turn(state, Waking::Asleep);
        Tap { gate: self.clone(), frames, rate: AtRate::new(self.rate()) }
    }

    /// A manual action (W2): whether it is awake now.
    pub(crate) fn wake(&self) -> bool {
        let trigger = {
            let mut state = self.state();
            if state.waking == Waking::Awake {
                return true;
            }
            self.trigger(&mut state, wire::wake_manual(), Vec::new())
        };
        self.settle(trigger)
    }

    /// A person cut it off while awake (W4): whether it was. The core's last words no longer open it
    /// (W5).
    pub(crate) fn cancel(&self) -> bool {
        let mut state = self.state();
        if state.waking != Waking::Awake {
            return false;
        }
        state.played_at = None;
        self.outlet.offer(AUDIO_CAPTURE, wire::wake_cancelled());
        self.turn(state, Waking::Asleep)
    }

    /// `intent.sleep` (W4); already asleep, nothing changes.
    pub(crate) fn sleep(&self) {
        self.turn(self.state(), Waking::Asleep);
    }

    /// An intent of the link: `intent.sleep`, or `intent.listen` (W5), which wakes it only if it is
    /// asleep and just played the core's voice, confirmed by `observation.wake` (`by: listen`).
    pub(crate) fn handle(&self, intent: WakeIntent) {
        match intent {
            WakeIntent::Sleep => self.sleep(),
            WakeIntent::Listen => {
                let state = self.state();
                let just_played = state.played_at.is_some_and(|at| at.elapsed() <= LISTEN_AFTER);
                if state.waking == Waking::Asleep
                    && state.open
                    && state.readers > 0
                    && state.tap.is_none()
                    && just_played
                    && self.outlet.offer(AUDIO_CAPTURE, wire::wake_listen())
                {
                    self.turn(state, Waking::Awake);
                }
            }
        }
    }

    /// Listen for a word with `word` from the next frame (W7), or for none; what was heard before
    /// does not carry over to it.
    pub(crate) fn listen_for(&self, word: Option<Box<dyn WakeWord>>) {
        let mut state = self.state();
        state.lookback = word.as_ref().map_or(0, |word| word.span().div_duration_f64(FRAME).ceil() as usize);
        state.word = Some(word);
        state.ring.clear();
    }

    /// The core's audio, as it is played: `intent.listen` opens while its voice plays and up to 3 s
    /// after (W5).
    pub(crate) fn played(&self, pcm: &[i16]) {
        if pcm.iter().any(|sample| sample.unsigned_abs() > VOICED_PEAK.unsigned_abs()) {
            self.state().played_at = Some(Instant::now());
        }
    }

    /// One frame of the microphone, on the detection thread.
    fn hear(&self, pcm: Vec<i16>, rate: u32, detectors: &mut Detectors) {
        let (fresh, asleep) = {
            let mut state = self.state();
            if let Some(word) = state.word.take() {
                detectors.word = word;
            }
            if let Some(tap) = &state.tap {
                tap.push(pcm);
                return; // in a call, the call has the microphone: nothing is listened to for waking
            }
            (std::mem::take(&mut state.fresh), state.waking == Waking::Asleep)
        };
        if fresh {
            detectors.word.iter_mut().for_each(|word| word.reset());
            detectors.vad.iter_mut().for_each(|vad| vad.reset());
        }
        let speech = detectors.vad.as_mut().map(|vad| vad.speech(&pcm, rate));
        let found = match (&mut detectors.word, asleep) {
            (Some(word), true) => word.hear(&pcm, rate),
            _ => None,
        };
        let heard = Heard { pcm, rate, speech };
        let trigger = {
            let mut state = self.state();
            if state.tap.is_some() {
                return; // a call began while the detectors listened
            }
            if state.waking == Waking::Awake {
                keep(&mut state.pending, heard, BACKLOG);
                drop(state);
                self.arrived.notify_waiters();
                return;
            }
            let lookback = state.lookback;
            keep(&mut state.ring, heard, lookback);
            if let Some(speech) = speech {
                self.activity(&mut state, speech);
            }
            let Some(found) = found else { return };
            match wire::wake_word(&found.word, found.score) {
                Ok(message) => {
                    let backlog = state.ring.drain(..).collect();
                    self.trigger(&mut state, message, backlog)
                }
                Err(error) => {
                    warn!("{}", self.language.say("wake-word-refused", &[("error", error.to_string().into())]));
                    return;
                }
            }
        };
        self.settle(trigger);
    }

    /// Asleep, a trigger (W2): `message` told to the core, then `backlog` sent first.
    fn trigger(&self, state: &mut State, message: Value, backlog: Vec<Heard>) -> Trigger {
        if state.tap.is_some() {
            return Trigger::InCall;
        }
        if !state.open {
            return Trigger::Closed;
        }
        if state.readers == 0 || !self.outlet.offer(AUDIO_CAPTURE, message) {
            state.forget(); // heard once: the word starts over
            return Trigger::Unreachable;
        }
        state.set(Waking::Awake);
        state.pending.extend(backlog);
        Trigger::Woke(state.turns)
    }

    /// What a trigger leads to, once the state is let go.
    fn settle(&self, trigger: Trigger) -> bool {
        match trigger {
            Trigger::Woke(turn) => {
                self.changed(Waking::Awake, turn);
                return true;
            }
            Trigger::InCall => warn!("{}", self.language.say("wake-in-call", &[])),
            Trigger::Closed => {}
            Trigger::Unreachable => self.outlet.unreachable(),
        }
        false
    }

    /// W6: what the room does, said once it lasts.
    fn activity(&self, state: &mut State, speech: bool) {
        if speech == state.speaking {
            state.streak = 0;
            return;
        }
        state.streak += 1;
        if state.streak >= if speech { SPEECH_ON } else { SPEECH_OFF } {
            state.speaking = speech;
            state.streak = 0;
            self.outlet.offer(SPEECH_ACTIVITY, wire::speech_activity(speech));
        }
    }

    /// The microphone closed (`why`): asleep, nobody is heard speaking any more (W6), and a call's
    /// microphone ends.
    fn deafened(&self, why: AudioError) {
        let mut state = self.state();
        state.open = false;
        if let Some(tap) = &state.tap {
            tap.fail(why);
        }
        if std::mem::take(&mut state.speaking) {
            self.outlet.offer(SPEECH_ACTIVITY, wire::speech_activity(false));
        }
        state.streak = 0;
        self.turn(state, Waking::Asleep);
    }

    /// Asleep or awake as `waking`, then the state let go: whether it changed. A change is said once
    /// the state is let go (a read waiting for the microphone goes back to silence, the body shows
    /// it).
    fn turn(&self, mut state: MutexGuard<'_, State>, waking: Waking) -> bool {
        let turned = state.set(waking);
        let turn = state.turns;
        drop(state);
        if turned {
            self.changed(waking, turn);
        }
        turned
    }

    fn changed(&self, state: Waking, turn: u64) {
        self.arrived.notify_waiters();
        info!("{}", self.language.say("waking", &[("state", state.as_str().into())]));
        self.outlet.changed(state, turn);
    }
}

/// The detection thread: detection may take milliseconds a frame on a small board, never on the
/// runtime's workers. One frame at a time, in order; a microphone read too late keeps its freshest
/// frames by itself.
struct Listener {
    frames: std::sync::mpsc::Sender<(Vec<i16>, u32)>,
    heard: mpsc::UnboundedReceiver<()>,
}

impl Listener {
    /// The thread of `detectors`, which hears for `gate` until this is dropped.
    fn start(gate: Arc<Gate>, mut detectors: Detectors) -> std::result::Result<Self, AudioError> {
        let (frames, received) = std::sync::mpsc::channel::<(Vec<i16>, u32)>();
        let (done, heard) = mpsc::unbounded_channel();
        std::thread::Builder::new()
            .name("nestor-wake".into())
            .spawn(move || {
                for (pcm, rate) in received {
                    let heard = std::panic::catch_unwind(AssertUnwindSafe(|| gate.hear(pcm, rate, &mut detectors)));
                    if heard.is_err() {
                        // A detector of the driver's broke: the device goes on without it, woken by hand.
                        error!("{}", gate.language.say("wake-detection-failed", &[]));
                        detectors = Detectors { word: None, vad: None };
                    }
                    if done.send(()).is_err() {
                        return;
                    }
                }
            })
            .map_err(|error| AudioError(format!("cannot start the wake detection: {error}")))?;
        Ok(Self { frames, heard })
    }

    /// One frame heard, once it is.
    async fn hear(&mut self, pcm: Vec<i16>, rate: u32) -> std::result::Result<(), AudioError> {
        let stopped = || AudioError("the wake detection stopped".into());
        self.frames.send((pcm, rate)).map_err(|_| stopped())?;
        self.heard.recv().await.ok_or_else(stopped)
    }
}

/// The microphone as the voice's audio connection reads it: silence asleep, the microphone awake.
/// Dropped, the connection ended: asleep (W4).
pub(crate) struct Reader {
    gate: Arc<Gate>,
    rate: AtRate,
}

impl Drop for Reader {
    fn drop(&mut self) {
        let mut state = self.gate.state();
        state.readers -= 1;
        if state.readers == 0 {
            self.gate.turn(state, Waking::Asleep);
        }
    }
}

#[async_trait]
impl AudioSource for Reader {
    fn sample_rate(&self) -> u32 {
        self.rate.rate
    }

    async fn read(&mut self) -> Result<Vec<i16>, AudioError> {
        let gate = &self.gate;
        loop {
            let arrived = gate.arrived.notified();
            tokio::pin!(arrived);
            arrived.as_mut().enable();
            {
                let mut state = gate.state();
                if state.waking == Waking::Asleep {
                    return Ok(vec![0; frame_samples(self.rate.rate)]); // W1
                }
                // Behind real time: silence is skipped, down to what speech detection cannot tell yet (W3).
                while state.pending.len() > ONSET && state.pending.front().is_some_and(|f| f.speech == Some(false)) {
                    state.pending.pop_front();
                }
                if let Some(frame) = state.pending.pop_front() {
                    return Ok(self.rate.of(frame.pcm, frame.rate));
                }
            }
            arrived.await;
        }
    }
}

/// The microphone as a call hears it: every frame, while it lives.
pub(crate) struct Tap {
    gate: Arc<Gate>,
    frames: Arc<Frames>,
    rate: AtRate,
}

impl Drop for Tap {
    fn drop(&mut self) {
        let mut state = self.gate.state();
        state.tap = None;
        state.forget(); // nothing heard before the call carries over to the next wake
    }
}

#[async_trait]
impl AudioSource for Tap {
    fn sample_rate(&self) -> u32 {
        self.rate.rate
    }

    async fn read(&mut self) -> Result<Vec<i16>, AudioError> {
        let pcm = self.frames.next().await?;
        Ok(self.rate.of(pcm, self.gate.rate()))
    }
}

/// The rate a connection encodes at, whatever the microphone opens at later.
struct AtRate {
    rate: u32,
    resampler: Option<Resampler>,
}

impl AtRate {
    fn new(rate: u32) -> Self {
        Self { rate, resampler: None }
    }

    /// `pcm` heard at `from`, at this rate.
    fn of(&mut self, pcm: Vec<i16>, from: u32) -> Vec<i16> {
        if from == self.rate { pcm } else { Resampler::kept(&mut self.resampler, from, self.rate).pcm(&pcm) }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn a_word_goes_whole_for_as_long_as_its_longest_spelling_takes_a_slow_speaker_in_every_sdk() {
        let spec = |word: &str, variants: &[&str]| WakeWordSpec {
            word: word.into(),
            variants: variants.iter().map(|&v| v.into()).collect(),
            sensitivity: 0.5,
            model: None,
        };
        let spans: Vec<(u128, u128)> =
            [spec("Richie", &[]), spec("Hey Jarvis", &[]), spec("Richie", &["Ritchie", "Hey Richie"])]
                .iter()
                .map(|spec| (word_span(spec, KEYWORDS_DELAY).as_millis(), word_span(spec, TRAINED_DELAY).as_millis()))
                .collect();
        assert_eq!(spans, [(1280, 1130), (1670, 1520), (1670, 1520)]);
    }

    /// A link that keeps what the gate sent and showed; `linked` says whether it takes messages.
    #[derive(Default)]
    struct Link {
        linked: AtomicBool,
        sent: StdMutex<Vec<Value>>,
        shown: StdMutex<Vec<Waking>>,
        unreachable: AtomicUsize,
    }

    impl Link {
        fn sent(&self) -> Vec<Value> {
            self.sent.lock().unwrap().iter().map(|m| serde_json::json!([m["type"], m["payload"]])).collect()
        }
    }

    impl Outlet for Link {
        fn offer(&self, _capability: &'static str, message: Value) -> bool {
            let linked = self.linked.load(Ordering::SeqCst);
            if linked {
                self.sent.lock().unwrap().push(message);
            }
            linked
        }
        fn unreachable(&self) {
            self.unreachable.fetch_add(1, Ordering::SeqCst);
        }
        fn changed(&self, state: Waking, _turn: u64) {
            self.shown.lock().unwrap().push(state);
        }
    }

    /// A microphone that hears what the test says, one 20 ms frame of one value at a time, at the
    /// rate the device opens at (48 kHz unless told otherwise). Each read is told on `asked`: the
    /// gate reads again only once it heard the frame before.
    struct Room {
        heard: mpsc::UnboundedReceiver<i16>,
        asked: mpsc::UnboundedSender<()>,
        opens_at: u32,
        rate: u32,
    }

    #[async_trait]
    impl AudioSource for Room {
        fn sample_rate(&self) -> u32 {
            self.rate
        }

        async fn start(&mut self) -> Result<(), AudioError> {
            self.rate = self.opens_at;
            Ok(())
        }

        async fn read(&mut self) -> Result<Vec<i16>, AudioError> {
            let _ = self.asked.send(());
            let value = self.heard.recv().await.ok_or_else(|| AudioError("the room is gone".into()))?;
            Ok(vec![value; frame_samples(self.rate)])
        }
    }

    /// Hears its word in a frame of 99, which may have begun 80 ms (four frames) before.
    struct Word;

    impl WakeWord for Word {
        fn span(&self) -> Duration {
            Duration::from_millis(80)
        }
        fn hear(&mut self, pcm: &[i16], _sample_rate: u32) -> Option<Detection> {
            (pcm[0] == 99).then(|| Detection { word: "hey jarvis".into(), score: 0.8 })
        }
    }

    /// Speech is anything at 1,000 or louder.
    struct Loud;

    impl VoiceActivity for Loud {
        fn speech(&mut self, pcm: &[i16], _sample_rate: u32) -> bool {
            pcm[0].abs() >= 1_000
        }
    }

    struct Setup {
        gate: Arc<Gate>,
        link: Arc<Link>,
        room: mpsc::UnboundedSender<i16>,
        asked: mpsc::UnboundedReceiver<()>,
        /// Frames said, and reads asked: each frame was heard once there is one read more.
        said: usize,
        reads: usize,
    }

    impl Setup {
        /// Say `values`, one frame each, and wait until the gate heard them.
        async fn say(&mut self, values: &[i16]) {
            for &value in values {
                self.room.send(value).unwrap();
            }
            self.said += values.len();
            while self.reads <= self.said {
                self.asked.recv().await.unwrap();
                self.reads += 1;
            }
        }

        /// Wait until the microphone is open and read.
        async fn opened(&mut self) {
            self.say(&[]).await;
        }
    }

    fn setup(word: bool, vad: bool) -> Setup {
        setup_at(48_000, word, vad.then(|| Box::new(Loud) as Box<dyn VoiceActivity>))
    }

    fn setup_at(opens_at: u32, word: bool, vad: Option<Box<dyn VoiceActivity>>) -> Setup {
        let (room, heard) = mpsc::unbounded_channel();
        let (asking, asked) = mpsc::unbounded_channel();
        let hearing = Hearing { source: Box::new(Room { heard, asked: asking, opens_at, rate: 48_000 }), vad };
        let link = Arc::new(Link { linked: AtomicBool::new(true), ..Link::default() });
        let gate = Gate::new(&hearing, link.clone(), Language::En);
        if word {
            gate.listen_for(Some(Box::new(Word)));
        }
        let running = gate.clone();
        let backoff = Backoff::new(Duration::from_millis(10), Duration::from_millis(10));
        tokio::spawn(async move { running.run(hearing, backoff).await });
        Setup { gate, link, room, asked, said: 0, reads: 0 }
    }

    async fn read(source: &mut impl AudioSource, frames: usize) -> Vec<i16> {
        let mut read = Vec::new();
        for _ in 0..frames {
            let frame = tokio::time::timeout(Duration::from_secs(1), source.read()).await.unwrap().unwrap();
            read.push(frame[0]);
        }
        read
    }

    #[tokio::test]
    async fn asleep_only_silence_goes_out_and_the_word_goes_whole_first() {
        let mut setup = setup(true, false);
        let mut reader = setup.gate.reader();
        setup.say(&[5, 6, 7]).await;
        assert_eq!(read(&mut reader, 3).await, [0, 0, 0], "W1: the room is never sent asleep");
        setup.say(&[8, 99]).await;
        assert_eq!(
            setup.link.sent(),
            [serde_json::json!(["observation.wake", {"by": "word", "word": "hey jarvis", "score": 0.8}])]
        );
        setup.say(&[10, 11]).await;
        assert_eq!(read(&mut reader, 6).await, [6, 7, 8, 99, 10, 11], "W3: the word whole, at once");
        setup.say(&[99, 12]).await;
        assert_eq!(setup.link.sent().len(), 1, "W4: the word said again while awake changes nothing");
        setup.gate.handle(WakeIntent::Sleep);
        assert_eq!(read(&mut reader, 1).await, [0], "any intent.sleep puts it to sleep");
        assert_eq!(*setup.link.shown.lock().unwrap(), [Waking::Awake, Waking::Asleep]);
    }

    /// Hears "Richie" in a frame of 98, at once.
    struct Richie;

    impl WakeWord for Richie {
        fn hear(&mut self, pcm: &[i16], _sample_rate: u32) -> Option<Detection> {
            (pcm[0] == 98).then(|| Detection { word: "Richie".into(), score: 0.9 })
        }
    }

    #[tokio::test]
    async fn a_new_word_is_heard_from_the_next_frame_and_the_old_one_no_longer_wakes() {
        let mut setup = setup(true, false);
        let mut reader = setup.gate.reader();
        setup.opened().await;
        setup.gate.listen_for(Some(Box::new(Richie)));
        setup.say(&[99, 1]).await;
        assert!(setup.link.sent().is_empty(), "the old word no longer wakes it");
        setup.say(&[98]).await;
        assert_eq!(
            setup.link.sent(),
            [serde_json::json!(["observation.wake", {"by": "word", "word": "Richie", "score": 0.9}])]
        );
        setup.say(&[7]).await;
        assert_eq!(read(&mut reader, 1).await, [7], "awake, what follows the word goes out");
        setup.gate.sleep();
        setup.gate.listen_for(None);
        setup.say(&[98, 99]).await;
        assert_eq!(setup.link.sent().len(), 1, "no word any more: woken by hand only");
    }

    #[tokio::test]
    async fn awake_behind_real_time_the_silence_is_skipped_but_never_just_before_speech() {
        let mut setup = setup(false, true);
        let mut reader = setup.gate.reader();
        setup.say(&[1]).await;
        assert!(setup.gate.wake());
        setup.say(&[1, 2, 3, 4, 5, 6, 7, 8]).await;
        assert_eq!(read(&mut reader, 1).await, [4], "eight silent frames waited: the oldest go, five stay");
        setup.say(&[1_000, 9]).await;
        assert_eq!(read(&mut reader, 6).await, [5, 6, 7, 8, 1_000, 9], "the five before the speech: its onset");
    }

    #[tokio::test]
    async fn the_microphone_is_sent_at_the_rate_it_opened_at() {
        let mut setup = setup_at(16_000, false, None);
        setup.opened().await;
        let mut reader = setup.gate.reader();
        assert_eq!(reader.sample_rate(), 16_000);
        assert!(setup.gate.wake());
        setup.say(&[7]).await;
        assert_eq!(reader.read().await.unwrap(), vec![7; 320], "20 ms at 16 kHz");
    }

    #[tokio::test]
    async fn an_audio_connection_keeps_its_rate_when_the_microphone_opens_at_another() {
        let mut setup = setup_at(16_000, false, None);
        let mut reader = setup.gate.reader(); // before it opens: 48 kHz, as the source said
        setup.opened().await;
        assert_eq!(reader.sample_rate(), 48_000);
        assert!(setup.gate.wake());
        setup.say(&[7]).await;
        let frame = reader.read().await.unwrap();
        assert!(frame.len().abs_diff(960) <= 2 && frame.iter().all(|&sample| sample == 7), "20 ms at 48 kHz, still");
    }

    #[tokio::test]
    async fn a_call_s_microphone_ends_when_the_microphone_fails() {
        let mut setup = setup(false, false);
        setup.opened().await;
        let mut call = setup.gate.tap();
        setup.say(&[1]).await;
        drop(std::mem::replace(&mut setup.room, mpsc::unbounded_channel().0));
        assert_eq!(read(&mut call, 1).await, [1]);
        let ended = tokio::time::timeout(Duration::from_secs(1), call.read()).await.unwrap();
        assert_eq!(ended, Err(AudioError("the room is gone".into())));
    }

    /// Breaks on a frame of 13.
    struct Fragile;

    impl VoiceActivity for Fragile {
        fn speech(&mut self, pcm: &[i16], _sample_rate: u32) -> bool {
            assert_ne!(pcm[0], 13, "a frame this detector cannot take");
            false
        }
    }

    #[tokio::test]
    async fn a_detector_that_breaks_leaves_a_device_woken_by_hand() {
        let mut setup = setup_at(48_000, false, Some(Box::new(Fragile)));
        let mut reader = setup.gate.reader();
        tokio::time::timeout(Duration::from_secs(1), setup.say(&[13, 1])).await.unwrap();
        assert!(setup.gate.wake());
        setup.say(&[13]).await;
        assert_eq!(read(&mut reader, 1).await, [13], "heard without its detector");
    }

    #[tokio::test]
    async fn a_person_wakes_it_and_cuts_it_off_and_its_loss_of_audio_puts_it_to_sleep() {
        let mut setup = setup(false, false);
        setup.opened().await;
        let ended = setup.gate.reader();
        let reader = setup.gate.reader();
        drop(ended);
        assert!(setup.gate.wake(), "an audio connection that ended after the next began leaves it on");
        assert!(setup.gate.cancel());
        assert!(!setup.gate.cancel(), "already asleep");
        assert!(setup.gate.wake());
        drop(reader);
        assert_eq!(setup.gate.waking(), Waking::Asleep, "W4: the audio connection ended");
        assert_eq!(
            setup.link.sent(),
            [
                serde_json::json!(["observation.wake", {"by": "manual"}]),
                serde_json::json!(["observation.wake.cancelled", {}]),
                serde_json::json!(["observation.wake", {"by": "manual"}]),
            ]
        );
    }

    #[tokio::test]
    async fn woken_without_nestor_it_stays_asleep_and_the_link_says_so() {
        let mut setup = setup(false, false);
        setup.opened().await;
        assert!(!setup.gate.wake(), "no audio connection to send to");
        let _reader = setup.gate.reader();
        setup.link.linked.store(false, Ordering::SeqCst);
        assert!(!setup.gate.wake(), "no link to tell");
        assert_eq!(setup.gate.waking(), Waking::Asleep);
        assert!(setup.link.sent().is_empty());
        assert!(setup.link.shown.lock().unwrap().is_empty());
        assert_eq!(setup.link.unreachable.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn the_core_opens_the_microphone_only_right_after_its_voice_played() {
        let mut setup = setup(false, false);
        setup.opened().await;
        let mut reader = setup.gate.reader();
        setup.gate.handle(WakeIntent::Listen);
        setup.gate.played(&[0, 100, -200]);
        setup.gate.handle(WakeIntent::Listen);
        assert_eq!(setup.gate.waking(), Waking::Asleep, "W5: nothing played, or only silence");
        setup.gate.played(&[0, 4_000]);
        tokio::time::sleep(Duration::from_millis(3_100)).await;
        setup.gate.handle(WakeIntent::Listen);
        assert_eq!(setup.gate.waking(), Waking::Asleep, "W5: played more than 3 s ago");
        setup.gate.played(&[0, 4_000]);
        tokio::time::sleep(Duration::from_millis(2_900)).await;
        setup.gate.handle(WakeIntent::Listen);
        assert_eq!(setup.gate.waking(), Waking::Awake);
        setup.say(&[42]).await;
        assert_eq!(read(&mut reader, 1).await, [42]);
        assert!(setup.gate.cancel());
        setup.gate.handle(WakeIntent::Listen);
        assert_eq!(setup.gate.waking(), Waking::Asleep, "cut off, the core's last words no longer open it");
        assert_eq!(
            setup.link.sent(),
            [
                serde_json::json!(["observation.wake", {"by": "listen"}]),
                serde_json::json!(["observation.wake.cancelled", {}]),
            ]
        );
    }

    #[tokio::test]
    async fn a_call_has_the_whole_microphone_and_nothing_wakes_the_voice_meanwhile() {
        let mut setup = setup(true, false);
        let _reader = setup.gate.reader();
        setup.opened().await;
        assert!(setup.gate.wake());
        let mut call = setup.gate.tap();
        assert_eq!(setup.gate.waking(), Waking::Asleep, "the voice stepped aside");
        setup.say(&[1, 99, 2]).await;
        assert!(!setup.gate.wake());
        assert_eq!(read(&mut call, 3).await, [1, 99, 2]);
        assert_eq!(setup.link.sent().len(), 1, "only the wake before the call");
        drop(call);
        setup.say(&[3]).await;
        assert!(setup.gate.wake(), "the call over, a person wakes it again");
    }

    #[tokio::test]
    async fn asleep_it_says_when_people_speak_in_the_room_without_sending_them() {
        let mut setup = setup(false, true);
        let speech: Vec<i16> = vec![1_000; 10];
        setup.say(&speech[..9]).await;
        assert!(setup.link.sent().is_empty(), "not yet 0.2 s of speech");
        setup.say(&speech[9..]).await;
        setup.say(&[0; 49]).await;
        assert_eq!(setup.link.sent().len(), 1, "not yet 1 s of silence");
        setup.say(&[0]).await;
        assert_eq!(
            setup.link.sent(),
            [
                serde_json::json!(["observation.speech.activity", {"active": true}]),
                serde_json::json!(["observation.speech.activity", {"active": false}]),
            ]
        );
    }
}
