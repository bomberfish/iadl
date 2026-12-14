//! Keep stray keypresses from echoing into the progress display.
//!
//! Only ECHO is cleared: the terminal stays in canonical mode with signals
//! enabled, so ^C still arrives as SIGINT. Whatever was typed is discarded on
//! restore rather than spilling into the shell afterwards.

use std::fs::File;
use std::sync::Mutex;

use nix::sys::termios::{self, FlushArg, LocalFlags, SetArg, Termios};

static SAVED: Mutex<Option<(File, Termios)>> = Mutex::new(None);

/// Restores the terminal when dropped.
pub struct NoEcho(());

impl Drop for NoEcho {
    fn drop(&mut self) {
        restore();
    }
}

/// Turn off echo on the controlling terminal. None if there isn't one (or
/// echo is already off), in which case there's nothing to undo.
pub fn no_echo() -> Option<NoEcho> {
    let tty = File::options()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .ok()?;
    let orig = termios::tcgetattr(&tty).ok()?;
    if !orig.local_flags.contains(LocalFlags::ECHO) {
        return None;
    }
    let mut quiet = orig.clone();
    quiet
        .local_flags
        .remove(LocalFlags::ECHO | LocalFlags::ECHONL);
    termios::tcsetattr(&tty, SetArg::TCSANOW, &quiet).ok()?;
    *SAVED.lock().unwrap() = Some((tty, orig));
    Some(NoEcho(()))
}

/// Put the terminal back as it was. Safe to call more than once, and from the
/// SIGINT path that exits without unwinding.
pub fn restore() {
    if let Some((tty, orig)) = SAVED.lock().unwrap().take() {
        let _ = termios::tcflush(&tty, FlushArg::TCIFLUSH);
        let _ = termios::tcsetattr(&tty, SetArg::TCSANOW, &orig);
    }
}
