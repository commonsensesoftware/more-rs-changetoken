use crate::{
    Callback, ChangeToken, Registration, State,
    watcher::{FileSignal, FileWatch, WATCHER},
};
use std::{path::Path, sync::Arc};

/// Represents a [`ChangeToken`](ChangeToken) for a file.
///
/// # Remarks
///
/// Registered notifications always occur on another thread. The thread is shared by all file change tokens, which means
/// that a callback that takes a long time to complete can delay the notifications of other tokens.
///
/// Dropping the token cancels any callback that has not started. It does not wait for a callback that is already
/// running to complete.
pub struct FileChangeToken {
    inner: Arc<FileSignal>,
    _watch: Option<FileWatch>,
}

impl FileChangeToken {
    /// Initializes a new file change token.
    ///
    /// # Arguments
    ///
    /// * `path` - The [path](std::path::Path) of the file to watch for changes
    pub fn new<T: AsRef<Path>>(path: T) -> Self {
        let inner = Arc::new(FileSignal::default());
        let watch = WATCHER.watch(path.as_ref(), &inner).unwrap_or_else(|e| panic!("{}", e));

        Self { inner, _watch: watch }
    }
}

impl ChangeToken for FileChangeToken {
    #[inline]
    fn changed(&self) -> bool {
        self.inner.changed()
    }

    #[inline]
    fn register(&self, callback: Callback, state: State) -> Registration {
        self.inner.register(callback, state)
    }
}

impl Drop for FileChangeToken {
    fn drop(&mut self) {
        self.inner.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{assert_send_and_sync, on_change};
    use std::sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::{RecvTimeoutError, channel},
    };
    use std::time::{Duration, Instant};
    use std::{
        fs::{File, write},
        io::Write,
        thread::sleep,
    };
    use tempfile::{NamedTempFile, TempPath, tempdir};

    #[test]
    fn file_change_token_should_send_and_sync() {
        // arrange
        let dir = tempdir().expect("temp dir");
        let file = NamedTempFile::new_in(&dir).expect("new file");
        let token = FileChangeToken::new(file.path());

        // act

        // assert
        assert_send_and_sync(token);
    }

    #[test]
    fn changed_should_be_false_when_source_file_is_unchanged() {
        // arrange
        let dir = tempdir().expect("temp dir");
        let mut file = NamedTempFile::new_in(&dir).expect("new file");

        file.write_all("test".as_bytes()).unwrap();

        let token = FileChangeToken::new(file.path());

        // act
        let changed = token.changed();

        // assert
        assert!(!changed);
    }

    #[test]
    fn changed_should_be_true_when_source_file_changes() {
        // arrange
        let dir = tempdir().expect("temp dir");
        let mut file = NamedTempFile::new_in(&dir).expect("new file");

        file.write_all("original".as_bytes()).unwrap();

        let path = file.into_temp_path();
        let token = FileChangeToken::new(&path);
        let mut file = NamedTempFile::from_parts(File::create(&path).expect("valid path"), path);

        file.write_all("updated".as_bytes()).unwrap();
        sleep(Duration::from_millis(250));

        // act
        let changed = token.changed();

        // assert
        assert!(changed);
    }

    #[test]
    fn callback_should_be_invoked_when_source_file_changes() {
        // arrange
        let dir = tempdir().expect("temp dir");
        let mut file = NamedTempFile::new_in(&dir).expect("new file");

        file.write_all("original".as_bytes()).unwrap();

        let path = file.into_temp_path();
        let state = Arc::new((Mutex::new(false), Condvar::new(), AtomicBool::default()));
        let token = FileChangeToken::new(&path);
        let _unused = token.register(
            Box::new(|state| {
                let data = state.unwrap();
                let (fired, event, value) = data.downcast_ref::<(Mutex<bool>, Condvar, AtomicBool)>().unwrap();
                value.store(true, Relaxed);
                *fired.lock().unwrap() = true;
                event.notify_one();
            }),
            Some(state.clone()),
        );
        let mut file = NamedTempFile::from_parts(File::create(&path).expect("valid path"), path);

        // act
        file.write_all("updated".as_bytes()).unwrap();

        let time = Instant::now();
        let quarter_second = Duration::from_millis(250);
        let three_seconds = Duration::from_secs(3);
        let (mutex, event, changed) = &*state;
        let mut fired = mutex.lock().unwrap();

        while !*fired && time.elapsed() < three_seconds {
            fired = event.wait_timeout(fired, quarter_second).unwrap().0;
        }

        // assert
        assert!(changed.load(Relaxed));
    }

    #[test]
    fn callback_should_not_be_invoked_after_token_is_dropped() {
        // arrange
        let dir = tempdir().expect("temp dir");
        let mut file = NamedTempFile::new_in(&dir).expect("new file");

        file.write_all("original".as_bytes()).unwrap();

        let path = file.into_temp_path();
        let changed = Arc::<AtomicBool>::default();
        let token = FileChangeToken::new(&path);
        let registration = token.register(
            Box::new(|state| {
                state
                    .unwrap()
                    .downcast_ref::<AtomicBool>()
                    .unwrap()
                    .store(true, Relaxed)
            }),
            Some(changed.clone()),
        );

        // act
        drop(registration);
        drop(token);

        let mut file = NamedTempFile::from_parts(File::create(&path).expect("valid path"), path);

        file.write_all("updated".as_bytes()).unwrap();
        sleep(Duration::from_millis(250));

        // assert
        assert!(!changed.load(Relaxed));
    }

