//! The count of a background work for the bar of the window (UI-008). The threads of the work write it, and the window reads it
//! a few times in a second. Thus a step of the work costs the UI thread nothing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// Done and total. The total is `None` when the work does not know it.
pub type Steps = (u64, Option<u64>);

type Wake = Box<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub struct Count {
    /// `None` while the work rests.
    steps: Mutex<Option<Steps>>,
    wake: OnceLock<Wake>,
    /// True: the user cancelled the work that runs.
    cancel: Arc<AtomicBool>,
}

impl Count {
    /// `wake` runs on the thread of the work at each start of the work. Only the first call counts.
    pub fn on_start(&self, wake: impl Fn() + Send + Sync + 'static) {
        let _ = self.wake.set(Box::new(wake));
    }

    /// The new steps, `None` at the end of the work. A new work is not cancelled.
    pub fn set(&self, steps: Option<Steps>) {
        let old = std::mem::replace(&mut *self.lock(), steps);
        if let (None, Some(_)) = (old, steps) {
            self.cancel.store(false, Ordering::Relaxed);
            if let Some(wake) = self.wake.get() {
                wake();
            }
        }
    }

    pub fn get(&self) -> Option<Steps> {
        *self.lock()
    }

    /// The flag that the window sets.
    pub fn cancel_flag(&self) -> &Arc<AtomicBool> {
        &self.cancel
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Steps>> {
        self.steps.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
