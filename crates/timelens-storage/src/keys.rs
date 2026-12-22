//! The dataset's data key: made at random and kept on disk only under Windows
//! data protection, so only the same Windows user can read it.
use std::{
    fs, io,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};

use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::Cryptography::{
        BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom, CRYPT_INTEGER_BLOB,
        CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    },
};
use zeroize::Zeroizing;

use super::{Result, StorageError, staging::SideFile, wide};

pub(crate) const KEY_FILE: &str = "data-key.dpapi";

const KEY_MAGIC: &[u8; 8] = b"TLKEY\0\0\x01";

const KEY_BYTES: usize = 32;

const DPAPI_ENTROPY: &[u8] = b"Timelens local data key v1";

pub(crate) fn load_or_create_key(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    if path.exists() {
        return load_key(path);
    }

    let key = random_key()?;
    let content = key_file_content(&key)?;
    SideFile::create_new(new_key_path(path))?
        .write(&content)?
        .replace(path)?;
    Ok(key)
}

pub(crate) fn load_key(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    let bytes = fs::read(path)?;
    if bytes.len() < KEY_MAGIC.len() + size_of::<u32>() || &bytes[..KEY_MAGIC.len()] != KEY_MAGIC {
        return Err(StorageError::InvalidKeyFile);
    }
    let length_offset = KEY_MAGIC.len();
    let protected_length = u32::from_le_bytes(
        bytes[length_offset..length_offset + 4]
            .try_into()
            .map_err(|_| StorageError::InvalidKeyFile)?,
    ) as usize;
    let protected = &bytes[length_offset + 4..];
    if protected.len() != protected_length {
        return Err(StorageError::InvalidKeyFile);
    }
    let key = unprotect_data(protected)?;
    if key.len() != KEY_BYTES {
        return Err(StorageError::InvalidKeyFile);
    }
    Ok(Zeroizing::new(key))
}

pub(crate) fn random_key() -> Result<Zeroizing<Vec<u8>>> {
    let mut key = Zeroizing::new(vec![0_u8; KEY_BYTES]);
    // SAFETY: `key` is a live buffer and the length passed is exactly its size.
    let status = unsafe {
        BCryptGenRandom(
            null_mut(),
            key.as_mut_ptr(),
            key.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        return Err(StorageError::DataProtection(status));
    }
    Ok(key)
}

pub(crate) fn replace_key_file(path: &Path, key: &[u8]) -> Result<()> {
    let content = key_file_content(key)?;
    SideFile::create(new_key_path(path))?
        .write(&content)?
        .replace(path)
        .map_err(|error| StorageError::DataProtection(error.raw_os_error().unwrap_or_default()))
}

/// Where a key file is written before it takes effect.
fn new_key_path(path: &Path) -> PathBuf {
    path.with_extension(format!("dpapi.new.{}", std::process::id()))
}

fn key_file_content(key: &[u8]) -> Result<Vec<u8>> {
    let protected = protect_data(key)?;
    let mut content = KEY_MAGIC.to_vec();
    content.extend_from_slice(&(protected.len() as u32).to_le_bytes());
    content.extend_from_slice(&protected);
    Ok(content)
}

fn protect_data(plain: &[u8]) -> Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: plain.len() as u32,
        pbData: plain.as_ptr().cast_mut(),
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: DPAPI_ENTROPY.len() as u32,
        pbData: DPAPI_ENTROPY.as_ptr().cast_mut(),
    };
    let description = wide("Timelens local data key");
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input`, `entropy` and `description` point at buffers that outlive the call, the optional arguments are null, and `output` receives a LocalAlloc blob that `copy_local_blob` frees.
    if unsafe {
        CryptProtectData(
            &input,
            description.as_ptr(),
            &entropy,
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    } == 0
    {
        return Err(StorageError::DataProtection(last_os_error_code()));
    }
    copy_local_blob(output)
}

fn unprotect_data(protected: &[u8]) -> Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: protected.len() as u32,
        pbData: protected.as_ptr().cast_mut(),
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: DPAPI_ENTROPY.len() as u32,
        pbData: DPAPI_ENTROPY.as_ptr().cast_mut(),
    };
    let mut description = null_mut();
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` and `entropy` point at buffers that outlive the call, the optional arguments are null, and the description and `output` LocalAlloc buffers are freed below.
    if unsafe {
        CryptUnprotectData(
            &input,
            &mut description,
            &entropy,
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    } == 0
    {
        return Err(StorageError::DataProtection(last_os_error_code()));
    }
    if !description.is_null() {
        // SAFETY: DPAPI allocated `description` with LocalAlloc; it is freed once and not used afterwards.
        unsafe {
            LocalFree(description.cast());
        }
    }
    copy_local_blob(output)
}

/// The calling thread's last Windows error code, read right after a failed call.
fn last_os_error_code() -> i32 {
    io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or_default()
}

fn copy_local_blob(blob: CRYPT_INTEGER_BLOB) -> Result<Vec<u8>> {
    if blob.pbData.is_null() || blob.cbData == 0 {
        return Err(StorageError::InvalidKeyFile);
    }
    // SAFETY: DPAPI returned `cbData` bytes at the non-null `pbData`, which stay valid until the LocalFree below.
    let bytes = unsafe { std::slice::from_raw_parts(blob.pbData, blob.cbData as usize) }.to_vec();
    // SAFETY: DPAPI allocated `pbData` with LocalAlloc; the bytes were copied out above and the pointer is not used again.
    unsafe {
        LocalFree(blob.pbData.cast());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        faults::{fail_at, failed},
        fixtures::contains_bytes,
    };

    #[test]
    fn dpapi_round_trip_does_not_embed_the_plain_key() {
        let key = [0x5a_u8; KEY_BYTES];
        let protected = protect_data(&key).unwrap();
        assert!(!contains_bytes(&protected, &key));
        assert_eq!(unprotect_data(&protected).unwrap(), key);
    }

    #[test]
    fn an_interrupted_first_key_leaves_nothing_and_the_next_try_works() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(KEY_FILE);
        for point in ["side_file_written", "replace_file"] {
            fail_at(point);
            assert!(load_or_create_key(&path).is_err(), "{point}");
            assert!(failed(), "{point}");
            assert_eq!(
                fs::read_dir(directory.path()).unwrap().count(),
                0,
                "{point}"
            );
        }
        let key = load_or_create_key(&path).unwrap();
        assert_eq!(*load_key(&path).unwrap(), *key);
    }

    #[test]
    fn an_interrupted_key_change_keeps_the_old_key() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(KEY_FILE);
        let old = load_or_create_key(&path).unwrap();
        let new = random_key().unwrap();
        for point in ["side_file_written", "replace_file"] {
            fail_at(point);
            assert!(replace_key_file(&path, &new).is_err(), "{point}");
            assert!(failed(), "{point}");
            assert_eq!(*load_key(&path).unwrap(), *old, "{point}");
            assert!(!new_key_path(&path).exists(), "{point}");
        }
        replace_key_file(&path, &new).unwrap();
        assert_eq!(*load_key(&path).unwrap(), *new);
    }
}
