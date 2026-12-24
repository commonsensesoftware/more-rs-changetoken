{{#include links.md}}

# File Change Token

>This type is only available if the **fs** feature is activated

The [`FileChangeToken`] is a special type of [`ChangeToken`](default.md), which watches for changes to a file and notifies its consumers when a change is observed. The [`FileChangeToken`] only considers a single change. Once a change has been observed, it will not monitor further changes. The implementation is functionally equivalent to [`SingleChangeToken`](single.md), but for a file change.

>**Important**: [`FileChangeToken`] callbacks are always invoked on another thread; otherwise, the caller would be blocked waiting for a change. The one exception is a consumer registered with [`tokens::on_change`], which can be invoked on the calling thread if the file changes while [`tokens::on_change`] is still being set up.

All [`FileChangeToken`] instances share a single file watcher thread and a single thread that invokes callbacks. The file watcher only runs while there is at least one [`FileChangeToken`] and the callback thread only runs while there are callbacks to invoke. This has a few implications:

- A callback that takes a long time to complete can delay the callbacks of other tokens. [`changed`] is not affected and is updated as soon as a change is observed. If a callback is blocked for more than a second while others are waiting, an additional thread is used so that callbacks which wait on each other do not deadlock.
- Dropping a [`FileChangeToken`] cancels a callback that has not started, but does not wait for a callback that is already running to complete.
- [`changed`] can be `true` before the callbacks are invoked. As with any other registration, dropping it cancels its callback if it has not started.
- A token can be safely created or dropped inside of a callback.
- The operating system can discard changes if there are too many at once. All affected tokens are notified when that happens because there is no way to know which files changed.
- Renaming or removing the folder that contains the file also notifies the token if the operating system reports it, which Windows might not do for a rename.

If the file is a symbolic link, changes to the link and the file it refers to are both observed. This includes replacing a link in the middle of a relative target, which is how Kubernetes updates mounted files. Links to the folder containing the specified path, or to the folders of an absolute target, are only resolved when the [`FileChangeToken`] is created.

```rust
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use tokens::FileChangeToken;

fn main() {
    let path = PathBuf::from("./my-app/files/some.txt");
    let state = Arc::new((Mutex::new(false), Condvar::new()));
    let token = FileChangeToken::new(&path);
    let registration = token.register(
      Box::new(|state| {
        let data = state.unwrap();
        let (fired, event) = &*data.downcast_ref::<(Mutex<bool>, Condvar)>().unwrap();
        *fired.lock().unwrap() = true;
        event.notify_one();
      }),
      Some(state.clone()));
    let mut file = File::create(&path).unwrap();

    // make a change to the file
    file.write_all("updated".as_bytes()).unwrap();

    let (mutex, event) = &*state;
    let mut fired = mutex.lock().unwrap();

    // the callback happens on another thread so wait
    // here until the callback notifies us
    while !*fired {
        fired = event.wait(fired).unwrap();
    }

    println!("'{}' changed.", path.display());
}
```