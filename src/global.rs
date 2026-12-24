use crate::{ChangeToken, Registration, State, Subscription};
use std::{
    mem::replace,
    sync::{Arc, Mutex, OnceLock, Weak},
};

/// Registers a consumer action to be invoked whenever the [token](ChangeToken) produced changes.
///
/// # Arguments
///
/// * `producer` - The function that produces the [change token](ChangeToken)
/// * `consumer` - The function that is called when the change token changes
/// * `state` - The optional state supplied to the consumer
///
/// # Returns
///
/// An opaque [subscription](Subscription). When it is dropped, the producer will no longer be polled and the consumer
/// will no longer be notified.
///
/// # Remarks
///
/// If the token changes while the subscription is being set up, the consumer can be invoked on the calling thread before
/// this function returns. Avoid holding a lock that is also required by the consumer when calling this function.
#[must_use]
pub fn on_change<TToken, TProducer, TConsumer, TState>(
    producer: TProducer,
    consumer: TConsumer,
    state: Option<Arc<TState>>,
) -> impl Subscription
where
    TState: Send + Sync + 'static,
    TToken: ChangeToken + 'static,
    TProducer: Fn() -> TToken + Send + Sync + 'static,
    TConsumer: Fn(Option<Arc<TState>>) + Send + Sync + 'static,
{
    ChangeTokenRegistration::new(producer, consumer, state)
}

#[derive(PartialEq)]
enum Handler {
    Callback,
    Subscriber,
}

// links a callback to its subscription and tracks which side handles a change that occurs during registration
struct Link<T> {
    owner: Weak<T>,
    handler: OnceLock<Handler>,
}

impl<T> Link<T> {
    // a token can change more than once so a callback is only ignored if the subscriber handled the change instead
    fn handled_by_callback(&self) -> bool {
        *self.handler.get_or_init(|| Handler::Callback) == Handler::Callback
    }

    fn handled_by_subscriber(&self) -> bool {
        self.handler.set(Handler::Subscriber).is_ok()
    }
}

struct ChangeTokenRegistration<TToken, TProducer, TConsumer, TState> {
    me: Weak<Self>,
    producer: TProducer,
    consumer: TConsumer,
    state: Option<Arc<TState>>,

    // we are mediating between the producer and consumer so we need to hold onto the current ChangeToken and
    // Registration for the callback function. these are both dropped when this mediated registration is itself dropped.
    registration: Mutex<(Option<TToken>, Registration)>,
}

impl<TToken, TProducer, TConsumer, TState> ChangeTokenRegistration<TToken, TProducer, TConsumer, TState>
where
    TState: Send + Sync + 'static,
    TToken: ChangeToken + 'static,
    TProducer: Fn() -> TToken + Send + Sync + 'static,
    TConsumer: Fn(Option<Arc<TState>>) + Send + Sync + 'static,
{
    fn new(producer: TProducer, consumer: TConsumer, state: Option<Arc<TState>>) -> Arc<Self> {
        let token = (producer)();
        let instance = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            producer,
            consumer,
            state,
            registration: Default::default(),
        });

        instance.subscribe(token);
        instance
    }

    fn subscribe(&self, mut token: TToken) {
        while self.register(token) {
            token = (self.producer)();

            // the producer only provides tokens that have already changed so there is nothing left to wait for
            if token.changed() {
                break;
            }

            (self.consumer)(self.state.clone());
        }
    }

    // returns true if the token changed and the caller is responsible for handling it
    fn register(&self, token: TToken) -> bool {
        let link = Arc::new(Link {
            owner: self.me.clone(),
            handler: OnceLock::new(),
        });
        let registration = token.register(Box::new(Self::on_changed), Some(link.clone()));
        let mut current = self.registration.lock().unwrap();

        // this must be evaluated while locked. if the token changes on another thread, then the callback either replaces
        // this registration afterward or it already stored a newer one, which must not be overwritten
        if !token.changed() || token.must_poll() {
            let previous = replace(&mut *current, (Some(token), registration));

            drop(current);
            drop(previous);
            return false;
        }

        drop(current);

        // the token might have changed before the callback was registered, in which case it will never be invoked.
        // whichever side gets here first handles the change so that it is neither lost nor handled by both
        link.handled_by_subscriber()
    }

    fn on_changed(state: State) {
        let state = state.unwrap();
        let link = state.downcast_ref::<Link<Self>>().unwrap();

        // the subscription can be dropped while a notification from another thread is in flight
        if let Some(this) = link.owner.upgrade()
            && link.handled_by_callback()
        {
            this.on_notified()
        }
    }

    fn on_notified(&self) {
        let token = (self.producer)();
        (self.consumer)(self.state.clone());
        self.subscribe(token);
    }
}

impl<TToken, TProducer, TConsumer, TState> Subscription
    for Arc<ChangeTokenRegistration<TToken, TProducer, TConsumer, TState>>
