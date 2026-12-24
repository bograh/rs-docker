//! Terminal helpers: raw mode for `-t`, window size, tty detection.
use std::io;
use std::os::fd::RawFd;

/// Puts a terminal into raw mode; the original settings come back on drop.
pub struct RawMode {
    fd: RawFd,
    saved: libc::termios,
}

impl RawMode {
    pub fn enable(fd: RawFd) -> io::Result<Self> {
        // SAFETY: `termios` is a plain C struct for which all-zero bytes are valid; it is
        // fully overwritten by `tcgetattr` before use.
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `saved` is a valid, writable termios; a bad fd only yields an error.
        if unsafe { libc::tcgetattr(fd, &mut saved) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut raw = saved;
        // SAFETY: `raw` is a valid termios.
        unsafe { libc::cfmakeraw(&mut raw) };
        // SAFETY: `raw` is a valid termios; a bad fd only yields an error.
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd, saved })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        // SAFETY: `saved` is the termios `tcgetattr` returned for this fd. Errors are
        // ignored: there is nothing to do about a terminal that went away.
        unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &self.saved) };
    }
}

/// `(rows, cols)` of the terminal on `fd`, if it is one with a non-zero size.
pub fn window_size(fd: RawFd) -> Option<(u16, u16)> {
    // SAFETY: `winsize` is a plain C struct; all-zero is valid and `TIOCGWINSZ` fills it.
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: `ws` is a valid, writable winsize, which is what `TIOCGWINSZ` writes to.
    let r = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
    (r == 0 && ws.ws_row > 0 && ws.ws_col > 0).then_some((ws.ws_row, ws.ws_col))
}

pub fn is_tty(fd: RawFd) -> bool {
    // SAFETY: `isatty` only inspects the fd.
    unsafe { libc::isatty(fd) == 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_tty_false_for_pipe() {
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for the two descriptors `pipe` writes.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        assert!(!is_tty(fds[0]));
        assert!(window_size(fds[0]).is_none());
        assert!(RawMode::enable(fds[0]).is_err());
        // SAFETY: closing the descriptors created above.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }
}
