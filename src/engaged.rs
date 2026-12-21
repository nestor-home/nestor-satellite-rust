//! What occupies the device ([`Use`]): the voice awake, a call, a live view, a picture being taken,
//! a tool running. Each is held while it lasts; the body hears the whole set every time it changes
//! ([`Body::engaged`]), and, while the voice is awake, how far to turn to the person
//! ([`Body::attention`]).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::watch;

use crate::body::{Body, NoBody, Use};
use crate::protocol::Attention;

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
    /// Awake, how far the device turns to the person; `None` asleep.
    attention: Option<Attention>,
    /// What the body has yet to hear, in order.
    untold: VecDeque<Told>,
    /// A caller is telling the body: it tells what others add too.
    telling: bool,
}

/// What the body hears.
enum Told {
    Uses(BTreeSet<Use>),
    Attention(Attention),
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
        self.change(of, |count| *count += 1);
        Engaged { engagement: self.clone(), of }
    }

    /// The voice awake or asleep, as the microphone's `turn` (counted by the gate, each change one
    /// more) left it: a turn older than one applied already is dropped, so the set follows the
    /// microphone whatever order two threads tell it in. Every wake starts at a glance, told to the
    /// body before the voice engages it, even when the sleep before it was dropped as late.
    pub(crate) fn voice(&self, awake: bool, turn: u64) {
        let mut state = self.state();
        if turn <= state.voice_turn {
            return;
        }
        let woke = awake && (state.attention.is_none() || turn > state.voice_turn + 1);
        state.voice_turn = turn;
        if !awake {
            state.attention = None;
        } else if woke {
            state.attention = Some(Attention::Glance);
            state.untold.push_back(Told::Attention(Attention::Glance));
        }
        self.apply(state, Use::Voice, |count| *count = usize::from(awake));
    }

    /// `intent.attention`: told to the body when it changes while awake; asleep, it no longer applies.
    pub(crate) fn attend(&self, attention: Attention) {
        let mut state = self.state();
        if state.attention.is_none_or(|now| now == attention) {
            return;
        }
        state.attention = Some(attention);
        state.untold.push_back(Told::Attention(attention));
        self.tell(state);
    }

    fn change(&self, of: Use, how: impl FnOnce(&mut usize)) {
        self.apply(self.state(), of, how);
    }

    /// Change `of`, then tell the body the new set.
    fn apply<'a>(&'a self, mut state: MutexGuard<'a, State>, of: Use, how: impl FnOnce(&mut usize)) {
        let before = state.held.contains_key(&of);
        let count = state.held.entry(of).or_default();
        how(count);
        if *count == 0 {
            state.held.remove(&of);
        }
        if state.held.contains_key(&of) != before {
            self.rest.send_replace(state.held.is_empty());
            let set = state.held.keys().copied().collect();
            state.untold.push_back(Told::Uses(set));
        }
        self.tell(state); // a glance may wait without a new set: a wake whose sleep came late
    }

    /// Tell the body what it has yet to hear, in order, with no lock held: the body may ask what
    /// occupies the device, or occupy it, from [`Body::engaged`] or [`Body::attention`].
    fn tell<'a>(&'a self, mut state: MutexGuard<'a, State>) {
        if std::mem::replace(&mut state.telling, true) {
            return;
        }
        loop {
            let Some(told) = state.untold.pop_front() else {
                state.telling = false;
                return;
            };
            drop(state);
            match told {
                Told::Uses(set) => self.body.engaged(&set),
                Told::Attention(attention) => self.body.attention(attention),
            }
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
        self.engagement.change(self.of, |count| *count = count.saturating_sub(1));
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

    /// Every set and attention the body heard, in order.
    #[derive(Default)]
    struct Attentive(Mutex<Vec<String>>);

    impl Body for Attentive {
        fn engaged(&self, uses: &BTreeSet<Use>) {
            let uses: Vec<&str> = uses.iter().map(|u| u.as_str()).collect();
            self.0.lock().unwrap().push(format!("[{}]", uses.join(" ")));
        }

        fn attention(&self, attention: Attention) {
            self.0.lock().unwrap().push(attention.to_string());
        }
    }

    #[test]
    fn each_wake_starts_at_a_glance_and_the_conversation_asked_for_lasts_until_sleep() {
        let body = Arc::new(Attentive::default());
        let engagement = Engagement::new(body.clone());
        engagement.attend(Attention::Conversation); // asleep: it no longer applies
        engagement.voice(true, 1);
        engagement.attend(Attention::Conversation);
        engagement.attend(Attention::Conversation); // already: nothing more
        engagement.voice(false, 2);
        engagement.attend(Attention::Conversation);
        engagement.voice(true, 3);
        engagement.attend(Attention::Conversation);
        engagement.voice(true, 5); // woke again before the sleep of turn 4 was told
        engagement.voice(false, 4); // late: dropped
        let heard = body.0.lock().unwrap().clone();
        assert_eq!(heard, ["glance", "[voice]", "conversation", "[]", "glance", "[voice]", "conversation", "glance"]);
    }

    #[test]
    fn the_voice_follows_the_microphone_s_last_turn_whatever_order_it_is_told_in() {
        let engagement = Engagement::default();
        engagement.voice(false, 2); // fell asleep, told first
        engagement.voice(true, 1); // woke before, told late
        assert!(engagement.uses().is_empty());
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
