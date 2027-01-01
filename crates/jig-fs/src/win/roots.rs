//! The root certificates of Windows. There is no bundle file here: they are in the system store.

use std::io;

use windows_sys::Win32::Security::Cryptography as crypt;

/// The certificates of the `ROOT` store, each in DER. Windows may add a root the first time one of
/// its own programs needs it, so a new system can lack some.
pub fn system_roots() -> io::Result<Vec<Vec<u8>>> {
    let name: [u16; 5] = [b'R' as u16, b'O' as u16, b'O' as u16, b'T' as u16, 0];
    let mut roots = Vec::new();
    // SAFETY: a NUL-terminated name; the store is closed below. Each context is valid until the next
    // call, which frees it, and its bytes are copied before that.
    unsafe {
        let store = crypt::CertOpenSystemStoreW(0, name.as_ptr());
        if store.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut context = std::ptr::null::<crypt::CERT_CONTEXT>();
        loop {
            context = crypt::CertEnumCertificatesInStore(store, context);
            if context.is_null() {
                break;
            }
            let c = &*context;
            roots.push(
                std::slice::from_raw_parts(c.pbCertEncoded, c.cbCertEncoded as usize).to_vec(),
            );
        }
        crypt::CertCloseStore(store, 0);
    }
    Ok(roots)
}
