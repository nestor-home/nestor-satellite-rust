//! What occupies the device ([`Use`]): the voice awake, the conversation, a call, a live view, a
//! picture being taken, a tool running. Each is held while it lasts; the body hears the whole set every time it changes
//! ([`Body::engaged`]).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::watch;

use crate::body::{Body, NoBody, Use};

/// The uses of the device, counted (two pictures, three tools at once).
pub(crate) struct Engagement {
    body: Arc<dyn Body>,
    state: Mutex<State>,
    /// Nothing occupies the device.
    rest: watch::Sender<bool>,
}

#[derive(Default)]
struct State {
    held: BTreeMap<Use, usize>,
    /// The turn of the voice last applied: an older one arrives late and is dropped.
    voice_turn: u64,
    /// The sets the body has yet to hear, in order.
    untold: VecDeque<BTreeSet<Use>>,
    /// A caller is telling the body: it tells what others add too.
    telling: bool,
}

impl Default for Engagement {
    fn default() -> Self {
        Self::new(Arc::new(NoBody))
    }
}

impl Engagement {
    pub(crate) fn new(body: Arc<dyn Body>) -> Self {
        Self { body, state: Mutex::new(State::default()), rest: watch::Sender::new(true) }
    }

    /// Until nothing occupies the device: at once when nothing does.
    #[cfg_attr(not(feature = "voice"), allow(dead_code))] // only the voice waits for it
    pub(crate) async fn at_rest(&self) {
        let _ = self.rest.subscribe().wait_for(|rest| *rest).await;
    }

    /// The uses now.
    pub(crate) fn uses(&self) -> BTreeSet<Use> {
        self.state().held.keys().copied().collect()
    }

    /// `of` until the returned guard is dropped.
    pub(crate) fn hold(self: &Arc<Self>, of: Use) -> Engaged {
        self.apply(self.state(), |held| *held.entry(of).or_default() += 1);
        Engaged { engagement: self.clone(), of }
    }

    /// The voice awake or asleep, as the microphone's `turn` (counted by the gate, each change one
    /// more) left it: a turn older than one applied already is dropped, so the set follows the
    /// microphone whatever order two threads tell it in. The conversation ends with the voice, and
    /// with a sleep skipped that way.
    pub(crate) fn voice(&self, awake: bool, turn: u64) {
        let mut state = self.state();
        if turn <= state.voice_turn {
            return;
        }
        let slept = !awake || turn > state.voice_turn + 1;
        state.voice_turn = turn;
        self.apply(state, |held| {
            if slept {
                held.remove(&Use::Conversation);
            }
            if awake {
                held.insert(Use::Voice, 1);
            } else {
                held.remove(&Use::Voice);
            }
        });
    }

    /// `intent.attention`: the conversation, held once while the voice is; asleep, nothing changes.
    pub(crate) fn converse(&self) {
        self.apply(self.state(), |held| {
            if held.contains_key(&Use::Voice) {
                held.insert(Use::Conversation, 1);
            }
        });
    }

    /// Change what is held, then tell the body each new set in order, with no lock held: the body
    /// may ask what occupies the device, or occupy it, from [`Body::engaged`].
    fn apply<'a>(&'a self, mut state: MutexGuard<'a, State>, how: impl FnOnce(&mut BTreeMap<Use, usize>)) {
        let before: BTreeSet<Use> = state.held.keys().copied().collect();
        how(&mut state.held);
        state.held.retain(|_, count| *count > 0);
        if state.held.keys().eq(before.iter()) {
            return;
        }
        self.rest.send_replace(state.held.is_empty());
        let set = state.held.keys().copied().collect();
        state.untold.push_back(set);
        if std::mem::replace(&mut state.telling, true) {
            return;
        }
        loop {
            let Some(set) = state.untold.pop_front() else {
                state.telling = false;
                return;
            };
            drop(state);
            self.body.engaged(&set);
            state = self.state();
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A use of the device, released when dropped (a task that ends or is aborted).
pub(crate) struct Engaged {
    engagement: Arc<Engagement>,
    of: Use,
}

impl Drop for Engaged {
    fn drop(&mut self) {
        let of = self.of;
        self.engagement.apply(self.engagement.state(), |held| {
            if let Some(count) = held.get_mut(&of) {
                *count -= 1;
            }
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Every set the body heard, in order.
    #[derive(Default)]
    pub(crate) struct Noted(Mutex<Vec<Vec<Use>>>);

    impl Noted {
        pub(crate) fn sets(&self) -> Vec<Vec<Use>> {
            self.0.lock().unwrap().clone()
        }
    }

    impl Body for Noted {
        fn engaged(&self, uses: &BTreeSet<Use>) {
            self.0.lock().unwrap().push(uses.iter().copied().collect());
        }
    }

    #[test]
    fn the_body_hears_the_whole_set_only_when_it_changes() {
        let body = Arc::new(Noted::default());
        let engagement = Arc::new(Engagement::new(body.clone()));
        engagement.voice(true, 1);
        engagement.voice(true, 2);
        let first = engagement.hold(Use::Tool);
        let second = engagement.hold(Use::Tool);
        drop(first);
        assert_eq!(engagement.uses(), BTreeSet::from([Use::Voice, Use::Tool]), "one tool still runs");
        engagement.voice(false, 3);
        drop(second);
        assert_eq!(body.sets(), [vec![Use::Voice], vec![Use::Voice, Use::Tool], vec![Use::Tool], vec![]]);
    }

    #[test]
    fn the_voice_follows_the_microphone_s_last_turn_whatever_order_it_is_told_in() {
        let engagement = Engagement::default();
        engagement.voice(false, 2); // fell asleep, told first
        engagement.voice(true, 1); // woke before, told late
        assert!(engagement.uses().is_empty());
        engagement.voice(true, 3);
        engagement.converse();
        engagement.voice(true, 5); // woke again before the sleep of turn 4 was told
        assert_eq!(engagement.uses(), BTreeSet::from([Use::Voice]), "a new wake, without the conversation");
    }

    /// Asks what occupies the device, and occupies it, while it is told.
    struct Curious {
        engagement: std::sync::OnceLock<std::sync::Weak<Engagement>>,
        heard: Mutex<Vec<(Vec<Use>, Vec<Use>)>>,
        picture: Mutex<Option<Engaged>>,
    }

    impl Body for Curious {
        fn engaged(&self, uses: &BTreeSet<Use>) {
            let engagement = self.engagement.get().and_then(std::sync::Weak::upgrade).unwrap();
            let now = engagement.uses();
            self.heard.lock().unwrap().push((uses.iter().copied().collect(), now.into_iter().collect()));
            if uses.contains(&Use::Tool) && !uses.contains(&Use::Snapshot) {
                let picture = engagement.hold(Use::Snapshot);
                *self.picture.lock().unwrap() = Some(picture);
            }
        }
    }

    #[test]
    fn the_body_may_ask_and_change_what_occupies_the_device_while_it_is_told_in_order() {
        let body = Arc::new(Curious {
            engagement: std::sync::OnceLock::new(),
            heard: Mutex::default(),
            picture: Mutex::default(),
        });
        let engagement = Arc::new(Engagement::new(body.clone()));
        body.engagement.set(Arc::downgrade(&engagement)).ok();
        let tool = engagement.hold(Use::Tool);
        drop(tool);
        let heard = body.heard.lock().unwrap().clone();
        let sets: Vec<Vec<Use>> = heard.into_iter().map(|(set, _)| set).collect();
        assert_eq!(sets, [vec![Use::Tool], vec![Use::Snapshot, Use::Tool], vec![Use::Snapshot]]);
    }
}
