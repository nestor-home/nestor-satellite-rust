//! What occupies the device ([`Use`]): the voice awake, a call, a live view, a picture being taken,
//! a tool running. Each is held while it lasts; the body hears the whole set every time it changes
//! ([`Body::engaged`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::body::{Body, NoBody, Use};

/// The uses of the device, counted (two pictures, three tools at once).
pub(crate) struct Engagement {
    body: Arc<dyn Body>,
    held: Mutex<BTreeMap<Use, usize>>,
}

impl Default for Engagement {
    fn default() -> Self {
        Self::new(Arc::new(NoBody))
    }
}

impl Engagement {
    pub(crate) fn new(body: Arc<dyn Body>) -> Self {
        Self { body, held: Mutex::new(BTreeMap::new()) }
    }

    /// The uses now.
    pub(crate) fn uses(&self) -> BTreeSet<Use> {
        self.held().keys().copied().collect()
    }

    /// `of` until the returned guard is dropped.
    pub(crate) fn hold(self: &Arc<Self>, of: Use) -> Engaged {
        self.change(of, |count| *count += 1);
        Engaged { engagement: self.clone(), of }
    }

    /// `of` on or off, not counted (the voice is awake or not).
    pub(crate) fn set(&self, of: Use, on: bool) {
        self.change(of, |count| *count = usize::from(on));
    }

    /// The body is told under the lock, so it hears the changes in order (it returns at once).
    fn change(&self, of: Use, how: impl FnOnce(&mut usize)) {
        let mut held = self.held();
        let before = held.contains_key(&of);
        let count = held.entry(of).or_default();
        how(count);
        if *count == 0 {
            held.remove(&of);
        }
        if held.contains_key(&of) != before {
            self.body.engaged(&held.keys().copied().collect());
        }
    }

    fn held(&self) -> MutexGuard<'_, BTreeMap<Use, usize>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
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
mod tests {
    use super::*;

    #[derive(Default)]
    struct Noted(Mutex<Vec<Vec<Use>>>);

    impl Body for Noted {
        fn engaged(&self, uses: &BTreeSet<Use>) {
            self.0.lock().unwrap().push(uses.iter().copied().collect());
        }
    }

    #[test]
    fn the_body_hears_the_whole_set_only_when_it_changes() {
        let body = Arc::new(Noted::default());
        let engagement = Arc::new(Engagement::new(body.clone()));
        engagement.set(Use::Voice, true);
        engagement.set(Use::Voice, true);
        let first = engagement.hold(Use::Tool);
        let second = engagement.hold(Use::Tool);
        drop(first);
        assert_eq!(engagement.uses(), BTreeSet::from([Use::Voice, Use::Tool]), "one tool still runs");
        engagement.set(Use::Voice, false);
        drop(second);
        assert_eq!(*body.0.lock().unwrap(), [vec![Use::Voice], vec![Use::Voice, Use::Tool], vec![Use::Tool], vec![]]);
    }
}
