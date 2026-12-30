//! Native tests launched by adb have no Java VM. Keep synthetic identities
//! in this test process only and persist opaque handles of the expected size.
use anyhow::{Context, Result};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};
use zeroize::Zeroizing;

pub fn transform(input: &[u8], encrypt: bool) -> Result<Zeroizing<Vec<u8>>> {
    type Store = HashMap<Vec<u8>, Zeroizing<Vec<u8>>>;
    static STORE: LazyLock<Mutex<Store>> = LazyLock::new(Default::default);
    let mut store = STORE.lock().unwrap();
    if encrypt {
        let mut handle = vec![0; 12 + 16 + input.len()];
        handle[..8].copy_from_slice(&(store.len() as u64).to_le_bytes());
        store.insert(handle.clone(), Zeroizing::new(input.to_vec()));
        Ok(Zeroizing::new(handle))
    } else {
        store.get(input).cloned().context("unknown test key")
    }
}
