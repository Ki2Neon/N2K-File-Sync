//! Linux and Apple identities. The public random slot identifies a wrapping
//! key in the OS store, or is the salt for an explicitly chosen password.
//! The authenticated mode is sticky: a missing OS key never enables fallback.
use super::*;
use aws_lc_rs::{
    aead::{AES_256_GCM, Aad, Nonce, RandomizedNonceKey},
    rand,
};
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
use std::sync::OnceLock;

#[cfg(target_vendor = "apple")]
mod apple;
#[cfg(target_os = "linux")]
mod linux;

const MAGIC: &[u8] = b"N2K-VLT\x01";
const OS: u8 = 1;
#[cfg(any(target_os = "linux", test))]
const PASSWORD: u8 = 2;
const HEADER: usize = 8 + 1 + 16;
const NONCE: usize = 12;
type Secret = Zeroizing<Vec<u8>>;
type Slot = [u8; 16];
type Keyring = fn(&Slot, Option<&[u8]>) -> Result<Vec<u8>>;
#[cfg(any(target_os = "linux", test))]
type Prompt = fn(bool) -> Result<Zeroizing<String>>;

#[derive(Clone, Copy)]
pub(super) struct Store {
    keyring: Keyring,
    #[cfg(any(target_os = "linux", test))]
    prompt: Option<Prompt>,
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
static KEYRING: OnceLock<Keyring> = OnceLock::new();

/// Set an alternative key store before the first identity is opened. Tests
/// supply a process-local store so they never access a user's keychain.
/// A write must create a new slot and return the secret read back from it.
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub fn install_identity_store(keyring: Keyring) {
    let _ = KEYRING.set(keyring);
}

#[cfg(target_os = "linux")]
static PROMPT: OnceLock<Prompt> = OnceLock::new();

/// Register the UI callback on the main thread before starting the engine.
/// The argument is true only when a new password must be confirmed.
#[cfg(target_os = "linux")]
pub fn install_password_prompt(prompt: Prompt) {
    let _ = PROMPT.set(prompt);
}

#[cfg(test)]
#[path = "../../tests/support/keyring.rs"]
mod test_store;

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub(super) fn store() -> Store {
    #[cfg(test)]
    install_identity_store(test_store::keyring);
    #[cfg(target_vendor = "apple")]
    use apple::keyring;
    #[cfg(target_os = "linux")]
    use linux::keyring;
    Store {
        keyring: *KEYRING.get_or_init(|| keyring),
        #[cfg(target_os = "linux")]
        prompt: PROMPT.get().copied(),
        #[cfg(all(test, target_vendor = "apple"))]
        prompt: None,
    }
}

#[cfg(any(target_os = "linux", test))]
fn with_password<T>(
    slot: &Slot,
    create: bool,
    prompt: Prompt,
    use_key: impl FnOnce(&[u8]) -> Result<T>,
) -> Result<T> {
    use argon2::{Algorithm, Argon2, Params, Version};
    use std::sync::Mutex;
    // The engine loads the identity for every handshake. Keep only the
    // derived key in process memory, never the password or a file copy.
    static UNLOCKED: Mutex<Option<(Slot, Secret)>> = Mutex::new(None);
    let mut unlocked = UNLOCKED
        .lock()
        .map_err(|_| anyhow::anyhow!("鍵を取得できない"))?;
    if let Some((id, key)) = &*unlocked
        && id == slot
    {
        return use_key(key);
    }
    let password = prompt(create)?;
    ensure!(!password.is_empty(), "パスワードが空");
    let mut key = Zeroizing::new(vec![0; 32]);
    let params = Params::new(64 * 1024, 3, 1, Some(32))
        .map_err(|_| anyhow::anyhow!("パスワード保護を初期化できない"))?;
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), slot, &mut key)
        .map_err(|_| anyhow::anyhow!("パスワード保護を適用できない"))?;
    // Keep a derived key only after successful encryption or authentication.
    let result = use_key(&key)?;
    *unlocked = Some((*slot, key));
    Ok(result)
}

fn cipher(key: &[u8]) -> Result<RandomizedNonceKey> {
    RandomizedNonceKey::new(&AES_256_GCM, key).map_err(|_| anyhow::anyhow!("端末鍵の保護鍵が不正"))
}

