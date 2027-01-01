//! Sleeping behind a seam so tests do not wait in real time.

use std::time::Duration;

pub trait Clock: Send + Sync {
    fn sleep(&self, d: Duration);
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// A clock that never waits and remembers what it was asked to wait for.
#[derive(Default)]
pub struct RecordingClock(pub std::sync::Mutex<Vec<Duration>>);

impl Clock for RecordingClock {
    fn sleep(&self, d: Duration) {
        self.0.lock().unwrap().push(d);
    }
}

impl<T: Clock + ?Sized> Clock for std::sync::Arc<T> {
    fn sleep(&self, d: Duration) {
        (**self).sleep(d)
    }
}
