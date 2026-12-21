//! What a driver implements to carry out the core's intents. Every method has a no-op default:
//! override what the device can do.
//!
//! Calls come from the network task and must return at once: keep the state, animate elsewhere
//! (a task or thread of the driver's own). Physical safety (limits, watchdogs) lives in the
//! driver and never depends on the link being up.

use std::collections::BTreeSet;
use std::fmt;

use crate::protocol::{Attention, Behavior, Expression, Meaning};

/// What occupies the device now ([`Body::engaged`]): the SDK keeps track of each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Use {
    /// Awake: its microphone goes to the core.
    Voice,
    /// A call a person opened through it.
    Call,
    /// A person watches through its camera (a video call is both a call and live).
    Live,
    /// A still picture is being taken.
    Snapshot,
    /// A tool of the device is running.
    Tool,
}

impl Use {
    /// Every use.
    pub const ALL: [Self; 5] = [Self::Voice, Self::Call, Self::Live, Self::Snapshot, Self::Tool];

    /// Its name (`"voice"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Voice => "voice",
            Self::Call => "call",
            Self::Live => "live",
            Self::Snapshot => "snapshot",
            Self::Tool => "tool",
        }
    }
}

impl fmt::Display for Use {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The device's body, as the core drives it.
pub trait Body: Send + Sync + 'static {
    /// The assistant's attitude changed (idle, listening, thinking, speaking): show it until the next.
    fn behavior(&self, _behavior: Behavior) {}

    /// Perform an expression now (`intensity` between 0 and 1): it arrives as the matching audio
    /// is played.
    fn expression(&self, _expression: Expression, _intensity: f64) {}

    /// A word is being played: a light speech accent.
    fn beat(&self) {}

    /// The core was just heard from (a message or audio). A watchdog can rest the device when
    /// heartbeats stop.
    fn heartbeat(&self) {}

    /// A person asks which device this is: make it noticed for a few seconds with the outputs it
    /// has (blink, wiggle, chime, flash the screen). Called while it waits to be paired, and once
    /// paired on `intent.identify`; declare `device.identify` ([`IDENTIFY`](crate::IDENTIFY)) to
    /// receive it. By default nothing.
    fn identify(&self) {}

    /// The link to the core came up (welcomed) or went down.
    fn connected(&self, _up: bool) {}

    /// What occupies the device changed: `uses` is the whole set now (awake, in a call, watched, a
    /// picture taken, a tool running). Called only when it changes. A robot raises its head while it
    /// is not empty and lowers it once it is. Called with no lock held: it may read
    /// [`Observer::engaged`](crate::Observer::engaged).
    fn engaged(&self, _uses: &BTreeSet<Use>) {}

    /// What the core says of a turn (`intent.acknowledge`), to show briefly and say nothing of:
    /// [`Meaning::Heard`] it is at work on it (a tilt of the head, a light that breathes; again while
    /// the answer is slow), [`Meaning::Done`] a quick action was done (a nod, a blink),
    /// [`Meaning::Failed`] it could not answer (a shake of the head). With a speaker, the SDK also
    /// plays the meaning's short cue. By default nothing.
    fn acknowledge(&self, _meaning: Meaning) {}

    /// How far to turn to the person while awake: [`Attention::Glance`] as it wakes, just before
    /// [`Body::engaged`] holds [`Use::Voice`] (a light, quick sign: it woke for one request and may
    /// sleep again at once), then [`Attention::Conversation`] when the exchange goes on (full
    /// attention: head up, following the person). Sleep ends it, through [`Body::engaged`]; the next
    /// wake starts at a glance again. By default nothing: the body shows [`Use::Voice`] alone.
    fn attention(&self, _attention: Attention) {}
}

/// A body that does nothing: a speaker without lights or motors.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoBody;

impl Body for NoBody {}
