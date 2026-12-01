//! Hashing, random file names and the AES-GCM sealing of snapshot images, through
//! Windows CNG.

use std::{
    ffi::c_void,
    ptr::{null, null_mut},
};

use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_AES_ALGORITHM, BCRYPT_ALG_HANDLE, BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO,
    BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION, BCRYPT_CHAINING_MODE, BCRYPT_KEY_HANDLE,
    BCRYPT_SHA256_ALGORITHM, BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptCloseAlgorithmProvider,
    BCryptDecrypt, BCryptDestroyKey, BCryptEncrypt, BCryptGenRandom, BCryptGenerateSymmetricKey,
    BCryptHash, BCryptOpenAlgorithmProvider, BCryptSetProperty,
};

use super::{Result, StorageError};

const SNAPSHOT_MAGIC: &[u8; 8] = b"TLSNAP\0\x01";
const SNAPSHOT_NONCE_BYTES: usize = 12;
const SNAPSHOT_TAG_BYTES: usize = 16;

pub(crate) fn random_snapshot_file_name() -> Result<String> {
    let mut random = [0_u8; 16];
    // SAFETY: `random` is a live stack buffer and the length passed is exactly its size.
    let status = unsafe {
        BCryptGenRandom(
            null_mut(),
            random.as_mut_ptr(),
            random.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    nt_success(status, "snapshot file-name generation")?;
    Ok(format!("{}.tlsnap", hex::encode(random)))
}

pub(crate) fn sha256(bytes: &[u8]) -> Result<[u8; 32]> {
    // Checked before the provider opens so that an oversized input cannot leak the handle.
    let length = u32::try_from(bytes.len())
        .map_err(|_| StorageError::Integrity("snapshot is too large to hash".to_owned()))?;
    let mut algorithm: BCRYPT_ALG_HANDLE = null_mut();
    // SAFETY: `algorithm` is a valid out pointer, the algorithm id is a static wide string, and a null implementation name selects the default provider.
    let status =
        unsafe { BCryptOpenAlgorithmProvider(&mut algorithm, BCRYPT_SHA256_ALGORITHM, null(), 0) };
    nt_success(status, "snapshot SHA-256 provider open")?;
    let mut output = [0_u8; 32];
    // SAFETY: `algorithm` was opened above; the input and output slices outlive the call and their lengths are passed alongside the pointers.
    let status = unsafe {
        BCryptHash(
            algorithm,
            null(),
            0,
            bytes.as_ptr(),
            length,
            output.as_mut_ptr(),
            output.len() as u32,
        )
    };
    // SAFETY: `algorithm` was opened above and is not used after this call.
    unsafe {
        BCryptCloseAlgorithmProvider(algorithm, 0);
    }
    nt_success(status, "snapshot SHA-256")?;
    Ok(output)
}

pub(crate) fn encrypt_snapshot(key: &[u8], plain: &[u8], hash: &[u8; 32]) -> Result<Vec<u8>> {
    let mut nonce = [0_u8; SNAPSHOT_NONCE_BYTES];
    // SAFETY: `nonce` is a live stack buffer and the length passed is exactly its size.
    let status = unsafe {
        BCryptGenRandom(
            null_mut(),
            nonce.as_mut_ptr(),
            nonce.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    nt_success(status, "snapshot nonce generation")?;
    let mut tag = [0_u8; SNAPSHOT_TAG_BYTES];
    let cipher = aes_gcm(key, plain, hash, &mut nonce, &mut tag, true)?;
    let mut output = Vec::with_capacity(
        SNAPSHOT_MAGIC.len() + SNAPSHOT_NONCE_BYTES + SNAPSHOT_TAG_BYTES + cipher.len(),
    );
    output.extend_from_slice(SNAPSHOT_MAGIC);
    output.extend_from_slice(&nonce);
    output.extend_from_slice(&tag);
    output.extend_from_slice(&cipher);
    Ok(output)
}

pub(crate) fn decrypt_snapshot(key: &[u8], encrypted: &[u8], hash: &[u8; 32]) -> Result<Vec<u8>> {
    let header = SNAPSHOT_MAGIC.len() + SNAPSHOT_NONCE_BYTES + SNAPSHOT_TAG_BYTES;
    if encrypted.len() <= header || &encrypted[..SNAPSHOT_MAGIC.len()] != SNAPSHOT_MAGIC {
        return Err(StorageError::Integrity(
            "snapshot encrypted file header is invalid".to_owned(),
        ));
    }
    let mut nonce = [0_u8; SNAPSHOT_NONCE_BYTES];
    nonce.copy_from_slice(
        &encrypted[SNAPSHOT_MAGIC.len()..SNAPSHOT_MAGIC.len() + SNAPSHOT_NONCE_BYTES],
    );
    let mut tag = [0_u8; SNAPSHOT_TAG_BYTES];
    tag.copy_from_slice(&encrypted[SNAPSHOT_MAGIC.len() + SNAPSHOT_NONCE_BYTES..header]);
    aes_gcm(key, &encrypted[header..], hash, &mut nonce, &mut tag, false)
}

fn aes_gcm(
    key_bytes: &[u8],
    input: &[u8],
    hash: &[u8; 32],
    nonce: &mut [u8; SNAPSHOT_NONCE_BYTES],
    tag: &mut [u8; SNAPSHOT_TAG_BYTES],
    encrypting: bool,
) -> Result<Vec<u8>> {
    if key_bytes.len() != 32 || input.len() > u32::MAX as usize {
        return Err(StorageError::Integrity(
            "snapshot encryption input is invalid".to_owned(),
        ));
    }
    let mut algorithm: BCRYPT_ALG_HANDLE = null_mut();
    // SAFETY: `algorithm` is a valid out pointer, the algorithm id is a static wide string, and a null implementation name selects the default provider.
    let status =
        unsafe { BCryptOpenAlgorithmProvider(&mut algorithm, BCRYPT_AES_ALGORITHM, null(), 0) };
    nt_success(status, "snapshot AES provider open")?;
    let mode = "ChainingModeGCM\0".encode_utf16().collect::<Vec<_>>();
    // SAFETY: `algorithm` is open, and `mode` is a NUL-terminated UTF-16 buffer whose byte length is passed.
    let status = unsafe {
        BCryptSetProperty(
            algorithm.cast(),
            BCRYPT_CHAINING_MODE,
            mode.as_ptr().cast(),
            (mode.len() * 2) as u32,
            0,
        )
    };
    if let Err(error) = nt_success(status, "snapshot AES-GCM mode") {
        // SAFETY: `algorithm` is open and this error path returns without using it again.
        unsafe {
            BCryptCloseAlgorithmProvider(algorithm, 0);
        }
        return Err(error);
    }
    let mut key: BCRYPT_KEY_HANDLE = null_mut();
    // SAFETY: `algorithm` is open, `key` is a valid out pointer, a null key object asks CNG to allocate it, and the key bytes outlive the call.
    let status = unsafe {
        BCryptGenerateSymmetricKey(
            algorithm,
            &mut key,
            null_mut(),
            0,
            key_bytes.as_ptr(),
            key_bytes.len() as u32,
            0,
        )
    };
    if let Err(error) = nt_success(status, "snapshot AES key import") {
        // SAFETY: `algorithm` is open and this error path returns without using it again.
        unsafe {
            BCryptCloseAlgorithmProvider(algorithm, 0);
        }
        return Err(error);
    }
    let mut aad = Vec::with_capacity(SNAPSHOT_MAGIC.len() + hash.len());
    aad.extend_from_slice(SNAPSHOT_MAGIC);
    aad.extend_from_slice(hash);
    let mut auth = BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO {
        cbSize: std::mem::size_of::<BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO>() as u32,
        dwInfoVersion: BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO_VERSION,
        pbNonce: nonce.as_mut_ptr(),
        cbNonce: nonce.len() as u32,
        pbAuthData: aad.as_mut_ptr(),
        cbAuthData: aad.len() as u32,
        pbTag: tag.as_mut_ptr(),
        cbTag: tag.len() as u32,
        ..Default::default()
    };
    let mut output = vec![0_u8; input.len()];
    let mut output_bytes = 0_u32;
    let status = if encrypting {
        // SAFETY: `key` is a live AES-GCM key; `auth` points at the nonce, AAD and tag buffers, which all outlive the call, and `output` is as long as `input`, as GCM requires.
        unsafe {
            BCryptEncrypt(
                key,
                input.as_ptr(),
                input.len() as u32,
                (&mut auth as *mut BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO).cast::<c_void>(),
                null_mut(),
                0,
                output.as_mut_ptr(),
                output.len() as u32,
                &mut output_bytes,
                0,
            )
        }
    } else {
        // SAFETY: `key` is a live AES-GCM key; `auth` points at the nonce, AAD and tag buffers, which all outlive the call, and `output` is as long as `input`, as GCM requires.
        unsafe {
            BCryptDecrypt(
                key,
                input.as_ptr(),
                input.len() as u32,
                (&mut auth as *mut BCRYPT_AUTHENTICATED_CIPHER_MODE_INFO).cast::<c_void>(),
                null_mut(),
                0,
                output.as_mut_ptr(),
                output.len() as u32,
                &mut output_bytes,
                0,
            )
        }
    };
    // SAFETY: Both handles were created above, are released exactly once here and are not used afterwards.
    unsafe {
        BCryptDestroyKey(key);
        BCryptCloseAlgorithmProvider(algorithm, 0);
    }
    nt_success(
        status,
        if encrypting {
            "snapshot encryption"
        } else {
            "snapshot decryption"
        },
    )?;
    output.truncate(output_bytes as usize);
    Ok(output)
}

fn nt_success(status: i32, operation: &str) -> Result<()> {
    if status < 0 {
        Err(StorageError::Integrity(format!(
            "{operation} failed with NTSTATUS {status:#010x}"
        )))
    } else {
        Ok(())
    }
}
