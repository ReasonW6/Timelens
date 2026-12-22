//! Windows data protection (DPAPI) for the current user, the one place that
//! calls it. What comes out decrypted is a key or a policy, so it is wiped both
//! where Windows put it and, once dropped, where it was copied to.
use std::{
    io,
    ptr::{null, null_mut},
};

use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    },
};
use zeroize::{Zeroize, Zeroizing};

/// Encrypt `plain` so that only the current Windows user can read it, and only
/// with the same `entropy`. `description` is stored beside it unencrypted.
pub fn protect(plain: &[u8], description: Option<&str>, entropy: &[u8]) -> io::Result<Vec<u8>> {
    let description = description.map(|text| {
        text.encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>()
    });
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: The input and entropy blobs and the NUL-terminated description point at buffers that outlive the call, the other optional arguments are null, and `output` receives a LocalAlloc blob that `take` frees.
    let done = unsafe {
        CryptProtectData(
            &blob(plain),
            description.as_ref().map_or(null(), |text| text.as_ptr()),
            &blob(entropy),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if done == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(std::mem::take(&mut *take(output)))
}

/// Decrypt what [`protect`] made with the same `entropy`.
pub fn unprotect(protected: &[u8], entropy: &[u8]) -> io::Result<Zeroizing<Vec<u8>>> {
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: The input and entropy blobs point at buffers that outlive the call, the optional arguments are null (no description is asked for), and `output` receives a LocalAlloc blob that `take` wipes and frees.
    let done = unsafe {
        CryptUnprotectData(
            &blob(protected),
            null_mut(),
            &blob(entropy),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if done == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(take(output))
}

fn blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr().cast_mut(),
    }
}

/// Copy out what DPAPI allocated, then wipe and free it.
fn take(output: CRYPT_INTEGER_BLOB) -> Zeroizing<Vec<u8>> {
    if output.pbData.is_null() {
        return Zeroizing::new(Vec::new());
    }
    // SAFETY: DPAPI succeeded and returned `cbData` writable bytes at the non-null `pbData`, which nothing else refers to until the LocalFree below.
    let bytes = unsafe { std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize) };
    let copy = Zeroizing::new(bytes.to_vec());
    bytes.zeroize();
    // SAFETY: DPAPI allocated `pbData` with LocalAlloc; it is freed once and not used again.
    unsafe {
        LocalFree(output.pbData.cast());
    }
    copy
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_same_entropy_reads_it_back() {
        let plain = b"a private marker that must not show";
        for description in [None, Some("Timelens test")] {
            let protected = protect(plain, description, b"one").unwrap();
            assert!(!protected.windows(plain.len()).any(|part| part == plain));
            assert_eq!(*unprotect(&protected, b"one").unwrap(), plain);
            let error = unprotect(&protected, b"two").unwrap_err();
            assert!(error.raw_os_error().is_some());
        }
        assert!(unprotect(b"not protected data", b"one").is_err());
    }
}
