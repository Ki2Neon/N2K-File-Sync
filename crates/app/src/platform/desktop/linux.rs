use super::*;
use gio::{BusType, Cancellable, DBusCallFlags, DBusSignalFlags};
use gtk::{
    Clipboard, TargetEntry, TargetFlags,
    glib::{self, ToVariant},
    prelude::*,
};
use std::{collections::HashMap, sync::atomic::AtomicU32};

const SERVICE: &str = "org.freedesktop.Notifications";
const OBJECT: &str = "/org/freedesktop/Notifications";
static IDS: [AtomicU32; 7] = [const { AtomicU32::new(0) }; 7];
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn bus() -> Result<gio::DBusConnection> {
    Ok(gio::bus_get_sync(BusType::Session, None::<&Cancellable>)?)
}

pub(crate) fn check_tray() -> Result<()> {
    let name = "org.freedesktop.DBus";
    let reply = bus()?.call_sync(
        Some(name),
        "/org/freedesktop/DBus",
        name,
        "NameHasOwner",
        Some(&("org.kde.StatusNotifierWatcher",).to_variant()),
        None,
        DBusCallFlags::NONE,
        400,
        None::<&Cancellable>,
    )?;
    ensure!(
        reply.get::<(bool,)>() == Some((true,)),
        "通知領域を利用できない"
    );
    // tray-icon's libappindicator backend panics if neither library is
    // installed. Probe the same names before handing control to it.
    for name in [
        "libayatana-appindicator3.so.1",
        "libappindicator3.so.1",
        "libayatana-appindicator3.so",
        "libappindicator3.so",
    ] {
        // SAFETY: fixed names for the same native GTK backend loaded by tray-icon.
        if unsafe { libloading::Library::new(name) }.is_ok() {
            return Ok(());
        }
    }
    bail!("AppIndicator が見つからない")
}

pub(super) fn initialize() {
    if automatic() {
        Clipboard::get(&gdk::SELECTION_CLIPBOARD).connect_local("owner-change", false, |_| {
            SEQUENCE.fetch_add(1, Ordering::Relaxed);
            None
        });
    }
    if let Ok(connection) = bus() {
        connection.signal_subscribe(
            Some(SERVICE),
            Some(SERVICE),
            Some("ActionInvoked"),
            Some(OBJECT),
            None,
            DBusSignalFlags::NONE,
            |_, _, _, _, _, args| {
                if let Some((id, action)) = args.get::<(u32, String)>()
                    && id != 0
                    && action == "default"
                    && IDS.iter().any(|entry| entry.load(Ordering::Relaxed) == id)
                    && let Ok(platform) = super::super::info()
                {
                    crate::tray::restore_existing(&platform.state);
                }
            },
        );
    }
}

pub(super) fn notify(kind: NoticeKind, message: &str) -> Result<()> {
    let slot = &IDS[(kind as u32).trailing_zeros() as usize];
    let old = slot.load(Ordering::Relaxed);
    let (method, args) = if message.is_empty() {
        if old == 0 {
            return Ok(());
        }
        ("CloseNotification", (old,).to_variant())
    } else {
        let title = format!("N2K · {}", kind.label());
        let escaped = glib::markup_escape_text(message);
        let actions = vec!["default", "N2K を開く"];
        let hints = HashMap::<String, glib::Variant>::new();
        let timeout = if kind == NoticeKind::Registration {
            180_000i32
        } else {
            8_000
        };
        (
            "Notify",
            (
                "N2K",
                old,
                "io.n2k.sync",
                title,
                escaped.as_str(),
                actions,
                hints,
                timeout,
            )
                .to_variant(),
        )
    };
    let reply = bus()?.call_sync(
        Some(SERVICE),
        OBJECT,
        SERVICE,
        method,
        Some(&args),
        None,
        DBusCallFlags::NONE,
        1000,
        None::<&Cancellable>,
    )?;
    slot.store(
        reply.get::<(u32,)>().map_or(0, |(id,)| id),
        Ordering::Relaxed,
    );
    Ok(())
}

pub(crate) fn automatic() -> bool {
    // XWayland cannot reliably observe clipboard ownership changes while
    // the app is hidden. Never attempt to bypass compositor restrictions.
    !isolated()
        && std::env::var_os("WAYLAND_DISPLAY").is_none()
        && std::env::var("XDG_SESSION_TYPE").as_deref() != Ok("wayland")
        && gtk::is_initialized_main_thread()
        && gdk::Display::default().is_some_and(|display| display.type_().name() == "GdkX11Display")
}

pub(super) fn sequence() -> u64 {
    SEQUENCE.load(Ordering::Relaxed)
}

pub(super) fn read(mask: u8) -> Result<Raw> {
    let clip = Clipboard::get(&gdk::SELECTION_CLIPBOARD);
    let targets = clip.wait_for_targets().unwrap_or_default();
    let has = |name: &str| targets.contains(&gdk::Atom::intern(name));
    if has(MARKER) {
        return Ok(Raw::Own);
    }
    if has("x-kde-passwordManagerHint")
        || has("application/x-kde-passwordManagerHint")
        || has("application/x-keepass2")
        || has("application/x-sensitive")
    {
        return Ok(Raw::Content(Data::Sensitive));
    }
    if has("text/uri-list") || has("x-special/gnome-copied-files") {
        return Ok(Raw::Other);
    }
    if mask & MEDIA != 0 && has("image/png") {
        let data = clip
            .wait_for_contents(&gdk::Atom::intern("image/png"))
            .context("画像を取得できない")?;
        ensure!(
            data.length() > 0 && data.length() as usize <= MAX_BITMAP,
            "画像サイズが上限を超えた"
        );
        return Ok(Raw::Bitmap(
            Zeroizing::new(data.data()),
            image::ImageFormat::Png,
        ));
    }
    if mask & TEXT != 0
        && let Some(text) = clip.wait_for_text()
    {
        return Ok(Raw::Content(Data::Text(text.to_string().into())));
    }
    Ok(Raw::Other)
}

pub(super) fn write(data: Data) -> Result<()> {
    let clip = Clipboard::get(&gdk::SELECTION_CLIPBOARD);
    let target = |name, value| TargetEntry::new(name, TargetFlags::empty(), value);
    let mut targets = vec![target(MARKER, 0)];
    let mut urls = Vec::new();
    let png = paste_png(&data);
    if png.is_some() {
        targets.push(target("image/png", 4));
    }
    match &data {
        Data::Text(_) => {
            for name in [
                "UTF8_STRING",
                "text/plain;charset=utf-8",
                "text/plain",
                "TEXT",
                "STRING",
            ] {
                targets.push(target(name, 1));
            }
        }
        Data::Paths(paths, _) => {
            urls = file_urls(paths)?;
            targets.push(target("text/uri-list", 2));
            targets.push(target("x-special/gnome-copied-files", 3));
        }
        Data::Sensitive => bail!("機密データをコピーできない"),
    }
    let ok = clip.set_with_data(&targets, move |_, selection, kind| match kind {
        1 => {
            if let Data::Text(text) = &data {
                selection.set_text(text);
            }
        }
        2 => {
            selection.set_uris(&urls.iter().map(String::as_str).collect::<Vec<_>>());
        }
        3 => selection.set(
            &selection.target(),
            8,
            format!("copy\n{}", urls.join("\n")).as_bytes(),
        ),
        4 => {
            if let Some(bytes) = &png {
                selection.set(&selection.target(), 8, bytes);
            }
        }
        _ => selection.set(&selection.target(), 8, &[1]),
    });
    ensure!(ok, "クリップボードに書き込めない");
    Ok(())
}
