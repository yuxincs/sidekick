#[cfg(not(target_os = "linux"))]
use anyhow::Result;
use host_agent_core::{
    config::CredentialStorage, connection::CredentialStores, credentials::CredentialStore,
};
use std::sync::Arc;

pub fn stores(_directory: &std::path::Path) -> CredentialStores {
    #[cfg(unix)]
    let files: Arc<dyn CredentialStore> = Arc::new(host_agent_core::credentials::FileCredentials(
        _directory.join("credentials"),
    ));
    CredentialStores {
        #[cfg(target_os = "linux")]
        platform: files.clone(),
        #[cfg(not(target_os = "linux"))]
        platform: Arc::new(NativeStore),
        #[cfg(unix)]
        file: Some(files),
        #[cfg(windows)]
        file: None,
    }
}

pub fn storage_name(storage: CredentialStorage) -> &'static str {
    match storage {
        CredentialStorage::File => "file",
        #[cfg(target_os = "macos")]
        CredentialStorage::Platform => "keychain",
        #[cfg(target_os = "windows")]
        CredentialStorage::Platform => "credential-manager",
        #[cfg(target_os = "linux")]
        CredentialStorage::Platform => "file",
    }
}

#[cfg(not(target_os = "linux"))]
struct NativeStore;

#[cfg(target_os = "macos")]
const KEYCHAIN_HELP: &str = "macOS Keychain is locked or needs user interaction. Run `security unlock-keychain` in the same terminal and retry. For an unattended Mac, pair with `--credential-store file` to store the token in a private, unencrypted file.";

#[cfg(target_os = "macos")]
fn keychain_error(error: security_framework::base::Error) -> anyhow::Error {
    const ERR_SEC_INTERACTION_NOT_ALLOWED: i32 = -25308;
    if error.code() == ERR_SEC_INTERACTION_NOT_ALLOWED {
        anyhow::anyhow!(KEYCHAIN_HELP)
    } else {
        error.into()
    }
}

#[cfg(target_os = "macos")]
#[expect(
    unsafe_code,
    reason = "Read the default macOS Keychain lock state before claiming a pairing code"
)]
fn check_default_keychain() -> Result<()> {
    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        fn SecKeychainGetStatus(keychain: *const std::ffi::c_void, status: *mut u32) -> i32;
    }
    const UNLOCKED: u32 = 1;
    let mut status = 0;
    // SAFETY: A null keychain selects the user's default keychain. status is a
    // live, writable SecKeychainStatus (UInt32) for the synchronous call.
    let code = unsafe { SecKeychainGetStatus(std::ptr::null(), &mut status) };
    if code != 0 {
        return Err(keychain_error(security_framework::base::Error::from_code(
            code,
        )));
    }
    anyhow::ensure!(status & UNLOCKED != 0, KEYCHAIN_HELP);
    Ok(())
}

#[cfg(target_os = "macos")]
impl CredentialStore for NativeStore {
    fn prepare(&self) -> Result<()> {
        check_default_keychain()
    }
    fn get(&self, id: &str) -> Result<String> {
        Ok(String::from_utf8(
            security_framework::passwords::get_generic_password("dev.HostAgent.Sidekick", id)
                .map_err(keychain_error)?,
        )?)
    }
    fn set(&self, id: &str, secret: &str) -> Result<()> {
        security_framework::passwords::set_generic_password(
            "dev.HostAgent.Sidekick",
            id,
            secret.as_bytes(),
        )
        .map_err(keychain_error)?;
        Ok(())
    }
    fn delete(&self, id: &str) -> Result<()> {
        security_framework::passwords::delete_generic_password("dev.HostAgent.Sidekick", id)
            .map_err(keychain_error)?;
        Ok(())
    }
}
#[cfg(target_os = "windows")]
#[expect(unsafe_code, reason = "Windows Credential Manager FFI")]
impl CredentialStore for NativeStore {
    fn get(&self, id: &str) -> Result<String> {
        use windows_sys::Win32::Security::Credentials::*;
        let target: Vec<u16> = format!("Sidekick/{id}")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut value = std::ptr::null_mut();
        // SAFETY: target is null-terminated and value is a writable output pointer.
        // On success Windows returns an initialized CREDENTIALW allocation and a
        // readable blob of the stated length. Copy it before CredFree, exactly once.
        unsafe {
            if CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut value) == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            // An empty credential may use a null blob pointer, which must not be
            // passed to from_raw_parts even with a zero length.
            let bytes = if (*value).CredentialBlobSize == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(
                    (*value).CredentialBlob,
                    (*value).CredentialBlobSize as usize,
                )
                .to_vec()
            };
            CredFree(value.cast());
            Ok(String::from_utf8(bytes)?)
        }
    }
    fn set(&self, id: &str, secret: &str) -> Result<()> {
        use windows_sys::Win32::Security::Credentials::*;
        let mut target: Vec<u16> = format!("Sidekick/{id}")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut bytes = secret.as_bytes().to_vec();
        // SAFETY: CREDENTIALW contains only integers, raw pointers, and FILETIME;
        // all have valid all-zero representations. Required fields are set below.
        let mut value: CREDENTIALW = unsafe { std::mem::zeroed() };
        value.Type = CRED_TYPE_GENERIC;
        value.TargetName = target.as_mut_ptr();
        value.CredentialBlobSize = u32::try_from(bytes.len())?;
        value.CredentialBlob = bytes.as_mut_ptr();
        value.Persist = CRED_PERSIST_LOCAL_MACHINE;
        // SAFETY: value is initialized; target is null-terminated, and its mutable
        // blob buffer has the checked length. Both remain alive through CredWriteW,
        // which copies their data rather than retaining these pointers.
        unsafe {
            if CredWriteW(&value, 0) == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        Ok(())
    }
    fn delete(&self, id: &str) -> Result<()> {
        use windows_sys::Win32::Security::Credentials::*;
        let target: Vec<u16> = format!("Sidekick/{id}")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        // SAFETY: target is a live, null-terminated UTF-16 buffer; the type and
        // reserved flags are valid. CredDeleteW does not retain the pointer.
        unsafe {
            if CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        Ok(())
    }
}
