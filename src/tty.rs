//! Keep stray keypresses out of the progress display and the shell.

pub use imp::{no_echo, restore};

/// Restores the terminal when dropped.
pub struct NoEcho(());

impl Drop for NoEcho {
    fn drop(&mut self) {
        restore();
    }
}

/// Only ECHO is cleared: the terminal stays in canonical mode with signals
/// enabled, so ^C still arrives as SIGINT. Whatever was typed is discarded on
/// restore rather than spilling into the shell afterwards.
#[cfg(unix)]
mod imp {
    use std::fs::File;
    use std::sync::Mutex;

    use nix::sys::termios::{self, FlushArg, LocalFlags, SetArg, Termios};

    use super::NoEcho;

    static SAVED: Mutex<Option<(File, Termios)>> = Mutex::new(None);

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
}

/// A Windows console echoes input only while something is reading it, and
/// nothing does during a download, so there's no mode to change. Typed keys
/// still queue up for the shell, though, so drop them at the end.
#[cfg(windows)]
mod imp {
    use std::fs::File;
    use std::os::windows::io::AsRawHandle;
    use std::sync::Mutex;

    use windows_sys::Win32::System::Console::FlushConsoleInputBuffer;

    use super::NoEcho;

    static CONSOLE: Mutex<Option<File>> = Mutex::new(None);

    /// None if there's no console.
    pub fn no_echo() -> Option<NoEcho> {
        let con = File::options().read(true).write(true).open("CONIN$").ok()?;
        *CONSOLE.lock().unwrap() = Some(con);
        Some(NoEcho(()))
    }

    /// Discard what was typed. Safe to call more than once.
    pub fn restore() {
        if let Some(con) = CONSOLE.lock().unwrap().take() {
            // SAFETY: the handle is valid for as long as `con` is alive.
            unsafe { FlushConsoleInputBuffer(con.as_raw_handle()) };
        }
    }
}
