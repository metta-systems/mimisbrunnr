//! Host checkpoint driver: a thread that runs [`DiskEngine::run_due`] every poll period, or at
//! once when a mutation leaves the journal in the aggressive band (JOURNAL-DESIGN§1.4). Other
//! embedders call `due` / `run_due` from their own thread or event loop.

use std::{
    sync::{Arc, Condvar, Mutex, PoisonError},
    thread::JoinHandle,
    time::Duration,
};

use crate::{DiskEngine, EngineError};

#[derive(Default)]
struct Signal {
    /// `(woken, stopping)`.
    state: Mutex<(bool, bool)>,
    condvar: Condvar,
}

impl Signal {
    fn set(&self, stop: bool) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.0 = true;
        state.1 |= stop;
        self.condvar.notify_one();
    }
}

/// A running driver; dropping it stops the thread and removes its pressure hook.
pub struct Driver {
    engine: Arc<Mutex<DiskEngine>>,
    signal: Arc<Signal>,
    error: Arc<Mutex<Option<EngineError>>>,
    thread: Option<JoinHandle<()>>,
}

impl Driver {
    /// Drive `engine` on a new thread: every `poll`, or when woken, run what is due at
    /// `clock()` (physical ns). The first error stops the thread and is kept for
    /// [`Self::take_error`].
    pub fn spawn(
        engine: Arc<Mutex<DiskEngine>>,
        clock: impl Fn() -> i64 + Send + 'static,
        poll: Duration,
    ) -> Self {
        let signal = Arc::new(Signal::default());
        let error = Arc::new(Mutex::new(None));
        let hook_signal = signal.clone();
        lock(&engine).set_pressure_hook(Some(Box::new(move || hook_signal.set(false))));
        let thread = {
            let (engine, signal, error) = (engine.clone(), signal.clone(), error.clone());
            std::thread::spawn(move || loop {
                {
                    let state = signal.state.lock().unwrap_or_else(PoisonError::into_inner);
                    let (mut state, _) = signal
                        .condvar
                        .wait_timeout_while(state, poll, |(woken, _)| !*woken)
                        .unwrap_or_else(PoisonError::into_inner);
                    if state.1 {
                        return;
                    }
                    state.0 = false;
                }
                if let Err(failure) = lock(&engine).run_due(clock()) {
                    log::error!("checkpoint driver stopped: {failure}");
                    *error.lock().unwrap_or_else(PoisonError::into_inner) = Some(failure);
                    return;
                }
            })
        };
        Self { engine, signal, error, thread: Some(thread) }
    }

    /// Run the due work now rather than at the next poll.
    pub fn wake(&self) {
        self.signal.set(false);
    }

    /// The error that stopped the thread, if one did.
    pub fn take_error(&self) -> Option<EngineError> {
        self.error.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.signal.set(true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        lock(&self.engine).set_pressure_hook(None);
    }
}

fn lock(engine: &Mutex<DiskEngine>) -> std::sync::MutexGuard<'_, DiskEngine> {
    engine.lock().unwrap_or_else(PoisonError::into_inner)
}
