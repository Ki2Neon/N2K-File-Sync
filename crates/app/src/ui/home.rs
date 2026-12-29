use super::*;
use dioxus::html::HasFileData;

fn list_location(profile: &Profile, platform: &Platform) -> String {
    let root = &profile.root;
    if MOBILE {
        if let Ok(relative) = root.strip_prefix(&platform.inbox) {
            return PathBuf::from("Sync").join(relative).display().to_string();
        }
        for base in [
            platform.shared.as_path(),
            std::path::Path::new("内部ストレージ"),
        ] {
            if let Ok(relative) = root.strip_prefix(base) {
                return relative.display().to_string();
            }
        }
    }
    let path = root.display().to_string();
    if path.chars().count() > 52 && root.components().count() > 5 {
        let skip = root.components().count() - 2;
        let mut short = root.components().take(2).collect::<PathBuf>();
        short.push("…");
        short.extend(root.components().skip(skip));
        return short.display().to_string();
    }
    path
}

#[component]
pub(super) fn Home() -> Element {
    let mut ui = use_context::<Ui>();
    let mut search = use_signal(String::new);
    let mut over = use_signal(|| false);
    let prefs = ui.prefs.read();
    let needle = search.read().trim().to_lowercase();
    let targets: Vec<_> = prefs
        .targets
        .iter()
        .filter(|t| {
            needle.is_empty()
                || t.label().to_lowercase().contains(&needle)
                || t.profile
                    .root
                    .to_string_lossy()
                    .to_lowercase()
                    .contains(&needle)
                || t.devices
                    .iter()
                    .any(|d| d.name.to_lowercase().contains(&needle))
        })
        .collect();
    rsx! {
        div { class: if over() { "drop dragging" } else { "drop" },
            ondragover: move |evt| { evt.prevent_default(); if !MOBILE {over.set(true);} },
            ondragleave: move |_| over.set(false),
            ondrop: move |evt| {
                evt.prevent_default();
                over.set(false);
                if MOBILE || *ui.busy.peek() { return; }
                let files = evt.files();
                if files.len() == 1 { ui.choose(files[0].path()); }
                else { ui.error("ファイルかフォルダーを 1 つずつ追加する"); }
            },
            div { class: "heading",
                h1 { "同期対象" }
                if !prefs.targets.is_empty() {
                    div { class: "actions",
                        if MOBILE {
                            button { class: "outline square", disabled:(ui.busy)(), aria_label:"QR で追加", title:"QR で追加", onclick: move |_| ui.connect(None), {icon("scan")} }
                        }
                        button { class: "primary", disabled:(ui.busy)(), onclick: move |_| ui.modal.set(Modal::Add), {icon("plus")} "追加" }
                    }
                }
            }
            if MOBILE {
                BatchProgress {}
            }
            if prefs.migrated {
                div { class:"notice line",
                    span { class:"grow", "以前の同期先を取り込んだ。各項目から機器を登録すると、自動同期が始まる。" }
                    button { class:"plain square", aria_label:"閉じる", onclick: move |_| { ui.change(|p| {p.migrated = false; Ok(())}); }, {icon("close")} }
                }
            }
            if prefs.targets.is_empty() {
                Empty {}
            } else {
                if prefs.targets.len() > 4 {
                    div { class:"search", {icon("search")}
                        input { r#type:"search", placeholder:"名前・場所・機器で絞り込み", value:"{search}",
                            oninput: move |evt| search.set(evt.value()) }
                    }
                }
                if targets.is_empty() { p { class:"blank", "一致する同期対象がない" } }
                for (directory, name) in [(true,"フォルダー"), (false,"ファイル")] {
                    if targets.iter().any(|t| t.directory() == directory) {
                        section {
                            h2 { "{name}" small { "{targets.iter().filter(|t| t.directory()==directory).count()}" } }
                            div { class:"list",
                                for target in targets.iter().filter(|t| t.directory() == directory) {
                                    TargetRow { key:"{target.id}", target:(**target).clone() }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn BatchProgress() -> Element {
    let ui = use_context::<Ui>();
    let status = ui.status.read();
    let Some((remaining, total)) = status.batch else {
        return rsx! {};
    };
    rsx! {
        div { class: "notice",
            div { class: "line",
                strong { class: "grow", role: "status", "一括同期　残り {remaining} / {total} 件" }
                button { class: "plain text-link", aria_label: "一括同期を中止",
                    onclick: move |_| ui.engine.cancel_batch(), {icon("close")} "中止"
                }
            }
            if let Some(job) = &status.active {
                p { class: "cut", "{job.label}" }
                if let Some(p) = &job.progress {
                    if p.total_bytes > 0 {
                        progress { aria_label: "転送中", value: "{p.transferred_bytes}", max: "{p.total_bytes}" }
                    } else { progress { aria_label: "同期中" } }
                }
            } else if status.queued.is_empty() {
                p { class: "sub", "相手の端末への接続待ち" }
            }
        }
    }
}

#[component]
fn Empty() -> Element {
    let ui = use_context::<Ui>();
    rsx! {
        div { class:"welcome",
            div { class:"intro",
                div { class:"symbol", {icon("stack")} }
                h2 { "同期する場所を選択" }
                p { "ファイルやフォルダーごとに、同期する機器を登録できる。" }
            }
            div { class:"list",
                button { class:"row", disabled:(ui.busy)(), onclick:move |_| ui.pick(true),
                    span { class:"tile", {icon("folder")} }
                    span { class:"grow", strong { "フォルダーを選択" } span { class:"sub", "中のファイルとサブフォルダーを同期" } }
                    {icon("right")}
                }
                button { class:"row", disabled:(ui.busy)(), onclick:move |_| ui.pick(false),
                    span { class:"tile file", {icon("file")} }
                    span { class:"grow", strong { "ファイルを選択" } span { class:"sub", "指定したファイルだけを同期" } }
                    {icon("right")}
                }
                ReceiveRow {}
            }
            if !MOBILE { p { class:"hint", "ここにドラッグ＆ドロップしても追加できる" } }
        }
    }
}

#[component]
pub(super) fn ReceiveRow() -> Element {
    let ui = use_context::<Ui>();
    rsx! {
        button { class:"row", disabled:(ui.busy)(), onclick:move |_| ui.connect(None),
            span { class:"tile mint", {icon(if MOBILE {"scan"} else {"receive"})} }
            span { class:"grow",
                if MOBILE {
                    strong { "QR で追加" }
                    span { class:"sub", "受信先を選んで PC の QR を読み取る" }
                } else {
                    strong { "受信先を指定" }
                    span { class:"sub", "フォルダーを選んで別の PC と接続" }
                }
            }
            {icon("right")}
        }
    }
}

#[component]
fn TargetRow(target: Target) -> Element {
    let ui = use_context::<Ui>();
    let status = ui.status.read();
    let busy = status
        .active
        .as_ref()
        .is_some_and(|a| a.target == target.id);
    let paused = !target.enabled
        || (!target.devices.is_empty() && target.devices.iter().all(|d| !d.enabled));
    let failed = target
        .devices
        .iter()
        .any(|b| b.enabled && status.error(&target.id, &b.peer).is_some());
    let waiting = status.requests.contains(&target.id);
    let pending = target.devices.iter().any(|d| d.enabled && d.last.is_none());
    let offline = target
        .devices
        .iter()
        .any(|d| d.enabled && status.waiting(&target.id, &d.peer));
    let (tone, caption) = if busy {
        ("running", "同期中")
    } else if paused {
        ("", "一時停止")
    } else if target.devices.is_empty() {
        ("", "未接続")
    } else if status.queued.contains(&target.id) {
        ("", "順番待ち")
    } else if failed {
        ("warn", "要確認")
    } else if waiting || offline {
        ("", "接続待ち")
    } else if target.devices.iter().any(|d| d.enabled && d.excluded) {
        ("warn", "除外あり")
    } else if pending {
        ("", "待機中")
    } else {
        ("ok", "同期済み")
    };
    let path = target.profile.root.display().to_string();
    let location = list_location(&target.profile, &ui.platform.read());
    let device_names = match target.devices.as_slice() {
        [] => String::new(),
        [one] => one.name.clone(),
        [one, two] => format!("{}、{}", one.name, two.name),
        many => format!("{} ほか {} 台", many[0].name, many.len() - 1),
    };
    let label = target.label();
    let id = target.id.clone();
    let open_id = id.clone();
    rsx! {
        div { class: "target-line",
        button { class:"row target", onclick: move |_| ui.open(id.clone()),
            span { class: if target.directory() { "tile" } else { "tile file" },
                {icon(if target.directory() {"folder"} else {"file"})}
            }
            span { class: "grow",
                strong { title:label.clone(), "{label}" }
                span { class:"sub cut", title: path.clone(), "{location}" }
                if !target.devices.is_empty() {
                    span { class:"meta",
                        span { title:device_names.clone(), "{device_names}" }
                        for link in [Link::Lan, Link::Usb] {
                            if target.devices.iter().any(|d| d.link==link) {
                                span { "{link.label()}" }
                            }
                        }
                    }
                }
            }
            span { class:"tag {tone}", "{caption}" }
            {icon("right")}
        }
        button { class:"plain text-link row-open", title:"保存先のフォルダーを開く",
            aria_label:"{label} の保存先を開く", onclick:move |_| ui.show_folder(open_id.clone()),
            {icon("open")} "開く"
        }
        }
    }
}

#[component]
pub(super) fn Detail(target: Target) -> Element {
    let mut ui = use_context::<Ui>();
    let label = target.label();
    let path = target.profile.root.display().to_string();
    let status = ui.status.read();
    let active = status.active.as_ref().filter(|a| a.target == target.id);
    let waiting = status.requests.contains(&target.id);
    let has_devices = !target.devices.is_empty();
    let can_sync = target.enabled && target.devices.iter().any(|b| b.enabled);
    let add_id = target.id.clone();
    let toggle_id = target.id.clone();
    let remove_id = target.id.clone();
    let sync_id = target.id.clone();
    let action_id = target.id.clone();
    let on = target.enabled;
    let detail_id = target.id.clone();
    let folder_id = target.id.clone();
    let filter_id = target.id.clone();
    let filter = target.gitignore;
    let filtered_elsewhere = target
        .devices
        .iter()
        .any(|b| b.enabled && b.remote_features.is_some_and(|f| f.gitignore));
    let instant_elsewhere = !ui.prefs.read().instant
        && target
            .devices
            .iter()
            .any(|b| b.enabled && b.remote_features.is_some_and(|f| f.instant));
    let change_target = target.clone();
    let recent = ui
        .prefs
        .read()
        .history
        .iter()
        .find(|e| {
            e.profile.root == target.profile.root
                && e.profile.tree_uri == target.profile.tree_uri
                && e.profile.selected == target.profile.selected
        })
        .cloned();
    rsx! {
        div { class:"line detail-nav",
            button { class:"plain", onclick: move |_| ui.back(), {icon("back")} "戻る" }
            button { class:"outline open-folder", title:"保存先のフォルダーを開く", onclick: move |_| ui.show_folder(folder_id.clone()),
                {icon("open")} "開く"
            }
        }
        div { class:"title-block",
            span { class:if target.directory() { "tile big" } else { "tile big file" }, {icon(if target.directory() {"folder"} else {"file"})} }
            div { class:"grow", h1 { "{label}" } p { class:"path", "{path}" } }
        }
        if has_devices {
            div { class:"controls",
                if active.is_some() || waiting {
                    button { class:"outline", onclick: move |_| ui.engine.cancel_sync(&action_id), {icon("close")} "中止" }
                } else {
                    button { class:"primary", disabled:!can_sync, onclick: move |_| {
                        if let Err(e)=ui.engine.request(&sync_id) { ui.error(e); }
                    }, {icon("sync")} "今すぐ同期" }
                }
                button { class:"outline", onclick:move |_| {
                    if let Err(e) = ui.engine.toggle(&toggle_id,None,!on) { ui.error(e); }
                }, {icon(if on {"pause"} else {"play"})} if on { "一時停止" } else { "再開" } }
            }
            if let Some(job)=active {
                div { class:"notice",
                    strong { "{job.label}" }
                    if let Some(p)=&job.progress {
                        p { class:"cut", "{p.path}" }
                        if p.total_bytes>0 {
                            progress { value:"{p.transferred_bytes}", max:"{p.total_bytes}" }
                            span { class:"sub", "{bytes(p.transferred_bytes)} / {bytes(p.total_bytes)}" }
                        } else { progress {} }
                    }
                }
            } else if status.queued.contains(&target.id) {
                p { class:"notice", "ほかの同期が終わり次第、開始する…" }
            } else if waiting { p { class:"notice", "相手の端末が接続するのを待っている…" } }
        }
        section { class:"target-settings",
            div { class:"section-head",
                h2 { "同期設定" }
                button { class:"plain text-link", disabled:active.is_some() || *ui.busy.read(),
                    onclick:move |_| ui.pick_as(true, FolderAction::Relocate(Box::new(change_target.clone()))),
                    {icon("edit")} "保存先を変更"
                }
            }
            div { class:"list",
                div { class:"row preference",
                    {icon("filter")}
                    div { class:"grow",
                        strong { ".gitignore を適用" }
                        p { class:"sub", "除外された項目と .git を送受信しない" }
                    }
                    button { class:"toggle", role:"switch", aria_label:".gitignore を適用", aria_checked:"{filter}", disabled:active.is_some(),
                        onclick:move |_| { ui.set_filter(&filter_id,!filter); }, i {} }
                }
            }
            if !filter && filtered_elsewhere { p { class:"hint", "相手側の設定で除外が有効。" } }
            if instant_elsewhere { p { class:"hint", "相手側で即時同期がオンのため、この項目の変更を監視中。" } }
        }
        section {
            div { class:"section-head",
                h2 { "同期する機器" small { "{target.devices.len()}" } }
                if has_devices {
                    button { class:"plain text-link", onclick:move |_| ui.connect(Some(add_id.clone())), {icon(if MOBILE {"scan"} else {"plus"})} "機器を追加" }
                }
            }
            if has_devices {
                div { class:"list",
                    for b in target.devices.iter().cloned() {
                        BindingRow { key:"{b.peer}", id:detail_id.clone(), device:b, enabled:on }
                    }
                }
                if MOBILE {
                    p { class:"hint", "ここに別の PC を追加すると、この端末を経由して同期できる。" }
                }
            } else {
                div { class:"list start",
                    span { class:"tile subtle", {icon("devices")} }
                    h3 { "機器を追加して同期を開始" }
                    if MOBILE { p { "PC に表示される 2 枚の QR を続けて読み取る。" } }
                    else { p { "スマホとは QR コード、PC 同士は 4 文字のコードで接続。" } }
                    button { class:"primary", onclick:move |_| ui.connect(Some(detail_id.clone())),
                        {icon(if MOBILE {"scan"} else {"plus"})}
                        if MOBILE { "QR を読み取る" } else { "機器を追加" }
                    }
                }
            }
        }
        if let Some(item) = recent {
            section { h2 { "直近の同期" }
                div { class:"list", library::HistoryRow { item } }
            }
        }
        div { class:"remove",
            button { class:"plain danger", disabled:active.is_some(), onclick:move |_| ui.modal.set(Modal::Remove(remove_id.clone(),None)), {icon("bin")} "同期対象から外す" }
        }
    }
}

#[component]
fn BindingRow(id: String, device: crate::data::Binding, enabled: bool) -> Element {
    let mut ui = use_context::<Ui>();
    let direction = device.direction.label(device.host);
    let status = ui.status.read();
    let last = device.last.as_deref().unwrap_or("同期履歴なし");
    let error = status.error(&id, &device.peer);
    let waiting = status.waiting(&id, &device.peer);
    let toggle_id = id.clone();
    let peer = device.peer.clone();
    let on = device.enabled;
    #[cfg(not(target_os = "android"))]
    let usb_action = {
        let usb_id = id.clone();
        let usb_peer = device.peer.clone();
        rsx! {
            if enabled && on && device.host && device.link == Link::Usb {
                button { class:"plain text-link", disabled:status.active.is_some(),
                    onclick:move |_| ui.modal.set(Modal::Usb(usb_id.clone(),usb_peer.clone())),
                    {icon("usb")} "USB 端末を選択"
                }
            }
        }
    };
    #[cfg(target_os = "android")]
    let usb_action = rsx! {};
    rsx! {
        div { class:"binding",
            div { class:"line",
                span { class:"tile subtle", {icon(if device.mobile {"phone"} else {"computer"})} }
                div { class:"grow",
                    strong { "{device.name}" }
                    div { class:"meta", span { "{device.link.label()}" } span { "{direction}" } }
                }
                button { class:"toggle", role:"switch", aria_label:"{device.name} との同期", aria_checked: "{on}", disabled:!enabled,
                    onclick:move |_| { if let Err(e)=ui.engine.toggle(&toggle_id,Some(&peer),!on){ui.error(e);} },
                    i {}
                }
            }
            div { class:"line foot",
                span { class:"grow", if !on || !enabled { "一時停止中" } else if waiting { "接続待ち · 自動で再試行" } else { "{last}" } }
                button { class:"plain text-link", onclick:move |_| ui.modal.set(Modal::Remove(id.clone(),Some(device.peer.clone()))), "登録解除" }
            }
            {usb_action}
            if enabled && on && let Some(message) = error {
                p { class:"notice warn", "{message}" }
            } else if enabled && on && device.excluded {
                p { class:"notice warn", "この機器との同期は対象全体が除外された。両端末の .gitignore を確認する。" }
            }
        }
    }
}
