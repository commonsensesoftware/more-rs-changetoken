use std::{
    collections::VecDeque,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Condvar, Mutex, MutexGuard, PoisonError, Weak},
    thread::Builder,
    time::Duration,
};

/// The dispatcher shared by all change tokens that deliver their notifications in the background.
pub(crate) static DISPATCHER: Dispatcher = Dispatcher::new(Duration::from_secs(1));

/// Defines the behavior of an object that can be signaled by a [`Dispatcher`].
pub(crate) trait Signal: Send + Sync {
    /// Signals the object, which invokes any registered callbacks.
    fn signal(&self);
}

struct State {
    pending: VecDeque<Weak<dyn Signal>>,
    dequeued: usize,
    workers: usize,
    standby: bool,
    standby_failed: bool,
}

/// Represents a queue of signals that are delivered on a background thread.
///
/// # Remarks
///
/// A worker thread only exists while there is something to deliver. It is started by the first enqueued signal and exits
/// once the queue is empty.
///
/// Signals are weakly referenced. Dropping the target of a signal is all that is required to cancel it.
///
/// A callback is allowed to block, including on something that only another queued callback can provide. To prevent that
/// from being a deadlock, a standby thread exists while signals are queued behind a running callback. If nothing is
/// dequeued for the duration of the stall timeout, the standby becomes an additional worker. Threads are therefore only
/// added beyond the worker and its standby when callbacks are actually stuck.
///
/// No lock is held while a callback runs, which means that a callback can freely create, drop, or signal other tokens.
pub(crate) struct Dispatcher {
    state: Mutex<State>,
    drained: Condvar,
    stall_timeout: Duration,
    #[cfg(test)]
    spawn_failures: std::sync::atomic::AtomicUsize,
}