fn encrypt(plain: &[u8], slot: &Slot, mode: u8, key: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(HEADER + NONCE + plain.len() + AES_256_GCM.tag_len());
    out.extend_from_slice(MAGIC);
    out.push(mode);
    out.extend_from_slice(slot);
    // Reserve space for the tag before copying sensitive bytes.
    let mut sealed = Zeroizing::new(Vec::with_capacity(plain.len() + AES_256_GCM.tag_len()));
    sealed.extend_from_slice(plain);
    let nonce = cipher(key)?
        .seal_in_place_append_tag(Aad::from(&out), &mut *sealed)
        .map_err(|_| anyhow::anyhow!("端末鍵を暗号化できない"))?;
    out.extend_from_slice(nonce.as_ref());
    out.extend_from_slice(&sealed);
    ensure!(
        out.len() <= MAX_KEY_SIZE as usize,
        "暗号化された端末鍵が大きすぎる"
    );
    Ok(out)
}

fn unseal(stored: &[u8], store: Store) -> Result<Secret> {
    ensure!(
        stored.starts_with(MAGIC) && stored.len() > HEADER + NONCE + AES_256_GCM.tag_len(),
        "端末鍵の保存形式が不正"
    );
    let (header, payload) = stored.split_at(HEADER);
    let slot = header[MAGIC.len() + 1..].try_into()?;
    let (nonce, payload) = payload.split_at(NONCE);
    let decrypt = |key: &[u8]| -> Result<Secret> {
        let mut plain = Zeroizing::new(payload.to_vec());
        let len = cipher(key)?
            .open_in_place(
                Nonce::assume_unique_for_key(nonce.try_into()?),
                Aad::from(header),
                &mut plain,
            )
            .map_err(|_| anyhow::anyhow!("端末鍵の復号に失敗。鍵またはパスワードを確認"))?
            .len();
        plain.truncate(len);
        Ok(plain)
    };
    match header[MAGIC.len()] {
        OS => decrypt(&Zeroizing::new(
            (store.keyring)(slot, None).context("OS の鍵保管サービスを確認")?,
        )),
        #[cfg(any(target_os = "linux", test))]
        PASSWORD => with_password(
            slot,
            false,
            store.prompt.context("パスワード入力が必要")?,
            decrypt,
        ),
        _ => anyhow::bail!("この端末では読み取れない端末鍵の形式"),
    }
}

pub(super) fn seal(plain: &[u8], store: Store) -> Result<Vec<u8>> {
    let mut slot = [0u8; 16];
    let mut random = Zeroizing::new(vec![0u8; 32]);
    rand::fill(&mut slot)
        .and_then(|_| rand::fill(&mut random))
        .map_err(|_| anyhow::anyhow!("端末鍵の保護に必要な乱数を取得できない"))?;
    let envelope = match (store.keyring)(&slot, Some(&random)) {
        Ok(key) => {
            let key = Zeroizing::new(key);
            ensure!(key == random, "OS に保存した保護鍵の検証に失敗");
            encrypt(plain, &slot, OS, &key)?
        }
        #[cfg(any(target_os = "linux", test))]
        Err(_) if store.prompt.is_some() => {
            with_password(&slot, true, store.prompt.unwrap(), |key| {
                encrypt(plain, &slot, PASSWORD, key)
            })?
        }
        Err(error) => return Err(error.context("OS に保護鍵を保存できない")),
    };
    ensure!(
        unseal(&envelope, store)?.as_slice() == plain,
        "端末鍵の復元結果が一致しない"
    );
    Ok(envelope)
}

