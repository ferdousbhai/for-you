//! Random bytes from the kernel, and the two shapes Ghost writes them in.
const HEX: &[u8; 16] = b"0123456789abcdef";

pub(crate) fn bytes<const N: usize>() -> [u8; N] {
    let mut buffer = [0u8; N];
    #[cfg(target_os = "linux")]
    {
        let mut filled = 0;
        while filled < N {
            // SAFETY: `buffer[filled..]` is valid writable memory of length `N - filled`.
            let got = unsafe { libc::getrandom(buffer[filled..].as_mut_ptr().cast(), N - filled, 0) };
            if got < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                panic!("getrandom failed: {}", std::io::Error::last_os_error());
            }
            filled += got as usize;
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        for chunk in buffer.chunks_mut(256) {
            // SAFETY: `chunk` is valid writable memory of at most 256 bytes (`getentropy` limit).
            let rc = unsafe { libc::getentropy(chunk.as_mut_ptr().cast(), chunk.len()) };
            if rc != 0 {
                panic!("getentropy failed: {}", std::io::Error::last_os_error());
            }
        }
    }
    buffer
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize]);
        out.push(HEX[(byte & 0x0f) as usize]);
    }
    String::from_utf8(out).expect("ascii")
}

/// A random (version 4) UUID.
pub fn uuid() -> String {
    let mut b = bytes::<16>();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let mut out = [0u8; 36];
    let mut at = 0;
    for (index, &byte) in b.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            out[at] = b'-';
            at += 1;
        }
        out[at] = HEX[(byte >> 4) as usize];
        out[at + 1] = HEX[(byte & 0x0f) as usize];
        at += 2;
    }
    String::from_utf8(out.to_vec()).expect("ascii")
}
