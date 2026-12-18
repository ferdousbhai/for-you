//! TLS to a ghost on another machine, by the system's libcurl: it connects,
//! verifies the certificate against the system's trust store and the name
//! asked for, and from then on carries bytes; the HTTP over them is `http`'s.
//!
//! libcurl and not a TLS library of Ghost's own, because every machine with
//! Ghost has it (the package depends on `curl`), and not the system's OpenSSL
//! directly, because Omarchy builds a package once and installs it where
//! OpenSSL is another major version: `libcurl.so.4` and its symbols are the
//! same on both, whichever OpenSSL it was built with.
use crate::abort::Abort;
use std::ffi::{CStr, CString, c_char, c_int, c_long, c_void};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::path::Path;
use std::sync::{Mutex, Once};
use std::time::Duration;

#[repr(C)]
struct Easy {
    _opaque: [u8; 0],
}

#[link(name = "curl")]
unsafe extern "C" {
    fn curl_global_init(flags: c_long) -> c_int;
    fn curl_easy_init() -> *mut Easy;
    fn curl_easy_setopt(easy: *mut Easy, option: c_int, ...) -> c_int;
    fn curl_easy_perform(easy: *mut Easy) -> c_int;
    fn curl_easy_getinfo(easy: *mut Easy, info: c_int, ...) -> c_int;
    fn curl_easy_recv(easy: *mut Easy, buffer: *mut c_void, length: usize, received: *mut usize) -> c_int;
    fn curl_easy_send(easy: *mut Easy, buffer: *const c_void, length: usize, sent: *mut usize) -> c_int;
    fn curl_easy_cleanup(easy: *mut Easy);
    fn curl_easy_strerror(code: c_int) -> *const c_char;
}

// From curl/curl.h, which names them for good: a number there is never reused.
const GLOBAL_DEFAULT: c_long = 3;
const OPT_NOPROGRESS: c_int = 43;
const OPT_HTTP_VERSION: c_int = 84;
const OPT_NOSIGNAL: c_int = 99;
const OPT_CONNECT_ONLY: c_int = 141;
const OPT_CONNECTTIMEOUT_MS: c_int = 156;
const OPT_URL: c_int = 10002;
const OPT_ERRORBUFFER: c_int = 10010;
const OPT_XFERINFODATA: c_int = 10057;
const OPT_CAINFO: c_int = 10065;
const OPT_XFERINFOFUNCTION: c_int = 20219;
const INFO_ACTIVESOCKET: c_int = 0x500000 + 44;
const HTTP_VERSION_1_1: c_long = 2;
const E_OK: c_int = 0;
const E_OPERATION_TIMEDOUT: c_int = 28;
const E_AGAIN: c_int = 81;
const ERROR_SIZE: usize = 256;

/// A connection libcurl made and holds: TLS over a socket, read and written as bytes.
pub(crate) struct Stream {
    easy: *mut Easy,
    /// libcurl's own account of what went wrong, which says more than its code.
    said: Box<[c_char; ERROR_SIZE]>,
    /// The socket libcurl holds, once more: to wait on, and to shut down from another thread.
    socket: Option<TcpStream>,
    /// How long a read may wait for bytes.
    patience: Mutex<Option<Duration>>,
}

// The handle is used by whichever one thread holds the stream mutably; a shared
// reference reaches only the socket and the patience.
unsafe impl Send for Stream {}
unsafe impl Sync for Stream {}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe { curl_easy_cleanup(self.easy) }
    }
}

/// Asked by libcurl while it connects: anything but zero ends the attempt.
extern "C" fn aborted(abort: *mut c_void, _: i64, _: i64, _: i64, _: i64) -> c_int {
    // The pointer is `connect`'s own borrow of the signal, alive for the whole of `curl_easy_perform`.
    c_int::from(unsafe { &*abort.cast::<Abort>() }.is_aborted())
}

