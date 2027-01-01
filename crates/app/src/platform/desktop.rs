//! GTK and AppKit own their clipboards on the UI thread. The service only
//! holds the latest authenticated receipt and expires it on stop/revocation.
use super::*;
use crate::{
    data::{FILES, FOLDERS, MEDIA, NoticeKind, TEXT},
    service::{Engine, clipboard::Data},
};
use anyhow::{bail, ensure};
use std::{
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, SystemTime},
};
use zeroize::Zeroizing;

#[cfg(target_os = "linux")]
#[path = "desktop/linux.rs"]
mod native;
#[cfg(target_os = "macos")]
#[path = "desktop/macos.rs"]
mod native;
pub(crate) use native::automatic;
#[cfg(target_os = "linux")]
pub(crate) use native::check_tray;

const MARKER: &str = "io.n2k.sync.received.v1";
const MAX_BITMAP: usize = 128 * 1024 * 1024;

enum Raw {
    Own,
    Other,
    Content(Data),
    Bitmap(Zeroizing<Vec<u8>>, image::ImageFormat),
}

fn isolated() -> bool {
    cfg!(test) || (cfg!(debug_assertions) && std::env::var_os("N2K_TEST_DIR").is_some())
}

pub(crate) fn clip_cache(p: &Platform) -> Result<PathBuf> {
    Ok(p.state.join("clipboard"))
}

// The identifier belongs to one transfer, not to a string or file hash.
pub(crate) fn clip_serial() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn file_urls(paths: &[PathBuf]) -> Result<Vec<String>> {
    paths
        .iter()
        .map(|path| {
            let url = url::Url::from_file_path(path)
                .map_err(|_| anyhow::anyhow!("ファイルの場所が無効"))?;
            Ok(url.into())
        })
        .collect()
}

// Offer a single PNG to image editors as well as file managers. Larger
// transfers stay file-backed so a paste never allocates the whole batch.
fn paste_png(data: &Data) -> Option<Zeroizing<Vec<u8>>> {
    use std::io::Read;
    const MAX_PASTE: u64 = 16 * 1024 * 1024;
    let Data::Paths(paths, _) = data else {
        return None;
    };
    let [path] = paths.as_slice() else {
        return None;
    };
    let md = path.symlink_metadata().ok()?;
    if !md.is_file() || md.len() > MAX_PASTE || !path.extension()?.eq_ignore_ascii_case("png") {
        return None;
    }
    let mut bytes = Zeroizing::new(Vec::new());
    std::fs::File::open(path)
        .ok()?
        .take(MAX_PASTE + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_PASTE && bytes.starts_with(b"\x89PNG\r\n\x1a\n")).then_some(bytes)
}

// Never open arbitrary file URLs advertised by another application's
// clipboard. File grants come from the user's file picker instead.
fn materialize(engine: &Engine, raw: Raw) -> Result<Data> {
    match raw {
        Raw::Content(event) => Ok(event),
        Raw::Bitmap(bytes, format) => {
            ensure!(
                !bytes.is_empty() && bytes.len() <= MAX_BITMAP,
                "画像サイズが上限を超えた"
            );
            let mut reader = image::ImageReader::with_format(std::io::Cursor::new(&*bytes), format);
            let mut limits = image::Limits::default();
            limits.max_alloc = Some(MAX_BITMAP as u64);
            limits.max_image_width = Some(16384);
            limits.max_image_height = Some(16384);
            reader.limits(limits);
            let image = reader.decode()?;
            let dir = Arc::new(engine.clip_temp()?);
            let path = dir.path().join("image.png");
            image.save_with_format(&path, image::ImageFormat::Png)?;
            Ok(Data::Paths(vec![path], Some(dir)))
        }
        Raw::Own | Raw::Other => bail!("送信できるテキストまたは画像がない"),
    }
}

fn capture(engine: &'static Arc<Engine>, at: SystemTime, raw: Raw, target: Option<String>) {
    if matches!(raw, Raw::Own) {
        return;
    }
    engine.clip_changed(at);
    if matches!(raw, Raw::Other) {
        return;
    }
    // Image conversion and the local privacy classifier must not block input.
    static JOBS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let Ok(slot) = JOBS.try_acquire() else {
        engine.clip_notice("コピーの処理中。少し待って送信し直す");
        return;
    };
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        match materialize(engine, raw) {
            Ok(event) => match target {
                Some(id) => engine.capture_for(at, event, Some(&id)),
                None => engine.capture(at, event),
            },
            Err(_) => engine.clip_notice("コピーを読み取れなかった"),
        }
    });
}