pub(super) fn restore_or_migrate(
    dir: &StateDir<'_>,
    path: &Path,
    stored: &[u8],
    store: Store,
) -> Result<Identity> {
    if stored.starts_with(MAGIC) {
        return parse(&unseal(stored, store)?);
    }
    // Early desktop builds stored fingerprint + PKCS#8. Verify the old
    // identity and the replacement before atomically committing migration.
    let identity = parse(stored)?;
    let envelope = seal(stored, store)?;
    let mut file = dir.temporary()?;
    file.write_all(&envelope)?;
    file.as_file().sync_all()?;
    let current = read_key(dir.key()?.context("移行対象の端末鍵が見つからない")?)?;
    ensure!(current.as_slice() == stored, "移行中に端末鍵が変更された");
    file.persist(path)?;
    Ok(identity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn unavailable(_: &Slot, _: Option<&[u8]>) -> Result<Vec<u8>> {
        anyhow::bail!("unavailable")
    }

    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    #[test]
    fn startup_migrates_only_a_private_legacy_identity() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir()?;
        let state = home.path().join("N2K");
        let dir = StateDir::open(&state)?;
        let lock = dir.instance_lock()?;
        lock.try_lock()?;
        let path = state.join(KEY_FILE);
        let original = generate()?;
        let id = hex::encode(parse(&original)?.id);
        let mut key = dir.temporary()?;
        key.write_all(&original)?;
        key.persist(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(crate::local_id(&state).is_err());
        assert!(fs::read(&path)? == *original);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        assert_eq!(crate::local_id(&state)?, id);
        let protected = fs::read(&path)?;
        assert!(protected.starts_with(MAGIC));
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o077, 0);
        assert_eq!(crate::local_id(&state)?, id);
        assert!(fs::read(path)? == protected);
        Ok(())
    }

    #[test]
    fn os_backed_migration_preserves_identity_and_never_prompts_on_loss() -> Result<()> {
        let home = tempfile::tempdir()?;
        let dir = StateDir::open(home.path())?;
        let path = home.path().join(KEY_FILE);
        let original = generate()?;
        let id = parse(&original)?.id;
        let mut file = dir.temporary()?;
        file.write_all(&original)?;
        file.persist(&path)?;
        let missing = Store {
            keyring: unavailable,
            prompt: None,
        };
        assert!(restore_or_migrate(&dir, &path, &original, missing).is_err());
        let wrong = Store {
            keyring: |_, _| Ok(vec![0; 32]),
            prompt: None,
        };
        assert!(restore_or_migrate(&dir, &path, &original, wrong).is_err());
        let store = Store {
            keyring: test_store::keyring,
            prompt: None,
        };
        assert!(restore_or_migrate(&dir, &path, &generate()?, store).is_err());
        assert!(fs::read(&path)? == *original);
        assert_eq!(restore_or_migrate(&dir, &path, &original, store)?.id, id);
        let saved = fs::read(&path)?;
        assert!(saved.starts_with(MAGIC));
        assert_eq!(saved[MAGIC.len()], OS);
        assert_eq!(restore_or_migrate(&dir, &path, &saved, store)?.id, id);
        let locked = Store {
            keyring: unavailable,
            prompt: Some(|_| panic!("must not change protection modes")),
        };
        assert!(restore_or_migrate(&dir, &path, &saved, locked).is_err());
        for at in [0, MAGIC.len(), HEADER - 1, HEADER, saved.len() - 1] {
            let mut bytes = saved.clone();
            bytes[at] ^= 1;
            assert!(restore_or_migrate(&dir, &path, &bytes, store).is_err());
        }
        assert!(restore_or_migrate(&dir, &path, MAGIC, store).is_err());
        assert!(fs::read(path)? == saved);
        Ok(())
    }

    #[test]
    fn password_only_on_creation_and_authenticated_on_next_startup() -> Result<()> {
        let original = generate()?;
        let store = Store {
            keyring: unavailable,
            prompt: Some(|new| {
                ensure!(new, "unexpected re-prompt");
                Ok(Zeroizing::new("long test passphrase".to_owned()))
            }),
        };
        let cancelled = Store {
            keyring: unavailable,
            prompt: Some(|_| anyhow::bail!("cancelled")),
        };
        assert!(seal(&original, cancelled).is_err());
        let saved = seal(&original, store)?;
        assert_eq!(saved[MAGIC.len()], PASSWORD);
        assert!(unseal(&saved, store)? == original);
        let mut corrupted = saved.clone();
        *corrupted.last_mut().unwrap() ^= 1;
        assert!(unseal(&corrupted, store).is_err());
        // Unlock another valid identity to clear the one-entry cache.
        let other = seal(&original, store)?;
        assert_ne!(other, saved);
        let wrong = Store {
            keyring: |_, _| panic!("must not silently switch to system storage"),
            prompt: Some(|new| {
                ensure!(!new, "must only request decryption");
                Ok(Zeroizing::new("incorrect passphrase".to_owned()))
            }),
        };
        // A failed attempt for the actual identity must not poison a
        // subsequent retry in the same process.
        assert!(unseal(&saved, wrong).is_err());
        let reopened = Store {
            keyring: wrong.keyring,
            prompt: Some(|new| {
                ensure!(!new, "must only request decryption");
                Ok(Zeroizing::new("long test passphrase".to_owned()))
            }),
        };
        assert!(unseal(&saved, reopened)? == original);
        Ok(())
    }
}
