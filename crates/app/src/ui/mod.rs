//! The WebView holds presentation state. Pairing, sockets and file ownership
//! all live in the process-wide engine, including while the view is hidden.
mod art;
mod dialogs;
mod home;
mod library;
#[cfg(target_os = "android")]
mod picker;

use anyhow::Result;
use dioxus::{core::spawn_forever, prelude::*};
use std::{path::PathBuf, sync::Arc, time::Duration};

use crate::{
    data::{Entry, Link, Profile, Settings, Target, Theme, bytes, speed},
    platform::{self, MOBILE, Platform},
    service::{self, Engine, Method, PairView, Status},
};
use art::{icon, logo};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Home,
    Devices,
    History,
    Settings,
}

#[derive(Clone, Default, PartialEq)]
enum Modal {
    #[default]
    None,
    Add,
    #[cfg(not(target_os = "android"))]
    Connect(String),
    #[cfg(not(target_os = "android"))]
    Usb(String, String),
    Remove(String, Option<String>),
    Name,
    Clear,
    Entry(Box<Entry>),
    Pair,
    #[cfg(target_os = "android")]
    Browse,
    Error(String),
}

#[derive(Clone, Copy)]
struct Ui {
    engine: &'static Arc<Engine>,
    platform: Signal<Platform>,
    prefs: Signal<Settings>,
    status: Signal<Status>,
    page: Signal<Page>,
    detail: Signal<String>,
    modal: Signal<Modal>,
    toast: Signal<String>,
    busy: Signal<bool>,
}

impl Ui {
    fn error(mut self, e: impl std::fmt::Display) {
        self.modal.set(Modal::Error(format!("{e:#}")));
    }

    fn notify(mut self, message: String) {
        self.toast.set(message.clone());
        spawn_forever(async move {
            tokio::time::sleep(Duration::from_secs(4)).await;
            if *self.toast.peek() == message {
                self.toast.set(String::new());
            }
        });
    }

    fn back(mut self) {
        let modal = self.modal.peek().clone();
        if modal != Modal::None {
            if modal == Modal::Pair {
                self.engine.cancel_pair();
            }
            self.modal.set(Modal::None);
        } else if !self.detail.peek().is_empty() {
            self.detail.set(String::new());
        } else if *self.page.peek() != Page::Home {
            self.switch(Page::Home);
        } else {
            #[cfg(target_os = "android")]
            platform::minimize();
        }
    }

    fn switch(mut self, page: Page) {
        self.modal.set(Modal::None);
        self.detail.set(String::new());
        self.page.set(page);
    }

    fn open(mut self, id: String) {
        self.modal.set(Modal::None);
        self.detail.set(id);
    }

    fn change(mut self, f: impl FnOnce(&mut Settings) -> Result<()>) -> bool {
        match self.engine.edit(f) {
            Ok(()) => {
                self.prefs.set(self.engine.settings());
                true
            }
            Err(e) => {
                self.error(e);
                false
            }
        }
    }

    fn choose(self, path: PathBuf) {
        let mut profile = Profile::new(&self.platform.peek());
        profile.root = path;
        self.add(profile);
    }

    fn add(mut self, mut profile: Profile) {
        if *self.busy.peek() {
            return;
        }
        self.busy.set(true);
        // Publishing the first target unmounts Empty. The window owns the
        // operation so that navigation cannot cancel the busy reset or detail.
        spawn_forever(async move {
            let result = tokio::task::spawn_blocking(move || {
                #[cfg(target_os = "android")]
                let selection = profile.tree_uri.clone();
                let added = (|| {
                    if let Some(uri) = &profile.tree_uri {
                        profile.root = platform::tree_label(uri)?.into();
                    }
                    self.engine.add(profile)
                })();
                #[cfg(target_os = "android")]
                if let Some(uri) = selection {
                    platform::finish_folder(&uri)?;
                }
                added
            })
            .await;
            self.busy.set(false);
            #[cfg(target_os = "android")]
            if !matches!(result, Ok(Ok(_))) {
                let _ = self.engine.retain_folders();
            }
            match result {
                Ok(Ok(id)) => {
                    self.prefs.set(self.engine.settings());
                    self.page.set(Page::Home);
                    self.open(id);
                }
                Ok(Err(e)) => self.error(e),
                Err(e) => self.error(e),
            }
            #[cfg(target_os = "android")]
            self.folder_result();
        });
    }

    fn pick(mut self, folder: bool) {
        if *self.busy.peek() {
            return;
        }
        self.modal.set(Modal::None);
        #[cfg(not(target_os = "android"))]
        {
            // The button can belong to the Add dialog that just closed.
            self.busy.set(true);
            spawn_forever(async move {
                let dialog = rfd::AsyncFileDialog::new();
                let path = if folder {
                    dialog
                        .set_title("同期するフォルダーを選択")
                        .pick_folder()
                        .await
                } else {
                    dialog.set_title("同期するファイルを選択").pick_file().await
                };
                self.busy.set(false);
                if let Some(path) = path {
                    self.choose(path.path().to_owned());
                }
            });
        }
        #[cfg(target_os = "android")]
        if folder {
            if let Err(e) = platform::choose_folder(None) {
                self.error(e);
            }
        } else {
            self.modal.set(Modal::Browse);
        }
    }

    #[cfg(target_os = "android")]
    fn folder_result(self) {
        if *self.busy.peek() {
            return;
        }
        match platform::take_folder_result() {
            Ok(Some(uri)) => {
                let mut profile = Profile::new(&self.platform.peek());
                profile.tree_uri = Some(uri);
                self.add(profile);
            }
            Ok(None) => (),
            Err(e) => self.error(e),
        }
    }