    #[test]
    fn callback_should_be_invoked_when_source_file_is_created() {
        // arrange
        let dir = tempdir().expect("temp dir");
        let path = dir.path().join("new_file.txt");
        let state = Arc::new((Mutex::new(false), Condvar::new(), AtomicBool::default()));
        let token = FileChangeToken::new(&path);
        let _unused = token.register(
            Box::new(|state| {
                let data = state.unwrap();
                let (fired, event, value) = data.downcast_ref::<(Mutex<bool>, Condvar, AtomicBool)>().unwrap();
                value.store(true, Relaxed);
                *fired.lock().unwrap() = true;
                event.notify_one();
            }),
            Some(state.clone()),
        );
        let mut file = NamedTempFile::from_parts(
            File::create(&path).expect("valid path"),
            TempPath::try_from_path(path).unwrap(),
        );

        // act
        file.write_all("updated".as_bytes()).unwrap();

        let time = Instant::now();
        let quarter_second = Duration::from_millis(250);
        let three_seconds = Duration::from_secs(3);
        let (mutex, event, changed) = &*state;
        let mut fired = mutex.lock().unwrap();

        while !*fired && time.elapsed() < three_seconds {
            fired = event.wait_timeout(fired, quarter_second).unwrap().0;
        }

        // assert
        assert!(changed.load(Relaxed));
    }

    #[test]
    fn callback_should_be_invoked_when_source_file_is_removed() {
        // arrange
        let dir = tempdir().expect("temp dir");
        let mut file = NamedTempFile::new_in(&dir).expect("new file");

        file.write_all("existing".as_bytes()).unwrap();

        let state = Arc::new((Mutex::new(false), Condvar::new(), AtomicBool::default()));
        let token = FileChangeToken::new(file.path());
        let _unused = token.register(
            Box::new(|state| {
                let data = state.unwrap();
                let (fired, event, value) = data.downcast_ref::<(Mutex<bool>, Condvar, AtomicBool)>().unwrap();
                value.store(true, Relaxed);
                *fired.lock().unwrap() = true;
                event.notify_one();
            }),
            Some(state.clone()),
        );

        // act
        drop(file);

        let time = Instant::now();
        let quarter_second = Duration::from_millis(250);
        let three_seconds = Duration::from_secs(3);
        let (mutex, event, changed) = &*state;
        let mut fired = mutex.lock().unwrap();

        while !*fired && time.elapsed() < three_seconds {
            fired = event.wait_timeout(fired, quarter_second).unwrap().0;
        }

        // assert
        assert!(changed.load(Relaxed));
    }

    #[test]
    fn token_should_be_droppable_from_its_own_callback() {
        // arrange
        let dir = tempdir().expect("temp dir");
        let path = dir.path().join("file.txt");
        let slot = Arc::new(Mutex::new(None::<(FileChangeToken, Registration)>));
        let (sender, receiver) = channel();
        let token = FileChangeToken::new(&path);
        let owner = slot.clone();
        let registration = token.register(
            Box::new(move |_| {
                drop(owner.lock().unwrap().take());
                sender.send(()).unwrap();
            }),
            None,
        );

        *slot.lock().unwrap() = Some((token, registration));

        // act
        write(&path, "updated").unwrap();

        // assert
        assert!(receiver.recv_timeout(Duration::from_secs(5)).is_ok());
        assert!(slot.lock().unwrap().is_none());
    }

    #[test]
    fn on_change_should_signal_each_change_until_subscription_is_dropped() {
        // arrange
        let dir = tempdir().expect("temp dir");
        let path = dir.path().join("file.txt");
        let (sender, receiver) = channel();
        let file = path.clone();
        let subscription = on_change(
            move || FileChangeToken::new(&file),
            move |_: Option<Arc<()>>| sender.send(()).unwrap(),
            None,
        );
        let mut changes = 0;

        for i in 0..3 {
            write(&path, i.to_string()).unwrap();
            changes += usize::from(receiver.recv_timeout(Duration::from_secs(5)).is_ok());
            sleep(Duration::from_millis(250));
            while receiver.try_recv().is_ok() {}
        }

        // act
        drop(subscription);
        write(&path, "updated").unwrap();

        // assert
        // the consumer owns the only sender so a disconnect means that it was dropped without being called again
        assert_eq!(changes, 3);
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(5)),
            Err(RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn remaining_callbacks_should_not_be_invoked_when_token_is_dropped_while_callback_is_running() {
        // arrange
        let dir = tempdir().expect("temp dir");
        let path = dir.path().join("file.txt");
        let token = FileChangeToken::new(&path);
        let (started, wait_for_start) = channel();
        let (release, wait_for_release) = channel::<()>();
        let wait_for_release = Mutex::new(wait_for_release);
        let invoked = Arc::<AtomicBool>::default();
        let _first = token.register(
            Box::new(move |_| {
                started.send(()).unwrap();
                let _ = wait_for_release.lock().unwrap().recv();
            }),
            None,
        );
        let second = invoked.clone();
        let _second = token.register(Box::new(move |_| second.store(true, Relaxed)), None);

        write(&path, "updated").unwrap();
        wait_for_start.recv_timeout(Duration::from_secs(5)).unwrap();

        // act
        drop(token);
        drop(release);
        sleep(Duration::from_millis(250));

        // assert
        assert!(!invoked.load(Relaxed));
    }
}
