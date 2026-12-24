use crate::{Callback, ChangeToken, Registration, State};
use std::{
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{
        Arc, Mutex, PoisonError, RwLock, Weak,
        atomic::{
            AtomicBool,
            Ordering::{AcqRel, Acquire},
        },
    },
};

type CallbackRef = dyn Fn(State) + Send + Sync;

type StateSlot = Mutex<State>;

// clears the state when the callback, and therefore its registration, is dropped
struct StateGuard(Weak<StateSlot>);

impl Drop for StateGuard {
    fn drop(&mut self) {
        if let Some(slot) = self.0.upgrade() {
            // the state must be dropped after the lock is released because it can run arbitrary code
            let state = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
            drop(state);
        }
    }
}

// the state is owned by the token rather than the callback. if the callback owned the state, then state which holds its
// own registration would never be released
struct Entry {
    callback: Weak<CallbackRef>,
    state: Arc<StateSlot>,
}

impl Entry {
    fn upgrade(&self) -> Option<(Arc<CallbackRef>, State)> {
        let callback = self.callback.upgrade()?;
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner).clone();

        Some((callback, state))
    }
}

struct Ready {
    fired: bool,
    callbacks: Vec<(Arc<CallbackRef>, State)>,
}

#[derive(Default)]
struct Notification {
    fired: AtomicBool,
    callbacks: Vec<Entry>,
}

impl Notification {
    fn fire(&self, once: bool) -> Ready {
        // collect the callbacks before reporting the change. a consumer that observes the change is allowed to drop its
        // registration, which must not prevent the callback from being invoked
        let callbacks = self.callbacks.iter().filter_map(Entry::upgrade).collect();
        let fired = match self.fired.compare_exchange(false, once, AcqRel, Acquire) {
            Ok(value) => value,
            Err(value) => value,
        };

        Ready { fired, callbacks }
    }

    // returns the entries that are no longer registered, which must be dropped after the lock is released
    fn register(&mut self, callback: Callback, state: State) -> (Arc<CallbackRef>, Vec<Entry>) {
        let state = Arc::new(Mutex::new(state));
        let guard = StateGuard(Arc::downgrade(&state));
        let source: Arc<CallbackRef> = Arc::new(move |state| {
            let _ = &guard;
            callback(state)
        });
        let stale = self
            .callbacks
            .extract_if(.., |entry| entry.callback.strong_count() == 0)
            .collect();

        self.callbacks.push(Entry {
            callback: Arc::downgrade(&source),
            state,
        });

        (source, stale)
    }
}

/// Represents a default [`ChangeToken`](ChangeToken) that may change zero or more times.
#[derive(Default)]
pub struct DefaultChangeToken {
    once: bool,
    notification: RwLock<Notification>,
}

impl DefaultChangeToken {
    pub(crate) fn once() -> Self {
        Self {
            once: true,
            ..Default::default()
        }
    }

    /// Initializes a new default change token.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Notifies any registered callbacks of a change.
    #[inline]
    pub fn notify(&self) {
        self.notify_while(|| true)
    }

    // the condition is evaluated before each callback
    pub(crate) fn notify_while(&self, condition: impl Fn() -> bool) {
        let notification = self.notification.read().unwrap().fire(self.once);

        if notification.fired {
            return;
        }

        let mut panic = None;

        for (callback, state) in notification.callbacks {
            if !condition() {
                break;
            }

            // a panic must not prevent the remaining callbacks from being invoked
            if let Err(error) = catch_unwind(AssertUnwindSafe(|| callback(state))) {
                panic.get_or_insert(error);
            }
        }

        if let Some(panic) = panic {
            resume_unwind(panic);
        }
    }
}

impl ChangeToken for DefaultChangeToken {
    #[inline]
    fn changed(&self) -> bool {
        // always false unless self.once = true, which is used by SingleChangeToken
        self.notification.read().unwrap().fired.load(Acquire)
    }

    fn register(&self, callback: Callback, state: State) -> Registration {
        let (callback, stale) = self.notification.write().unwrap().register(callback, state);

        drop(stale);
        Registration::new(callback)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assert_send_and_sync;
    use std::sync::{
        Arc,
        atomic::{AtomicU8, Ordering::Relaxed},
    };

    #[test]
    fn default_change_token_should_send_and_sync() {
        // arrange
        let token = DefaultChangeToken::default();

        // act

        // assert
        assert_send_and_sync(token);
    }

    #[test]
    fn default_change_token_should_be_unchanged() {
        // arrange
        let token = DefaultChangeToken::default();

        // act
        let changed = token.changed();

        // assert
        assert!(!changed);
    }

    #[test]
    fn default_change_token_should_invoke_callback() {
        // arrange
        let counter = Arc::new(AtomicU8::default());
        let token = DefaultChangeToken::default();
        let _registration = token.register(
            Box::new(|state| {
                state.unwrap().downcast_ref::<AtomicU8>().unwrap().fetch_add(1, Relaxed);
            }),
            Some(counter.clone()),
        );

        // act
        token.notify();

        // assert
        assert_eq!(counter.load(Relaxed), 1);
    }

    #[test]
    fn default_change_token_should_invoke_callback_multiple_times() {
        // arrange
        let counter = Arc::new(AtomicU8::default());
        let token = DefaultChangeToken::default();
        let _registration = token.register(
            Box::new(|state| {
                state.unwrap().downcast_ref::<AtomicU8>().unwrap().fetch_add(1, Relaxed);
            }),
            Some(counter.clone()),
        );
        token.notify();

        // act
        token.notify();

        // assert
        assert_eq!(counter.load(Relaxed), 2);
    }

    #[test]
    fn default_change_token_should_release_state_when_registration_is_dropped() {
        // arrange
        let state = Arc::new(AtomicU8::default());
        let token = DefaultChangeToken::default();
        let registration = token.register(Box::new(|_| {}), Some(state.clone()));

        // act
        drop(registration);

        // assert
        assert_eq!(Arc::strong_count(&state), 1);
    }

    #[test]
    fn default_change_token_should_release_state_that_owns_its_registration() {
        // arrange
        let state = Arc::new(Mutex::new(Registration::none()));
        let released = Arc::downgrade(&state);
        let token = DefaultChangeToken::default();
        let registration = token.register(Box::new(|_| {}), Some(state.clone()));

        *state.lock().unwrap() = registration;

        // act
        drop(state);
        drop(token);

        // assert
        assert!(released.upgrade().is_none());
    }

    #[test]
    fn default_change_token_should_invoke_remaining_callbacks_when_callback_panics() {
        // arrange
        let counter = Arc::new(AtomicU8::default());
        let token = DefaultChangeToken::default();
        let _first = token.register(Box::new(|_| panic!("expected by test")), None);
        let _second = token.register(
            Box::new(|state| {
                state.unwrap().downcast_ref::<AtomicU8>().unwrap().fetch_add(1, Relaxed);
            }),
            Some(counter.clone()),
        );

        // act
        let result = catch_unwind(AssertUnwindSafe(|| token.notify()));

        // assert
        assert!(result.is_err());
        assert_eq!(counter.load(Relaxed), 1);
    }
}
