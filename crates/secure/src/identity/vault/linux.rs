use super::*;
use secret_service::{EncryptionType, blocking::SecretService};
use std::collections::HashMap;

pub(super) fn keyring(slot: &Slot, create: Option<&[u8]>) -> Result<Vec<u8>> {
    let service =
        SecretService::connect(EncryptionType::Dh).context("Secret Service に接続できない")?;
    let account = hex::encode(slot);
    let attributes = HashMap::from([
        ("application", "io.n2k.sync"),
        ("identity", account.as_str()),
    ]);
    if let Some(key) = create {
        // Never save the only copy of a wrapping key in the session collection.
        let collection = service.get_default_collection()?;
        if collection.is_locked()? {
            collection.unlock()?;
        }
        let item = collection.create_item(
            "N2K 端末鍵",
            attributes,
            key,
            false,
            "application/octet-stream",
        )?;
        return Ok(item.get_secret()?);
    }
    let items = service.search_items(attributes)?;
    ensure!(
        items.unlocked.len() + items.locked.len() == 1,
        "Secret Service の N2K 保護鍵を特定できない"
    );
    let item = if let Some(item) = items.unlocked.first() {
        item
    } else {
        let item = items
            .locked
            .first()
            .context("Secret Service の保護鍵がない")?;
        item.unlock()?;
        item
    };
    Ok(item.get_secret()?)
}
