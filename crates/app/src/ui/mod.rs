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
    Connect(Box<service::PairTarget>, bool),
    #[cfg(not(target_os = "android"))]
    Usb(String, String),
    Remove(String, Option<String>),
    Name,
    Clear,
    Entry(Box<Entry>),
    Pair,
    #[cfg(target_os = "android")]
    Browse,
    #[cfg(target_os = "android")]
    Receive,
    Relocate(Arc<Destination>),
    Error(String),
}

#[derive(Default)]
enum FolderAction {
    #[default]
    Add,
    Receive(bool),
    Relocate(Box<Target>),
}

// The Android activity can be recreated while the platform picker is open.
#[cfg(target_os = "android")]
static PICKER: std::sync::Mutex<FolderAction> = std::sync::Mutex::new(FolderAction::Add);

#[derive(PartialEq)]
struct Destination {
    before: Target,
    profile: Profile,
}

// Hold the new SAF permission until the confirmation dialog is committed or
// dismissed. Dropping the last view must not revoke an in-use folder.
#[cfg(target_os = "android")]
impl Drop for Destination {
    fn drop(&mut self) {
        if let Some(uri) = &self.profile.tree_uri {
            let _ = platform::finish_folder(uri);
            if let Ok(engine) = service::engine() {
                let _ = engine.retain_folders();
            }
        }
    }
}

