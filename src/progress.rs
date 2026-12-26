//! A sign of life on the terminal while something slow runs.
//!
//! [`Ticker`] draws one line on stderr, a spinner and the time so far, and
//! redraws it until it is dropped; then the line is cleared, so what comes
//! next starts on a clean line. It draws only when stderr is a terminal
//! (not `TERM=dumb`): scripts, pipes, the runner's log and the tests see
//! nothing at all.
//!
//! Messages written while a ticker may be on screen go through [`note`],
//! which clears the ticker's line first, so the two do not run together.

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Taken while writing to stderr; `true` while a ticker line is drawn.
static LINE: Mutex<bool> = Mutex::new(false);

const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
const TICK: Duration = Duration::from_millis(100);

/// Is stderr a terminal that can redraw a line?
pub fn interactive() -> bool {
    std::io::stderr().is_terminal() && std::env::var_os("TERM").is_none_or(|term| term != "dumb")
}

/// Write `message` and a newline to stderr, clearing a ticker's line first.
pub fn note(message: &str) {
    let mut drawn = LINE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut err = std::io::stderr().lock();
    if *drawn {
        let _ = write!(err, "\r\x1b[K");
        *drawn = false;
    }
    let _ = writeln!(err, "{message}");
}

/// The spinner line; see the module docs. Stops and clears on drop.
pub struct Ticker {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Ticker {
    /// Start drawing `label` with the time since now. A no-op ticker when
    /// stderr is not [`interactive`].
    pub fn start(label: &str) -> Ticker {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = interactive().then(|| {
            let stop = Arc::clone(&stop);
            let label = label.to_string();
            std::thread::spawn(move || draw(&label, &stop))
        });
        Ticker { stop, thread }
    }
}

impl Drop for Ticker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn draw(label: &str, stop: &AtomicBool) {
    let started = Instant::now();
    let mut frame = 0;
    while !stop.load(Ordering::Relaxed) {
        {
            let mut drawn = LINE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut err = std::io::stderr().lock();
            let _ = write!(
                err,
                "\r\x1b[K{} {label} {}",
                FRAMES[frame % FRAMES.len()],
                elapsed(started.elapsed())
            );
            let _ = err.flush();
            *drawn = true;
        }
        frame += 1;
        std::thread::sleep(TICK);
    }
    let mut drawn = LINE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if *drawn {
        let mut err = std::io::stderr().lock();
        let _ = write!(err, "\r\x1b[K");
        let _ = err.flush();
        *drawn = false;
    }
}

/// `7s`, `2m 05s`, `1h 02m`.
pub fn elapsed(time: Duration) -> String {
    let secs = time.as_secs();
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3600, secs % 3600 / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elapsed_reads_like_a_clock() {
        assert_eq!(elapsed(Duration::from_secs(0)), "0s");
        assert_eq!(elapsed(Duration::from_secs(59)), "59s");
        assert_eq!(elapsed(Duration::from_secs(125)), "2m 05s");
        assert_eq!(elapsed(Duration::from_secs(3720)), "1h 02m");
    }

    #[test]
    fn a_ticker_without_a_terminal_draws_nothing_and_stops() {
        // The test harness's stderr is not a terminal (or is captured):
        // starting and dropping must neither block nor leave a line drawn.
        drop(Ticker::start("checking"));
        assert!(!*LINE.lock().unwrap() || interactive());
    }
}
