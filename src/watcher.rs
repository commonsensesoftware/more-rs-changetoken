use crate::{
    Callback, ChangeToken, Registration, SingleChangeToken, State,
    dispatcher::{DISPATCHER, Signal},
};
use notify::{
    Config, ErrorKind, Event, EventKind, RecommendedWatcher, RecursiveMode::NonRecursive, Result, Watcher as _,
    event::ModifyKind,
};
use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf, absolute},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, Weak,
        atomic::{
            AtomicBool,
            Ordering::{Acquire, Release},
        },
    },
    thread::sleep,
    time::Duration,
};

// the same limit used by Linux, which prevents following a cycle forever
const MAX_LINKS: usize = 40;

const RESUME_DELAYS: [Duration; 4] = [
    Duration::from_millis(10),
    Duration::from_millis(50),
    Duration::from_millis(250),
    Duration::from_millis(1000),
];

/// The file watcher shared by all file change tokens.
pub(crate) static WATCHER: FileWatcher = FileWatcher::new();

struct WatchedFile {
    paths: Vec<PathBuf>,
    changed: Arc<AtomicBool>,
    token: Weak<FileSignal>,
}

struct Active {
    watcher: RecommendedWatcher,
    folders: HashMap<PathBuf, Folder>,
}

struct Folder {
    files: usize,
    identity: Option<Identity>,
}

// the volume and index
type Identity = (u64, u64);

impl Active {
    fn watch(&mut self, folder: &Path) -> Result<()> {
        // the operating system ends a watch when the folder is deleted and follows the folder when it is renamed, so an
        // existing watch might not be for the folder that is there now. watching the folder again is harmless, except
        // on Windows where it discards changes that have not been reported to the other tokens in the same folder. it
        // is only done there if necessary
        let identity = identify(folder);
        let watched = cfg!(windows)
            && self
                .folders
                .get(folder)
                .is_some_and(|f| is_same_folder(f.identity, identity))
            && self.watcher.watched_paths()?.iter().any(|w| w.path == folder);

        if !watched {
            self.watcher.watch(folder, NonRecursive)?;
        }

        let entry = self
            .folders
            .entry(folder.to_path_buf())
            .or_insert(Folder { files: 0, identity });

        entry.files += 1;

        if !watched {
            entry.identity = identity;
        }

        Ok(())
    }

    fn unwatch(&mut self, folder: &Path) {
        if let Some(entry) = self.folders.get_mut(folder) {
            entry.files -= 1;

            if entry.files == 0 {
                self.folders.remove(folder);

                // this only fails if the folder no longer exists, in which case, there is nothing left to stop
                let _ = self.watcher.unwatch(folder);
            }
        }
    }
}

/// Represents a file watcher that supports any number of files using a single thread.
///
/// # Remarks
///
/// The underlying watcher, including its thread, only exists while at least one file is being watched.
///
/// Adding or removing a folder blocks until it is acknowledged by the watcher thread. This means `active` can be locked
/// while waiting on the watcher thread; therefore, the watcher thread must never lock `active` or invoke callbacks.
pub(crate) struct FileWatcher {
    active: Mutex<Option<Active>>,
    files: Mutex<Vec<WatchedFile>>,
}

impl FileWatcher {
    pub(crate) const fn new() -> Self {
        Self {
            active: Mutex::new(None),
            files: Mutex::new(Vec::new()),
        }
    }

