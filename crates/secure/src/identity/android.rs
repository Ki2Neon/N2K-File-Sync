//! The Android Keystore holds an AES wrapping key. Only a tagged envelope
//! containing an IV, ciphertext and GCM tag may be written by this version.
use super::*;

const HEADER: &[u8] = b"N2K-AKS\x01";
const OVERHEAD: usize = 12 + 16;

type Keystore = fn(&[u8], bool) -> Result<Zeroizing<Vec<u8>>>;

#[cfg(test)]
#[path = "../../tests/support/keystore.rs"]
mod test_store;

#[cfg(target_os = "android")]
static BRIDGE: std::sync::OnceLock<Keystore> = std::sync::OnceLock::new();

/// Register the process-wide JNI bridge before opening the first identity.
/// The second argument selects encryption (true) or decryption (false).
#[cfg(target_os = "android")]
pub fn install_android_keystore(bridge: Keystore) {
    let _ = BRIDGE.set(bridge);
}

#[cfg(target_os = "android")]
pub(super) fn keystore() -> Result<Keystore> {
    #[cfg(test)]
    install_android_keystore(test_store::transform);
    BRIDGE.get().copied().context("Android Keystore が未初期化")
}

fn unseal(bytes: &[u8], bridge: Keystore) -> Result<Zeroizing<Vec<u8>>> {
    let sealed = bytes
        .strip_prefix(HEADER)
        .context("端末鍵の保存形式が不正")?;
    ensure!(sealed.len() > OVERHEAD, "暗号化された端末鍵が破損している");
    bridge(sealed, false).context("Android Keystore で端末鍵を復元できなかった")
}

pub(super) fn seal(plain: &[u8], bridge: Keystore) -> Result<Vec<u8>> {
    let sealed = bridge(plain, true).context("Android Keystore で端末鍵を保護できなかった")?;
    ensure!(
        sealed.len() == plain.len() + OVERHEAD
            && HEADER.len() + sealed.len() <= MAX_KEY_SIZE as usize,
        "暗号化された端末鍵のサイズが不正"
    );
    let mut envelope = Vec::with_capacity(HEADER.len() + sealed.len());
    envelope.extend_from_slice(HEADER);
    envelope.extend_from_slice(&sealed);
    // Do not commit even the first identity unless the key is usable.
    ensure!(
        unseal(&envelope, bridge)?.as_slice() == plain,
        "Android Keystore で端末鍵の復元結果が一致しない"
    );
    Ok(envelope)
}

// The engine holds its exclusive instance lock before local_id runs at startup.
// Only use a legacy identity once the protected file has been committed.
pub(super) fn restore_or_migrate(
    dir: &StateDir<'_>,
    path: &Path,
    stored: &[u8],
    bridge: Keystore,
) -> Result<Identity> {
    if stored.starts_with(HEADER) {
        return parse(&unseal(stored, bridge)?);
    }
    let identity = parse(stored)?;
    let envelope = seal(stored, bridge)?;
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
    use tempfile::tempdir;
    use test_store::transform as provider;

    #[cfg(target_os = "android")]
    #[test]
    fn first_load_migrates_once_and_does_not_regenerate_a_damaged_key() -> Result<()> {
        let root = tempdir()?;
        let dir = StateDir::open(root.path())?;
        let path = root.path().join(KEY_FILE);
        let original = generate()?;
        let id = parse(&original)?.id;
        let mut file = dir.temporary()?;
        file.write_all(&original)?;
        file.persist(&path)?;
        let lock = dir.instance_lock()?;
        rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
        assert_eq!(load(root.path())?.id, id);
        let sealed = fs::read(&path)?;
        assert!(sealed.starts_with(HEADER));
        assert_eq!(load(root.path())?.id, id);
        assert!(sealed == fs::read(&path)?);
        fs::write(&path, b"invalid")?;
        assert!(load(root.path()).is_err());
        assert_eq!(fs::read(&path)?, b"invalid");
        Ok(())
    }

    #[test]
    fn identity_survives_verified_atomic_migration() -> Result<()> {
        let root = tempdir()?;
        let dir = StateDir::open(root.path())?;
        let path = root.path().join(KEY_FILE);
        let original = generate()?;
        let id = parse(&original)?.id;
        let mut file = dir.temporary()?;
        file.write_all(&original)?;
        file.persist(&path)?;
        assert_eq!(restore_or_migrate(&dir, &path, &original, provider)?.id, id);
        assert_eq!(fs::read_dir(root.path())?.count(), 1);
        let mut stored = fs::read(&path)?;
        assert!(stored.starts_with(HEADER));
        assert_eq!(restore_or_migrate(&dir, &path, &stored, provider)?.id, id);
        assert!(
            restore_or_migrate(&dir, &path, &stored, |_, _| anyhow::bail!(
                "keystore unavailable"
            ))
            .is_err()
        );
        assert!(stored == fs::read(&path)?);
        *stored.last_mut().unwrap() ^= 1;
        assert!(restore_or_migrate(&dir, &path, &stored, provider).is_err());
        assert!(restore_or_migrate(&dir, &path, HEADER, provider).is_err());
        Ok(())
    }

    #[test]
    fn migration_never_commits_a_failed_round_trip_or_replaces_a_changed_file() -> Result<()> {
        let root = tempdir()?;
        let dir = StateDir::open(root.path())?;
        let path = root.path().join(KEY_FILE);
        let original = generate()?;
        let mut file = dir.temporary()?;
        file.write_all(&original)?;
        file.persist(&path)?;
        let unavailable = |_: &[u8], _: bool| anyhow::bail!("unavailable");
        assert!(restore_or_migrate(&dir, &path, &original, unavailable).is_err());
        let wrong_key = |input: &[u8], encrypt| {
            if encrypt {
                provider(input, true)
            } else {
                generate()
            }
        };
        assert!(restore_or_migrate(&dir, &path, &original, wrong_key).is_err());
        assert!(restore_or_migrate(&dir, &path, &generate()?, provider).is_err());
        assert!(restore_or_migrate(&dir, &path, b"invalid", provider).is_err());
        assert_eq!(fs::read_dir(root.path())?.count(), 1);
        assert!(fs::read(path)? == *original);
        Ok(())
    }
}
