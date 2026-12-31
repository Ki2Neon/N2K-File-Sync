//! Real clipboard changes only. The message window belongs to this worker,
//! independent of the WebView. No injection, polling or simulated keystrokes.
use super::*;
use crate::{
    data::{FILES, FOLDERS, MEDIA, TEXT},
    service::{Engine, clipboard::Data},
};
use anyhow::{bail, ensure};
use image::{DynamicImage, ImageDecoder, ImageFormat};
use std::{
    ffi::{OsStr, OsString},
    io::{self, Cursor},
    os::windows::ffi::{OsStrExt, OsStringExt},
    ptr::{null, null_mut},
    sync::{Arc, Weak},
    thread,
    time::{Duration, SystemTime},
};
use windows_sys::Win32::{
    Foundation::{GlobalFree, HWND},
    Storage::FileSystem::GetDriveTypeW,
    System::{
        DataExchange::*,
        Memory::*,
        Ole::{CF_DIB, CF_HDROP, CF_UNICODETEXT},
    },
    UI::{Shell::DragQueryFileW, WindowsAndMessaging::*},
};
use zeroize::Zeroizing;

const MARKER: &str = "io.n2k.sync.received.v1";
const EXCLUDE: &str = "ExcludeClipboardContentFromMonitorProcessing";
const MAX_BITMAP: usize = 256 * 1024 * 1024;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

struct Window(HWND);
impl Window {
    fn new() -> Result<Self> {
        // SAFETY: standard system class, message-only parent, no user pointer.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                wide("STATIC").as_ptr(),
                null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                null_mut(),
                null(),
            )
        };
        if hwnd.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self(hwnd))
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: window created on and dropped by the same thread.
        unsafe {
            DestroyWindow(self.0);
        }
    }
}

struct Open<'a> {
    _window: &'a Window,
}
impl Drop for Open<'_> {
    fn drop(&mut self) {
        // SAFETY: one successful OpenClipboard on this thread.
        unsafe {
            CloseClipboard();
        }
    }
}

fn format(name: &str) -> Result<u32> {
    // SAFETY: null-terminated string is live for the duration of the call.
    let id = unsafe { RegisterClipboardFormatW(wide(name).as_ptr()) };
    ensure!(id != 0, "クリップボード形式を登録できない");
    Ok(id)
}

impl<'a> Open<'a> {
    fn acquire(window: &'a Window) -> Result<Self> {
        for _ in 0..12 {
            // SAFETY: window stays alive until after CloseClipboard.
            if unsafe { OpenClipboard(window.0) } != 0 {
                return Ok(Self { _window: window });
            }
            thread::sleep(Duration::from_millis(10));
        }
        bail!("クリップボードが使用中")
    }

    fn has(&self, id: u32) -> bool {
        // SAFETY: valid clipboard format.
        unsafe { IsClipboardFormatAvailable(id) != 0 }
    }

    fn bytes(&self, id: u32, limit: usize) -> Result<Zeroizing<Vec<u8>>> {
        // SAFETY: only HGLOBAL-backed formats. Copy while locked, never
        // free handles owned by the clipboard.
        unsafe {
            let handle = GetClipboardData(id);
            ensure!(!handle.is_null(), "データが見つからない");
            let len = GlobalSize(handle);
            ensure!(
                len > 0 && len <= limit,
                "クリップボードのデータ量が上限を超えた"
            );
            let data = GlobalLock(handle);
            ensure!(!data.is_null(), "クリップボードを開けない");
            let bytes = Zeroizing::new(std::slice::from_raw_parts(data.cast::<u8>(), len).to_vec());
            GlobalUnlock(handle);
            Ok(bytes)
        }
    }

