//! One stop signal shared by everything a turn or a request started: a flag
//! to poll, a wait that ends early, and callbacks that end what blocks (a
//! process group, a socket).
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Non-blocking wakeup descriptor (`eventfd` on Linux, self-pipe elsewhere) used to wake blocking
/// `poll()` loops immediately without timers.
#[cfg(target_os = "linux")]
pub(crate) struct WakeFd(OwnedFd);

#[cfg(target_os = "linux")]
impl WakeFd {
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: `eventfd` returns a fresh file descriptor or -1 on error.
        let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a valid owned file descriptor just returned by `eventfd`.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(raw) }))
    }

    pub(crate) fn wake(&self) {
        let one: u64 = 1;
        // SAFETY: `self.0` is an open eventfd and `one` points to 8 readable bytes.
        let _ = unsafe { libc::write(self.0.as_raw_fd(), (&raw const one).cast(), size_of::<u64>()) };
    }

    pub(crate) fn drain(&self) {
        let mut count: u64 = 0;
        // SAFETY: `self.0` is an open non-blocking eventfd and `count` holds 8 writable bytes.
        let _ = unsafe { libc::read(self.0.as_raw_fd(), (&raw mut count).cast(), size_of::<u64>()) };
    }

    pub(crate) fn as_raw_fd(&self) -> libc::c_int {
        self.0.as_raw_fd()
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) struct WakeFd {
    read: OwnedFd,
    write: OwnedFd,
}

#[cfg(not(target_os = "linux"))]
impl WakeFd {
    pub(crate) fn new() -> io::Result<Self> {
        let mut ends = [0 as libc::c_int; 2];
        // SAFETY: creating a fresh OS pipe and wrapping both descriptors in `OwnedFd`.
        unsafe {
            if libc::pipe(ends.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            for fd in ends {
                let fd_flags = libc::fcntl(fd, libc::F_GETFD);
                if fd_flags >= 0 {
                    let _ = libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
                }
                let fl = libc::fcntl(fd, libc::F_GETFL);
                if fl >= 0 {
                    let _ = libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                }
            }
            Ok(Self { read: OwnedFd::from_raw_fd(ends[0]), write: OwnedFd::from_raw_fd(ends[1]) })
        }
    }

    pub(crate) fn wake(&self) {
        let one: u8 = 1;
        // SAFETY: `self.write` is an open non-blocking pipe write end.
        let _ = unsafe { libc::write(self.write.as_raw_fd(), (&raw const one).cast(), 1) };
    }

    pub(crate) fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: `self.read` is an open non-blocking pipe read end.
            let n = unsafe { libc::read(self.read.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }

    pub(crate) fn as_raw_fd(&self) -> libc::c_int {
        self.read.as_raw_fd()
    }
}

type Callback = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct State {
    aborted: bool,
    next: u64,
    callbacks: Vec<(u64, Callback)>,
}

#[derive(Default)]
struct Inner {
    aborted: AtomicBool,
    state: Mutex<State>,
    wake: Condvar,
}

#[derive(Clone, Default)]
pub struct Abort {
    inner: Arc<Inner>,
}

/// Unregisters its callback when dropped.
pub(crate) struct AbortGuard {
    abort: Abort,
    id: u64,
}

impl Drop for AbortGuard {
    fn drop(&mut self) {
        let mut state = self.abort.inner.state.lock().unwrap();
        state.callbacks.retain(|(id, _)| *id != self.id);
    }
}

impl Abort {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_aborted(&self) -> bool {
        self.inner.aborted.load(Ordering::Acquire)
    }

    /// Set the flag once, wake every waiter, and run each registered callback.
    pub fn abort(&self) {
        let callbacks = {
            let mut state = self.inner.state.lock().unwrap();
            if state.aborted {
                return;
            }
            state.aborted = true;
            self.inner.aborted.store(true, Ordering::Release);
            std::mem::take(&mut state.callbacks)
        };
        self.inner.wake.notify_all();
        for (_, callback) in callbacks {
            callback();
        }
    }

    /// Run `callback` on abort, at once when already aborted. Dropping the
    /// guard withdraws it.
    pub(crate) fn on_abort(&self, callback: impl FnOnce() + Send + 'static) -> AbortGuard {
        let mut state = self.inner.state.lock().unwrap();
        let id = state.next;
        state.next += 1;
        if state.aborted {
            drop(state);
            callback();
        } else {
            state.callbacks.push((id, Box::new(callback)));
        }
        AbortGuard { abort: self.clone(), id }
    }

    /// A signal that aborts when this one does, and can be aborted alone.
    pub(crate) fn child(&self) -> (Abort, AbortGuard) {
        let child = Abort::new();
        let linked = child.clone();
        let guard = self.on_abort(move || linked.abort());
        (child, guard)
    }

    /// An `eventfd` that becomes readable as soon as this signal aborts (or immediately if already aborted).
    #[cfg(target_os = "linux")]
    pub(crate) fn wake_fd(&self) -> io::Result<(Arc<WakeFd>, AbortGuard)> {
        let wake = Arc::new(WakeFd::new()?);
        let trigger = wake.clone();
        let guard = self.on_abort(move || trigger.wake());
        Ok((wake, guard))
    }

    /// Sleep up to `duration`; true when aborted before or during it.
    pub(crate) fn wait(&self, duration: Duration) -> bool {
        if self.is_aborted() {
            return true;
        }
        let state = self.inner.state.lock().unwrap();
        let (state, _) = self.inner.wake.wait_timeout_while(state, duration, |state| !state.aborted).unwrap();
        state.aborted
    }
}
