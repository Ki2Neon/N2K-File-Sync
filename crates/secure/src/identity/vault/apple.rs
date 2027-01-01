use super::*;
use security_framework::passwords::{
    PasswordOptions, generic_password, set_generic_password_options,
};

// Ad-hoc signed macOS packages cannot require provisioned access groups.
// Use a local login Keychain item, scoped to this Mac even after migration.
#[cfg(target_os = "macos")]
fn account(slot: &Slot) -> Result<String> {
    let mut host = [0u8; 16];
    let timeout = libc::timespec {
        tv_sec: 2,
        tv_nsec: 0,
    };
    // SAFETY: Darwin accepts exactly 16 writable bytes and a timespec valid
    // for the duration of this synchronous call.
    if unsafe { libc::gethostuuid(host.as_mut_ptr(), &timeout) } != 0 {
        return Err(std::io::Error::last_os_error()).context("Mac の識別情報を取得できない");
    }
    let mut binding = aws_lc_rs::digest::Context::new(&SHA256);
    binding.update(slot);
    binding.update(&host);
    Ok(hex::encode(binding.finish().as_ref()))
}

pub(super) fn keyring(slot: &Slot, create: Option<&[u8]>) -> Result<Vec<u8>> {
    #[cfg(target_os = "macos")]
    let account = account(slot)?;
    #[cfg(not(target_os = "macos"))]
    let account = hex::encode(slot);
    let query = || {
        let mut options = PasswordOptions::new_generic_password("io.n2k.sync.identity", &account);
        options.set_access_synchronized(Some(false));
        options
    };
    if let Some(key) = create {
        let mut options = query();
        options.set_label("N2K 端末鍵");
        #[cfg(not(target_os = "macos"))]
        {
            use security_framework::access_control::{ProtectionMode, SecAccessControl};
            options.set_access_control(SecAccessControl::create_with_protection(
                Some(ProtectionMode::AccessibleAfterFirstUnlockThisDeviceOnly),
                0,
            )?);
        }
        set_generic_password_options(key, options).context("Keychain に保護鍵を保存できない")?;
    }
    generic_password(query()).context("Keychain から保護鍵を読み込めない")
}
