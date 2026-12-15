//! Ctrl-C, `kill` and a closed terminal wait while a package changes in a
//! way that is not safe to stop halfway, as brew's `ignore_interrupts` does:
//! moving a keg into the Cellar and linking it, or replacing a cask's
//! artifacts. Outside such a step they stop fm at once, as they always did.

use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use std::sync::{Mutex, OnceLock};

/// How many steps are running, and the signal that arrived during them.
static STATE: Mutex<(usize, i32)> = Mutex::new((0, 0));

/// Hold the returned value across the step. A signal that arrives meanwhile
/// stops fm when the last such value is dropped.
pub fn defer() -> Deferred {
    static LISTENER: OnceLock<()> = OnceLock::new();
    LISTENER.get_or_init(|| {
        // Without a listener the signals keep their default action.
        let Ok(mut signals) = signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGHUP]) else {
            return;
        };
        std::thread::spawn(move || {
            for signal in signals.forever() {
                let mut state = STATE
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.0 == 0 {
                    stop(signal);
                }
                if state.1 == 0 {
                    eprintln!(
                        "\nfm stops when this step is done, so no package is left half changed."
                    );
                }
                state.1 = signal;
            }
        });
    });
    STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .0 += 1;
    Deferred
}

pub struct Deferred;

impl Drop for Deferred {
    fn drop(&mut self) {
        let mut state = STATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.0 -= 1;
        if state.0 == 0 && state.1 != 0 {
            stop(state.1);
        }
    }
}

/// End the process the way the signal's default action would.
fn stop(signal: i32) -> ! {
    let _ = signal_hook::low_level::emulate_default_handler(signal);
    std::process::exit(128 + signal)
}
