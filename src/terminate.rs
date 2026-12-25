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
        .spawn(move || match catch(&[SIGINT, SIGTERM, SIGHUP]) {
            Ok(signals) => {
                let _ = ready.send(Ok(()));
                act(signals, engine, quit);
            }
            Err(error) => {
                let _ = ready.send(Err(error));
            }
        })
        .and_then(|_| caught.recv().unwrap_or(Ok(())));
    if let Err(error) = started {
        log::warn!("Signals will end Nightcap without restoring levels: {error}");
    }
}

/// Leave ignored signals alone and roll back partial registration on failure.
fn catch(wanted: &[c_int]) -> io::Result<Signals> {
    let signals = Signals::new(std::iter::empty::<c_int>())?;
    let mut originals = Vec::new();
    wanted
        .iter()
        .try_for_each(|&signal| -> io::Result<()> {
            let original = action(signal)?;
            if original.sa_sigaction != libc::SIG_IGN {
                signals.add_signal(signal)?;
                originals.push((signal, original));
            }
            Ok(())
        })
        .inspect_err(|_| {
            // Dropping signal-hook unregisters callbacks but leaves its handler installed.
            for (signal, original) in originals.iter().rev() {
                // SAFETY: this is the complete disposition read for this same signal.
                if unsafe { libc::sigaction(*signal, original, std::ptr::null_mut()) } != 0 {
                    log::warn!(
                        "Could not restore handler for signal {signal}: {}",
                        io::Error::last_os_error()
                    );
                }
            }
        })?;
    Ok(signals)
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

fn action(signal: c_int) -> io::Result<libc::sigaction> {
    // SAFETY: a zeroed sigaction is a valid value to overwrite, and passing no new
    // action only reads the current one.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(signal, std::ptr::null(), &mut current) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::process;

    #[test]
    fn partial_setup_restores_prior_signal_handlers() {
        // Signal handlers belong to the whole process. Exercise them in a fresh copy
        // of the test binary so even a failed assertion cannot affect other tests.
        const CHILD: &str = "NIGHTCAP_TEST_SIGNAL_ROLLBACK";
        if std::env::var_os(CHILD).is_none() {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "terminate::tests::partial_setup_restores_prior_signal_handlers",
                    "--nocapture",
                ])
                .env(CHILD, "1");
            let output = process::run(&mut child, process::TIMEOUT).unwrap();
            assert!(output.contains("rollback checked"), "{output}");
            return;
        }

        extern "C" fn handler(_: c_int) {}
        let custom = handler as *const () as libc::sighandler_t;
        // SAFETY: the handler has the C signal ABI and stays valid for this process.
        unsafe {
            libc::signal(libc::SIGWINCH, custom);
            libc::signal(libc::SIGURG, libc::SIG_IGN);
            libc::signal(libc::SIGUSR1, libc::SIG_DFL);
        }
        let ignored = catch(&[libc::SIGURG]).unwrap();
        assert_eq!(action(libc::SIGURG).unwrap().sa_sigaction, libc::SIG_IGN);
        drop(ignored);
        // An invalid final signal fails after both valid registrations.
        assert!(catch(&[libc::SIGWINCH, libc::SIGUSR1, -1]).is_err());
        assert_eq!(action(libc::SIGWINCH).unwrap().sa_sigaction, custom);
        assert_eq!(action(libc::SIGUSR1).unwrap().sa_sigaction, libc::SIG_DFL);
        println!("rollback checked");
    }
}
