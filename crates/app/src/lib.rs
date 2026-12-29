mod data;
mod lan;
mod platform;
mod service;
#[cfg(windows)]
mod startup;
#[cfg(windows)]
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
    use dioxus::prelude::{Element, VirtualDom};
    use dioxus_desktop::{
        DesktopContext,
        tao::event::{Event, WindowEvent},
    };
    use std::{
        cell::RefCell,
        sync::atomic::{AtomicBool, Ordering},
    };

    type Slot = std::rc::Rc<RefCell<Option<DesktopContext>>>;

    fn app(slot: Slot) -> Element {
        *slot.borrow_mut() = Some(dioxus_desktop::window());
        super::ui::app()
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn main() {
        static STARTED: AtomicBool = AtomicBool::new(false);
        if STARTED.swap(true, Ordering::AcqRel) {
            return;
        }
        super::platform::init_looper();
        let slot = Slot::default();
        let dom = VirtualDom::new_with_props(app, slot.clone());
        let mut detached = false;
        let options = super::options()
            .with_exits_when_last_window_closes(false)
            .with_custom_event_handler(move |event, _| match event {
                Event::WindowEvent {
                    event: WindowEvent::Destroyed,
                    ..
                } => detached = true,
                Event::Resumed if detached => {
                    detached = false;
                    if let Some(w) = slot.borrow_mut().take() {
                        drop(w.new_window(
                            VirtualDom::new_with_props(app, slot.clone()),
                            super::options(),
                        ));
                    }
                }
                _ => {}
            });
        dioxus_desktop::launch::launch_virtual_dom(dom, options);
    }
}

#[cfg(target_os = "android")]
pub use mobile::main as launch;
#[cfg(not(target_os = "android"))]
pub fn launch() {
    // Acquire the instance lock before creating another WebView profile.
    #[cfg(windows)]
    if service::already_running() {
        return;
    }
    #[cfg(windows)]
    let to_tray = std::env::args_os().skip(1).any(|x| x == "--tray") && service::engine().is_ok();
    #[cfg(windows)]
    if to_tray && service::engine().is_ok_and(|e| !e.settings().resident) {
        return;
    }
    let config = options();
    let config = {
        use dioxus_desktop::{LogicalSize, WindowBuilder, icon_from_memory};
        let window = WindowBuilder::new()
            .with_title("N2K")
            .with_inner_size(LogicalSize::new(940., 780.))
            .with_min_inner_size(LogicalSize::new(420., 490.));
        #[cfg(windows)]
        let window = window.with_visible(!to_tray);
        let config = config.with_window(window).with_icon(
            icon_from_memory(include_bytes!("../assets/n2k.ico")).expect("embedded icon"),
        );
        if let Ok(info) = platform::info() {
            config.with_data_directory(info.state.join("WebView"))
        } else {
            config
        }
    };
    dioxus_desktop::launch::launch_virtual_dom(dioxus::prelude::VirtualDom::new(ui::app), config);
}