impl Dispatcher {
    /// Initializes a new dispatcher.
    ///
    /// # Arguments
    ///
    /// * `stall_timeout` - The amount of time without progress before another worker is added
    pub(crate) const fn new(stall_timeout: Duration) -> Self {
        Self {
            state: Mutex::new(State {
                pending: VecDeque::new(),
                dequeued: 0,
                workers: 0,
                standby: false,
                standby_failed: false,
            }),
            drained: Condvar::new(),
            stall_timeout,
            #[cfg(test)]
            spawn_failures: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// Enqueues a signal to be delivered at most once.
    ///
    /// # Arguments
    ///
    /// * `target` - The target to signal, which is skipped if it has been dropped by the time it is dequeued
    pub(crate) fn enqueue(&'static self, target: Weak<dyn Signal>) {
        let mut state = self.lock();

        state.pending.push_back(target);
        self.ensure_threads(&mut state);
    }

    /// Attempts to start a thread if there are pending signals without one, which happens when a thread fails to start.
    ///
    /// # Returns
    ///
    /// True if all pending signals will be delivered; otherwise, false.
    pub(crate) fn resume(&'static self) -> bool {
        let mut state = self.lock();

        if state.workers == 0 || state.standby_failed {
            self.ensure_threads(&mut state);
        }

        state.pending.is_empty() || (state.workers > 0 && !state.standby_failed)
    }

    // if a thread cannot be started, the signals remain queued until the next signal or resume
    fn ensure_threads(&'static self, state: &mut State) {
        if state.pending.is_empty() {
            return;
        }

        if state.workers == 0 {
            state.workers = usize::from(self.spawn(Self::work).is_ok());
        } else if !state.standby {
            state.standby = self.spawn(Self::stand_by).is_ok();
            state.standby_failed = !state.standby;
        }
    }

    fn spawn(&'static self, run: fn(&'static Self)) -> io::Result<()> {
        #[cfg(test)]
        {
            use std::sync::atomic::Ordering::Relaxed;

            if self.spawn_failures.load(Relaxed) > 0 {
                self.spawn_failures.fetch_sub(1, Relaxed);
                return Err(io::ErrorKind::WouldBlock.into());
            }
        }

        Builder::new()
            .name("change-token-dispatcher".into())
            .spawn(move || run(self))
            .map(drop)
    }

    fn work(&'static self) {
        while let Some(target) = self.dequeue() {
            // a panic is reported by the panic hook, but it must not prevent the delivery of unrelated signals. dropping
            // the target can also run arbitrary code if this ends up being the last reference
            let _ = catch_unwind(AssertUnwindSafe(|| {
                if let Some(target) = target.upgrade() {
                    target.signal();
                }
            }));
        }
    }

    // the decision to exit is made under the same lock used to enqueue so that a signal can never be left behind
    fn dequeue(&'static self) -> Option<Weak<dyn Signal>> {
        let mut state = self.lock();
        let target = state.pending.pop_front();

        if target.is_some() {
            state.dequeued = state.dequeued.wrapping_add(1);
            self.ensure_threads(&mut state);
        } else {
            state.workers -= 1;
        }

        if state.pending.is_empty() {
            self.drained.notify_all();
        }

        target
    }

    fn stand_by(&'static self) {
        let mut state = self.lock();

        while !state.pending.is_empty() {
            let dequeued = state.dequeued;
            let (guard, wait) = self
                .drained
                .wait_timeout(state, self.stall_timeout)
                .unwrap_or_else(PoisonError::into_inner);

            state = guard;

            if wait.timed_out() && state.dequeued == dequeued && !state.pending.is_empty() {
                state.standby = false;
                state.workers += 1;
                drop(state);
                self.work();
                return;
            }
        }

        state.standby = false;
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{
            Arc,
            mpsc::{Receiver, Sender, channel},
        },
        thread::{ThreadId, current, sleep},
        time::Instant,
    };

    const TIMEOUT: Duration = Duration::from_secs(10);
    const NEVER_STALLED: Duration = Duration::from_secs(60);

    struct Action<F: Fn() + Send + Sync>(F);

    impl<F: Fn() + Send + Sync> Signal for Action<F> {
        fn signal(&self) {
            (self.0)()
        }
    }

    fn action(callback: impl Fn() + Send + Sync + 'static) -> Arc<dyn Signal> {
        Arc::new(Action(callback))
    }

    // blocks the dispatcher until the returned sender is signaled or dropped
    fn block(dispatcher: &'static Dispatcher) -> (Arc<dyn Signal>, Sender<()>) {
        let (started, wait_for_start) = channel();
        let (release, wait_for_release) = channel();
        let wait_for_release = Mutex::new(wait_for_release);
        let target = action(move || {
            started.send(()).unwrap();
            let _ = wait_for_release.lock().unwrap().recv();
        });

        dispatcher.enqueue(Arc::downgrade(&target));
        wait_for_start.recv_timeout(TIMEOUT).unwrap();
        (target, release)
    }

    fn is_shut_down(dispatcher: &Dispatcher) -> bool {
        let start = Instant::now();

        while start.elapsed() < TIMEOUT {
            let state = dispatcher.lock();

            if state.workers == 0 && !state.standby && state.pending.is_empty() {
                return true;
            }

            drop(state);
            sleep(Duration::from_millis(5));
        }

        false
    }

    fn thread_id_of_next_signal(dispatcher: &'static Dispatcher) -> ThreadId {
        let (sender, receiver) = channel();
        let target = action(move || sender.send(current().id()).unwrap());

        dispatcher.enqueue(Arc::downgrade(&target));
        receiver.recv_timeout(TIMEOUT).unwrap()
    }

    fn received(receiver: &Receiver<i32>) -> Vec<i32> {
        let mut values: Vec<_> = receiver.try_iter().collect();
        values.sort();
        values
    }

    #[test]
    fn dispatcher_should_shut_down_when_empty_and_restart_on_next_signal() {
        // arrange
        static DISPATCHER: Dispatcher = Dispatcher::new(NEVER_STALLED);
        let first = thread_id_of_next_signal(&DISPATCHER);
        let stopped = is_shut_down(&DISPATCHER);

        // act
        let second = thread_id_of_next_signal(&DISPATCHER);

        // assert
        assert!(stopped);
        assert_ne!(first, second);
        assert!(is_shut_down(&DISPATCHER));
    }

    #[test]
    fn dispatcher_should_deliver_all_signals_on_one_thread() {
        // arrange
        static DISPATCHER: Dispatcher = Dispatcher::new(NEVER_STALLED);
        let (sender, receiver) = channel();
        let (_blocker, release) = block(&DISPATCHER);
        let targets: Vec<_> = (0..100)
            .map(|_| {
                let sender = sender.clone();
                action(move || sender.send(current().id()).unwrap())
            })
            .collect();

        for target in &targets {
            DISPATCHER.enqueue(Arc::downgrade(target));
        }

        // act
        drop(release);

        // assert
        assert!(is_shut_down(&DISPATCHER));

        let threads: Vec<_> = receiver.try_iter().collect();

        assert_eq!(threads.len(), 100);
        assert!(threads.iter().all(|id| *id == threads[0]));
    }

    #[test]
    fn dispatcher_should_skip_dropped_target() {
        // arrange
        static DISPATCHER: Dispatcher = Dispatcher::new(NEVER_STALLED);
        let (sender, receiver) = channel();
        let (_blocker, release) = block(&DISPATCHER);
        let sender2 = sender.clone();
        let dropped = action(move || sender.send(1).unwrap());
        let retained = action(move || sender2.send(2).unwrap());

        DISPATCHER.enqueue(Arc::downgrade(&dropped));
        DISPATCHER.enqueue(Arc::downgrade(&retained));

        // act
        drop(dropped);
        drop(release);

        // assert
        assert!(is_shut_down(&DISPATCHER));
        assert_eq!(received(&receiver), [2]);
    }

    #[test]
    fn dispatcher_should_continue_after_callback_panics() {
        // arrange
        static DISPATCHER: Dispatcher = Dispatcher::new(NEVER_STALLED);
        let (sender, receiver) = channel();
        let (_blocker, release) = block(&DISPATCHER);
        let panics = action(|| panic!("expected by test"));
        let succeeds = action(move || sender.send(1).unwrap());

        DISPATCHER.enqueue(Arc::downgrade(&panics));
        DISPATCHER.enqueue(Arc::downgrade(&succeeds));

        // act
        drop(release);

        // assert
        assert!(is_shut_down(&DISPATCHER));
        assert_eq!(received(&receiver), [1]);
    }

    #[test]
    fn dispatcher_should_not_deadlock_when_callbacks_wait_on_later_callbacks() {
        // arrange
        static DISPATCHER: Dispatcher = Dispatcher::new(Duration::from_millis(25));
        let (sender, receiver) = channel();
        let (release1, wait1) = channel();
        let (release2, wait2) = channel();
        let (wait1, wait2) = (Mutex::new(wait1), Mutex::new(wait2));
        let sender2 = sender.clone();
        let sender3 = sender.clone();
        let first = action(move || {
            wait1.lock().unwrap().recv_timeout(TIMEOUT).unwrap();
            sender.send(1).unwrap();
        });
        let second = action(move || {
            wait2.lock().unwrap().recv_timeout(TIMEOUT).unwrap();
            release1.send(()).unwrap();
            sender2.send(2).unwrap();
        });
        let third = action(move || {
            release2.send(()).unwrap();
            sender3.send(3).unwrap();
        });

        // act
        DISPATCHER.enqueue(Arc::downgrade(&first));
        DISPATCHER.enqueue(Arc::downgrade(&second));
        DISPATCHER.enqueue(Arc::downgrade(&third));

        // assert
        assert!(is_shut_down(&DISPATCHER));
        assert_eq!(received(&receiver), [1, 2, 3]);
    }

    #[test]
    fn callback_should_be_able_to_enqueue_another_signal() {
        // arrange
        static DISPATCHER: Dispatcher = Dispatcher::new(NEVER_STALLED);
        let (sender, receiver) = channel();
        let inner = action(move || sender.send(1).unwrap());
        let next = Arc::downgrade(&inner);
        let outer = action(move || DISPATCHER.enqueue(next.clone()));

        // act
        DISPATCHER.enqueue(Arc::downgrade(&outer));

        // assert
        assert_eq!(receiver.recv_timeout(TIMEOUT), Ok(1));
        assert!(is_shut_down(&DISPATCHER));
    }

    #[test]
    fn dispatcher_should_deliver_pending_signals_when_resumed_after_thread_fails_to_start() {
        // arrange
        static DISPATCHER: Dispatcher = Dispatcher::new(NEVER_STALLED);
        let (sender, receiver) = channel();
        let target = action(move || sender.send(1).unwrap());

        DISPATCHER.spawn_failures.store(2, std::sync::atomic::Ordering::Relaxed);
        DISPATCHER.enqueue(Arc::downgrade(&target));

        // act
        let resumed = [DISPATCHER.resume(), DISPATCHER.resume()];

        // assert
        assert_eq!(resumed, [false, true]);
        assert_eq!(receiver.recv_timeout(TIMEOUT), Ok(1));
        assert!(is_shut_down(&DISPATCHER));
    }

    #[test]
    fn dispatcher_should_not_deadlock_when_resumed_after_standby_fails_to_start() {
        // arrange
        static DISPATCHER: Dispatcher = Dispatcher::new(Duration::from_millis(25));
        let (sender, receiver) = channel();
        let (_blocker, release) = block(&DISPATCHER);
        let target = action(move || sender.send(1).unwrap());

        DISPATCHER.spawn_failures.store(2, std::sync::atomic::Ordering::Relaxed);
        DISPATCHER.enqueue(Arc::downgrade(&target));

        // act
        let resumed = [DISPATCHER.resume(), DISPATCHER.resume()];

        // assert
        assert_eq!(resumed, [false, true]);
        assert_eq!(receiver.recv_timeout(TIMEOUT), Ok(1));
        drop(release);
        assert!(is_shut_down(&DISPATCHER));
    }
}