    fn read(&self, mask: u8) -> Result<Option<Raw>> {
        if self.has(format(MARKER)?) {
            return Ok(None);
        }
        if self.has(format(EXCLUDE)?) {
            return Ok(Some(Raw::Sensitive));
        }
        for name in ["CanIncludeInClipboardHistory", "CanUploadToCloudClipboard"] {
            let id = format(name)?;
            if self.has(id)
                && !self
                    .bytes(id, 64)
                    .is_ok_and(|b| b.starts_with(&1u32.to_le_bytes()))
            {
                return Ok(Some(Raw::Sensitive));
            }
        }
        if self.has(CF_HDROP.into()) {
            if mask & (MEDIA | FILES | FOLDERS) == 0 {
                return Ok(Some(Raw::Ignored));
            }
            // SAFETY: CF_HDROP remains owned by the open clipboard.
            let paths = unsafe { drop_paths(GetClipboardData(CF_HDROP.into()))? };
            return Ok(Some(Raw::Paths(paths)));
        }
        for (id, png) in [(format("PNG")?, true), (u32::from(CF_DIB), false)] {
            if mask & MEDIA != 0 && self.has(id) {
                return Ok(Some(Raw::Bitmap(self.bytes(id, MAX_BITMAP)?, png)));
            }
        }
        if mask & TEXT != 0 && self.has(CF_UNICODETEXT.into()) {
            let bytes = self.bytes(CF_UNICODETEXT.into(), 16 * 1024 * 1024 + 64)?;
            let words = Zeroizing::new(
                bytes
                    .chunks_exact(2)
                    .map(|b| u16::from_le_bytes([b[0], b[1]]))
                    .take_while(|&u| u != 0)
                    .collect::<Vec<_>>(),
            );
            return Ok(Some(Raw::Text(String::from_utf16(&words)?.into())));
        }
        Ok(Some(Raw::Ignored))
    }

    fn put(&self, id: u32, bytes: &[u8]) -> Result<()> {
        // SAFETY: exactly bytes.len() bytes allocated and initialized.
        // SetClipboardData takes ownership only on success.
        unsafe {
            let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
            if memory.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            let ptr = GlobalLock(memory);
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast(), bytes.len());
                GlobalUnlock(memory);
                if !SetClipboardData(id, memory).is_null() {
                    return Ok(());
                }
            }
            let error = io::Error::last_os_error();
            GlobalFree(memory);
            Err(error.into())
        }
    }
}

/// Safety: the caller owns a live HDROP or has its clipboard open.
unsafe fn drop_paths(drop: windows_sys::Win32::UI::Shell::HDROP) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    // SAFETY: query count first, then allocate one terminated path at a time.
    unsafe {
        ensure!(!drop.is_null(), "ファイル一覧を取得できない");
        let n = DragQueryFileW(drop, u32::MAX, null_mut(), 0);
        ensure!(n <= 4096, "ファイル数が多すぎる");
        for i in 0..n {
            let len = DragQueryFileW(drop, i, null_mut(), 0);
            ensure!((1..=32767).contains(&len), "ファイル名が不正");
            let mut buf = vec![0u16; len as usize + 1];
            ensure!(
                DragQueryFileW(drop, i, buf.as_mut_ptr(), len + 1) == len,
                "コピーが更新された"
            );
            let path = PathBuf::from(OsString::from_wide(&buf[..len as usize]));
            if local(&path) {
                paths.push(path);
            }
        }
    }
    Ok(paths)
}

fn local(path: &Path) -> bool {
    let Some(Component::Prefix(p)) = path.components().next() else {
        return false;
    };
    let std::path::Prefix::Disk(letter) = p.kind() else {
        return false;
    };
    if !path.is_absolute() || path.components().any(|x| matches!(x, Component::ParentDir)) {
        return false;
    }
    let drive = [letter as u16, 58, 92, 0];
    // SAFETY: four code units make an absolute null-terminated drive root.
    matches!(unsafe { GetDriveTypeW(drive.as_ptr()) }, 2 | 3 | 6)
}

enum Raw {
    Ignored,
    Sensitive,
    Text(crate::service::Secret),
    Bitmap(Zeroizing<Vec<u8>>, bool),
    Paths(Vec<PathBuf>),
}

fn bitmap(bytes: &[u8], png: bool) -> Result<DynamicImage> {
    if png {
        return decode(Cursor::new(bytes), ImageFormat::Png);
    }
    let decoder = image::codecs::bmp::BmpDecoder::new_without_file_header(Cursor::new(bytes))?;
    ensure!(
        decoder.total_bytes() <= MAX_BITMAP as u64,
        "画像が大きすぎる"
    );
    Ok(DynamicImage::from_decoder(decoder)?)
}

fn decode(r: impl io::BufRead + io::Seek, format: ImageFormat) -> Result<DynamicImage> {
    let mut reader = image::ImageReader::with_format(r, format);
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_BITMAP as u64);
    limits.max_image_width = Some(32768);
    limits.max_image_height = Some(32768);
    reader.limits(limits);
    Ok(reader.decode()?)
}

