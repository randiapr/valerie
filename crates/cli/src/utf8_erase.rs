// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Terminal UTF-8 erase (`IUTF8`) line-discipline guard for interactive CLI input on Linux/Android.

/// Ensures `IUTF8` is enabled on stdin while alive so backspacing multi-byte UTF-8 characters in
/// cooked terminal prompts erases full code points cleanly. No-op on macOS and Windows.
#[must_use]
pub fn ensure_terminal_utf8_erase() -> Utf8EraseGuard {
    imp::ensure()
}

pub struct Utf8EraseGuard {
    #[cfg(any(target_os = "android", target_os = "linux"))]
    fd: libc::c_int,
    #[cfg(any(target_os = "android", target_os = "linux"))]
    original: Option<libc::termios>,
}

#[cfg(any(target_os = "android", target_os = "linux"))]
impl Drop for Utf8EraseGuard {
    fn drop(&mut self) {
        let Some(original) = self.original.as_ref() else {
            return;
        };
        // SAFETY: `original` was initialized by a successful `tcgetattr` on `self.fd`.
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSANOW, original);
        }
    }
}

#[cfg(not(any(target_os = "android", target_os = "linux")))]
impl Drop for Utf8EraseGuard {
    fn drop(&mut self) {}
}

#[cfg(any(target_os = "android", target_os = "linux"))]
mod imp {
    use super::Utf8EraseGuard;

    pub(super) fn ensure() -> Utf8EraseGuard {
        let fd = libc::STDIN_FILENO;
        let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: `termios` points to valid uninitialized storage for `libc::termios`.
        if unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) } != 0 {
            return Utf8EraseGuard { fd, original: None };
        }
        // SAFETY: `tcgetattr` succeeded above and initialized the struct.
        let original = unsafe { termios.assume_init() };
        if original.c_iflag & libc::IUTF8 != 0 {
            return Utf8EraseGuard { fd, original: None };
        }
        let mut updated = original;
        updated.c_iflag |= libc::IUTF8;
        // SAFETY: `updated` is a valid initialized `libc::termios`.
        let rc = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &updated) };
        Utf8EraseGuard {
            fd,
            original: (rc == 0).then_some(original),
        }
    }
}

#[cfg(not(any(target_os = "android", target_os = "linux")))]
mod imp {
    use super::Utf8EraseGuard;

    pub(super) fn ensure() -> Utf8EraseGuard {
        Utf8EraseGuard {}
    }
}
