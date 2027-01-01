//! OS-backed secret storage for the Bluesky app password.
//!
//! On Windows, secrets are stored as generic credentials in **Windows Credential Manager**
//! via `advapi32.dll` (`CredWriteW` / `CredReadW` / `CredDeleteW`) with zero extra crates.
//! On other platforms, passwords come from `BSKY_APP_PASSWORD`.

/// Whether this platform has a built-in OS credential store backend wired up.
pub fn is_supported() -> bool {
    cfg!(windows)
}

/// Human-readable name of the credential storage backend on this platform.
pub fn backend_name() -> &'static str {
    if cfg!(windows) {
        "Windows Credential Manager"
    } else {
        "environment variables only"
    }
}

/// Normalizes a Bluesky handle for use as a credential key.
pub fn normalize_handle(handle: &str) -> String {
    handle.trim().trim_start_matches('@').to_ascii_lowercase()
}

/// Credential Manager target name for `handle`.
pub fn target_name(handle: &str) -> String {
    format!("rsbsky:{}", normalize_handle(handle))
}

/// Reads the stored app password for `handle`, or `Ok(None)` when absent.
pub fn get_password(handle: &str) -> Result<Option<String>, String> {
    #[cfg(windows)]
    {
        let normalized = normalize_handle(handle);
        if normalized.is_empty() {
            return Ok(None);
        }
        imp::read_target(&format!("rsbsky:{normalized}"))
    }
    #[cfg(not(windows))]
    {
        let _ = handle;
        Ok(None)
    }
}

/// Stores `password` for `handle` in the OS credential store.
pub fn set_password(handle: &str, password: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        let normalized = normalize_handle(handle);
        if normalized.is_empty() {
            return Err("handle must not be empty".into());
        }
        imp::write_target(&format!("rsbsky:{normalized}"), &normalized, password)
    }
    #[cfg(not(windows))]
    {
        let _ = (handle, password);
        Err(
            "storing passwords in the OS credential store is currently supported on Windows; \
             set BSKY_APP_PASSWORD in your environment"
                .into(),
        )
    }
}

