use crate::{ChangeToken, Registration, State, Subscription};
use std::{
    any::Any,
    mem::replace,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    thread::{sleep, yield_now},
    time::Duration,
};

// the number of times a producer can provide a token that has already changed before it is presumed to always do so
const MAX_ATTEMPTS: u32 = 12;
const MAX_ATTEMPTS_WITHOUT_DELAY: u32 = 8;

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
/// will no longer be notified. A call that is already in progress on another thread is not waited for.
///
/// # Remarks
///
/// If the token changes while the subscription is being set up, the consumer can be invoked on the calling thread
/// before this function returns. Avoid holding a lock that is also required by the consumer when calling this function.
///
/// If the consumer panics, the subscription remains active. The subscription ends if the producer panics or repeatedly
/// provides tokens that have already changed because there is no token left to wait for.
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
    ChangeTokenRegistration::subscribe(producer, consumer, state)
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

struct Produced<T> {
    token: T,
    generation: u64,
    fresh: bool,
}

// we are mediating between the producer and consumer so we need to hold onto the current ChangeToken and Registration
// for the callback function. these are both dropped when the subscription is itself dropped.
struct Current<T> {
    token: Option<T>,
    registration: Registration,
    generation: u64,
    closed: bool,
}

type Panic = Option<Box<dyn Any + Send>>;

struct ChangeTokenRegistration<TToken, TProducer, TConsumer, TState> {
    me: Weak<Self>,
    producer: TProducer,
    consumer: TConsumer,
    state: Option<Arc<TState>>,
    generation: AtomicU64,
    current: Mutex<Current<TToken>>,
}

impl<TToken, TProducer, TConsumer, TState> ChangeTokenRegistration<TToken, TProducer, TConsumer, TState> {
    fn lock(&self) -> MutexGuard<'_, Current<TToken>> {
        self.current.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_closed(&self) -> bool {
        self.lock().closed
    }

    fn close(&self) {
        let mut current = self.lock();

        current.closed = true;

        let token = current.token.take();
        let registration = replace(&mut current.registration, Registration::none());

        // dropping either of these can run arbitrary code
        drop(current);
        drop(registration);
        drop(token);
    }
}