    fn connect(mut self, target: Option<String>) {
        if *self.busy.peek() {
            return;
        }
        #[cfg(target_os = "android")]
        {
            if let Err(e) = self.engine.scan(target) {
                self.error(e);
            } else {
                self.modal.set(Modal::Pair);
            }
        }
        #[cfg(not(target_os = "android"))]
        if let Some(target) = target {
            self.modal.set(Modal::Connect(target));
        }
    }

    fn refresh(mut self) {
        let (prefs, status) = self.engine.snapshot();
        if *self.prefs.peek() != prefs {
            self.prefs.set(prefs);
        }
        match &status.pair {
            PairView::Done(id, name) => {
                self.engine.dismiss_pair();
                self.page.set(Page::Home);
                self.open(id.clone());
                self.notify(format!("{name} を登録した"));
            }
            PairView::Failed(_) => self.modal.set(Modal::Pair),
            PairView::None if *self.modal.peek() == Modal::Pair => self.modal.set(Modal::None),
            _ => {}
        }
        self.status.set(status);
    }
}

pub fn app() -> Element {
    match service::engine() {
        Ok(_) => rsx! { Shell {} },
        Err(e) => rsx! {
            main { class: "fatal", {logo()} h1 { "N2K を起動できない" } p { "{e:#}" } }
        },
    }
}

#[component]
fn Shell() -> Element {
    let engine = service::engine().expect("startup checked");
    let initial = use_hook(|| engine.snapshot());
    #[allow(unused_mut)] // Android updates the platform signal on Activity events.
    let mut ui = Ui {
        engine,
        platform: use_signal(|| platform::info().unwrap_or_else(|_| engine.platform.clone())),
        prefs: use_signal(|| initial.0),
        status: use_signal(|| initial.1),
        page: use_signal(Page::default),
        detail: use_signal(String::new),
        modal: use_signal(Modal::default),
        toast: use_signal(String::new),
        busy: use_signal(|| false),
    };
    use_context_provider(|| ui);
    use_future(move || async move {
        let mut events = engine.changes();
        ui.refresh();
        while events.changed().await.is_ok() {
            ui.refresh();
        }
    });
    #[cfg(target_os = "android")]
    use_future(move || async move {
        let mut events = platform::events();
        let settings = engine.settings();
        if let Err(e) = platform::set_theme(settings.theme.key())
            .and_then(|_| platform::set_resident(settings.resident))
        {
            ui.error(e);
        }
        ui.folder_result();
        loop {
            match events.recv().await {
                Ok(1 | 3 | 5 | 7) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    if let Ok(info) = platform::info()
                        && *ui.platform.peek() != info
                    {
                        ui.platform.set(info);
                    }
                    ui.folder_result();
                    engine.wake();
                }
                Ok(2) => ui.back(),
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                _ => {}
            }
        }
    });
    let prefs = ui.prefs.read();
    #[cfg(windows)]
    crate::tray::use_tray(prefs.resident);
    let theme = if MOBILE && prefs.theme == Theme::Auto {
        if ui.platform.read().dark {
            "dark"
        } else {
            "light"
        }
    } else {
        prefs.theme.key()
    };
    let current = *ui.page.read();
    let modal = *ui.modal.read() != Modal::None;
    let status = ui.status.read();
    let (tone, state) = if status.active.is_some() {
        ("on", "同期中")
    } else if !prefs.resident {
        ("off", "手動")
    } else if !status.issue.is_empty() || (MOBILE && !ui.platform.read().resident_error.is_empty())
    {
        ("warn", "要確認")
    } else {
        ("on", "待受中")
    };
    let detail = ui.detail.read();
    let target = prefs.target(&detail).ok().cloned();
    rsx! {
        div { class: if MOBILE { "shell mobile" } else { "shell desktop" },
            "data-theme": theme, tabindex: "-1",
            onkeydown: move |e| if e.key() == Key::Escape { ui.back(); },
            div { class: "layout", "inert": if modal { Some("") } else { None },
                header { class: "top",
                    div { class: "wrap bar",
                        div { class: "brand", {logo()} "N2K" }
                        button { class: "plain device", title: "この端末の設定", onclick: move |_| ui.switch(Page::Settings),
                            {icon(if MOBILE { "phone" } else { "computer" })} span { "{prefs.name}" }
                        }
                        span { class: "live {tone}", i {} "{state}" }
                    }
                }
                main { key: "{current:?}-{detail}", class: "scroll",
                    div { class: "wrap content",
                        if !status.issue.is_empty() { p { class: "notice warn", role: "alert", "{status.issue}" } }
                        if *ui.busy.read() { p { class: "notice", "保存場所を確認中…" } }
                        if let Some(target) = target { home::Detail { target } }
                        else {
                            match current {
                                Page::Home => rsx!{ home::Home {} },
                                Page::Devices => rsx!{ library::Devices {} },
                                Page::History => rsx!{ library::History {} },
                                Page::Settings => rsx!{ library::Preferences {} },
                            }
                        }
                    }
                }
                nav { class: "tabs", aria_label: "メインメニュー",
                    div { class: "tabbar",
                        for (page, name, glyph) in [
                            (Page::Home,"同期","sync"), (Page::Devices,"機器","devices"),
                            (Page::History,"履歴","clock"), (Page::Settings,"設定","settings")
                        ] {
                            button { class: if current==page { "tab selected" } else { "tab" },
                                aria_current: if current==page { "page" } else { "false" },
                                onclick: move |_| ui.switch(page),
                                span { {icon(glyph)} } "{name}"
                            }
                        }
                    }
                }
            }
            if modal { dialogs::Overlay {} }
            if !ui.toast.read().is_empty() { div { class:"toast", role:"status", {icon("check")} "{ui.toast}" } }
        }
    }
}
