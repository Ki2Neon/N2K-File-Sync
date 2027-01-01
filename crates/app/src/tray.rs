//! Desktop tray and single-instance activation. The instance lock, held by
//! the application, determines which process owns the sync engine.

use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::Rc,
};
#[cfg(windows)]
use std::{fs::OpenOptions, io, os::windows::fs::OpenOptionsExt};

use dioxus::prelude::{use_future, use_hook};
use dioxus_desktop::{
    DesktopContext, WindowCloseBehaviour, icon_from_memory,
    trayicon::{
        MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
        menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    },
    use_muda_event_handler, use_tray_icon_event_handler, use_tray_menu_event_handler, use_window,
};
#[cfg(windows)]
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

const SHOW: &str = "n2k.show";
const HIDE: &str = "n2k.hide";
const EXIT: &str = "n2k.exit";

struct Tray {
    icon: TrayIcon,
    #[cfg(unix)]
    status: MenuItem,
}

fn create_icon() -> anyhow::Result<Tray> {
    #[cfg(target_os = "linux")]
    crate::platform::check_tray()?;
    let menu = Menu::new();
    #[cfg(unix)]
    let status = MenuItem::new("N2K", false, None);
    #[cfg(unix)]
    menu.append(&status)?;
    menu.append_items(&[
        &MenuItem::with_id(SHOW, "ウィンドウを表示", true, None),
        &MenuItem::with_id(HIDE, "トレイに戻す", true, None),
        &PredefinedMenuItem::separator(),
        &MenuItem::with_id(EXIT, "N2K を終了", true, None),
    ])?;
    let icon = TrayIconBuilder::new()
        .with_tooltip("N2K")
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(cfg!(target_os = "macos"))
        .with_icon(icon_from_memory(include_bytes!("../assets/n2k.ico"))?)
        .build()?;
    Ok(Tray {
        icon,
        #[cfg(unix)]
        status,
    })
}

fn show(window: &DesktopContext) {
    window.set_visible(true);
    if window.is_minimized() {
        window.set_minimized(false);
    }
    window.set_focus();
}

/// Call once in the root component that owns the instance lock. Keep the
/// window closable if the tray couldn't be created.
pub fn use_tray(resident: bool, tooltip: &str) {
    let window = use_window();
    #[cfg(target_os = "macos")]
    {
        let dock_window = window.clone();
        dioxus_desktop::use_wry_event_handler(move |event, _| {
            if matches!(event, dioxus_desktop::tao::event::Event::Reopen { .. }) {
                show(&dock_window);
            }
        });
    }
    let icon = use_hook(|| Rc::new(RefCell::new(None::<Tray>)));
    let requested = use_hook(|| Rc::new(Cell::new(false)));
    if requested.replace(resident) != resident {
        let tray = if resident {
            create_icon()
                .map_err(|e| eprintln!("トレイを作成できない。{e:#}"))
                .ok()
        } else {
            None
        };
        window.set_close_behavior(if tray.is_some() {
            WindowCloseBehaviour::WindowHides
        } else {
            if resident {
                let fallback = window.clone();
                dioxus::prelude::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    show(&fallback);
                });
            }
            WindowCloseBehaviour::WindowCloses
        });
        icon.replace(tray);
    }

    if let Some(current) = icon.borrow().as_ref() {
        let _ = current.icon.set_tooltip(Some(tooltip));
        #[cfg(unix)]
        current.status.set_text(tooltip.replace('\n', " · "));
    }
    let menu_window = window.clone();
    let on_menu = move |event: &MenuEvent| match event.id().as_ref() {
        SHOW => show(&menu_window),
        HIDE if icon.borrow().is_some() => menu_window.set_visible(false),
        EXIT => {
            menu_window.set_close_behavior(WindowCloseBehaviour::WindowCloses);
            menu_window.close();
        }
        _ => {}
    };
    // Dioxus 0.7 shares muda's global menu handler with tray-icon. Either
    // event route may receive these commands depending on registration order.
    use_muda_event_handler(on_menu.clone());
    use_tray_menu_event_handler(on_menu);
    let click_window = window.clone();
    use_tray_icon_event_handler(move |event| {
        if matches!(
            event,
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
        ) {
            show(&click_window);
        }
    });
    use_future(move || {
        let window = window.clone();
        async move {
            if let Err(error) = listen(window).await {
                eprintln!("再表示の通知を受信できない。{error:#}");
            }
        }
    });
}