/// Connect to `host` over TLS, verified; `authority`, a file of certificates, replaces the system's trust store
/// (a test's own certificate). `timeout` bounds the connecting, the handshake with it, and then each read.
pub(crate) fn connect(host: &str, port: u16, timeout: Option<Duration>, abort: Option<&Abort>, authority: Option<&Path>) -> io::Result<Stream> {
    static INIT: Once = Once::new();
    INIT.call_once(|| unsafe {
        curl_global_init(GLOBAL_DEFAULT);
    });
    let easy = unsafe { curl_easy_init() };
    if easy.is_null() {
        return Err(io::Error::other("TLS is unavailable: libcurl gave no handle"));
    }
    let mut stream = Stream { easy, said: Box::new([0; ERROR_SIZE]), socket: None, patience: Mutex::new(timeout) };
    let text = |text: String| CString::new(text).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "an address with a NUL in it"));
    // An IPv6 address is bracketed in a URL.
    let url = text(if host.contains(':') { format!("https://[{host}]:{port}/") } else { format!("https://{host}:{port}/") })?;
    // No timeout is libcurl's zero, which it reads as its own five minutes.
    let milliseconds = timeout.map_or(0, |timeout| c_long::try_from(timeout.as_millis().max(1)).unwrap_or(c_long::MAX));
    // libcurl copies a string it is given; the error buffer it writes to, so it lives in the stream.
    unsafe {
        curl_easy_setopt(easy, OPT_ERRORBUFFER, stream.said.as_mut_ptr());
        curl_easy_setopt(easy, OPT_URL, url.as_ptr());
        // Connect, shake hands and stop: the bytes after that are ours.
        curl_easy_setopt(easy, OPT_CONNECT_ONLY, 1 as c_long);
        // HTTP/1.1 is what `http` speaks over these bytes, so it is all the handshake offers: where HTTP/2 was
        // agreed on instead (Tailscale Serve offers both), libcurl read the answer as HTTP/2 frames and crashed.
        curl_easy_setopt(easy, OPT_HTTP_VERSION, HTTP_VERSION_1_1);
        // Signals are the process's, not a library's: several threads connect.
        curl_easy_setopt(easy, OPT_NOSIGNAL, 1 as c_long);
        curl_easy_setopt(easy, OPT_CONNECTTIMEOUT_MS, milliseconds);
        if let Some(authority) = authority {
            curl_easy_setopt(easy, OPT_CAINFO, text(authority.to_string_lossy().into_owned())?.as_ptr());
        }
        if let Some(abort) = abort {
            curl_easy_setopt(easy, OPT_XFERINFOFUNCTION, aborted as extern "C" fn(*mut c_void, i64, i64, i64, i64) -> c_int);
            curl_easy_setopt(easy, OPT_XFERINFODATA, std::ptr::from_ref(abort));
            curl_easy_setopt(easy, OPT_NOPROGRESS, 0 as c_long);
        }
    }
    // Disarm the borrowed abort callback before returning, so `easy` never keeps a dangling pointer to `abort`.
    struct ClearProgress(*mut Easy);
    impl Drop for ClearProgress {
        fn drop(&mut self) {
            unsafe {
                curl_easy_setopt(self.0, OPT_NOPROGRESS, 1 as c_long);
                curl_easy_setopt(self.0, OPT_XFERINFOFUNCTION, std::ptr::null::<c_void>());
                curl_easy_setopt(self.0, OPT_XFERINFODATA, std::ptr::null::<c_void>());
            }
        }
    }
    let _clear = abort.map(|_| ClearProgress(easy));
    match unsafe { curl_easy_perform(easy) } {
        E_OK => {}
        code => return Err(stream.error(code)),
    }
    drop(_clear);
    let mut descriptor: c_int = -1;
    let code = unsafe { curl_easy_getinfo(easy, INFO_ACTIVESOCKET, &raw mut descriptor) };
    if code != E_OK || descriptor < 0 {
        return Err(io::Error::other("TLS is unavailable: libcurl kept no socket"));
    }
    // A second descriptor of the same socket, ours to close: libcurl closes its own.
    stream.socket = Some(TcpStream::from(unsafe { BorrowedFd::borrow_raw(descriptor) }.try_clone_to_owned()?));
    Ok(stream)
}

impl Stream {
    /// The socket under the TLS: shutting it down ends a read in progress.
    pub(crate) fn socket(&self) -> &TcpStream {
        self.socket.as_ref().expect("a connected stream has its socket")
    }

    /// Change how long a read may wait for bytes; None waits for ever.
    pub(crate) fn set_read_timeout(&self, timeout: Option<Duration>) {
        *self.patience.lock().unwrap() = timeout;
    }

    /// What libcurl said of `code`, as the error of a read, a write or a connection.
    fn error(&self, code: c_int) -> io::Error {
        let said = unsafe { CStr::from_ptr(self.said.as_ptr()) }.to_string_lossy();
        let said = match said.trim() {
            "" => unsafe { CStr::from_ptr(curl_easy_strerror(code)) }.to_string_lossy().into_owned(),
            said => said.to_string(),
        };
        io::Error::new(if code == E_OPERATION_TIMEDOUT { io::ErrorKind::TimedOut } else { io::ErrorKind::Other }, said)
    }

    /// Wait until the socket can be read (or written), as long as a read may wait.
    fn wait(&self, events: libc::c_short) -> io::Result<()> {
        let patience = *self.patience.lock().unwrap();
        let milliseconds = patience.map_or(-1, |patience| c_int::try_from(patience.as_millis().max(1)).unwrap_or(c_int::MAX));
        let mut waiting = libc::pollfd { fd: self.socket().as_raw_fd(), events, revents: 0 };
        loop {
            match unsafe { libc::poll(&raw mut waiting, 1, milliseconds) } {
                // As a socket's own read timeout says it.
                0 => return Err(io::Error::new(io::ErrorKind::WouldBlock, "timed out")),
                -1 => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
                _ => return Ok(()),
            }
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        loop {
            let mut received = 0;
            self.said[0] = 0;
            // Asked before waiting: TLS may hold bytes the socket no longer shows.
            match unsafe { curl_easy_recv(self.easy, buffer.as_mut_ptr().cast(), buffer.len(), &raw mut received) } {
                E_OK => return Ok(received),
                E_AGAIN => self.wait(libc::POLLIN)?,
                code => return Err(self.error(code)),
            }
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        loop {
            let mut sent = 0;
            self.said[0] = 0;
            match unsafe { curl_easy_send(self.easy, buffer.as_ptr().cast(), buffer.len(), &raw mut sent) } {
                E_OK => return Ok(sent),
                E_AGAIN => self.wait(libc::POLLOUT)?,
                code => return Err(self.error(code)),
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
