//! Quits cleanly when asked to by a signal: logging out, shutting down, `kill` and
//! Ctrl+C all send one. The default is to end at once, which would leave the screen
//! dark and the volume low.

use std::{ffi::c_int, io, sync::mpsc, thread, time::Duration};

use signal_hook::{
    consts::{SIGHUP, SIGINT, SIGTERM},
    iterator::Signals,
    low_level::emulate_default_handler,
};

use crate::engine::EngineHandle;

/// How long the app may take to save and close once levels are restored. It cannot
/// when the UI thread is stuck, for example behind a display server that is gone.
const GRACE: Duration = Duration::from_secs(2);

/// On the first signal, stops `engine`, which restores levels without the UI's help,
/// then calls `quit` to close the app. If the app is still running after `GRACE`, or
/// another signal comes meanwhile, the process ends as the signal would have ended it.
///
/// Returns once the signals are caught. A signal already ignored stays ignored, as
/// `nohup` asks.
pub fn on_signal(engine: EngineHandle, quit: impl FnOnce() + Send + 'static) {
    let (ready, caught) = mpsc::channel();
    // The thread comes first: a caught signal with no thread to act on it does nothing.
    let started = thread::Builder::new()
        .name("nightcap-signals".into())
        .spawn(move || {
            let wanted = [SIGINT, SIGTERM, SIGHUP].map(|signal| (signal, ignored(signal)));
            let wanted = wanted.iter().filter(|(_, ignored)| !ignored);
            match catch(&wanted.map(|(signal, _)| *signal).collect::<Vec<_>>()) {
                Ok(signals) => {
                    let _ = ready.send(Ok(()));
                    act(signals, engine, quit);
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                }
            }
        })
        .and_then(|_| caught.recv().unwrap_or(Ok(())));
    if let Err(error) = started {
        log::warn!("Signals will end Nightcap without restoring levels: {error}");
    }
}

/// Catches all of `signals`, or leaves every one with its default action.
fn catch(signals: &[c_int]) -> io::Result<Signals> {
    Signals::new(signals).inspect_err(|_| {
        for signal in signals {
            // signal-hook keeps its handler installed after a failure, which would
            // swallow the signal.
            // SAFETY: the default action is always valid, and `on_signal` only passes
            // signals that had it.
            unsafe { libc::signal(*signal, libc::SIG_DFL) };
        }
    })
}

fn act(mut signals: Signals, engine: EngineHandle, quit: impl FnOnce() + Send + 'static) {
    let Some(signal) = signals.forever().next() else {
        return;
    };
    log::info!("Quitting on signal {signal}");
    let handle = signals.handle();
    let restoring = thread::Builder::new().name("nightcap-quit".into()).spawn({
        let engine = engine.clone();
        move || {
            engine.shutdown();
            quit();
            thread::sleep(GRACE);
            handle.close();
        }
    });
    match restoring {
        // A second signal, or the end of the grace period.
        Ok(_) => {
            let _ = signals.forever().next();
        }
        Err(_) => engine.shutdown(),
    }
    let _ = emulate_default_handler(signal);
}

fn ignored(signal: c_int) -> bool {
    action(signal) == Some(libc::SIG_IGN)
}

/// The handler `signal` has now.
fn action(signal: c_int) -> Option<libc::sighandler_t> {
    // SAFETY: a zeroed sigaction is a valid value to overwrite, and passing no new
    // action only reads the current one.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        (libc::sigaction(signal, std::ptr::null(), &mut current) == 0)
            .then_some(current.sa_sigaction)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ignored_signal_is_recognized() {
        // SAFETY: SIGURG is ignored by default and unused by the tests.
        unsafe { libc::signal(libc::SIGURG, libc::SIG_IGN) };
        assert!(ignored(libc::SIGURG));
        // SAFETY: as above.
        unsafe { libc::signal(libc::SIGURG, libc::SIG_DFL) };
        assert!(!ignored(libc::SIGURG));
    }

    #[test]
    fn signals_keep_their_default_action_when_catching_them_fails() {
        // No system has a signal 120, so this fails after catching SIGWINCH.
        assert!(catch(&[libc::SIGWINCH, 120]).is_err());
        assert_eq!(action(libc::SIGWINCH), Some(libc::SIG_DFL));
    }
}
