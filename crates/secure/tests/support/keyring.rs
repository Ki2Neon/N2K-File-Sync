//! An isolated in-memory store for test processes with no login session.
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};

pub fn keyring(slot: &[u8; 16], create: Option<&[u8]>) -> anyhow::Result<Vec<u8>> {
    static STORE: LazyLock<Mutex<HashMap<[u8; 16], Vec<u8>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    let mut items = STORE.lock().unwrap();
    if let Some(secret) = create {
        anyhow::ensure!(!items.contains_key(slot), "slot already exists");
        items.insert(*slot, secret.to_vec());
    }
    items
        .get(slot)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no test secret"))
}
