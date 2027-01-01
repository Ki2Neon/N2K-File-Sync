//! Present a read-only PhotoKit snapshot as a document tree. Only URLs
//! selected in Files are native filesystem roots, never a Photos identifier.
use super::*;
use n2k_sync::{DocumentStage, DocumentTree};
use serde::Serialize;
use std::{collections::BTreeMap, fs::File};

pub(crate) const PHOTOS: &str = "content://io.n2k.sync/photokit";

pub(crate) fn tree_label(uri: &str) -> Result<String> {
    ensure!(uri == PHOTOS, "写真ライブラリの識別子が不正");
    Ok("写真とビデオ".into())
}

#[derive(Deserialize, Serialize)]
struct Resource {
    id: String,
    index: u32,
    name: String,
    modified: f64,
    count: u32,
}

struct Photos {
    resources: BTreeMap<String, Resource>,
    cache: tempfile::TempDir,
}

pub(crate) fn open_tree(uri: &str) -> Result<Arc<dyn DocumentTree>> {
    tree_label(uri)?;
    let mut resources = BTreeMap::new();
    let list: Vec<Resource> =
        serde_json::from_value(call(json!({"op":"photos"}))?["items"].take())?;
    for asset in list {
        let id = blake3::hash(asset.id.as_bytes()).to_hex();
        let name = format!("{}-{}-{}", &id[..16], asset.index, asset.name);
        n2k_sync::validate_file_name(&name)?;
        ensure!(
            resources.insert(name, asset).is_none(),
            "写真ライブラリに同名の項目がある"
        );
    }
    Ok(Arc::new(Photos {
        resources,
        cache: tempfile::Builder::new().prefix("n2k-photos-").tempdir()?,
    }))
}

impl DocumentTree for Photos {
    fn entries(&self, parent: &str) -> Result<Vec<(String, bool)>> {
        ensure!(parent.is_empty(), "写真ライブラリの階層が不正");
        Ok(self
            .resources
            .keys()
            .map(|name| (name.clone(), false))
            .collect())
    }
    fn create_dir(&self, _: &str) -> Result<()> {
        bail!("写真ライブラリには書き込めない")
    }
    fn stage(&self, _: &str) -> Result<Box<dyn DocumentStage>> {
        bail!("写真ライブラリには書き込めない")
    }
    fn open(&self, path: &str) -> Result<File> {
        let resource = self.resources.get(path).context("写真が見つからない")?;
        let local = self.cache.path().join(path);
        if !local.try_exists()? {
            call(json!({"op":"export","resource":resource,"path":local}))?;
        }
        ensure!(
            local.symlink_metadata()?.is_file(),
            "写真の一時ファイルが不正"
        );
        Ok(File::open(local)?)
    }
    fn remove_verified(&self, path: &str) -> Result<()> {
        // Entry is reached only after the engine re-hashed this exact snapshot
        // and verified receipts from every registered destination. Never
        // delete a compound asset based on a receipt for just one resource.
        let resource = self.resources.get(path).context("写真が見つからない")?;
        ensure!(
            resource.count == 1 && resource.modified > 0.0 && ACTIVE.load(Ordering::Acquire),
            "写真の原本を保持した"
        );
        call(json!({"op":"deletePhoto","resource":resource,"path":self.cache.path().join(path)}))?;
        Ok(())
    }
}