    /// Signals the specified token the first time a file changes.
    ///
    /// # Arguments
    ///
    /// * `path` - The path of the file to watch
    /// * `token` - The token to signal
    ///
    /// # Returns
    ///
    /// The corresponding [`FileWatch`] or `None` if the folder containing the file does not exist.
    pub(crate) fn watch(&'static self, path: &Path, token: &Arc<FileSignal>) -> Result<Option<FileWatch>> {
        DISPATCHER.resume();

        let Some((folder, path)) = resolve(path) else {
            return Ok(None);
        };
        let file = path.clone();
        let targets = follow_links(&file);
        let mut guard = lock(&self.active);
        let mut active = match guard.take() {
            Some(active) => active,
            None => Active {
                watcher: RecommendedWatcher::new(move |event| self.on_event(event), Config::default())?,
                folders: HashMap::new(),
            },
        };
        let mut paths = Vec::with_capacity(targets.len() + 1);
        let mut folders = Vec::with_capacity(targets.len() + 1);
        let result = active.watch(&folder);

        if result.is_ok() {
            paths.push(path);
            folders.push(folder);

            // the requested path is still watched if a target cannot be, such as when the link is broken
            for (folder, path) in targets.iter().cloned() {
                if active.watch(&folder).is_ok() {
                    paths.push(path);
                    folders.push(folder);
                }
            }
        }

        if !active.folders.is_empty() {
            *guard = Some(active);
        }

        drop(guard);

        match result {
            Ok(_) => {}
            Err(error) if matches!(error.kind, ErrorKind::PathNotFound) => return Ok(None),
            Err(error) => return Err(error),
        }

        let changed = token.changed.clone();
        let token = Arc::downgrade(token);

        // the file is added after the watcher thread has responded so that the remaining events of a change that is
        // already being processed are not mistaken for a new change
        lock(&self.files).push(WatchedFile {
            paths,
            changed,
            token: token.clone(),
        });

        // a link could have been replaced before it was watched, in which case the wrong target is being watched
        if follow_links(&file) != targets {
            self.signal(|file| file.token.ptr_eq(&token));
        }

        Ok(Some(FileWatch {
            owner: self,
            folders,
            token,
        }))
    }

    fn on_event(&self, event: Result<Event>) {
        let event = match event {
            Ok(event) => event,
            // the operating system might no longer be watching so any of the files could have changed
            Err(error) => return self.signal_all(&error.paths),
        };

        // the operating system discarded events, which means that any file could have changed
        if event.need_rescan() {
            return self.signal_all(&event.paths);
        }

        // the watch does not continue at the same path if the folder is removed or renamed
        let moved = event.kind.is_remove() || matches!(event.kind, EventKind::Modify(ModifyKind::Name(_)));

        if moved || event.kind.is_modify() || event.kind.is_create() {
            self.signal(|file| {
                file.paths.iter().any(|path| {
                    event.paths.iter().any(|changed| {
                        is_same_path(changed, path)
                            || (moved && path.parent().is_some_and(|folder| is_same_path(changed, folder)))
                    })
                })
            });
        }
    }

    // signals all files in the specified paths or all files if there are not any paths
    fn signal_all(&self, paths: &[PathBuf]) {
        self.signal(|file| paths.is_empty() || file.paths.iter().any(|path| paths.iter().any(|p| path.starts_with(p))));
    }

    fn signal(&self, condition: impl Fn(&WatchedFile) -> bool) {
        // a file is removed the first time it changes, which ensures its token is enqueued at most once
        let changed: Vec<_> = lock(&self.files).extract_if(.., |file| condition(file)).collect();

        for file in changed {
            // the token must not be upgraded. if that ended up being the last reference, then dropping it could run
            // arbitrary code on this thread
            file.changed.store(true, Release);
            DISPATCHER.enqueue(file.token);
        }

        // the files are no longer watched so nothing else is guaranteed to start the dispatcher if it failed to. this
        // is limited because adding and removing files waits for this thread. creating another token also tries again
        if DISPATCHER.resume() {
            return;
        }

        for delay in RESUME_DELAYS {
            sleep(delay);

            if DISPATCHER.resume() {
                break;
            }
        }
    }
}

/// Represents a file being watched, which stops when dropped.
pub(crate) struct FileWatch {
    owner: &'static FileWatcher,
    folders: Vec<PathBuf>,
    token: Weak<FileSignal>,
}

impl Drop for FileWatch {
    fn drop(&mut self) {
        lock(&self.owner.files).retain(|file| !file.token.ptr_eq(&self.token));

        let mut guard = lock(&self.owner.active);

        if let Some(active) = guard.as_mut() {
            for folder in &self.folders {
                active.unwatch(folder);
            }

            if active.folders.is_empty() {
                *guard = None;
            }
        }
    }
}

/// Represents the signal for a file change.
///
/// # Remarks
///
/// The change is reported as soon as it is observed, but the callbacks are invoked later by the [`DISPATCHER`].
#[derive(Default)]
pub(crate) struct FileSignal {
    changed: Arc<AtomicBool>,
    canceled: AtomicBool,
    token: SingleChangeToken,
}

impl FileSignal {
    pub(crate) fn changed(&self) -> bool {
        self.changed.load(Acquire)
    }

    pub(crate) fn register(&self, callback: Callback, state: State) -> Registration {
        self.token.register(callback, state)
    }