fn capture(e: &Engine, w: &Window) -> Result<()> {
    let when = SystemTime::now();
    let mask = e.clip_mask();
    if mask == 0 {
        return Ok(());
    }
    let (raw, serial) = {
        let open = Open::acquire(w)?;
        (open.read(mask)?, clip_serial())
    };
    if raw.is_none() {
        return Ok(());
    }
    e.clip_changed(when);
    let event = match raw {
        None | Some(Raw::Ignored) => return Ok(()),
        Some(Raw::Sensitive) => Data::Sensitive,
        Some(Raw::Text(s)) => Data::Text(s),
        Some(Raw::Paths(p)) => Data::Paths(p, None),
        Some(Raw::Bitmap(bytes, png)) => {
            let dir = Arc::new(e.clip_temp()?);
            let path = dir.path().join("image.png");
            bitmap(&bytes, png)?.save_with_format(&path, ImageFormat::Png)?;
            Data::Paths(vec![path], Some(dir))
        }
    };
    if clip_serial() == serial {
        e.capture(when, event);
    }
    Ok(())
}

fn isolated() -> bool {
    cfg!(test) || (cfg!(debug_assertions) && std::env::var_os("N2K_TEST_DIR").is_some())
}
pub(crate) fn clip_serial() -> u64 {
    // SAFETY: retrieves only the window station's monotonic counter.
    if isolated() {
        0
    } else {
        unsafe { GetClipboardSequenceNumber().into() }
    }
}

pub(crate) fn clip_cache(p: &Platform) -> Result<PathBuf> {
    Ok(p.state.join("clipboard"))
}

pub(crate) fn monitor_clipboard(engine: Weak<Engine>) {
    if isolated() {
        return;
    }
    thread::spawn(move || {
        let Ok(window) = Window::new() else {
            return;
        };
        // SAFETY: listener window belongs to this thread; destruction
        // unregisters it on shutdown.
        unsafe {
            if AddClipboardFormatListener(window.0) == 0 {
                return;
            }
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                if msg.message == WM_CLIPBOARDUPDATE {
                    let Some(e) = engine.upgrade() else {
                        break;
                    };
                    if capture(&e, &window).is_err() {
                        e.clip_notice("コピーを読み取れなかった");
                    }
                }
                DispatchMessageW(&msg);
            }
            RemoveClipboardFormatListener(window.0);
        }
    });
}

fn dropfiles(paths: &[PathBuf]) -> Vec<u8> {
    // DROPFILES header is 20 bytes, fWide=TRUE, then a double-null list.
    let mut data = vec![0; 20];
    data[0] = 20;
    data[16] = 1;
    for p in paths {
        data.extend(
            OsStr::new(p)
                .encode_wide()
                .chain([0])
                .flat_map(u16::to_le_bytes),
        );
    }
    data.extend([0, 0]);
    data
}

fn as_dib(path: &Path) -> Result<Vec<u8>> {
    let format = ImageFormat::from_path(path)?;
    let file = std::fs::File::open(path)?;
    ensure!(
        file.metadata()?.len() <= MAX_BITMAP as u64,
        "画像が大きすぎる"
    );
    let image = decode(io::BufReader::new(file), format)?;
    let mut bmp = Cursor::new(Vec::new());
    image.write_to(&mut bmp, ImageFormat::Bmp)?;
    let mut raw = bmp.into_inner();
    raw.drain(..14);
    Ok(raw)
}