where
    TState: Send + Sync + 'static,
    TToken: ChangeToken + 'static,
    TProducer: Fn() -> TToken + Send + Sync + 'static,
    TConsumer: Fn(Option<Arc<TState>>) + Send + Sync + 'static,
{
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Callback, DefaultChangeToken, SharedChangeToken, SingleChangeToken};
    use std::{
        mem::ManuallyDrop,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
        },
        thread::{sleep, spawn},
        time::Duration,
    };

    #[test]
    fn changed_should_signal_consumer() {
        // arrange
        let token = SharedChangeToken::<DefaultChangeToken>::default();
        let fired = Arc::new(AtomicBool::default());
        let producer = token.clone();
        let _unused = on_change(
            move || producer.clone(),
            |state| state.unwrap().store(true, Relaxed),
            Some(fired.clone()),
        );

        // act
        token.notify();

        // assert
        assert!(fired.load(Relaxed));
    }

    #[test]
    fn changed_should_not_signal_consumer_after_registration_is_dropped() {
        // arrange
        let token = SharedChangeToken::<SingleChangeToken>::default();
        let fired = Arc::new(AtomicBool::default());
        let producer = token.clone();
        let subscription = ManuallyDrop::new(on_change(
            move || producer.clone(),
            |state| state.unwrap().store(true, Relaxed),
            Some(fired.clone()),
        ));

        // act
        let _ = ManuallyDrop::into_inner(subscription);
        token.notify();

        // assert
        assert!(!fired.load(Relaxed));
    }

    #[derive(Clone, Copy, PartialEq)]
    enum ChangeWhen {
        Never,
        BeforeRegister,
        AfterRegister,
        BeforeStored,
    }

    // changes at a specific point while on_change is registering its callback
    struct RacingChangeToken {
        inner: SharedChangeToken<SingleChangeToken>,
        when: ChangeWhen,
        raced: AtomicBool,
    }

    impl ChangeToken for RacingChangeToken {
        fn changed(&self) -> bool {
            let changed = self.inner.changed();

            if self.when == ChangeWhen::BeforeStored && !self.raced.swap(true, Relaxed) {
                let other = self.inner.clone();

                // the other thread can be blocked by the caller so it cannot be joined
                spawn(move || other.notify());
                sleep(Duration::from_millis(100));
            }

            changed
        }

        fn register(&self, callback: Callback, state: State) -> Registration {
            if self.when == ChangeWhen::BeforeRegister {
                self.inner.notify();
            }

            let registration = self.inner.register(callback, state);

            if self.when == ChangeWhen::AfterRegister {
                self.inner.notify();
            }

            registration
        }
    }

    // returns the number of times the consumer is called after the race and then after one more change
    fn race(when: ChangeWhen) -> (usize, usize) {
        let calls = Arc::new(AtomicUsize::default());
        let latest = Arc::new(Mutex::new(SharedChangeToken::<SingleChangeToken>::default()));
        let current = latest.clone();
        let first = AtomicBool::new(true);
        let _subscription = on_change(
            move || {
                let inner = SharedChangeToken::<SingleChangeToken>::default();

                *current.lock().unwrap() = inner.clone();

                RacingChangeToken {
                    inner,
                    when: if first.swap(false, Relaxed) {
                        when
                    } else {
                        ChangeWhen::Never
                    },
                    raced: AtomicBool::default(),
                }
            },
            |calls: Option<Arc<AtomicUsize>>| {
                calls.unwrap().fetch_add(1, Relaxed);
            },
            Some(calls.clone()),
        );

        sleep(Duration::from_millis(100));

        let after_race = calls.load(Relaxed);
        let token = latest.lock().unwrap().clone();

        token.notify();
        (after_race, calls.load(Relaxed))
    }

    #[test]
    fn on_change_should_remain_subscribed_when_token_changes_before_registration() {
        // arrange
        let when = ChangeWhen::BeforeRegister;

        // act
        let calls = race(when);

        // assert
        assert_eq!(calls, (1, 2));
    }

    #[test]
    fn on_change_should_remain_subscribed_when_token_changes_after_registration() {
        // arrange
        let when = ChangeWhen::AfterRegister;

        // act
        let calls = race(when);

        // assert
        assert_eq!(calls, (1, 2));
    }

    #[test]
    fn on_change_should_remain_subscribed_when_token_changes_before_registration_is_stored() {
        // arrange
        let when = ChangeWhen::BeforeStored;

        // act
        let calls = race(when);

        // assert
        assert_eq!(calls, (1, 2));
    }

    #[test]
    fn on_change_should_signal_once_when_producer_always_returns_changed_token() {
        // arrange
        let token = SharedChangeToken::<SingleChangeToken>::default();
        let calls = Arc::new(AtomicUsize::default());
        let producer = token.clone();
        let _subscription = on_change(
            move || producer.clone(),
            |calls: Option<Arc<AtomicUsize>>| {
                calls.unwrap().fetch_add(1, Relaxed);
            },
            Some(calls.clone()),
        );

        // act
        token.notify();

        // assert
        assert_eq!(calls.load(Relaxed), 1);
    }

    #[test]
    fn on_change_should_signal_change_that_occurs_while_consumer_is_running() {
        // arrange
        let token = SharedChangeToken::<DefaultChangeToken>::default();
        let calls = Arc::new(AtomicUsize::default());
        let producer = token.clone();
        let other = token.clone();
        let _subscription = on_change(
            move || producer.clone(),
            move |calls: Option<Arc<AtomicUsize>>| {
                if calls.unwrap().fetch_add(1, Relaxed) == 0 {
                    let other = other.clone();
                    spawn(move || other.notify()).join().unwrap();
                }
            },
            Some(calls.clone()),
        );

        // act
        token.notify();

        // assert
        assert_eq!(calls.load(Relaxed), 2);
    }
}