// A connection is the entire request. Nothing can be read, executed or
// configured by this pipe. Each local app data directory has its own name.
#[cfg(windows)]
fn pipe_name(state: &Path) -> io::Result<String> {
    let path = state.canonicalize()?;
    let key = blake3::hash(path.as_os_str().as_encoded_bytes());
    Ok(format!(r"\\.\pipe\N2K-show-{key}"))
}

#[cfg(windows)]
fn server(state: &Path) -> io::Result<NamedPipeServer> {
    ServerOptions::new()
        .access_outbound(false)
        .reject_remote_clients(true)
        .first_pipe_instance(true)
        .max_instances(1)
        .create(pipe_name(state)?)
}

#[cfg(windows)]
async fn listen(window: DesktopContext) -> anyhow::Result<()> {
    let pipe = server(&crate::platform::info()?.state)?;
    loop {
        pipe.connect().await?;
        show(&window);
        pipe.disconnect()?;
    }
}

/// Notify the current owner after an instance lock conflict. Opening the
/// local pipe requests only a window restore, with anonymous client QoS.
#[cfg(windows)]
pub fn restore_existing(state: &Path) -> bool {
    notify(state).is_ok()
}

#[cfg(windows)]
fn notify(state: &Path) -> io::Result<()> {
    OpenOptions::new()
        .write(true)
        .security_qos_flags(0)
        .open(pipe_name(state)?)?;
    Ok(())
}

// Only the process holding the instance lock may replace a stale socket.
// Never interpret a message as a path or a command.
#[cfg(unix)]
fn bind(state: &Path) -> std::io::Result<tokio::net::UnixDatagram> {
    use std::{fs, os::unix::fs::FileTypeExt};
    let path = state.join("show.sock");
    if let Ok(meta) = fs::symlink_metadata(&path)
        && meta.file_type().is_socket()
    {
        fs::remove_file(&path)?;
    }
    tokio::net::UnixDatagram::bind(path)
}

#[cfg(unix)]
async fn listen(window: DesktopContext) -> anyhow::Result<()> {
    let socket = bind(&crate::platform::info()?.state)?;
    let mut packet = [0; 2];
    loop {
        if socket.recv(&mut packet).await? == 1 && packet[0] == 1 {
            show(&window);
        }
    }
}

#[cfg(unix)]
pub fn restore_existing(state: &Path) -> bool {
    use std::os::unix::net::UnixDatagram;
    let Ok(socket) = UnixDatagram::unbound() else {
        return false;
    };
    let _ = socket.set_nonblocking(true);
    socket.send_to(&[1], state.join("show.sock")).is_ok()
}

#[cfg(all(test, unix))]
#[test]
fn activation_cannot_replace_a_file_and_is_scoped_to_the_state() -> anyhow::Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let dir = tempfile::tempdir()?;
            let other = tempfile::tempdir()?;
            let file = other.path().join("show.sock");
            std::fs::write(&file, b"untouched")?;
            assert!(bind(other.path()).is_err());
            assert!(!restore_existing(other.path()));
            assert_eq!(std::fs::read(&file)?, b"untouched");
            drop(bind(dir.path())?);
            let listener = bind(dir.path())?;
            assert!(restore_existing(dir.path()));
            let mut packet = [0; 2];
            assert_eq!(listener.recv(&mut packet).await?, 1);
            assert_eq!(packet, [1, 0]);
            Ok(())
        })
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn activation_is_local_to_the_locked_state_and_repeatable() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let owner = tempfile::tempdir().unwrap();
            let other = tempfile::tempdir().unwrap();
            assert!(!restore_existing(owner.path()));
            let pipe = server(owner.path()).unwrap();
            assert!(server(owner.path()).is_err());
            assert!(!restore_existing(other.path()));
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let listener = tokio::spawn(async move {
                for _ in 0..3 {
                    pipe.connect().await.unwrap();
                    pipe.disconnect().unwrap();
                    tx.send(()).unwrap();
                }
            });
            for attempt in 0..3 {
                notify(&owner.path().join("."))
                    .unwrap_or_else(|e| panic!("request {attempt}: {e:?}"));
                tokio::time::timeout(Duration::from_secs(3), rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
            }
            listener.await.unwrap();
        });
    }
}
