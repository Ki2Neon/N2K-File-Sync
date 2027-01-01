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
    modified: i64,
    count: u32,
}

static STATUS: Mutex<String> = Mutex::new(String::new());

pub(crate) fn photo_state() -> String {
    let status = STATUS.lock().unwrap();
    if status.is_empty() {
        "端末内にある原本を分けて転送。iCloud のみにある原本はダウンロード後に再同期する。".into()
    } else {
        status.clone()
    }
}

pub(crate) struct Photos {
    resources: BTreeMap<String, Resource>,
    cache: tempfile::TempDir,
    progress: Option<(PathBuf, usize, usize, usize)>,
}

impl Photos {
    pub(crate) fn finish(&self) -> Result<()> {
        if let Some((path, cursor, total, held)) = &self.progress {
            // Advance only after the destination authenticated and finished.
            // Each grant has its own position, so an offline PC cannot skip
            // a batch which has only been checked by a different PC.
            let parent = path.parent().context("写真の進捗保存先が不正")?;
            let file = tempfile::NamedTempFile::new_in(parent)?;
            std::fs::write(file.path(), cursor.to_string())?;
            file.persist(path)?;
            let checked = if *cursor == 0 { *total } else { *cursor };
            let more = if *cursor == 0 {
                ""
            } else {
                "。次回も続きから転送"
            };
            *STATUS.lock().unwrap() = format!(
                "直近の保存先で {checked} / {total} 項目を確認。今回の保留 {held} 件{more}。保留時は端末内の原本と空き容量を確認。"
            );
        }
        Ok(())
    }
}

pub(crate) fn open_tree(uri: &str) -> Result<Arc<dyn DocumentTree>> {
    tree_label(uri)?;
    Ok(photo_batch(None, &AtomicBool::new(false))?)
}

pub(crate) fn photo_batch(cursor_file: Option<PathBuf>, stop: &AtomicBool) -> Result<Arc<Photos>> {
    let mut resources = BTreeMap::new();
    let mut library = call(json!({"op":"photos"}))?;
    let mut list: Vec<Resource> = serde_json::from_value(library["items"].take())?;
    list.sort_by(|a, b| (&a.id, a.index).cmp(&(&b.id, b.index)));
    let total = list.len();
    let start = cursor_file
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|i| *i < total)
        .unwrap_or(0);
    let cache = tempfile::Builder::new().prefix("n2k-photos-").tempdir()?;
    let free = library["free"].as_u64().unwrap_or(0);
    let mut staged = 0;
    let until = std::time::Instant::now() + Duration::from_secs(30);
    let mut cursor = start;
    let mut held = 0;
    for asset in list.into_iter().skip(start).take(128) {
        ensure!(!stop.load(Ordering::Acquire), "写真の読み込みを中止した");
        if std::time::Instant::now() >= until {
            break;
        }
        let Some(limit) = budget::export_limit(free, staged) else {
            break;
        };
        cursor += 1;
        let id = blake3::hash(asset.id.as_bytes()).to_hex();
        let name = format!("{}-{}-{}", &id[..16], asset.index, asset.name);
        if limit == 0 || n2k_sync::validate_file_name(&name).is_err() {
            held += 1;
            continue;
        }
        let local = cache.path().join(&name);
        let result = call(json!({"op":"export","resource":asset,"path":local,"limit":limit}));
        let oversized = result.as_ref().is_ok_and(|r| r["limitReached"] == true);
        if oversized || result.is_err() {
            let _ = std::fs::remove_file(&local);
            if oversized && staged != 0 {
                cursor -= 1;
                break;
            }
            held += 1;
            continue;
        }
        staged += local.symlink_metadata()?.len();
        ensure!(
            resources.insert(name, asset).is_none(),
            "写真ライブラリに同名の項目がある"
        );
    }
    let progress =
        cursor_file.map(|path| (path, if cursor == total { 0 } else { cursor }, total, held));
    Ok(Arc::new(Photos {
        resources,
        cache,
        progress,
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
        ensure!(self.resources.contains_key(path), "写真が見つからない");
        let local = self.cache.path().join(path);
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
            resource.count == 1 && resource.modified > 0 && ACTIVE.load(Ordering::Acquire),
            "写真の原本を保持した"
        );
        let local = self.cache.path().join(path);
        call(
            json!({"op":"deletePhoto","resource":resource,"path":local,"limit":local.symlink_metadata()?.len()}),
        )?;
        Ok(())
    }
}