pub(crate) fn apply_clip(
    expected: u64,
    data: &Data,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<bool> {
    if isolated() {
        return Ok(false);
    }
    write_clip(expected, data, stop)
}

struct ClipboardFormats {
    id: u32,
    bytes: Zeroizing<Vec<u8>>,
    dib: Option<Vec<u8>>,
}

fn formats(data: &Data) -> Option<ClipboardFormats> {
    let (id, bytes, dib) = match data {
        Data::Text(s) => (
            u32::from(CF_UNICODETEXT),
            s.encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect(),
            None,
        ),
        Data::Paths(paths, _) => {
            let image = if paths.len() == 1 && paths[0].is_file() {
                as_dib(&paths[0]).ok()
            } else {
                None
            };
            (u32::from(CF_HDROP), dropfiles(paths), image)
        }
        Data::Sensitive => return None,
    };
    Some(ClipboardFormats {
        id,
        bytes: Zeroizing::new(bytes),
        dib,
    })
}

fn write_clip(expected: u64, data: &Data, stop: &std::sync::atomic::AtomicBool) -> Result<bool> {
    let Some(ClipboardFormats { id, bytes, dib }) = formats(data) else {
        return Ok(false);
    };
    let w = Window::new()?;
    let open = Open::acquire(&w)?;
    // SAFETY: query the sequence again while we hold the clipboard.
    if expected != u64::from(unsafe { GetClipboardSequenceNumber() })
        || stop.load(std::sync::atomic::Ordering::Acquire)
    {
        return Ok(false);
    }
    let marker = format(MARKER)?;
    let private = format(EXCLUDE)?;
    // SAFETY: the clipboard is held by the live owner window.
    ensure!(
        unsafe { EmptyClipboard() } != 0,
        "クリップボードを書き換えられない"
    );
    open.put(marker, &1u32.to_le_bytes())?;
    open.put(private, &1u32.to_le_bytes())?;
    open.put(id, &bytes)?;
    if let Some(image) = dib {
        let _ = open.put(CF_DIB.into(), &image);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires Windows permission to create an exclusive named station"]
    fn isolated_window_station_clipboard_roundtrip() -> Result<()> {
        use std::sync::atomic::AtomicBool;
        use windows_sys::Win32::System::StationsAndDesktops::*;
        const CHILD: &str = "N2K_TEST_CLIP_STATION";
        if std::env::var_os(CHILD).is_none() {
            let exe = std::env::current_exe()?;
            let name = std::thread::current().name().unwrap().to_owned();
            let output = std::process::Command::new(exe)
                .env(CHILD, "child")
                .args(["--ignored", "--exact", &name, "--nocapture"])
                .output()?;
            ensure!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "isolated clipboard test failed: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }
        // A separate desktop on WinSta0 would still share the user's
        // clipboard. Switch this single-test child to an entirely new
        // station, and fail closed unless its exact name can be verified.
        let name = format!("N2K-Test-Station-{}", std::process::id());
        // SAFETY: UTF-16 arguments are terminated. New station and desktop
        // handles live until child process exit. No clipboard call precedes
        // the independent station and desktop checks.
        unsafe {
            let station =
                CreateWindowStationW(wide(&name).as_ptr(), CWF_CREATE_ONLY, 0x37f, null());
            ensure!(
                !station.is_null() && SetProcessWindowStation(station) != 0,
                "private station: {}",
                io::Error::last_os_error()
            );
            let desktop =
                CreateDesktopW(wide("Clipboard").as_ptr(), null(), null(), 0, 0x1ff, null());
            ensure!(
                !desktop.is_null() && SetThreadDesktop(desktop) != 0,
                "private desktop: {}",
                io::Error::last_os_error()
            );
            let mut actual = [0u16; 128];
            let mut needed = 0;
            ensure!(
                GetUserObjectInformationW(
                    GetProcessWindowStation(),
                    UOI_NAME,
                    actual.as_mut_ptr().cast(),
                    size_of_val(&actual) as u32,
                    &mut needed
                ) != 0,
                "cannot verify private station"
            );
            ensure!(
                actual.starts_with(&wide(&name)),
                "clipboard is not isolated"
            );
        }
        let listener = Window::new()?;
        // SAFETY: all owned handles belong to the verified station.
        unsafe {
            ensure!(
                AddClipboardFormatListener(listener.0) != 0,
                "clipboard listener failed"
            );
        }
        let window = Window::new()?;
        let publish = |id, bytes: &[u8]| -> Result<()> {
            let opened = Open::acquire(&window)?;
            // SAFETY: only the private test clipboard is held by this thread.
            unsafe {
                ensure!(EmptyClipboard() != 0, "empty test clipboard");
            }
            opened.put(id, bytes)
        };
        let text = wide("テスト / N2K")
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        publish(u32::from(CF_UNICODETEXT), &text)?;
        let mut message = MSG::default();
        // SAFETY: filter on the listener owned by this thread.
        let updated = (0..50).any(|_| {
            if unsafe {
                PeekMessageW(
                    &mut message,
                    listener.0,
                    WM_CLIPBOARDUPDATE,
                    WM_CLIPBOARDUPDATE,
                    PM_REMOVE,
                )
            } != 0
            {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
            false
        });
        assert!(updated);
        assert!(
            matches!(Open::acquire(&window)?.read(TEXT)?,Some(Raw::Text(s)) if &*s=="テスト / N2K")
        );
        let temp = tempfile::tempdir()?;
        let file = temp.path().join("写真.png");
        image::RgbImage::new(6, 3).save(&file)?;
        let paths = vec![file.clone(), temp.path().to_owned()];
        publish(CF_HDROP.into(), &dropfiles(&paths))?;
        assert!(matches!(Open::acquire(&window)?.read(15)?,Some(Raw::Paths(p)) if p==paths));
        publish(format(EXCLUDE)?, &1u32.to_le_bytes())?;
        assert!(matches!(
            Open::acquire(&window)?.read(15)?,
            Some(Raw::Sensitive)
        ));
        let payload = Data::Paths(vec![file], None);
        // SAFETY: query the private station's sequence.
        let sequence = u64::from(unsafe { GetClipboardSequenceNumber() });
        assert!(!write_clip(
            sequence.wrapping_add(1),
            &payload,
            &AtomicBool::new(false)
        )?);
        assert!(!write_clip(sequence, &payload, &AtomicBool::new(true))?);
        assert!(write_clip(sequence, &payload, &AtomicBool::new(false))?);
        let opened = Open::acquire(&window)?;
        assert!(opened.has(CF_HDROP.into()) && opened.has(CF_DIB.into()));
        assert!(opened.read(15)?.is_none(), "must not echo a received item");
        Ok(())
    }

    #[test]
    fn received_formats_offer_paths_to_explorer_and_pixels_to_image_editors() -> Result<()> {
        let root = tempfile::tempdir()?;
        let folder = root.path().join("写真");
        std::fs::create_dir(&folder)?;
        let file = root.path().join("文書.txt");
        std::fs::write(&file, "sample")?;
        let png = root.path().join("写真.png");
        let sample = image::RgbImage::from_pixel(3, 2, image::Rgb([200, 60, 10]));
        sample.save(&png)?;
        for paths in [
            vec![folder.clone()],
            vec![file.clone()],
            vec![png.clone()],
            vec![file, folder, png.clone()],
        ] {
            let image_only = paths.len() == 1 && paths[0] == png;
            let expected = dropfiles(&paths);
            let native = formats(&Data::Paths(paths, None)).unwrap();
            assert_eq!(native.id, u32::from(CF_HDROP));
            assert_eq!(*native.bytes, expected);
            assert_eq!(native.dib.is_some(), image_only);
            if let Some(pixels) = native.dib {
                assert_eq!(bitmap(&pixels, false)?.into_rgb8(), sample);
            }
        }
        let text = formats(&Data::Text("貼り付け".to_owned().into())).unwrap();
        assert_eq!(text.id, u32::from(CF_UNICODETEXT));
        assert_eq!(
            *text.bytes,
            wide("貼り付け")
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        );
        assert!(formats(&Data::Sensitive).is_none());
        Ok(())
    }

    #[test]
    fn hdrop_and_dib_roundtrip_without_accessing_user_clipboard() -> Result<()> {
        let bytes = dropfiles(&[PathBuf::from(r"C:\日本語\a"), PathBuf::from(r"C:\B")]);
        // Exercise the actual Windows HDROP decoder on an owned allocation,
        // without opening the interactive clipboard.
        // SAFETY: contents are initialized, unlocked, queried and freed in order.
        let parsed = unsafe {
            let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
            ensure!(!memory.is_null(), "cannot allocate test data");
            let data = GlobalLock(memory);
            ensure!(!data.is_null(), "cannot lock test data");
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), data.cast(), bytes.len());
            GlobalUnlock(memory);
            let result = drop_paths(memory);
            GlobalFree(memory);
            result?
        };
        assert_eq!(
            parsed,
            vec![PathBuf::from(r"C:\日本語\a"), PathBuf::from(r"C:\B")]
        );
        assert_eq!(bytes[0], 20);
        assert_eq!(bytes[16], 1);
        let buf = bytes[20..]
            .chunks_exact(2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect::<Vec<_>>();
        assert_eq!(String::from_utf16(&buf)?, "C:\\日本語\\a\0C:\\B\0\0");
        let home = tempfile::tempdir()?;
        let png = home.path().join("red.png");
        let image = image::RgbImage::from_pixel(3, 2, image::Rgb([250, 31, 9]));
        image.save(&png)?;
        let dib = as_dib(&png)?;
        assert_eq!(bitmap(&dib, false)?.into_rgb8(), image);
        assert!(bitmap(&[0; 32], false).is_err());
        assert!(!local(Path::new(r"\\server\share\abc.txt")));
        Ok(())
    }
}
