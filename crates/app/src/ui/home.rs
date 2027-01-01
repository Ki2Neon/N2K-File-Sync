use super::*;
use dioxus::html::HasFileData;
use n2k_secure::CODE_LENGTH;

fn list_location(profile: &Profile, platform: &Platform) -> String {
    let root = &profile.root;
    if MOBILE {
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
                h1 { if prefs.targets.is_empty() {"同期を始める"}else{"同期対象"} }
                if !prefs.targets.is_empty() {
                    div { class: "actions",
                        button { class: "primary", disabled:(ui.busy)(), onclick: move |_| ui.modal.set(Modal::Add), {icon("plus")} "追加" }
                    }
                }
            }
            Overview {}
            BatchProgress {}
            sharing::Received {}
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
                for (group,name) in [(0,"クリップボード"),(1,"バックアップ"),(2,"フォルダー"),(3,"ファイル")] {
                    if targets.iter().any(|t| category(t)==group) {
                        section {
                            h2 { "{name}" small { "{targets.iter().filter(|t| category(t)==group).count()}" } }
                            div { class:"list",
                                for target in targets.iter().filter(|t| category(t)==group) {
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

fn transfer_progress(job: &service::Active) -> Element {
    if let Some(t) = job.transfer() {
        rsx! {
            progress { aria_label: "転送中", value: "{t.percent}", max: "100" }
            span { class: "sub", "{t.percent}% · {t.amount}" }
            span { class: "sub", "{t.estimate} · {job.elapsed()}" }
        }
    } else {
        rsx! { progress { aria_label: "同期中" } }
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
                button { class: "plain text-link", aria_label: "残りの同期を一時停止",
                    onclick: move |_| if let Err(e) = ui.engine.pause_batch() { ui.error(e); }, {icon("pause")} "一括停止"
                }
            }
            if let Some(job) = &status.active {
                p { class: "cut", "現在の転送 · {job.label}" }
                {transfer_progress(job)}
            } else if status.queued.is_empty() {
                p { class: "sub", "相手の端末への接続待ち" }
            }
        }
    }
}

#[component]
fn Empty() -> Element {
    rsx! {
        div { class:"welcome",
            Choices {}
            if !MOBILE { p { class:"hint", "ここにドラッグ＆ドロップしても追加できる" } }
        }
    }
}

#[component]
pub(super) fn Choices() -> Element {
    let mut ui = use_context::<Ui>();
    rsx! {
        div {class:"purpose",
            for (i,name,glyph,caption) in [
                (0,"ファイル同期","sync","ファイル・フォルダー"),
                (1,"バックアップ","backup","保存して容量を空ける"),
                (2,"クリップボード","clipboard","コピーした内容を共有"),
                (3,"受け取る","receive","相手の機器から登録")
            ]{
                button {class:"purpose-card p{i}",disabled:*ui.busy.read(),
                    onclick:move |_|match i {
                        0|1=>ui.modal.set(Modal::Pick(i==1)),
                        2=>match ui.engine.prepare_clipboard(Clipboard::default()){
                            Ok(draft)=>ui.modal.set(Modal::Connect(Box::new(draft))),
                            Err(e)=>ui.error(e),
                        },
                        _=>ui.modal.set(Modal::Inbox),
                    },
                    span {class:"tile",{icon(glyph)}}
                    span {class:"grow",strong {"{name}"} span {class:"sub","{caption}"}}
                    {icon("right")}
                }
            }
        }
    }
}

#[component]
fn Overview() -> Element {
    let ui = use_context::<Ui>();
    let prefs = ui.prefs.read();
    let status = ui.status.read();
    let counts = status.counts(&prefs);
    rsx! {
        div {class:"overview",aria_label:"機器の状態",
            for (glyph,name,n) in [("transfer","転送中",counts.transferring),("radio","接続中",counts.connected),("pause","中断中",counts.interrupted)] {
                div {class:"metric",
                    span {class:"metric-name",{icon(glyph)} "{name}"}
                    strong {"{n}"} small {"台"}
                }
            }
        }
    }
}

fn category(t: &Target) -> u8 {
    match t.sharing {
        Sharing::Clipboard(_) => 0,
        Sharing::Backup(_) => 1,
        Sharing::Files if t.directory() => 2,
        Sharing::Files => 3,
    }
}

#[component]
fn TargetRow(target: Target) -> Element {
    let ui = use_context::<Ui>();
    let status = ui.status.read();
    let active = status.active.as_ref().filter(|a| a.target == target.id);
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
    let mismatch = matches!(target.sharing, Sharing::Clipboard(c)
        if target.devices.first().and_then(|b| c.last_agreement(b))
            .is_some_and(|agreed| !agreed.receive && !agreed.send));
    let (tone, caption) = if active.is_some() {
        ("running", "同期中")
    } else if paused {
        ("", "一時停止")
    } else if target.devices.is_empty() {
        ("", "未接続")
    } else if status.queued.contains(&target.id) {
        ("", "順番待ち")
    } else if failed {
        ("warn", "要確認")
    } else if mismatch {
        ("warn", "設定待ち")
    } else if waiting || offline {
        ("", "接続待ち")
    } else if target.devices.iter().any(|d| d.enabled && d.excluded) {
        ("warn", "除外あり")
    } else if !target
        .devices
        .iter()
        .any(|b| b.available() && status.item_online(&target.id, &b.peer).is_some())
    {
        ("", "未接続")
    } else if pending {
        ("", "待機中")
    } else {
        ("ok", "接続中")
    };
    let path = target.profile.root.display().to_string();
    let location = if target.sharing.normal() {
        list_location(&target.profile, &ui.platform.read())
    } else {
        sharing::summary(&target)
    };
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
                {icon(sharing::glyph(&target))}
            }
            span { class: "grow",
                strong { title:label.clone(), "{label}" }
                span { class:"sub cut", title: path.clone(), "{location}" }
                if let Some(job) = active.filter(|a| status.batch.is_none() && a.progress.as_ref().is_some_and(|p| p.total_bytes > 0)) {
                    span { class:"sub cut", "{job.label}" }
                    {transfer_progress(job)}
                } else if !target.devices.is_empty() {
                    span { class:"meta",
                        span { title:device_names.clone(), "{device_names}" }
                        for link in [Link::Lan, Link::Usb] {
                            if target.devices.iter().any(|d| status.item_online(&target.id,&d.peer)==Some(link)) {
                                span { "{link.label()}" }
                            }
                        }
                    }
                }
            }
            span { class:"tag {tone}", "{caption}" }
            {icon("right")}
        }
        if !target.sharing.is_clipboard(){
        button { class:"plain text-link row-open", title:"保存先のフォルダーを開く",
            aria_label:"{label} の保存先を開く", onclick:move |_| ui.show_folder(open_id.clone()),
            {icon("open")} "開く"
        }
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
    let full_id = target.id.clone();
    let on = target.enabled;
    let detail_id = target.id.clone();
    let folder_id = target.id.clone();
    let owner = target.upstream().map(|b| b.name.clone());
    let filter = target.gitignore;
    let exclude_git = target.exclude_git;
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
            e.target_id.as_ref().map_or_else(
                || {
                    e.profile.root == target.profile.root
                        && e.profile.tree_uri == target.profile.tree_uri
                        && e.profile.selected == target.profile.selected
                },
                |id| id == &target.id,
            )
        })
        .cloned();
    rsx! {
        div { class:"line detail-nav",
            button { class:"plain", onclick: move |_| ui.back(), {icon("back")} "戻る" }
            if !target.sharing.is_clipboard(){
            button { class:"outline open-folder", title:"保存先のフォルダーを開く", onclick: move |_| ui.show_folder(folder_id.clone()),
                {icon("open")} "開く"
            }
            }
        }
        div { class:"title-block",
            span { class:if target.directory() { "tile big" } else { "tile big file" }, {icon(sharing::glyph(&target))} }
            div { class:"grow", h1 { "{label}" }
                if target.sharing.is_clipboard() && let Some(peer)=target.devices.first() {
                    p { class:"path","{peer.name}" }
                } else if !path.is_empty() { p { class:"path", "{path}" } }
            }
        }
        if has_devices {
            div { class:"controls",
                if active.is_none() && !waiting {
                    button { class:"primary", disabled:!can_sync, onclick: move |_| {
                        if let Err(e)=ui.engine.request(&sync_id) { ui.error(e); }
                    }, {icon("sync")} if target.sharing.is_clipboard() {"接続を確認"}else if target.sharing.is_backup() {"今すぐバックアップ"}else{"今すぐ同期"} }
                }
                button { class:"outline", onclick:move |_| {
                    if let Err(e) = ui.engine.toggle(&toggle_id,None,!on) { ui.error(e); }
                }, {icon(if on {"pause"} else {"play"})} if on { "一時停止" } else { "再開" } }
            }
            if active.is_none() && !waiting && target.sharing.normal() {
                button { class:"plain text-link", disabled:!can_sync, title:"全ファイルの内容を読み直して同期する", onclick: move |_| {
                    if let Err(e)=ui.engine.request_full(&full_id) { ui.error(e); }
                }, "全件確認して同期" }
            }
            if let Some(job)=active {
                div { class:"notice",
                    strong { "{job.label}" }
                    if let Some(p)=&job.progress {
                        p { class:"cut", "{p.path}" }
                    }
                    {transfer_progress(job)}
                }
            } else if status.queued.contains(&target.id) {
                p { class:"notice", "ほかの同期が終わり次第、開始する…" }
            } else if waiting { p { class:"notice", "相手の端末が接続するのを待っている…" } }
        }
        if target.sharing.normal(){
        section { class:"target-settings",
            div { class:"section-head",
                h2 { "同期設定" }
                button { class:"plain text-link", disabled:active.is_some() || *ui.busy.read(),
                    onclick:move |_| ui.pick_as(FolderAction::Relocate(Box::new(change_target.clone()))),
                    {icon("edit")} "保存先を変更"
                }
            }
            if let Some(owner) = owner {
                p { class:"hint", "除外設定は「{owner}」で変更できる。" }
                div { class:"list",
                    for (name, checked) in [(".gitignore を適用",filter),(".git を除外",exclude_git)] {
                        div { class:"row inherited",
                            span { class:"grow", "{name}" }
                            span { class:if checked {"tag ok"} else {"tag"}, if checked {"オン"} else {"オフ"} }
                        }
                    }
                }
            } else {
                div { class:"list",
                    for (is_rules, name, hint, checked) in [
                        (true, ".gitignore を適用", "規則に一致する項目を送受信しない", filter),
                        (false, ".git を除外", "Git の管理データを送受信しない", exclude_git),
                    ] {
                        {
                            let id = target.id.clone();
                            rsx! {
                                div { class:"row preference",
                                    {icon("filter")}
                                    div { class:"grow", strong { "{name}" } p { class:"sub", "{hint}" } }
                                    button { class:"toggle", role:"switch", aria_label:name, aria_checked:"{checked}", disabled:active.is_some(),
                                        onclick:move |_| ui.set_filter(&id,is_rules.then_some(!checked),(!is_rules).then_some(!checked)), i {} }
                                }
                            }
                        }
                    }
                }
            }
            if instant_elsewhere { p { class:"hint", "相手側で即時同期がオンのため、この項目の変更を監視中。" } }
        }
        }else{
            sharing::SettingsCard {target:target.clone(),busy:active.is_some()}
        }
        section {
            div { class:"section-head",
                h2 { "同期する機器" small { "{target.devices.len()}" } }
                if has_devices && (target.sharing.normal() || (target.sharing.is_backup() && target.devices.iter().all(crate::data::Binding::sends))) {
                    button { class:"plain text-link", onclick:move |_| ui.connect(&add_id), {icon(if MOBILE {"scan"} else {"plus"})} "機器を追加" }
                }
            }
            if has_devices {
                div { class:"list",
                    for b in target.devices.iter().cloned() {
                        BindingRow { key:"{b.grant}", id:detail_id.clone(), origin:library::registration_origin(&target, &b), device:b, enabled:on, folder:target.sharing.normal() && target.directory(),sharing:target.sharing }
                    }
                }
                if MOBILE && target.sharing.normal() {
                    p { class:"hint", "同じ項目の PC 同士は同じ LAN 上で直接同期する。スマホとの登録を外した後も PC 間の登録は残る。" }
                }
            } else {
                div { class:"list start",
                    span { class:"tile subtle", {icon("devices")} }
                    h3 { "機器を追加して同期を開始" }
                    if MOBILE { p { "PC に表示される 2 枚の QR を続けて読み取る。" } }
                    else { p { "スマホとは QR コード、PC 同士は {CODE_LENGTH} 文字のコードで接続。" } }
                    button { class:"primary", onclick:move |_| ui.connect(&detail_id),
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
fn BindingRow(
    id: String,
    origin: String,
    device: crate::data::Binding,
    enabled: bool,
    folder: bool,
    sharing: Sharing,
) -> Element {
    let mut ui = use_context::<Ui>();
    let direction = match sharing {
        Sharing::Clipboard(c) => sharing::direction(c.last_agreement(&device).unwrap_or(c)),
        _ => device.direction.label(device.host),
    };
    let status = ui.status.read();
    let online = status.item_online(&id, &device.peer);
    let last = device.last.as_deref().unwrap_or("同期履歴なし");
    let error = status.error(&id, &device.peer);
    let waiting = status.waiting(&id, &device.peer);
    let toggle_id = id.clone();
    let peer = device.peer.clone();
    let on = device.enabled;
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let usb_action = {
        let usb_id = id.clone();
        let usb_peer = device.peer.clone();
        rsx! {
            if enabled && on && device.host && ui.prefs.read().usb(&device) {
                button { class:"plain text-link", disabled:status.active.is_some(),
                    onclick:move |_| ui.modal.set(Modal::Usb(usb_id.clone(),usb_peer.clone())),
                    {icon("usb")} "USB 端末を選択"
                }
            }
        }
    };
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let usb_action = rsx! {};
    rsx! {
        div { class:"binding",
            div { class:"line",
                span { class:"tile subtle", {icon(if device.mobile {"phone"} else {"computer"})} }
                div { class:"grow",
                    strong { "{device.name}" }
                    div { class:"meta", span { if !enabled || !on {"一時停止中"} else if let Some(link)=online { "{link.label()} · 接続中" } else { "未接続" } } span { "{direction}" } }
                }
                button { class:"toggle", role:"switch", aria_label:"{device.name} との同期", aria_checked: "{on}", disabled:!enabled,
                    onclick:move |_| { if let Err(e)=ui.engine.toggle(&toggle_id,Some(&peer),!on){ui.error(e);} },
                    i {}
                }
            }
            if let Sharing::Clipboard(c) = sharing && let Some(text) = sharing::agreement(c, &device) {
                p {class:"hint","{text}"}
            }
            details { class:"registration sub",
                summary { "{origin} ・ 鍵の識別子を確認" }
                p { "相手の端末" }
                p { class:"fingerprint", "{device.peer}" }
                if let Some(via) = &device.via {
                    p { "紹介元のスマホ" }
                    p { class:"fingerprint", "{via.peer}" }
                }
            }
            if folder && device.direction != crate::data::Direction::Both && device.via.is_none() {
                super::limits::BindingOptions { id:id.clone(), device:device.clone(), busy:status.active.is_some() }
            }
            div { class:"line foot",
                span { class:"grow", if !on || !enabled { "一時停止中" } else if waiting { "接続待ち · 自動で再試行" } else { "{last}" } }
                button { class:"plain text-link", onclick:move |_| ui.modal.set(Modal::Remove(id.clone(),Some(device.peer.clone()))), "登録解除" }
            }
            {usb_action}
            if device.via.as_ref().is_some_and(|v| v.restricted) {
                p { class:"hint", "スマホとの同期範囲を守るため、直接同期を保留中。" }
            } else if enabled && on && let Some(message) = error {
                p { class:"notice warn", "{message}" }
            } else if enabled && on && device.excluded {
                p { class:"notice warn", "対象全体が除外された。除外設定と .gitignore の規則を確認する。" }
            }
        }
    }
}