/// Deletes the stored app password for `handle`. Returns `Ok(true)` if an entry was removed.
pub fn delete_password(handle: &str) -> Result<bool, String> {
    #[cfg(windows)]
    {
        let normalized = normalize_handle(handle);
        if normalized.is_empty() {
            return Ok(false);
        }
        imp::delete_target(&format!("rsbsky:{normalized}"))
    }
    #[cfg(not(windows))]
    {
        let _ = handle;
        Ok(false)
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::ptr;

    const CRED_TYPE_GENERIC: u32 = 1;
    const CRED_PERSIST_LOCAL_MACHINE: u32 = 2;
    const ERROR_NOT_FOUND: i32 = 1168;
    const CRED_MAX_CREDENTIAL_BLOB_SIZE: usize = 2560;

    #[repr(C)]
    struct FileTime {
        low_date_time: u32,
        high_date_time: u32,
    }

    #[repr(C)]
    struct CredentialW {
        flags: u32,
        cred_type: u32,
        target_name: *mut u16,
        comment: *mut u16,
        last_written: FileTime,
        credential_blob_size: u32,
        credential_blob: *mut u8,
        persist: u32,
        attribute_count: u32,
        attributes: *mut c_void,
        target_alias: *mut u16,
        user_name: *mut u16,
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn CredWriteW(credential: *const CredentialW, flags: u32) -> i32;
        fn CredReadW(
            target_name: *const u16,
            cred_type: u32,
            flags: u32,
            credential: *mut *mut CredentialW,
        ) -> i32;
        fn CredDeleteW(target_name: *const u16, cred_type: u32, flags: u32) -> i32;
        fn CredFree(buffer: *mut c_void);
    }

    /// Calls `CredFree` when dropped.
    struct CredGuard(*mut CredentialW);

    impl Drop for CredGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `CredReadW` and has not been freed yet.
                unsafe { CredFree(self.0.cast()) };
            }
        }
    }

    fn to_wide_z(s: &str, label: &str) -> Result<Vec<u16>, String> {
        if s.contains('\0') {
            return Err(format!("{label} must not contain NUL characters"));
        }
        Ok(s.encode_utf16().chain(std::iter::once(0)).collect())
    }

    fn decode_blob(bytes: &[u8]) -> String {
        if bytes.len().is_multiple_of(2) {
            let mut units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            while units.last() == Some(&0) {
                units.pop();
            }
            if let Ok(s) = String::from_utf16(&units) {
                return s;
            }
        }
        String::from_utf8_lossy(bytes).into_owned()
    }

    pub(crate) fn write_target(target: &str, user: &str, password: &str) -> Result<(), String> {
        if target.is_empty() {
            return Err("credential target must not be empty".into());
        }
        if password.is_empty() {
            return Err("password must not be empty".into());
        }
        if password.contains('\0') {
            return Err("password must not contain NUL characters".into());
        }
        let mut target_w = to_wide_z(target, "credential target")?;
        let mut user_w = to_wide_z(user, "handle")?;
        let mut blob: Vec<u8> = password.encode_utf16().flat_map(u16::to_le_bytes).collect();
        if blob.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE {
            blob.fill(0);
            return Err("password is too long for Windows Credential Manager".into());
        }
        let cred = CredentialW {
            flags: 0,
            cred_type: CRED_TYPE_GENERIC,
            target_name: target_w.as_mut_ptr(),
            comment: ptr::null_mut(),
            last_written: FileTime {
                low_date_time: 0,
                high_date_time: 0,
            },
            credential_blob_size: blob.len() as u32,
            credential_blob: blob.as_mut_ptr(),
            persist: CRED_PERSIST_LOCAL_MACHINE,
            attribute_count: 0,
            attributes: ptr::null_mut(),
            target_alias: ptr::null_mut(),
            user_name: user_w.as_mut_ptr(),
        };
        // SAFETY: all pointers in `cred` stay valid and NUL-terminated (where required)
        // for the duration of the synchronous `CredWriteW` call.
        let ok = unsafe { CredWriteW(&cred, 0) };
        let err = if ok == 0 {
            Some(std::io::Error::last_os_error())
        } else {
            None
        };
        blob.fill(0);
        match err {
            None => Ok(()),
            Some(e) => Err(format!("Windows Credential Manager write failed: {e}")),
        }
    }

    pub(crate) fn read_target(target: &str) -> Result<Option<String>, String> {
        let target_w = to_wide_z(target, "credential target")?;
        let mut raw: *mut CredentialW = ptr::null_mut();
        // SAFETY: `target_w` is NUL-terminated UTF-16 and `raw` is a valid out-pointer.
        let ok = unsafe { CredReadW(target_w.as_ptr(), CRED_TYPE_GENERIC, 0, &mut raw) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_NOT_FOUND) {
                return Ok(None);
            }
            return Err(format!("Windows Credential Manager read failed: {err}"));
        }
        if raw.is_null() {
            return Ok(None);
        }
        let guard = CredGuard(raw);
        // SAFETY: `CredReadW` succeeded and returned a non-null `CredentialW` valid until `guard` drops.
        let cred = unsafe { &*guard.0 };
        if cred.credential_blob.is_null() || cred.credential_blob_size == 0 {
            return Ok(Some(String::new()));
        }
        // SAFETY: `credential_blob` points to `credential_blob_size` readable bytes owned by `guard`.
        let bytes = unsafe {
            std::slice::from_raw_parts(cred.credential_blob, cred.credential_blob_size as usize)
        };
        Ok(Some(decode_blob(bytes)))
    }

    pub(crate) fn delete_target(target: &str) -> Result<bool, String> {
        let target_w = to_wide_z(target, "credential target")?;
        // SAFETY: `target_w` is NUL-terminated UTF-16.
        let ok = unsafe { CredDeleteW(target_w.as_ptr(), CRED_TYPE_GENERIC, 0) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_NOT_FOUND) {
                return Ok(false);
            }
            return Err(format!("Windows Credential Manager delete failed: {err}"));
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_name_normalizes_handle() {
        assert_eq!(
            normalize_handle("  @Alice.BSKY.Social "),
            "alice.bsky.social"
        );
        assert_eq!(
            target_name(" @Alice.BSKY.Social "),
            "rsbsky:alice.bsky.social"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_credential_manager_round_trip() {
        struct Cleanup(String);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = imp::delete_target(&self.0);
            }
        }

        let target = format!("rsbsky-test-{}", std::process::id());
        let _cleanup = Cleanup(target.clone());

        let _ = imp::delete_target(&target);
        assert_eq!(imp::read_target(&target).unwrap(), None);

        imp::write_target(&target, "test.bsky.social", "abcd-efgh-ijkl-mnop").unwrap();
        assert_eq!(
            imp::read_target(&target).unwrap().as_deref(),
            Some("abcd-efgh-ijkl-mnop")
        );

        imp::write_target(&target, "test.bsky.social", "pw-üñîçødé-2").unwrap();
        assert_eq!(
            imp::read_target(&target).unwrap().as_deref(),
            Some("pw-üñîçødé-2")
        );

        assert!(imp::delete_target(&target).unwrap());
        assert_eq!(imp::read_target(&target).unwrap(), None);
        assert!(!imp::delete_target(&target).unwrap());
    }
}
