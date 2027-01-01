mod data;
mod lan;
#[cfg(target_os = "linux")]
mod password;
mod platform;
mod service;
#[cfg(windows)]
mod startup;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "platform/login.rs"]
mod startup;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod tray;
mod ui;

fn options() -> dioxus_desktop::Config {
    dioxus_desktop::Config::new()
        .with_menu(None)
        .with_navigation_handler(|_| false)
        .with_background_color((246, 247, 250, 255))
        .with_custom_index(
            r#"<!doctype html><html lang="ja"><head><meta charset="utf-8"><title>N2K</title><link rel="icon" href="data:,">
            <meta name="viewport" content="width=device-width, initial-scale=1">
            <script>
              // Android 11's original WebView lacks FinalizationRegistry.
              // The one Dioxus channel (pull.js) lives until pagehide.
              if (!window.FinalizationRegistry) window.finalizationRegistry = { register() {} };
            </script>
            </head><body><div id="main"></div></body></html>"#
                .into(),
        )
        .with_custom_head(format!(
            "<style>{}</style>",
            include_str!("../assets/style.css")
        ))
}

// The foreground service and the renderer share a process, but not an
// Activity lifetime. Destroying one WebView must not exit the process or
// start an additional Rust event loop the next time a window is requested.
#[cfg(target_os = "android")]
mod mobile {
    use dioxus::core::{ScopeId, VirtualDom, try_consume_context};
    use dioxus_desktop::{
        DesktopContext,
        tao::event::{Event, WindowEvent},
    };
    use std::{
        rc::Rc,
        sync::atomic::{AtomicBool, Ordering},
    };

    // Android loads this symbol directly. The Rust test harness supplies its own main.
    #[cfg_attr(not(test), unsafe(no_mangle))]
    pub extern "C" fn main() {
        static STARTED: AtomicBool = AtomicBool::new(false);
        if STARTED.swap(true, Ordering::AcqRel) {
            return;
        }
        super::platform::init_looper();
        let dom = VirtualDom::new(super::ui::app);
        let mut current = Rc::downgrade(&dom.runtime());
        let mut detached = None;
        let options = super::options()
            .with_exits_when_last_window_closes(false)
            .with_custom_event_handler(move |event, _| match event {
                Event::WindowEvent {
                    event: WindowEvent::Destroyed,
                    ..
                } => {
                    // Dioxus provides this context before the WebView's JS starts.
                    // The root component may never render if Android recreates the
                    // Activity during launch. Capture it before Dioxus drops the DOM.
                    detached = current.upgrade().and_then(|runtime| {
                        runtime.in_scope(ScopeId::ROOT, try_consume_context::<DesktopContext>)
                    });
                }
                Event::Resumed => {
                    if let Some(window) = detached.take() {
                        let next = VirtualDom::new(super::ui::app);
                        current = Rc::downgrade(&next.runtime());
                        drop(window.new_window(next, super::options()));
                    }
                }
                _ => {}
            });
        dioxus_desktop::launch::launch_virtual_dom(dom, options);
    }
}

#[cfg(target_os = "android")]
pub use mobile::main as launch;
#[cfg(target_os = "ios")]
pub fn launch() {
    platform::install();
    dioxus_desktop::launch::launch_virtual_dom(
        dioxus::prelude::VirtualDom::new(ui::app),
        options(),
    );
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn launch() {
    #[cfg(target_os = "linux")]
    n2k_secure::install_password_prompt(password::prompt);
    // Acquire the instance lock before creating another WebView profile.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if service::already_running() {
        return;
    }
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    let to_tray = std::env::args_os().skip(1).any(|x| x == "--tray") && service::engine().is_ok();
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    if to_tray && service::engine().is_ok_and(|e| !e.settings().resident) {
        return;
    }
    let config = options();
    let config = {
        #[cfg(windows)]
        use dioxus_desktop::tao::platform::windows::WindowBuilderExtWindows;
        use dioxus_desktop::{LogicalSize, WindowBuilder, icon_from_memory};
        let icon: dioxus_desktop::tao::window::Icon =
            icon_from_memory(include_bytes!("../assets/n2k.ico")).expect("embedded icon");
        let window = WindowBuilder::new()
            .with_title("N2K")
            .with_inner_size(LogicalSize::new(940., 780.))
            .with_min_inner_size(LogicalSize::new(420., 490.));
        #[cfg(windows)]
        let window = window
            .with_visible(!to_tray)
            .with_taskbar_icon(Some(icon.clone()));
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let window = window.with_visible(!to_tray);
        let config = config.with_window(window).with_icon(icon);
        if let Ok(info) = platform::info() {
            config.with_data_directory(info.state.join("WebView"))
        } else {
            config
        }
    };
    dioxus_desktop::launch::launch_virtual_dom(dioxus::prelude::VirtualDom::new(ui::app), config);
}