pub(crate) fn send_clip(engine: &'static Arc<Engine>, target: &str) -> Result<()> {
    let at = SystemTime::now();
    let mask = engine.target_clip_mask(target);
    ensure!(
        !isolated() && mask & (TEXT | MEDIA) != 0,
        "送信を許可した機器に接続してから実行する"
    );
    let serial = native::sequence();
    let raw = native::read(mask)?;
    ensure!(serial == native::sequence(), "クリップボードが変更された");
    ensure!(
        !matches!(raw, Raw::Other | Raw::Own),
        "送信できるテキストまたは画像がない"
    );
    capture(engine, at, raw, Some(target.to_owned()));
    Ok(())
}

pub(crate) async fn send_paths(
    engine: &'static Arc<Engine>,
    target: String,
    folder: bool,
) -> Result<()> {
    let dialog = rfd::AsyncFileDialog::new().set_title("この機器に送る項目を選択");
    let files = if folder {
        dialog.pick_folders().await
    } else {
        dialog.pick_files().await
    };
    let Some(files) = files else {
        return Ok(());
    };
    let mask = engine.target_clip_mask(&target);
    let kinds = if folder { FOLDERS } else { FILES | MEDIA };
    ensure!(mask & kinds != 0, "機器の接続と許可した種類を確認する");
    let paths = files
        .into_iter()
        .map(|file| file.path().to_owned())
        .collect::<Vec<_>>();
    ensure!(
        !paths.is_empty() && paths.len() <= 4096,
        "選んだ項目数が上限を超えた"
    );
    for path in &paths {
        let md = path.symlink_metadata()?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .context("ファイル名が無効")?;
        ensure!(
            path.is_absolute() && if folder { md.is_dir() } else { md.is_file() },
            "通常のファイル・フォルダーだけを送信できる"
        );
        ensure!(
            crate::service::clipboard::included(mask, name, folder),
            "許可していない種類を含んでいる"
        );
    }
    capture(
        engine,
        SystemTime::now(),
        Raw::Content(Data::Paths(paths, None)),
        Some(target),
    );
    Ok(())
}

pub(crate) fn copy_clipboard(engine: &Engine, serial: u64, auto: bool) -> Result<()> {
    ensure!(!isolated(), "テスト中はクリップボードを使用できない");
    let data = engine
        .desktop_clip(serial, auto)
        .context("受信内容の期限が切れた")?;
    native::write(data)
}

pub(crate) fn use_desktop(engine: &'static Arc<Engine>) {
    dioxus::prelude::use_future(move || async move {
        if isolated() {
            return;
        }
        native::initialize();
        let mut last = native::sequence();
        let mut previous = SystemTime::now();
        let mut delivered = None;
        loop {
            tokio::time::sleep(Duration::from_millis(180)).await;
            let now = SystemTime::now();
            let current = native::sequence();
            if last != current && automatic() {
                last = current;
                let mask = engine.clip_mask();
                if mask != 0 || engine.desktop_receipt().is_some() {
                    match native::read(mask) {
                        Ok(event) if current == native::sequence() => {
                            // Use the previous boundary so interleaved connection
                            // grants cannot be used for an older clipboard event.
                            capture(engine, previous, event, None);
                        }
                        Ok(_) => {}
                        Err(_) => {
                            engine.clip_changed(previous);
                            if mask != 0 {
                                engine.clip_notice("コピーを読み取れなかった");
                            }
                        }
                    }
                } else {
                    // A local edit also takes precedence during a receive-only
                    // transfer. No clipboard payload needs to be inspected.
                    engine.clip_changed(previous);
                }
            }
            previous = now;
            if let Some((serial, enabled)) = engine.desktop_receipt()
                && delivered != Some(serial)
            {
                delivered = Some(serial);
                let copied = enabled
                    && automatic()
                    && last == native::sequence()
                    && copy_clipboard(engine, serial, true).is_ok();
                engine.notify_os(
                    NoticeKind::Receipt,
                    if copied {
                        "受信した内容をコピーした"
                    } else {
                        "受信した内容は同期画面からコピーできる"
                    },
                );
            }
        }
    });
}

pub(crate) fn notice(kind: NoticeKind, message: &str) {
    if isolated() {
        return;
    }
    // Notification daemons may stall. A bounded mailbox keeps both the UI
    // and sync workers responsive, even when the session bus is unavailable.
    static QUEUE: LazyLock<mpsc::SyncSender<(NoticeKind, String)>> = LazyLock::new(|| {
        let (tx, rx) = mpsc::sync_channel::<(NoticeKind, String)>(32);
        std::thread::spawn(move || {
            for (kind, message) in rx {
                let _ = native::notify(kind, &message);
            }
        });
        tx
    });
    let clean = message
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(256)
        .collect();
    let _ = QUEUE.try_send((kind, clean));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_urls_escape_reserved_and_non_ascii_names() -> Result<()> {
        let path = PathBuf::from("/tmp/a #?あ.txt");
        let urls = file_urls(std::slice::from_ref(&path))?;
        assert_eq!(url::Url::parse(&urls[0])?.to_file_path().unwrap(), path);
        assert!(file_urls(&[PathBuf::from("relative")]).is_err());
        Ok(())
    }
}
