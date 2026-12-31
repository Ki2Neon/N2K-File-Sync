//! Manual Android integration fixture. A fresh loopback-only peer supplies
//! synthetic copies without touching the Windows clipboard or real app state.
use super::*;
use crate::data::{FILES, FOLDERS, MEDIA, TEXT};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::{
    io::{BufRead, Cursor},
    process::{Command, Stdio},
    time::SystemTime,
};

fn frame(serial: &str, value: &str) -> Result<()> {
    let qr = qrcode::QrCode::new(value.as_bytes())?;
    let width = (qr.width() as u32 + 8) * 8;
    let image = image::GrayImage::from_fn(width, width, |x, y| {
        let inset = 32..width - 32;
        let black = inset.contains(&x)
            && inset.contains(&y)
            && qr[((x / 8 - 4) as usize, (y / 8 - 4) as usize)] == qrcode::Color::Dark;
        image::Luma([if black { 0 } else { 255 }])
    });
    let mut png = Cursor::new(Vec::new());
    image.write_to(&mut png, image::ImageFormat::Png)?;
    let mut child = Command::new("adb")
        .args([
            "-s",
            serial,
            "shell",
            "-T",
            "run-as io.n2k.sync sh -c 'base64 -d > cache/n2k-qr-frame.png'",
        ])
        .stdin(Stdio::piped())
        .spawn()?;
    // On Windows adb shell reads stdin in text mode (0x1a terminates a PNG).
    let encoded = zeroize::Zeroizing::new(STANDARD.encode(png.get_ref()));
    child
        .stdin
        .take()
        .context("adb stdin")?
        .write_all(encoded.as_bytes())?;
    ensure!(child.wait()?.success(), "could not supply scanner frame");
    Ok(())
}

#[test]
#[ignore = "interactive test with a dedicated Android debug emulator and no real clipboard"]
fn send_to_android() -> Result<()> {
    let serial = std::env::var("N2K_TEST_EMULATOR")?;
    let port_number = serial
        .strip_prefix("emulator-")
        .context("emulator required")?;
    ensure!(
        port_number.parse::<u16>().is_ok(),
        "invalid emulator serial"
    );
    let home = tempdir()?;
    let pc = device(home.path(), "QA PC", port());
    let data = home.path().join("samples");
    let folder = data.join("資料と写真");
    fs::create_dir_all(folder.join("写真/空フォルダー"))?;
    let photo = folder.join("写真/テスト.png");
    let text = folder.join("説明.txt");
    let video = data.join("movie.mp4");
    fs::write(&text, b"folder document")?;
    fs::write(&video, b"video file fixture")?;
    image::RgbImage::from_pixel(48, 36, image::Rgb([38, 124, 223])).save(&photo)?;
    eprintln!(
        "Ready: pair | request | cancel | status | text | image | files | folder | mixed | large | exit"
    );
    for line in std::io::stdin().lock().lines() {
        let cmd = line?;
        let paths = match cmd.trim() {
            "exit" => break,
            "pair" => {
                let t = pc.prepare_clipboard(Clipboard {
                    kinds: TEXT | MEDIA | FILES | FOLDERS,
                    ..Clipboard::default()
                })?;
                pc.offer_target(t, Method::Qr, None)?;
                let first = code(&pc);
                let (head, _) = first.rsplit_once(':').context("missing address")?;
                frame(&serial, &format!("{head}:10.0.2.2"))?;
                wait("second frame", || {
                    matches!(pc.snapshot().1.pair, PairView::Show { second: true, .. })
                });
                thread::sleep(Duration::from_millis(650));
                frame(&serial, &code(&pc))?;
                eprintln!("Confirm clipboard types on the emulator.");
                continue;
            }
            "request" => {
                let mut profile = Profile::new(&pc.platform);
                profile.root = folder.clone();
                let target = pc.prepare(profile, Kind::Folder, true)?;
                let peer = pc.settings().targets[0].devices[0].peer.clone();
                pc.attach_item(&peer, Some(target))?;
                eprintln!("Requested a folder on the registered emulator.");
                continue;
            }
            "cancel" => {
                pc.cancel_pair();
                continue;
            }
            "status" => {
                let (prefs, status) = pc.snapshot();
                eprintln!(
                    "connected mask {} | approval {} | errors {} | sent bytes {}",
                    pc.clip_mask(),
                    status.approval.is_some(),
                    status.errors.len(),
                    prefs
                        .history
                        .iter()
                        .map(|e| e.totals.sent_bytes)
                        .sum::<u64>()
                );
                continue;
            }
            "text" => Vec::new(),
            "image" => vec![photo.clone()],
            "files" => vec![text.clone(), video.clone()],
            "folder" => vec![folder.clone()],
            "mixed" => vec![folder.clone(), video.clone(), photo.clone()],
            "large" => {
                let big = data.join("large.bin");
                File::create(&big)?.set_len(110_000_000)?;
                vec![big]
            }
            _ => continue,
        };
        if pc.clip_mask() == 0 {
            eprintln!("Not connected");
            continue;
        }
        let event = if paths.is_empty() {
            clipboard::Data::Text("N2K paste test".to_owned().into())
        } else {
            clipboard::Data::Paths(paths, None)
        };
        pc.capture(SystemTime::now(), event);
        eprintln!("Queued {}", cmd.trim());
    }
    stop(pc);
    Ok(())
}