impl<TToken, TProducer, TConsumer, TState> ChangeTokenRegistration<TToken, TProducer, TConsumer, TState>
where
    TState: Send + Sync + 'static,
    TToken: ChangeToken + 'static,
    TProducer: Fn() -> TToken + Send + Sync + 'static,
    TConsumer: Fn(Option<Arc<TState>>) + Send + Sync + 'static,
{
    fn subscribe(
        producer: TProducer,
        consumer: TConsumer,
        state: Option<Arc<TState>>,
    ) -> ChangeTokenSubscription<TToken, TProducer, TConsumer, TState> {
        let subscription = ChangeTokenSubscription(Arc::new_cyclic(|me| Self {
            me: me.clone(),
            producer,
            consumer,
            state,
            generation: AtomicU64::new(0),
            current: Mutex::new(Current {
                token: None,
                registration: Registration::none(),
                generation: 0,
                closed: false,
            }),
        }));
        let this = &subscription.0;

        this.wait_for_change(this.produce(), None);
        subscription
    }

    // the generation is assigned before the token is produced so that a higher generation never has an older token
    fn produce(&self) -> Produced<TToken> {
        let generation = self.generation.fetch_add(1, Relaxed) + 1;
        let token = (self.producer)();
        let fresh = !token.changed();

        Produced {
            token,
            generation,
            fresh,
        }
    }

    // a token that has already changed is either the result of changes in quick succession, which is worth trying
    // again, or the producer only has such tokens. there isn't a way to tell them apart so the number of attempts is
    // limited
    fn produce_fresh(&self) -> Option<Produced<TToken>> {
        for attempt in 0..MAX_ATTEMPTS {
            if self.is_closed() {
                return None;
            }

            let produced = self.produce();

            if produced.fresh || produced.token.must_poll() {
                return Some(produced);
            }

            if attempt < MAX_ATTEMPTS_WITHOUT_DELAY {
                yield_now();
            } else {
                sleep(Duration::from_millis(1 << (attempt - MAX_ATTEMPTS_WITHOUT_DELAY)));
            }
        }

        None
    }

    // a panic is captured so that it can be resumed after the next token is registered
    fn consume(&self, panic: &mut Panic) {
        if self.is_closed() {
            return;
        }

        if let Err(error) = catch_unwind(AssertUnwindSafe(|| (self.consumer)(self.state.clone()))) {
            panic.get_or_insert(error);
        }
    }

    fn wait_for_change(&self, mut next: Produced<TToken>, mut panic: Panic) {
        loop {
            let fresh = next.fresh;

            if !self.register(next) {
                break;
            }

            let replacement = self.produce_fresh();

            // if the token had already changed when it was produced and there isn't a replacement, then the producer
            // only provides tokens that have already changed, which is not a new change
            if fresh || replacement.is_some() {
                self.consume(&mut panic);
            }

            match replacement {
                Some(replacement) => next = replacement,
                None => break,
            }
        }

        if let Some(panic) = panic {
            resume_unwind(panic);
        }
    }

    // returns true if the token changed and the caller is responsible for handling it
    fn register(&self, produced: Produced<TToken>) -> bool {
        let Produced { token, generation, .. } = produced;
        let link = Arc::new(Link {
            owner: self.me.clone(),
            handler: OnceLock::new(),
        });
        let registration = token.register(Box::new(Self::on_changed), Some(link.clone()));

        // a token is allowed to invoke callbacks when this is evaluated so it cannot be locked
        let changed = token.changed() && !token.must_poll();
        let mut current = self.lock();

        // if the token already changed on another thread, then the callback might have stored a newer registration
        if current.closed || generation < current.generation {
            drop(current);
            return false;
        }

        if !changed {
            let previous = (
                replace(&mut current.registration, registration),
                current.token.replace(token),
            );

            current.generation = generation;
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
            && !this.is_closed()
            && link.handled_by_callback()
        {
            let next = this.produce();
            let mut panic = None;

            this.consume(&mut panic);
            this.wait_for_change(next, panic);
        }
    }
}

// a callback in progress also references the registration so it must be explicitly closed when the subscription is
// dropped
struct ChangeTokenSubscription<TToken, TProducer, TConsumer, TState>(
    Arc<ChangeTokenRegistration<TToken, TProducer, TConsumer, TState>>,
);

impl<TToken, TProducer, TConsumer, TState> Drop for ChangeTokenSubscription<TToken, TProducer, TConsumer, TState> {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl<TToken, TProducer, TConsumer, TState> Subscription
    for ChangeTokenSubscription<TToken, TProducer, TConsumer, TState>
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
            mpsc::channel,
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
        registered: AtomicBool,
        raced: AtomicBool,
    }

    impl RacingChangeToken {
        fn new(inner: SharedChangeToken<SingleChangeToken>, when: ChangeWhen) -> Self {
            Self {
                inner,
                when,
                registered: AtomicBool::default(),
                raced: AtomicBool::default(),
            }
        }
    }

    impl ChangeToken for RacingChangeToken {
        fn changed(&self) -> bool {
            let changed = self.inner.changed();

            if self.when == ChangeWhen::BeforeStored && self.registered.load(Relaxed) && !self.raced.swap(true, Relaxed)
            {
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

            self.registered.store(true, Relaxed);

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

                RacingChangeToken::new(
                    inner,
                    if first.swap(false, Relaxed) {
                        when
                    } else {
                        ChangeWhen::Never
                    },
                )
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

    type Shared = SharedChangeToken<SingleChangeToken>;

    fn count(calls: Option<Arc<AtomicUsize>>) {
        calls.unwrap().fetch_add(1, Relaxed);
    }

    #[test]
    fn on_change_should_remain_subscribed_when_replacement_token_has_already_changed() {
        // arrange
        let calls = Arc::new(AtomicUsize::default());
        let latest = Arc::new(Mutex::new(Shared::default()));
        let current = latest.clone();
        let produced = AtomicUsize::default();
        let _subscription = on_change(
            move || {
                let index = produced.fetch_add(1, Relaxed);
                let inner = Shared::default();

                *current.lock().unwrap() = inner.clone();

                if (1..5).contains(&index) {
                    inner.notify();
                }

                RacingChangeToken::new(
                    inner,
                    if index == 0 {
                        ChangeWhen::BeforeRegister
                    } else {
                        ChangeWhen::Never
                    },
                )
            },
            count,
            Some(calls.clone()),
        );
        let after_race = calls.load(Relaxed);
        let token = latest.lock().unwrap().clone();

        // act
        token.notify();

        // assert
        assert_eq!((after_race, calls.load(Relaxed)), (1, 2));
    }

    #[test]
    fn on_change_should_signal_missed_change_when_there_is_no_replacement_token() {
        // arrange
        let calls = Arc::new(AtomicUsize::default());
        let first = AtomicBool::new(true);

        // act
        let _subscription = on_change(
            move || {
                let inner = Shared::default();

                if first.swap(false, Relaxed) {
                    RacingChangeToken::new(inner, ChangeWhen::BeforeRegister)
                } else {
                    inner.notify();
                    RacingChangeToken::new(inner, ChangeWhen::Never)
                }
            },
            count,
            Some(calls.clone()),
        );

        // assert
        assert_eq!(calls.load(Relaxed), 1);
    }

    #[test]
    fn on_change_should_not_signal_after_subscription_is_dropped_while_consumer_is_running() {
        // arrange
        let calls = Arc::new(AtomicUsize::default());
        let latest = Arc::new(Mutex::new(Shared::default()));
        let current = latest.clone();
        let (started, wait_for_start) = channel();
        let (release, wait_for_release) = channel::<()>();
        let wait_for_release = Mutex::new(wait_for_release);
        let subscription = on_change(
            move || {
                let token = Shared::default();
                *current.lock().unwrap() = token.clone();
                token
            },
            move |calls| {
                count(calls);
                started.send(()).unwrap();
                let _ = wait_for_release.lock().unwrap().recv();
            },
            Some(calls.clone()),
        );
        let token = latest.lock().unwrap().clone();
        let notification = spawn(move || token.notify());

        wait_for_start.recv().unwrap();

        // act
        drop(subscription);
        latest.lock().unwrap().notify();
        drop(release);
        notification.join().unwrap();

        // assert
        assert_eq!(calls.load(Relaxed), 1);
    }

    #[test]
    fn on_change_should_remain_subscribed_when_consumer_panics() {
        // arrange
        let calls = Arc::new(AtomicUsize::default());
        let latest = Arc::new(Mutex::new(Shared::default()));
        let current = latest.clone();
        let _subscription = on_change(
            move || {
                let token = Shared::default();
                *current.lock().unwrap() = token.clone();
                token
            },
            |calls: Option<Arc<AtomicUsize>>| {
                if calls.unwrap().fetch_add(1, Relaxed) == 0 {
                    panic!("expected by test");
                }
            },
            Some(calls.clone()),
        );
        let first = latest.lock().unwrap().clone();
        let result = spawn(move || first.notify()).join();
        let second = latest.lock().unwrap().clone();

        // act
        second.notify();

        // assert
        assert!(result.is_err());
        assert_eq!(calls.load(Relaxed), 2);
    }

    #[test]
    fn on_change_should_keep_newest_token_when_recurring_token_changes_during_registration() {
        // arrange
        struct Recurring(SharedChangeToken<DefaultChangeToken>, bool);

        impl ChangeToken for Recurring {
            fn changed(&self) -> bool {
                self.0.changed()
            }

            fn register(&self, callback: Callback, state: State) -> Registration {
                let registration = self.0.register(callback, state);

                if self.1 {
                    self.0.notify();
                }

                registration
            }
        }

        let calls = Arc::new(AtomicUsize::default());
        let latest = Arc::new(Mutex::new(SharedChangeToken::<DefaultChangeToken>::default()));
        let current = latest.clone();
        let first = AtomicBool::new(true);
        let _subscription = on_change(
            move || {
                let token = SharedChangeToken::<DefaultChangeToken>::default();
                *current.lock().unwrap() = token.clone();
                Recurring(token, first.swap(false, Relaxed))
            },
            count,
            Some(calls.clone()),
        );
        let after_race = calls.load(Relaxed);
        let token = latest.lock().unwrap().clone();

        // act
        token.notify();

        // assert
        assert_eq!((after_race, calls.load(Relaxed)), (1, 2));
    }

    #[test]
    fn on_change_should_not_deadlock_when_evaluating_changed_invokes_callbacks() {
        // arrange
        struct Lazy(Shared, bool, AtomicBool);

        impl ChangeToken for Lazy {
            fn changed(&self) -> bool {
                if self.1 && self.2.load(Relaxed) {
                    self.0.notify();
                }

                self.0.changed()
            }

            fn register(&self, callback: Callback, state: State) -> Registration {
                let registration = self.0.register(callback, state);
                self.2.store(true, Relaxed);
                registration
            }
        }

        let calls = Arc::new(AtomicUsize::default());
        let state = calls.clone();
        let first = AtomicBool::new(true);
        let (sender, receiver) = channel();

        // act
        spawn(move || {
            let _subscription = on_change(
                move || Lazy(Shared::default(), first.swap(false, Relaxed), AtomicBool::default()),
                count,
                Some(state),
            );
            sender.send(()).unwrap();
        });

        // assert
        assert!(receiver.recv_timeout(Duration::from_secs(5)).is_ok());
        assert_eq!(calls.load(Relaxed), 1);
    }
}
