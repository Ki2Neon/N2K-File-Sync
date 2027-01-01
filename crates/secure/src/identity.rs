//! Per-device identities. A verified one-way migration preserves the original
//! identity. Decode errors must never cause replacement or regeneration.

use std::{
    io::{ErrorKind, Read, Write},
    path::Path,
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use aws_lc_rs::{
    digest::{SHA256, digest},
    signature::{ML_DSA_65_SIGNING, PqdsaKeyPair},
};
use rustls::{
    SignatureScheme,
    crypto::aws_lc_rs::sign::any_supported_type,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    sign::CertifiedKey,
};
use zeroize::Zeroizing;

use crate::storage::StateDir;

#[cfg(any(target_os = "android", test))]
pub(crate) mod android;
#[cfg(windows)]
mod dpapi;
#[cfg(any(target_os = "linux", target_vendor = "apple", test))]
pub(crate) mod vault;

pub(super) const KEY_FILE: &str = "n2k-identity-v1.key";
const MAX_KEY_SIZE: u64 = 16 * 1024;

pub(super) type Id = [u8; 32];

pub(super) struct Identity {
    pub key: Arc<CertifiedKey>,
    pub id: Id,
}

pub(super) fn fingerprint(spki: &[u8]) -> Id {
    digest(&SHA256, spki).as_ref().try_into().expect("SHA-256")
}

fn decode(pkcs8: &[u8]) -> Result<Identity> {
    let private = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8));
    let signing = any_supported_type(&private)?;
    ensure!(
        signing
            .choose_scheme(&[SignatureScheme::ML_DSA_65])
            .is_some(),
        "ML-DSA-65 以外の端末鍵は使用できない"
    );
    let spki = signing.public_key().context("端末公開鍵の取得に失敗")?;
    let id = fingerprint(spki.as_ref());
    let cert = CertificateDer::from(spki.as_ref().to_vec());
    let key = Arc::new(CertifiedKey::new(vec![cert], signing));
    Ok(Identity { key, id })
}

fn generate() -> Result<Zeroizing<Vec<u8>>> {
    let key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)?;
    let pkcs8 = key.to_pkcs8v1()?;
    let identity = decode(pkcs8.as_ref())?;
    // A damaged seed can decode as a different valid key. Store the expected
    // fingerprint as a corruption check, not as a replacement for OS access control.
    let mut bytes = Zeroizing::new(Vec::with_capacity(32 + pkcs8.as_ref().len()));
    bytes.extend_from_slice(&identity.id);
    bytes.extend_from_slice(pkcs8.as_ref());
    Ok(bytes)
}

fn create(state_dir: &StateDir<'_>, path: &Path) -> Result<()> {
    let bytes = generate()?;
    #[cfg(windows)]
    let bytes = dpapi::protect(&bytes)?;
    #[cfg(target_os = "android")]
    let bytes = android::seal(&bytes, android::keystore()?)?;
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    let bytes = vault::seal(&bytes, vault::store())?;

    let mut file = state_dir.temporary()?;
    file.write_all(&bytes)?;
    file.as_file().sync_all()?;
    // Concurrent first use can race. Both callers load the winning file.
    match file.persist_noclobber(path) {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.error.into()),
    }
}

pub(super) fn load(state_dir: &Path) -> Result<Identity> {
    let path = state_dir.join(KEY_FILE);
    let dir = StateDir::open(state_dir)?;
    let file = match dir.key()? {
        None => {
            create(&dir, &path).context("端末鍵の保存に失敗")?;
            dir.key()?.context("作成した端末鍵が見つからない")?
        }
        Some(file) => file,
    };
    let bytes = read_key(file)?;
    #[cfg(windows)]
    let bytes = dpapi::unprotect(&bytes)?;
    #[cfg(target_os = "android")]
    {
        android::restore_or_migrate(&dir, &path, &bytes, android::keystore()?)
            .context("Android の端末鍵の読み込みまたは暗号化に失敗した")
    }
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    {
        vault::restore_or_migrate(&dir, &path, &bytes, vault::store())
            .context("端末鍵を開けない。元の端末鍵と設定は変更していない")
    }
    #[cfg(not(any(target_os = "android", target_os = "linux", target_vendor = "apple")))]
    parse(&bytes)
}

fn read_key(file: std::fs::File) -> Result<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_KEY_SIZE as usize + 1));
    file.take(MAX_KEY_SIZE + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_KEY_SIZE, "端末鍵のサイズが不正");
    Ok(bytes)
}

fn parse(bytes: &[u8]) -> Result<Identity> {
    let (id, pkcs8) = bytes.split_at_checked(32).context("端末鍵が破損している")?;
    let identity = decode(pkcs8).context("端末鍵が破損している")?;
    ensure!(identity.id == id, "端末鍵と公開鍵の指紋が一致しない");
    Ok(identity)
}
