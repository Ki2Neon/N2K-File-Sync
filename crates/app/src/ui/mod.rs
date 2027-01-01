//! The WebView holds presentation state. Pairing, sockets and file ownership
//! all live in the process-wide engine, including while the view is hidden.
mod art;
mod dialogs;
mod home;
mod library;
mod limits;
mod notices;
#[cfg(target_os = "android")]
mod picker;
mod sharing;

use anyhow::Result;
use dioxus::{core::spawn_forever, prelude::*};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    data::{
        Clipboard, Entry, Link, Profile, RoutePolicy, Settings, Sharing, Target, Theme, bytes,
        speed,
    },
    platform::{self, MOBILE, Platform},
    service::{self, Engine, Kind, Method, PairView, Status},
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
    Pick(bool),
    Inbox,
    Register(Box<service::PairTarget>),
    Clip(Box<Target>),
    Backup(Box<Target>),
    Route(Option<String>),
    Forget(String),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Receive(Method),
    Connect(Box<service::PairTarget>),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Usb(String, String),
    Remove(String, Option<String>),
    Name,
    Clear,
    RestoreHistory,
    Entry(Box<Entry>),
    Pair,
    #[cfg(target_os = "android")]
    Browse(bool),
    Relocate(Arc<Destination>),
    Error(String),
}

enum FolderAction {
    Sync(Kind, bool),
    Receive(Instant, bool),
    #[cfg(target_os = "android")]
    Authorize(Instant, bool),
    Relocate(Box<Target>),
}

// A recreated process has no pending choice. Discard an orphaned picker
// result instead of interpreting a grant for Documents as a sync target.
#[cfg(target_os = "android")]
static PICKER: std::sync::Mutex<Option<FolderAction>> = std::sync::Mutex::new(None);

#[derive(PartialEq)]
struct Destination {
    before: Target,
    profile: Profile,
    #[cfg(target_os = "android")]
    _hold: Option<Arc<service::FolderGrant>>,
}

enum Selection {
    Draft(Box<service::PairTarget>),
    Confirm(Arc<Destination>),
    Received,
}

#[derive(Clone, Copy)]
struct Ui {
    engine: &'static Arc<Engine>,
    platform: Signal<Platform>,
    prefs: Signal<Settings>,
    status: Signal<Status>,
    page: Signal<Page>,
    machine: Signal<String>,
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

    fn close_dialog(mut self) {
        if *self.busy.peek() {
            return;
        }
        if *self.modal.peek() == Modal::Pair {
            self.engine.cancel_pair();
        }
        self.modal.set(Modal::None);
    }

