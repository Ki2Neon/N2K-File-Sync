use super::*;
use crate::service::clipboard::Data;
use std::{
    sync::{Weak, atomic::AtomicU64},
    time::SystemTime,
};

static SEQUENCE: AtomicU64 = AtomicU64::new(1);
// A receipt is never re-applied by a delayed main-queue callback after
// revocation. Keep text in the engine's zeroizing Secret, never in defaults.
static RECEIPT: Mutex<Option<(u64, Data)>> = Mutex::new(None);

pub(crate) fn clip_cache(p: &Platform) -> Result<PathBuf> {
    Ok(p.state.join("clipboard"))
}

pub(crate) fn clip_serial() -> u64 {
    SEQUENCE.fetch_add(1, Ordering::Relaxed)
}

fn deliver(event: &Data, share: bool, serial: u64, automatic: bool) -> Result<bool> {
    let mut request = json!({"op":"write","share":share,"serial":serial,"auto":automatic});
    match event {
        Data::Text(text) => request["text"] = json!(&**text),
        Data::Paths(paths, _) => request["paths"] = json!(paths),
        Data::Sensitive => return Ok(false),
    }
    Ok(call(request)?["ok"] == true)
}

pub(crate) fn apply_clip(serial: u64, event: &Data, stop: &AtomicBool) -> Result<bool> {
    let engine = service::engine()?;
    if stop.load(Ordering::Acquire) || !engine.current_clip(serial) {
        return Ok(false);
    }
    let copy = match event {
        Data::Text(text) => Data::Text(text.clone()),
        Data::Paths(paths, _) => Data::Paths(paths.clone(), None),
        Data::Sensitive => return Ok(false),
    };
    *RECEIPT.lock().unwrap() = Some((serial, copy));
    if ACTIVE.load(Ordering::Acquire)
        && engine.settings().auto_copy
        && !stop.load(Ordering::Acquire)
    {
        // If the user left the app or copied something newer, leave the
        // receipt available for a deliberate action on the sync screen.
        let _ = deliver(event, false, serial, true);
    }
    Ok(true)
}

#[unsafe(no_mangle)]
extern "C" fn n2k_ios_can_copy(serial: u64) -> bool {
    ACTIVE.load(Ordering::Acquire) && service::engine().is_ok_and(|e| e.current_clip(serial))
}

pub(crate) fn use_clip(serial: u64, share: bool) -> Result<()> {
    let engine = service::engine()?;
    ensure!(engine.retained_clip(serial), "受信内容は期限切れ");
    let receipt = RECEIPT.lock().unwrap();
    let (_, event) = receipt
        .as_ref()
        .filter(|(n, _)| *n == serial)
        .context("受信内容は期限切れ")?;
    ensure!(
        deliver(event, share, serial, false)?,
        "前面でコピーを実行する"
    );
    Ok(())
}

pub(crate) fn read_clip(target: &str) -> Result<()> {
    let engine = service::engine()?;
    ensure!(
        engine.target_clip_mask(target) != 0,
        "クリップボードの送信先が未接続"
    );
    capture(engine, Some(target))
}

pub(crate) async fn send_items(target: String, folder: bool) -> Result<()> {
    let engine = service::engine()?;
    let Some(selection) = pick(!folder, false).await? else {
        return Ok(());
    };
    let mut profile = Profile::new(&engine.platform);
    profile.root = selection.path;
    profile.bookmark = selection.bookmark;
    profile.validate_path(&engine.platform)?;
    ensure!(
        profile.root.is_dir() == folder,
        "選択した項目の種類が一致しない"
    );
    let name = profile
        .root
        .file_name()
        .and_then(|s| s.to_str())
        .context("項目名が不正")?;
    ensure!(
        service::clipboard::included(engine.target_clip_mask(&target), name, folder),
        "接続先またはデータの種類を確認"
    );
    engine.capture_for(
        SystemTime::now(),
        Data::Paths(vec![profile.root], None),
        Some(&target),
    );
    Ok(())
}

fn capture(engine: &Arc<service::Engine>, target: Option<&str>) -> Result<()> {
    let manual = target.is_some();
    if !ACTIVE.load(Ordering::Acquire) {
        return Ok(());
    }
    let mask = target.map_or_else(|| engine.clip_mask(), |id| engine.target_clip_mask(id));
    let change = call(json!({"op":"change","manual":manual,"mask":mask}))?;
    if change["changed"] != true || mask == 0 {
        return Ok(());
    }
    let now = SystemTime::now();
    engine.clip_changed(now);
    let cache = Arc::new(engine.clip_temp()?);
    let value =
        call(json!({"op":"read","path":cache.path(),"mask":mask,"sequence":change["sequence"]}))?;
    if !ACTIVE.load(Ordering::Acquire) {
        return Ok(());
    }
    if value["sensitive"] == true {
        engine.capture_for(now, Data::Sensitive, target);
    } else if let Some(text) = value["text"].as_str() {
        engine.capture_for(now, Data::Text(text.to_owned().into()), target);
    } else if value["files"] == true {
        let paths = std::fs::read_dir(cache.path())?
            .map(|e| e.map(|v| v.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        ensure!(
            paths.iter().all(|p| p
                .symlink_metadata()
                .is_ok_and(|md| md.is_file() || md.is_dir())),
            "リンクは送信できない"
        );
        engine.capture_for(now, Data::Paths(paths, Some(cache)), target);
    } else if manual {
        bail!("送信できるコピーがない。ペースト許可とデータの種類を確認");
    }
    Ok(())
}

pub(crate) fn monitor_clipboard(weak: Weak<service::Engine>) {
    std::thread::spawn(move || {
        while let Some(engine) = weak.upgrade() {
            if ACTIVE.load(Ordering::Acquire) && capture(&engine, None).is_err() {
                engine.clip_notice("コピーの読み取り権限と形式を確認");
            }
            let serial = RECEIPT.lock().unwrap().as_ref().map(|(n, _)| *n);
            if let Some(n) = serial
                && !engine.current_clip(n)
                && !engine.retained_clip(n)
            {
                let mut receipt = RECEIPT.lock().unwrap();
                if receipt.as_ref().is_some_and(|(s, _)| *s == n) {
                    receipt.take();
                }
            }
            drop(engine);
            std::thread::sleep(Duration::from_millis(800));
        }
    });
}