    /// Cancels all callbacks that have not started.
    pub(crate) fn cancel(&self) {
        self.canceled.store(true, Release);
    }
}

impl Signal for FileSignal {
    fn signal(&self) {
        self.token.notify_while(|| !self.canceled.load(Acquire))
    }
}

// different paths to the same folder, such as relative paths or symbolic links, are a single watch to the operating
// system, but events are only reported for one of them. a canonical path ensures every token uses the same one
fn resolve(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let name = path.file_name()?;
    let folder = match path.parent()? {
        folder if folder.as_os_str().is_empty() => Path::new("."),
        folder => folder,
    };

    if !folder.exists() {
        return None;
    }

    // some file systems, such as a Windows RAM disk, do not support canonical paths
    let folder = folder.canonicalize().or_else(|_| absolute(folder)).ok()?;
    let path = folder.join(name);

    Some((folder, path))
}

// gets the location of everything a file depends on when it is a symbolic link, which is each link that is followed and
// the file at the end. a link in the middle of a relative target is included because replacing it changes the file. for
// example, Kubernetes updates a mounted file by replacing '..data' in 'app.json -> ..data/app.json'
fn follow_links(path: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut locations = Vec::new();
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return locations;
    };
    let mut folder = parent.to_path_buf();
    let mut remaining = PathBuf::from(name);
    let mut links = 0;

    loop {
        let mut components = remaining.components();
        let Some(component) = components.next() else {
            break;
        };
        let rest = components.as_path().to_path_buf();
        let name = match component {
            Component::Normal(name) => name,
            Component::ParentDir => {
                folder.pop();
                remaining = rest;
                continue;
            }
            _ => {
                remaining = rest;
                continue;
            }
        };
        let current = folder.join(name);

        match current.read_link() {
            Ok(target) if links < MAX_LINKS => {
                links += 1;
                locations.push((folder.clone(), current));

                if target.has_root() {
                    // links to the folders of an absolute path are not included because they can be anywhere, including
                    // the root of the file system, which is expensive to watch
                    let Some((parent, target)) = resolve(&folder.join(target)) else {
                        break;
                    };

                    remaining = Path::new(target.file_name().unwrap_or_default()).join(rest);
                    folder = parent;
                } else {
                    remaining = target.join(rest);
                }
            }
            Ok(_) => break,
            Err(_) if rest.as_os_str().is_empty() => {
                locations.push((folder, current));
                break;
            }
            // the target is available once the missing folder is created
            Err(_) if !current.exists() => {
                locations.push((folder, current));
                break;
            }
            Err(_) => {
                folder = current;
                remaining = rest;
            }
        }
    }

    // the first location is always the requested path
    locations.into_iter().skip(1).collect()
}

// whether names are case-sensitive depends on the file system, but this matches the default for each platform
fn is_same_path(path: &Path, other: &Path) -> bool {
    if cfg!(any(windows, target_vendor = "apple")) {
        let (path, other) = (path.as_os_str(), other.as_os_str());

        if path.eq_ignore_ascii_case(other) {
            return true;
        }

        if path.is_ascii() || other.is_ascii() {
            return false;
        }

        match (path.to_str(), other.to_str()) {
            (Some(path), Some(other)) => path.to_lowercase() == other.to_lowercase(),
            _ => false,
        }
    } else {
        path == other
    }
}

// not all folders can be identified. discarding changes is worse than not noticing that a folder was replaced
fn is_same_folder(identity: Option<Identity>, other: Option<Identity>) -> bool {
    match (identity, other) {
        (Some(identity), Some(other)) => identity == other,
        _ => true,
    }
}

#[cfg(windows)]
fn identify(folder: &Path) -> Option<Identity> {
    let handle = winapi_util::Handle::from_path_any(folder).ok()?;
    let info = winapi_util::file::information(&handle).ok()?;

    Some((info.volume_serial_number(), info.file_index()))
}

