use crate::{Callback, ChangeToken, Registration, State};
use std::sync::{
    Arc, RwLock, Weak,
    atomic::{
        AtomicBool,
        Ordering::{AcqRel, Acquire},
    },
};

type CallbackRef = dyn Fn(State) + Send + Sync;

struct Ready {
    fired: bool,
    callbacks: Vec<Arc<CallbackRef>>,
}

#[derive(Default)]
struct Notification {
    fired: AtomicBool,
    callbacks: Vec<Weak<CallbackRef>>,
}

impl Notification {
    fn fire(&self, once: bool) -> Ready {
        // collect the callbacks before reporting the change. a consumer that observes the change is allowed to drop its
        // registration, which must not prevent the callback from being invoked
        let callbacks = self.callbacks.iter().filter_map(Weak::upgrade).collect();
        let fired = match self.fired.compare_exchange(false, once, AcqRel, Acquire) {
            Ok(value) => value,
            Err(value) => value,
        };

        Ready { fired, callbacks }
    }

    fn register(&mut self, callback: Callback, state: State) -> Arc<CallbackRef> {
        // the state is owned by the callback so that both are released when the registration is dropped
        let source: Arc<CallbackRef> = Arc::new(move |_| callback(state.clone()));

        self.callbacks.retain(|callback| callback.strong_count() > 0);
        self.callbacks.push(Arc::downgrade(&source));
        source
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

        if !notification.fired {
            for callback in notification.callbacks {
                if !condition() {
                    break;
                }

                callback(None);
            }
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
        Registration::new(self.notification.write().unwrap().register(callback, state))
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
}