enum Selection {
    Added(String),
    #[cfg(target_os = "android")]
    Scanning,
    #[cfg(not(target_os = "android"))]
    Draft(Box<service::PairTarget>),
    Confirm(Arc<Destination>),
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
        if *self.busy.peek() {
            return;
        }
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
        self.process_selection(profile, FolderAction::Add);
    }

    fn process_selection(mut self, mut profile: Profile, action: FolderAction) {
        if *self.busy.peek() {
            return;
        }
        self.busy.set(true);
        // Adding a first target unmounts Empty. The window owns the operation.
        spawn_forever(async move {
            let result = tokio::task::spawn_blocking(move || -> Result<Selection> {
                #[cfg(target_os = "android")]
                let selection = profile.tree_uri.clone();
                let added = (|| {
                    if let Some(uri) = &profile.tree_uri {
                        profile.root = platform::tree_label(uri)?.into();
                    }
                    Ok(match action {
                        FolderAction::Add => Selection::Added(self.engine.add(profile)?),
                        #[cfg(target_os = "android")]
                        FolderAction::Receive(filter) => {
                            let dest = self.engine.destination(profile, filter)?;
                            self.engine
                                .scan_target(Some(dest), false, selection.clone())?;
                            Selection::Scanning
                        }
                        #[cfg(not(target_os = "android"))]
                        FolderAction::Receive(filter) => {
                            Selection::Draft(Box::new(self.engine.destination(profile, filter)?))
                        }
                        FolderAction::Relocate(before) => {
                            Selection::Confirm(Arc::new(Destination {
                                before: *before,
                                profile,
                            }))
                        }
                    })
                })();
                #[cfg(target_os = "android")]
                if !matches!(added, Ok(Selection::Confirm(_) | Selection::Scanning))
                    && let Some(uri) = selection
                {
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
                Ok(Ok(Selection::Added(id))) => {
                    self.prefs.set(self.engine.settings());
                    self.page.set(Page::Home);
                    self.open(id);
                }
                #[cfg(target_os = "android")]
                Ok(Ok(Selection::Scanning)) => {
                    self.modal.set(Modal::Pair);
                    self.refresh();
                }
                #[cfg(not(target_os = "android"))]
                Ok(Ok(Selection::Draft(t))) => self.modal.set(Modal::Connect(t, true)),
                Ok(Ok(Selection::Confirm(dest))) => self.modal.set(Modal::Relocate(dest)),
                Ok(Err(e)) => self.error(e),
                Err(e) => self.error(e),
            }
            #[cfg(target_os = "android")]
            self.folder_result();
        });
    }

    fn show_folder(self, id: String) {
        spawn_forever(async move {
            match tokio::task::spawn_blocking(move || self.engine.open_folder(&id)).await {
                Ok(Ok(())) => (),
                Ok(Err(e)) => self.error(e),
                Err(e) => self.error(e),
            }
        });
    }

    fn relocate(mut self, destination: Arc<Destination>) {
        self.modal.set(Modal::None);
        self.busy.set(true);
        spawn_forever(async move {
            let result = tokio::task::spawn_blocking(move || {
                self.engine
                    .relocate(&destination.before, destination.profile.clone())
            })
            .await;
            self.busy.set(false);
            match result {
                Ok(Ok(())) => {
                    self.prefs.set(self.engine.settings());
                    self.notify("保存先を変更した。元のファイルはそのまま残る".into());
                }
                Ok(Err(e)) => self.error(e),
                Err(e) => self.error(e),
            }
        });
    }

    fn set_filter(mut self, id: &str, enabled: bool) -> bool {
        if self
            .prefs
            .peek()
            .target(id)
            .is_ok_and(|t| t.gitignore == enabled)
        {
            return true;
        }
        if let Err(e) = self.engine.set_gitignore(id, enabled) {
            self.error(e);
            return false;
        }
        self.prefs.set(self.engine.settings());
        true
    }

    fn pick(self, folder: bool) {
        self.pick_as(folder, FolderAction::Add);
    }

    fn pick_as(mut self, folder: bool, action: FolderAction) {
        if *self.busy.peek() {
            return;
        }
        #[cfg(not(target_os = "android"))]
        {
            if !matches!(*self.modal.peek(), Modal::Connect(..)) {
                self.modal.set(Modal::None);
            }
            self.busy.set(true);
            spawn_forever(async move {
                let dialog = rfd::AsyncFileDialog::new();
                let path = if folder {
                    let dialog = match &action {
                        FolderAction::Add => dialog.set_title("同期するフォルダーを選択"),
                        FolderAction::Receive(_) => {
                            dialog.set_title("受信したファイルを保存するフォルダーを選択")
                        }
                        FolderAction::Relocate(old) => {
                            let dialog = dialog.set_title("新しい保存先を選択");
                            if let Ok((path, _)) = old.folder() {
                                dialog.set_directory(path)
                            } else {
                                dialog
                            }
                        }
                    };
                    dialog.pick_folder().await
                } else {
                    dialog.set_title("同期するファイルを選択").pick_file().await
                };
                self.busy.set(false);
                if let Some(path) = path {
                    let mut profile = Profile::new(&self.platform.peek());
                    profile.root = path.path().to_owned();
                    self.process_selection(profile, action);
                }
            });
        }
        #[cfg(target_os = "android")]
        {
            self.modal.set(Modal::None);
            if folder {
                let current = match &action {
                    FolderAction::Relocate(t) => t.profile.tree_uri.clone(),
                    _ => None,
                };
                *PICKER.lock().unwrap() = action;
                if let Err(e) = platform::choose_folder(current.as_deref()) {
                    *PICKER.lock().unwrap() = FolderAction::Add;
                    self.error(e);
                }
            } else {
                self.modal.set(Modal::Browse);
            }
        }
    }

    #[cfg(target_os = "android")]
    fn folder_result(self) {
        if *self.busy.peek() {
            return;
        }
        let result = platform::take_folder_result();
        if matches!(result, Ok(None)) {
            return;
        }
        let action = std::mem::take(&mut *PICKER.lock().unwrap());
        match result {
            Ok(Some(Some(uri))) => {
                let mut profile = Profile::new(&self.platform.peek());
                profile.tree_uri = Some(uri);
                self.process_selection(profile, action);
            }
            Ok(_) => (),
            Err(e) => self.error(e),
        }
    }

    #[cfg(target_os = "android")]
    fn scan_inbox(mut self, filter: bool) {
        if let Err(e) = self.engine.scan_with_filter(None, filter) {
            self.error(e);
        } else {
            self.modal.set(Modal::Pair);
        }
    }

    fn connect(mut self, target: Option<String>) {
        if *self.busy.peek() {
            return;
        }
        #[cfg(target_os = "android")]
        {
            if target.is_none() {
                self.modal.set(Modal::Receive);
            } else if let Err(e) = self.engine.scan(target) {
                self.error(e);
            } else {
                self.modal.set(Modal::Pair);
            }
        }
        #[cfg(not(target_os = "android"))]
        if let Some(target) = target {
            match self.engine.settings().target(&target) {
                Ok(t) => self.modal.set(Modal::Connect(
                    Box::new(service::PairTarget::existing(t.clone())),
                    false,
                )),
                Err(e) => self.error(e),
            }
        } else {
            self.pick_as(true, FolderAction::Receive(false));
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
    if MOBILE {
        use_future(move || async move {
            // Touch cancellation and scrollTop must be handled synchronously
            // in the WebView. Only a completed pull crosses the bridge.
            let mut pulls = document::eval(include_str!("pull.js"));
            while let Ok(id) = pulls.recv::<String>().await {
                if *ui.modal.peek() != Modal::None
                    || *ui.busy.peek()
                    || *ui.detail.peek() != id
                    || (id.is_empty() && *ui.page.peek() != Page::Home)
                {
                    continue;
                }
                let result = if id.is_empty() {
                    engine.request_all()
                } else {
                    engine.request(&id)
                };
                if let Err(e) = result {
                    ui.error(e);
                }
            }
        });
    }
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
    } else if !status.issue.is_empty()
        || !status.watch_issue.is_empty()
        || (MOBILE && !ui.platform.read().resident_error.is_empty())
    {
        ("warn", "要確認")
    } else {
        ("on", "待受中")
    };
    let detail = ui.detail.read();
    let target = prefs.target(&detail).ok().cloned();
    let enabled = |t: &Target| t.enabled && t.devices.iter().any(|d| d.enabled);
    let pull = MOBILE
        && !modal
        && !*ui.busy.read()
        && match &target {
            Some(t) => enabled(t) && !status.manual.contains(&t.id),
            None => {
                current == Page::Home
                    && detail.is_empty()
                    && status.batch.is_none()
                    && prefs
                        .targets
                        .iter()
                        .any(|t| enabled(t) && !status.manual.contains(&t.id))
            }
        };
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
                    if pull {
                        div { class: "pull", "data-target": "{detail}", aria_hidden: "true",
                            {icon("sync")}
                            span { class: "pull-more", if target.is_some() { "下に引いて同期" } else { "下に引いて全項目を同期" } }
                            span { class: "pull-release", if target.is_some() { "離して同期" } else { "離して全項目を同期" } }
                        }
                    }
                    div { class: "wrap content",
                        if !status.issue.is_empty() { p { class: "notice warn", role: "alert", "{status.issue}" } }
                        if !status.watch_issue.is_empty() { p { class: "notice warn", role: "alert", "{status.watch_issue}" } }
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
