//! Protect the key with Windows Data Protection API under the current user.

use std::{io, ptr, slice};

use anyhow::{Context, Result, ensure};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    },
};
use zeroize::{Zeroize, Zeroizing};

pub(super) fn protect(bytes: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    transform(bytes, true).context("Windows で端末鍵を保護できなかった")
}

pub(super) fn unprotect(bytes: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    transform(bytes, false).context("この Windows ユーザーで端末鍵を復元できなかった")
}

fn transform(bytes: &[u8], encrypt: bool) -> Result<Zeroizing<Vec<u8>>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len().try_into()?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: Both calls treat input as read-only and run synchronously.
    // Output storage is supplied by DPAPI, optional arguments are unused.
    let ok = unsafe {
        if encrypt {
            CryptProtectData(
                &input,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if ok == 0 {
        return Err(io::Error::last_os_error().into());
    }
    ensure!(!output.pbData.is_null(), "Windows DPAPI の結果が空");
    // SAFETY: On success the caller owns this cbData-byte buffer. Copy it,
    // scrub its contents and release once with the documented allocator.
    unsafe {
        let source = slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let copy = Zeroizing::new(source.to_vec());
        source.zeroize();
        LocalFree(output.pbData.cast());
        Ok(copy)
    }
}