    fn back(mut self) {
        if *self.busy.peek() {
            return;
        }
        if let Some(a) = &self.status.peek().approval {
            self.engine.decide(&a.token, false);
            return;
        }
        let modal = self.modal.peek().clone();
        if modal != Modal::None {
            if modal == Modal::Pair {
                self.engine.cancel_pair();
            }
            self.modal.set(match modal {
                Modal::Register(t) => Modal::Connect(t),
                Modal::Pick(_) | Modal::Inbox if !self.prefs.peek().targets.is_empty() => {
                    Modal::Add
                }
                _ => Modal::None,
            });
        } else if !self.detail.peek().is_empty() {
            self.detail.set(String::new());
        } else if !self.machine.peek().is_empty() {
            self.machine.set(String::new());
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
        self.machine.set(String::new());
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

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn receive(mut self, method: Method) {
        self.modal.set(Modal::Receive(method));
    }

    #[cfg(any(target_os = "android", target_os = "ios"))]
    fn receive(self, method: Method) {
        debug_assert_eq!(method, Method::Qr);
        self.pairing(self.engine.scan_target(None));
    }

    fn pairing(mut self, result: Result<()>) {
        match result {
            Ok(()) => {
                self.modal.set(Modal::Pair);
                self.refresh();
            }
            Err(e) => self.error(e),
        }
    }

    fn choose(self, path: PathBuf) {
        let mut profile = Profile::new(&self.platform.peek());
        // Only the desktop supports dragging in an entire directory.
        let kind = if !MOBILE && path.is_dir() {
            Kind::Folder
        } else {
            Kind::File
        };
        profile.root = path;
        #[cfg(target_os = "android")]
        let backup = matches!(*self.modal.peek(), Modal::Browse(true));
        #[cfg(not(target_os = "android"))]
        let backup = false;
        self.process_selection(profile, FolderAction::Sync(kind, backup));
    }

    fn process_selection(mut self, mut profile: Profile, action: FolderAction) {
        if *self.busy.peek() {
            return;
        }
        self.busy.set(true);
        spawn_forever(async move {
            let result = tokio::task::spawn_blocking(move || -> Result<Selection> {
                #[cfg(target_os = "android")]
                let hold = profile
                    .tree_uri
                    .clone()
                    .map(|uri| Arc::new(service::FolderGrant(uri)));
                #[cfg(target_os = "android")]
                if let FolderAction::Authorize(expires, keep) = action {
                    self.engine
                        .choose_destination(expires, service::SaveTo::Inbox { hold }, keep);
                    return Ok(Selection::Received);
                }
                if let FolderAction::Receive(expires, keep) = action {
                    self.engine.choose_destination(
                        expires,
                        service::SaveTo::Folder {
                            profile,
                            #[cfg(target_os = "android")]
                            hold,
                        },
                        keep,
                    );
                    return Ok(Selection::Received);
                }
                if let Some(uri) = &profile.tree_uri {
                    profile.root = platform::tree_label(uri)?.into();
                }
                Ok(match action {
                    FolderAction::Sync(kind, backup) => {
                        #[allow(unused_mut)]
                        let mut draft = self.engine.prepare(profile, kind, true)?;
                        if draft.is_new() && backup {
                            draft.item.sharing = Sharing::Backup(30);
                            draft.send_only = true;
                        }
                        anyhow::ensure!(
                            draft.item.sharing.is_backup() == backup,
                            "この場所は別の種類の同期に登録済み"
                        );
                        anyhow::ensure!(
                            !backup || draft.item.devices.iter().all(crate::data::Binding::sends),
                            "バックアップ先を同期元として使えない"
                        );
                        #[cfg(target_os = "android")]
                        {
                            draft.hold = hold;
                        }
                        Selection::Draft(Box::new(draft))
                    }
                    #[cfg(target_os = "android")]
                    FolderAction::Authorize(..) => unreachable!(),
                    FolderAction::Receive(..) => unreachable!(),
                    FolderAction::Relocate(before) => Selection::Confirm(Arc::new(Destination {
                        before: *before,
                        profile,
                        #[cfg(target_os = "android")]
                        _hold: hold,
                    })),
                })
            })
            .await;
            self.busy.set(false);
            match result {
                Ok(Ok(Selection::Draft(t))) => self.modal.set(Modal::Connect(t)),
                Ok(Ok(Selection::Confirm(dest))) => self.modal.set(Modal::Relocate(dest)),
                Ok(Ok(Selection::Received)) => self.refresh(),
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

    fn set_filter(mut self, id: &str, gitignore: Option<bool>, git: Option<bool>) {
        if let Err(e) = self.engine.set_exclusions(id, gitignore, git) {
            self.error(e);
        } else {
            self.prefs.set(self.engine.settings());
        }
    }

    #[cfg(target_os = "ios")]
    fn ios_pick(mut self, action: FolderAction, photos: bool) {
        let file = matches!(action, FolderAction::Sync(Kind::File, _));
        self.busy.set(true);
        spawn_forever(async move {
            let selected = platform::pick(file, photos).await;
            self.busy.set(false);
            match selected {
                Ok(Some(selection)) => {
                    if let FolderAction::Receive(expires, _) = &action
                        && !matches!(self.engine.snapshot().1.pair, PairView::Destination { expires: end, .. } if *expires == end)
                    {
                        return;
                    }
                    let mut profile = Profile::new(&self.platform.peek());
                    profile.root = selection.path;
                    profile.bookmark = selection.bookmark;
                    if photos {
                        profile.tree_uri = Some(platform::PHOTOS.into());
                    }
                    self.process_selection(profile, action);
                }
                Ok(None) => {}
                Err(e) => self.picker_error(e),
            }
        });
    }

    #[cfg_attr(target_os = "ios", allow(unused_mut))]
    fn pick_as(mut self, action: FolderAction) {
        if *self.busy.peek() {
            return;
        }
        #[cfg(target_os = "ios")]
        self.ios_pick(action, false);
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            if !matches!(*self.modal.peek(), Modal::Connect(_) | Modal::Pair) {
                self.modal.set(Modal::None);
            }
            self.busy.set(true);
            spawn_forever(async move {
                let dialog = rfd::AsyncFileDialog::new();
                let path = match &action {
                    FolderAction::Sync(Kind::File, _) => {
                        dialog.set_title("同期するファイルを選択").pick_file().await
                    }
                    FolderAction::Sync(Kind::Folder, _) => {
                        dialog
                            .set_title("同期するフォルダーを選択")
                            .pick_folder()
                            .await
                    }
                    FolderAction::Receive(..) => {
                        dialog
                            .set_title("受信したデータを保存するフォルダーを選択")
                            .pick_folder()
                            .await
                    }
                    FolderAction::Relocate(old) => {
                        let mut dialog = dialog.set_title("新しい保存先を選択");
                        if let Ok((path, _)) = old.folder() {
                            dialog = dialog.set_directory(path);
                        }
                        dialog.pick_folder().await
                    }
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
            if let FolderAction::Sync(Kind::File, backup) = action {
                self.modal.set(Modal::Browse(backup));
                return;
            }
            let current = match &action {
                FolderAction::Relocate(t) => t.profile.tree_uri.clone(),
                _ => None,
            };
            let inbox = matches!(action, FolderAction::Authorize(..));
            {
                let mut active = PICKER.lock().unwrap();
                if active.is_some() {
                    return;
                }
                *active = Some(action);
            }
            let result = if inbox {
                platform::choose_inbox()
            } else {
                platform::choose_folder(current.as_deref())
            };
            if let Err(e) = result {
                *PICKER.lock().unwrap() = None;
                self.picker_error(e);
            }
        }
    }

    #[cfg(any(target_os = "android", target_os = "ios"))]
    fn picker_error(self, e: impl std::fmt::Display) {
        if *self.modal.peek() == Modal::Pair {
            self.engine.cancel_pair();
        }
        self.error(e);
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
        let action = PICKER.lock().unwrap().take();
        if let Some(FolderAction::Receive(deadline, _) | FolderAction::Authorize(deadline, _)) =
            &action
            && !matches!(self.engine.snapshot().1.pair, PairView::Destination { expires, .. } if *deadline == expires)
        {
            if let Ok(Some(Some(uri))) = result {
                drop(service::FolderGrant(uri));
            }
            return;
        }
        match result {
            Ok(Some(Some(uri))) => {
                if let Some(action) = action {
                    let mut profile = Profile::new(&self.platform.peek());
                    profile.tree_uri = Some(uri);
                    self.process_selection(profile, action);
                } else {
                    drop(service::FolderGrant(uri));
                }
            }
            Ok(_) => (),
            Err(e) if action.is_some() => self.picker_error(e),
            Err(_) => (),
        }
    }

    #[cfg(target_os = "android")]
    fn receive_inbox(self, expires: Instant, keep: bool) {
        match platform::inbox_authorized() {
            Ok(false) => self.pick_as(FolderAction::Authorize(expires, keep)),
            Ok(true) => {
                self.engine
                    .choose_destination(expires, service::SaveTo::Inbox { hold: None }, keep)
            }
            Err(e) => self.picker_error(e),
        }
    }

    fn connect(mut self, id: &str) {
        if *self.busy.peek() {
            return;
        }
        match self.engine.settings().target(id) {
            Ok(target) => self
                .modal
                .set(Modal::Connect(Box::new(service::PairTarget::existing(
                    target.clone(),
                )))),
            Err(e) => self.error(e),
        }
    }

    fn refresh(mut self) {
        let (prefs, status) = self.engine.snapshot();
        if *self.prefs.peek() != prefs {
            let missing = !self.machine.peek().is_empty()
                && !prefs
                    .targets
                    .iter()
                    .any(|t| t.binding(&self.machine.peek()).is_some());
            if missing {
                self.machine.set(String::new());
            }
            self.prefs.set(prefs);
        }
        match &status.pair {
            PairView::Done(id, name) => {
                self.engine.dismiss_pair();
                self.switch(Page::Home);
                self.open(id.clone());
                self.notify(format!("{name} を登録した"));
            }
            PairView::Failed(_) | PairView::Destination { .. } => self.modal.set(Modal::Pair),
            #[cfg(any(target_os = "android", target_os = "ios", test))]
            PairView::ExistingFolder { .. } => self.modal.set(Modal::Pair),
            #[cfg(target_os = "android")]
            PairView::Joining(_) if *self.modal.peek() == Modal::None => {
                self.modal.set(Modal::Pair)
            }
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
        machine: use_signal(String::new),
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
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    platform::use_desktop(engine);
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    {
        let status = ui.status.read();
        use crate::data::NoticeKind;
        let mut tip = if prefs.notifications.enabled(NoticeKind::Connections) {
            format!("N2K · {}", status.counts(&prefs))
        } else {
            "N2K".to_owned()
        };
        if prefs.notifications.enabled(NoticeKind::Transfer)
            && let Some(job) = &status.active
            && let Some(t) = job.transfer()
        {
            tip.push_str(&format!(
                "\n{}% · {}\n{} · {}",
                t.percent,
                t.amount,
                t.estimate,
                job.elapsed()
            ));
        }
        if prefs.notifications.enabled(NoticeKind::Registration)
            && let Some(request) = status.registrations().next()
        {
            tip.push_str(&format!(
                "\n登録依頼 · {} · {}",
                request.name,
                request.label()
            ));
        }
        crate::tray::use_tray(prefs.resident, &tip);
    }
    let theme = if cfg!(target_os = "android") && prefs.theme == Theme::Auto {
        if ui.platform.read().dark {
            "dark"
        } else {
            "light"
        }
    } else {
        prefs.theme.key()
    };
    let current = *ui.page.read();
    let _machine = ui.machine.read();
    let modal = *ui.modal.read() != Modal::None || ui.status.read().approval.is_some();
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
                    notices::RegistrationBanner {}
                }
                main { key: "{current:?}-{_machine}-{detail}", class: "scroll",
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
                        if let Some(target) = target {
                            div { class:"split",
                                if !MOBILE && current==Page::Home { sharing::Outline { chosen:target.id.clone() } }
                                div { class:"detail-body", home::Detail { target } }
                            }
                        }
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
            if let Some(approval)=&status.approval {
                sharing::Approval { key:"{approval.token}", token:approval.token.clone(), peer:approval.peer.clone(), sending:approval.sending, count:approval.count, size:approval.bytes, expires:approval.expires }
            } else if modal { dialogs::Overlay {} }
            if let Some(note)=&status.clip_notice && !modal {
                div { class:"toast",role:"status", {icon("shield")} "{note.message}" }
            }
            if !modal && status.clip_notice.is_none() && !ui.toast.read().is_empty() { div { class:"toast", role:"status", {icon("check")} "{ui.toast}" } }
        }
    }
}