#[cfg(not(windows))]
fn identify(_folder: &Path) -> Option<Identity> {
    None
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::{
        Error,
        event::{Flag, RenameMode},
    };
    use std::{
        fs::{create_dir, remove_dir_all, rename, write},
        time::Instant,
    };
    use tempfile::tempdir;

    fn wait_until(condition: impl Fn() -> bool) -> bool {
        let start = Instant::now();

        while start.elapsed() < Duration::from_secs(5) {
            if condition() {
                return true;
            }

            sleep(Duration::from_millis(5));
        }

        false
    }

    #[test]
    fn watcher_should_be_shared_and_stop_after_last_file() {
        // arrange
        static WATCHER: FileWatcher = FileWatcher::new();
        let dir = tempdir().expect("temp dir");
        let token = Arc::new(FileSignal::default());
        let first = WATCHER.watch(&dir.path().join("1.txt"), &token).unwrap();
        let second = WATCHER.watch(&dir.path().join("2.txt"), &token).unwrap();
        let folders = lock(&WATCHER.active).as_ref().map(|a| a.folders.len());

        // act
        drop(first);
        let after_first = lock(&WATCHER.active).is_some();
        drop(second);
        let after_second = lock(&WATCHER.active).is_some();

        // assert
        assert_eq!(folders, Some(1));
        assert!(after_first);
        assert!(!after_second);
        assert!(lock(&WATCHER.files).is_empty());
    }

    #[test]
    fn watcher_should_not_start_when_folder_does_not_exist() {
        // arrange
        static WATCHER: FileWatcher = FileWatcher::new();
        let dir = tempdir().expect("temp dir");
        let token = Arc::new(FileSignal::default());

        // act
        let watch = WATCHER
            .watch(&dir.path().join("missing").join("1.txt"), &token)
            .unwrap();

        // assert
        assert!(watch.is_none());
        assert!(lock(&WATCHER.active).is_none());
    }

    #[test]
    fn watcher_should_only_signal_changed_file() {
        // arrange
        static WATCHER: FileWatcher = FileWatcher::new();
        let dir = tempdir().expect("temp dir");
        let path = dir.path().join("1.txt");
        let token1 = Arc::new(FileSignal::default());
        let token2 = Arc::new(FileSignal::default());
        let _watch1 = WATCHER.watch(&path, &token1).unwrap();
        let _watch2 = WATCHER.watch(&dir.path().join("2.txt"), &token2).unwrap();

        // act
        write(&path, "updated").unwrap();

        // assert
        assert!(wait_until(|| token1.changed()));
        assert!(!token2.changed());
    }

    #[test]
    fn watcher_should_signal_all_tokens_for_different_paths_to_the_same_file() {
        // arrange
        static WATCHER: FileWatcher = FileWatcher::new();
        let dir = tempdir().expect("temp dir");
        let sub = dir.path().join("sub");
        let path = dir.path().join("1.txt");
        create_dir(&sub).unwrap();
        let token1 = Arc::new(FileSignal::default());
        let token2 = Arc::new(FileSignal::default());
        let _watch1 = WATCHER.watch(&path, &token1).unwrap();
        let _watch2 = WATCHER.watch(&sub.join("..").join("1.txt"), &token2).unwrap();

        // act
        write(&path, "updated").unwrap();

        // assert
        assert!(wait_until(|| token1.changed() && token2.changed()));
    }

    #[test]
    fn watcher_should_signal_token_after_folder_is_recreated() {
        // arrange
        static WATCHER: FileWatcher = FileWatcher::new();
        let dir = tempdir().expect("temp dir");
        let folder = dir.path().join("sub");
        let path = folder.join("1.txt");
        create_dir(&folder).unwrap();
        let old = Arc::new(FileSignal::default());
        let new = Arc::new(FileSignal::default());
        let _old = WATCHER.watch(&path, &old).unwrap();

        remove_dir_all(&folder).unwrap();
        assert!(wait_until(|| create_dir(&folder).is_ok()));
        sleep(Duration::from_millis(100));

        let _new = WATCHER.watch(&path, &new).unwrap();

        // act
        write(&path, "updated").unwrap();

        // assert
        assert!(wait_until(|| new.changed()));
    }

    #[test]
    fn watcher_should_report_change_before_callbacks_are_dispatched() {
        // arrange
        static WATCHER: FileWatcher = FileWatcher::new();
        let dir = tempdir().expect("temp dir");
        let path = dir.path().join("1.txt");
        let token = Arc::new(FileSignal::default());
        let _watch = WATCHER.watch(&path, &token).unwrap();
        let path = lock(&WATCHER.files)[0].paths[0].clone();

        // act
        WATCHER.on_event(Ok(Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path)));

        // assert
        assert!(token.changed());
    }

    #[test]
    fn watcher_should_signal_all_files_when_events_are_discarded() {
        // arrange
        static WATCHER: FileWatcher = FileWatcher::new();
        let dir = tempdir().expect("temp dir");
        let token1 = Arc::new(FileSignal::default());
        let token2 = Arc::new(FileSignal::default());
        let _watch1 = WATCHER.watch(&dir.path().join("1.txt"), &token1).unwrap();
        let _watch2 = WATCHER.watch(&dir.path().join("2.txt"), &token2).unwrap();

        // act
        WATCHER.on_event(Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)));

        // assert
        assert!(token1.changed());
        assert!(token2.changed());
    }

    #[test]
    fn watcher_should_only_signal_files_in_folder_when_its_events_are_discarded() {
        // arrange
        static WATCHER: FileWatcher = FileWatcher::new();
        let dir1 = tempdir().expect("temp dir");
        let dir2 = tempdir().expect("temp dir");
        let token1 = Arc::new(FileSignal::default());
        let token2 = Arc::new(FileSignal::default());
        let _watch1 = WATCHER.watch(&dir1.path().join("1.txt"), &token1).unwrap();
        let _watch2 = WATCHER.watch(&dir2.path().join("2.txt"), &token2).unwrap();
        let folder = lock(&WATCHER.files)[0].paths[0].parent().unwrap().to_path_buf();

        // act
        WATCHER.on_event(Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan).add_path(folder)));

        // assert
        assert!(token1.changed());
        assert!(!token2.changed());
    }

    #[test]
    fn watcher_should_signal_token_after_folder_is_replaced() {
        // arrange
        static WATCHER: FileWatcher = FileWatcher::new();
        let dir = tempdir().expect("temp dir");
        let folder = dir.path().join("sub");
        let path = folder.join("1.txt");
        create_dir(&folder).unwrap();
        let old = Arc::new(FileSignal::default());
        let new = Arc::new(FileSignal::default());
        let _old = WATCHER.watch(&path, &old).unwrap();

        rename(&folder, dir.path().join("sub.old")).unwrap();
        create_dir(&folder).unwrap();

        let _new = WATCHER.watch(&path, &new).unwrap();

        // act
        write(&path, "updated").unwrap();

        // assert
        assert!(wait_until(|| new.changed()));
    }

    #[test]
    fn is_same_path_should_match_case_sensitivity_of_platform() {
        // arrange
        let path = Path::new("folder/Config.json");
        let accented = Path::new("folder/\u{c9}.json");
        let expected = cfg!(any(windows, target_vendor = "apple"));

        // act
        let same = is_same_path(path, Path::new("folder/config.json"));
        let same_accented = is_same_path(accented, Path::new("folder/\u{e9}.json"));
        let different = is_same_path(path, accented);

        // assert
        assert_eq!(same, expected);
        assert_eq!(same_accented, expected);
        assert!(!different);
    }

    #[cfg(unix)]
    mod links {
        use super::*;
        use std::os::unix::fs::symlink;

        #[test]
        fn watcher_should_signal_token_when_target_of_link_changes() {
            // arrange
            static WATCHER: FileWatcher = FileWatcher::new();
            let dir1 = tempdir().expect("temp dir");
            let dir2 = tempdir().expect("temp dir");
            let target = dir2.path().join("target.txt");
            let path = dir1.path().join("1.txt");
            let token = Arc::new(FileSignal::default());

            write(&target, "original").unwrap();
            symlink(&target, &path).unwrap();

            let watch = WATCHER.watch(&path, &token).unwrap();

            // act
            write(&target, "updated").unwrap();

            // assert
            assert!(wait_until(|| token.changed()));
            drop(watch);
            assert!(lock(&WATCHER.active).is_none());
        }

        #[test]
        fn watcher_should_signal_token_when_link_in_middle_of_target_is_replaced() {
            // arrange
            static WATCHER: FileWatcher = FileWatcher::new();
            let dir = tempdir().expect("temp dir");
            let path = dir.path().join("app.json");
            let token = Arc::new(FileSignal::default());

            for version in ["..v1", "..v2"] {
                create_dir(dir.path().join(version)).unwrap();
                write(dir.path().join(version).join("app.json"), version).unwrap();
            }

            symlink("..v1", dir.path().join("..data")).unwrap();
            symlink("..data/app.json", &path).unwrap();
            symlink("..v2", dir.path().join("..data_tmp")).unwrap();

            let _watch = WATCHER.watch(&path, &token).unwrap();

            // act
            rename(dir.path().join("..data_tmp"), dir.path().join("..data")).unwrap();

            // assert
            assert!(wait_until(|| token.changed()));
        }

        #[test]
        fn watcher_should_signal_token_when_missing_folder_of_target_is_created() {
            // arrange
            static WATCHER: FileWatcher = FileWatcher::new();
            let dir = tempdir().expect("temp dir");
            let path = dir.path().join("app.json");
            let token = Arc::new(FileSignal::default());

            symlink("..data/app.json", &path).unwrap();

            let _watch = WATCHER.watch(&path, &token).unwrap();

            // act
            create_dir(dir.path().join("..data")).unwrap();

            // assert
            assert!(wait_until(|| token.changed()));
        }

        #[test]
        fn watcher_should_support_broken_and_cyclic_links() {
            // arrange
            static WATCHER: FileWatcher = FileWatcher::new();
            let dir = tempdir().expect("temp dir");
            let broken = dir.path().join("broken");
            let cycle = dir.path().join("cycle");
            let token1 = Arc::new(FileSignal::default());
            let token2 = Arc::new(FileSignal::default());

            symlink("missing/1.txt", &broken).unwrap();
            symlink("cycle", &cycle).unwrap();

            // act
            let watch1 = WATCHER.watch(&broken, &token1);
            let watch2 = WATCHER.watch(&cycle, &token2);

            // assert
            assert!(watch1.unwrap().is_some());
            assert!(watch2.unwrap().is_some());
        }
    }

    #[test]
    fn is_same_folder_should_only_be_false_when_both_identities_are_known() {
        // arrange
        let identities = [
            (Some((1, 1)), Some((1, 1))),
            (Some((1, 1)), Some((1, 2))),
            (None, Some((1, 1))),
            (Some((1, 1)), None),
        ];

        // act
        let same = identities.map(|(identity, other)| is_same_folder(identity, other));

        // assert
        assert_eq!(same, [true, false, true, true]);
    }

    #[test]
    fn watcher_should_signal_files_in_folder_when_watching_fails() {
        // arrange
        static WATCHER: FileWatcher = FileWatcher::new();
        let dir1 = tempdir().expect("temp dir");
        let dir2 = tempdir().expect("temp dir");
        let token1 = Arc::new(FileSignal::default());
        let token2 = Arc::new(FileSignal::default());
        let _watch1 = WATCHER.watch(&dir1.path().join("1.txt"), &token1).unwrap();
        let _watch2 = WATCHER.watch(&dir2.path().join("2.txt"), &token2).unwrap();
        let folder = lock(&WATCHER.files)[0].paths[0].parent().unwrap().to_path_buf();

        // act
        WATCHER.on_event(Err(Error::generic("test").add_path(folder)));

        // assert
        assert!(token1.changed());
        assert!(!token2.changed());
    }

    #[test]
    fn watcher_should_signal_files_when_folder_is_renamed_but_not_otherwise_modified() {
        // arrange
        static WATCHER: FileWatcher = FileWatcher::new();
        let dir = tempdir().expect("temp dir");
        let token = Arc::new(FileSignal::default());
        let _watch = WATCHER.watch(&dir.path().join("1.txt"), &token).unwrap();
        let folder = lock(&WATCHER.files)[0].paths[0].parent().unwrap().to_path_buf();
        let modified = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(folder.clone());
        let renamed = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From))).add_path(folder);

        // act
        WATCHER.on_event(Ok(modified));
        let after_modified = token.changed();
        WATCHER.on_event(Ok(renamed));
        let after_renamed = token.changed();

        // assert
        assert!(!after_modified);
        assert!(after_renamed);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn watcher_should_signal_token_when_folder_is_renamed() {
        // arrange
        static WATCHER: FileWatcher = FileWatcher::new();
        let dir = tempdir().expect("temp dir");
        let folder = dir.path().join("sub");
        create_dir(&folder).unwrap();
        let token = Arc::new(FileSignal::default());
        let _watch = WATCHER.watch(&folder.join("1.txt"), &token).unwrap();

        // act
        rename(&folder, dir.path().join("sub.old")).unwrap();

        // assert
        assert!(wait_until(|| token.changed()));
    }
}
