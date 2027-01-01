use super::*;
use n2k_secure::CODE_LENGTH;

#[component]
pub(super) fn Overlay() -> Element {
    let ui = use_context::<Ui>();
    let modal = ui.modal.read().clone();
    rsx! {
        div { class:"veil", onclick: move |_| ui.close_dialog(),
            div { class:"dialog", role:"dialog", aria_modal:"true", aria_labelledby:"dialog-title",
                onclick:move |e| e.stop_propagation(),
                button { class:"plain square close", aria_label:"閉じる", disabled:*ui.busy.read(), onclick:move |_| ui.close_dialog(), {icon("close")} }
                match modal {
                    Modal::None=>rsx!{},
                    Modal::Pick(backup)=>rsx!{ sharing::Pick { backup } },
                    Modal::Inbox=>rsx!{ sharing::Inbox {} },
                    Modal::Register(t)=>rsx!{ Register {target:*t} },
                    Modal::Backup(t)=>rsx!{ sharing::BackupSetup {dest:service::PairTarget::existing(*t),edit:true} },
                    Modal::Clip(t)=>rsx!{ sharing::ClipSetup {dest:service::PairTarget::existing(*t),edit:true} },
                    Modal::Route(peer)=>rsx!{ sharing::Network {peer} },
                    Modal::Forget(peer)=>rsx!{ sharing::Forget {peer} },
                    Modal::Add=>rsx!{
                        h2 { id:"dialog-title", "同期対象を追加" }
                        home::Choices {}
                    },
                    #[cfg(not(any(target_os="android",target_os="ios")))]
                    Modal::Receive(method) => rsx!{ Receive { method } },
                    Modal::Connect(target) => rsx!{ Connect { key:"{target.item.id}", dest:*target } },
                    #[cfg(not(any(target_os="android",target_os="ios")))]
                    Modal::Usb(id,peer) => rsx!{ UsbReconnect { id, peer } },
                    Modal::Pair => rsx!{ Pair {} },
                    Modal::Name => rsx!{ Name {} },
                    Modal::Remove(id,peer)=>rsx!{ Remove {id,peer} },
                    Modal::Clear=>rsx!{ Clear {} },
                    Modal::RestoreHistory=>rsx!{ RestoreHistory {} },
                    Modal::Entry(item)=>rsx!{ Details { item:*item } },
                    #[cfg(target_os="android")]
                    Modal::Browse(_)=>rsx!{ picker::Picker {} },
                    Modal::Relocate(dest)=>rsx!{ Relocate { dest } },
                    Modal::Error(message)=>rsx!{
                        h2 { id:"dialog-title", "操作を完了できない" }
                        p { class:"message", "{message}" }
                        button { class:"outline full", onclick: move |_| ui.back(), "閉じる" }
                    },
                }
            }
        }
    }
}

#[component]
fn Relocate(dest: Arc<Destination>) -> Element {
    let ui = use_context::<Ui>();
    let target = &dest.before;
    let peers = target
        .devices
        .iter()
        .map(|b| b.name.as_str())
        .collect::<Vec<_>>()
        .join("、");
    let display = dest.profile.root.display().to_string();
    let chosen = dest.clone();
    rsx! {
        h2 { id:"dialog-title", "保存先を変更" }
        p { class:"message", "元の場所にあるファイルはそのまま残る。" }
        div { class:"new-path",
            strong { "新しい保存先" }
            p { class:"path", "{display}" }
        }
        if !target.directory() {
            p { class:"hint", "ここにある「{target.label()}」だけが同期対象。" }
        }
        if !peers.is_empty() {
            p { class:"message", "この場所を {peers} と同期する。" }
            if target.directory() && target.devices.iter().any(|b| b.sends()) {
                p { class:"hint", "送信先には新しい保存先の既存ファイルも送る。" }
            }
        }
        div { class:"actions end",
            button { class:"outline", onclick:move |_| ui.back(), "キャンセル" }
            button { class:"primary", onclick:move |_| ui.relocate(chosen.clone()), "変更する" }
        }
    }
}

#[component]
fn RoleChoice(mut source: Signal<bool>) -> Element {
    rsx! {
        div { class:"segmented roles", role:"group", aria_label:"データの場所",
            for (value, label) in [(true,"この端末のデータを使う"),(false,"相手から受け取る")] {
                button { class:if source()==value {"selected"} else {""},
                    aria_pressed:"{source()==value}", onclick:move |_| source.set(value), "{label}" }
            }
        }
    }
}

// Group only the displayed value. The service and SPAKE2 use eight ASCII
// characters without a separator.
fn grouped_code(code: &str) -> String {
    let mut display = String::with_capacity(CODE_LENGTH + 1);
    display.push_str(code);
    if code.len() > CODE_LENGTH / 2 {
        display.insert(CODE_LENGTH / 2, ' ');
    }
    display
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[component]
fn ConnectionFields(
    pc: bool,
    joining: bool,
    mut link: Signal<Link>,
    selected: Signal<String>,
    mut code: Signal<service::Secret>,
) -> Element {
    let ui = use_context::<Ui>();
    let prefs = ui.prefs.read();
    let policy = &prefs.default_route;
    let wired = !pc && link() == Link::Usb;
    rsx! {
        if !pc {
            if *policy==RoutePolicy::Auto {
                h3 {"通信方法"}
                div {class:"segmented",
                    for (value,glyph,name) in [(Link::Lan,"auto","自動 · LAN / USB"),(Link::Usb,"usb","USB 端末を選ぶ")] {
                        button {class:if link()==value {"selected"}else{""},aria_pressed:link()==value,
                            onclick:move |_|link.set(value), {icon(glyph)} "{name}"}
                    }
                }
            }else{p {class:"hint","通信経路 · {policy.label()}"}}

            if wired {
                UsbPicker { selected }
                p { class:"hint", "接続時にスマホで USB の利用を許可する。" }
            }
        }
        if joining {
            h3 { "相手の PC に表示されたコード" }
            input { class:"code", aria_label:"{CODE_LENGTH} 文字のコード", maxlength:"{CODE_LENGTH + 1}", placeholder:"AB12 CD34", autocomplete:"off", spellcheck:false,
                value:grouped_code(&code.read()),
                oninput:move |e| {
                    let mut input = e.value();
                    input.retain(|c| c.is_ascii_alphanumeric());
                    input.truncate(CODE_LENGTH);
                    input.make_ascii_uppercase();
                    code.set(input.into());
                }
            }
        }
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[component]
fn Receive(method: Method) -> Element {
    let ui = use_context::<Ui>();
    let link = use_signal(|| {
        if ui.prefs.read().default_route.lan() {
            Link::Lan
        } else {
            Link::Usb
        }
    });
    let selected = use_signal(String::new);
    let code = use_signal(service::Secret::default);
    let pc = method == Method::Code;
    let wired = !pc && link() == Link::Usb;
    let disabled = if pc {
        code.read().len() != CODE_LENGTH
    } else {
        wired && selected.read().is_empty()
    };
    rsx! {
        div { class:"setup",
            h2 { id:"dialog-title", if pc { "PC から受け取る" } else { "スマホから受け取る" } }
            if !pc {
                p { class:"hint", "スマホの「同期を始める」で対象を選び、この PC に表示される QR コードを読み取る。" }
            }
            ConnectionFields { pc, joining:pc, link, selected, code }
            button { class:"primary full", disabled:*ui.busy.read() || disabled, onclick:move |_| {
                let result = if pc {
                    ui.engine.join_target(None,code.read().to_string())
                } else {
                    ui.engine.receive_from_phone(if wired { Some(selected()) } else { None })
                };
                ui.pairing(result);
            }, if pc { "接続" } else { {icon("qr")} "QR コードを表示" } }
        }
    }
}

#[component]
fn FilterOption(label: &'static str, mut enabled: Signal<bool>) -> Element {
    rsx! {
        div { class:"line pair-filter",
            strong { class:"grow", "{label}" }
            button { class:"toggle", role:"switch", aria_label:label, aria_checked:"{enabled}",
                onclick:move |_| enabled.toggle(), i {} }
        }
    }
}

#[component]
fn Name() -> Element {
    let ui = use_context::<Ui>();
    let mut name = use_signal(|| ui.prefs.peek().name.clone());
    rsx! {
        h2 { id:"dialog-title", "端末名を変更" }
        form { onsubmit: move |e| {
            e.prevent_default();
            if ui.change(|p| { p.name=name().trim().to_string(); Ok(()) }) { ui.back(); }
        },
            input { autofocus:true, aria_label:"端末名", value:"{name}", maxlength:32, placeholder:"端末名", oninput:move |e| name.set(e.value()) }
            div { class:"actions end", button { class:"primary", r#type:"submit", disabled:name.read().trim().is_empty(), "保存" } }
        }
    }
}

#[component]
fn RestoreHistory() -> Element {
    let mut ui = use_context::<Ui>();
    let resident = ui.prefs.read().resident;
    let busy = *ui.busy.read();
    rsx! {
        h2 { id:"dialog-title", "共通履歴を旧形式に変換" }
        p { class:"message", "ファイルの競合判定に使う記録を、旧版で読める形式に戻す。同期ファイルと画面に表示する履歴はそのまま残る。" }
        if resident {
            p { class:"notice warn", "設定で「バックグラウンドで自動同期」をオフにしてから実行する。" }
        } else {
            p { class:"message", "変換後は同期せずにアプリを終了する。新版で同期すると再び新形式に移行する。" }
        }
        div { class:"actions end",
            button { class:"outline", disabled:busy, onclick:move |_| ui.back(), "キャンセル" }
            button { class:"primary", disabled:resident || busy, onclick:move |_| {
                ui.busy.set(true);
                spawn_forever(async move {
                    let result = tokio::task::spawn_blocking(move || ui.engine.restore_legacy_history()).await;
                    ui.busy.set(false);
                    match result {
                        Ok(Ok(count)) => {
                            ui.modal.set(Modal::None);
                            ui.notify(if count == 0 { "変換が必要な共通履歴はない".into() }
                                else {format!("共通履歴を{count}件変換した。同期せずにアプリを終了する")});
                        }
                        Ok(Err(e))=>ui.error(e),
                        Err(e)=>ui.error(e),
                    }
                });
            }, if busy { "変換中" } else { "変換する" } }
        }
    }
}

#[component]
fn Clear() -> Element {
    let ui = use_context::<Ui>();
    rsx! {
        h2 { id:"dialog-title", "履歴を消去する？" }
        p { class:"message", "表示している同期履歴をすべて消去する。ファイルや同期設定はそのまま残る。" }
        div { class:"actions end",
            button { class:"outline", onclick:move |_| ui.back(), "キャンセル" }
            button { class:"destructive", onclick:move |_| {
                if ui.change(|p| {p.history.clear(); Ok(())}) {ui.back();}
            }, "消去" }
        }
    }
}

#[component]
fn Remove(id: String, peer: Option<String>) -> Element {
    let ui = use_context::<Ui>();
    let prefs = ui.prefs.read();
    let Ok(target) = prefs.target(&id) else {
        return rsx! {};
    };
    let text = if let Some(b) = peer.as_ref().and_then(|id| target.binding(id)) {
        format!(
            "「{}」と {} の同期をこの端末で解除する。",
            target.label(),
            b.name
        )
    } else {
        format!(
            "「{}」を一覧から外し、この項目の同期をすべて停止する。",
            target.label()
        )
    };
    rsx! {
        h2 { id:"dialog-title", if peer.is_some() { "機器の登録を解除する？" } else { "同期対象から外す？" } }
        p { class:"message", "{text} 保存済みのファイルはすべて残る。" }
        div { class:"actions end",
            button { class:"outline", onclick:move |_| ui.back(), "キャンセル" }
            button { class:"destructive", onclick:move |_| {
                if let Err(e) = ui.engine.remove(&id,peer.as_deref()) {ui.error(e);}
                else {
                    ui.refresh();
                    ui.back();
                    if peer.is_none() {ui.switch(Page::Home);}
                }
            }, if peer.is_some() {"登録解除"} else {"一覧から外す"} }
        }
    }
}

#[component]
fn Details(item: Entry) -> Element {
    let t = &item.totals;
    let info = [
        ("機器", item.peer.clone()),
        ("日時", item.at.clone()),
        ("接続方法", item.profile.link.label().to_string()),
        ("送信", format!("{} 件 · {}", t.sent, bytes(t.sent_bytes))),
        (
            "受信",
            format!("{} 件 · {}", t.received, bytes(t.received_bytes)),
        ),
        ("転送速度", speed(t.bytes(), item.duration_ms)),
        ("再利用", bytes(t.reused)),
        ("変更なし", format!("{} 件", t.skipped)),
        ("作成したフォルダー", format!("{} 件", t.folders)),
        ("削除した項目", format!("{} 件", t.deleted)),
        ("削除から保護", format!("{} 件", t.protected)),
    ];
    rsx! {
        h2 { id:"dialog-title", if item.backup {"バックアップの詳細"}else{"同期の詳細"} }
        strong { "{item.profile.label()}" }
        if !item.profile.root.as_os_str().is_empty(){p { class:"path", "{item.profile.root.display()}" }}
        if let Some(message) = item.error { p { class:"notice warn", "{message}" } }
        if t.excluded { p { class:"notice warn", "除外設定または .gitignore の規則により対象全体が除外された。" } }
        dl {
            for (key,value) in info { dt { "{key}" } dd { "{value}" } }
            if item.backup {
                dt {"解放した容量"} dd {"{bytes(t.released)}"}
                if let Some(reason)=&t.protected_reason {dt {"保護した理由"} dd {"{reason}"}}
            }
        }
        if t.conflicts>0 {
            h3 {if item.backup {"別名で保存 · {t.conflicts} 件"}else{ "競合したファイル · {t.conflicts} 件" } }
            for path in &t.copies { p { class:"path", "{path}" } }
        }
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[component]
fn UsbPicker(mut selected: Signal<String>) -> Element {
    let mut usb = use_resource(move || async move {
        tokio::task::spawn_blocking(n2k_usb::devices)
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    });
    let list = usb.read();
    rsx! {
        div { class:"line usb",
            select { aria_label:"USB 端末", value:"{selected}", onchange:move |e| selected.set(e.value()),
                option { value:"", "スマホを選択" }
                if let Some(Ok(devices))=&*list {
                    for d in devices { option { value:d.id.clone(), "{d.label}" } }
                }
            }
            button { class:"outline square", aria_label:"再検索", onclick:move |_| {selected.set(String::new());usb.restart();}, {icon("sync")} }
        }
        if let Some(Err(msg))=&*list { p { class:"warn", "{msg}" } }
        if let Some(Ok(devices))=&*list && devices.is_empty() {
            p { class:"hint", "USB 端末が見つからない。ケーブルを接続して再検索する。" }
        }
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[component]
fn UsbReconnect(id: String, peer: String) -> Element {
    let ui = use_context::<Ui>();
    let selected = use_signal(String::new);
    let prefs = ui.prefs.read();
    let Some(device) = prefs.target(&id).ok().and_then(|t| t.binding(&peer)) else {
        return rsx! {};
    };
    rsx! {
        h2 { id:"dialog-title", "USB 端末を選択" }
        p { class:"message", "「{device.name}」に再接続する。選んだスマホを USB アクセサリーモードに切り替える。" }
        UsbPicker { selected }
        p { class:"hint", "スマホで USB の利用を許可する。登録した機器と一致すると同期が始まる。" }
        div { class:"actions end",
            button { class:"outline", onclick:move |_| ui.back(), "キャンセル" }
            button { class:"primary", disabled:selected.read().is_empty(), onclick:move |_| {
                match ui.engine.select_usb(&id, &peer, selected()) {
                    Ok(()) => ui.back(),
                    Err(e) => ui.error(e),
                }
            }, "接続" }
        }
    }
}

#[component]
fn Connect(dest: service::PairTarget) -> Element {
    let mut ui = use_context::<Ui>();
    if dest.item.sharing.is_clipboard() {
        return rsx! {sharing::ClipSetup{dest,edit:false}};
    }
    if dest.item.sharing.is_backup() {
        return rsx! {sharing::BackupSetup{dest,edit:false}};
    }
    let kind = dest.kind;
    let source = use_signal(|| dest.source);
    let mut send_only = use_signal(|| dest.send_only);
    let mut prefer_source = use_signal(|| dest.prefer_source);
    let filter = use_signal(|| dest.item.gitignore);
    let git = use_signal(|| dest.item.exclude_git);
    let owner = dest.item.upstream().map(|b| b.name.clone());
    let new = dest.is_new();
    let rules = use_signal(|| dest.rules);
    let valid = use_signal(|| true);
    let folder = source() && send_only() && kind == Kind::Folder;
    rsx! {
        div {class:"setup",
            h2 {id:"dialog-title",if !new {"機器を追加"}else if kind==Kind::File {"ファイルを同期"}else{"フォルダーを同期"}}
            if !new {RoleChoice {source}}
            div {class:"summary-block",
                span {class:"tile",{icon(sharing::glyph(&dest.item))}}
                div {class:"grow",strong {"{dest.item.label()}"} p {class:"path","{dest.item.profile.root.display()}"}}
                if new {
                    button {class:"plain square",aria_label:"選び直す",disabled:*ui.busy.read(),
                        onclick:move |_|ui.pick_as(FolderAction::Sync(kind,false)),{icon("edit")}}
                }
            }
            if source(){
                h3 {"同期方向"}
                div {class:"segmented directions",role:"group",aria_label:"同期方向",
                    for (value,glyph,name) in [(false,"transfer","双方向"),(true,"arrow","送信のみ")] {
                        button {class:if send_only()==value {"selected"}else{""},aria_pressed:send_only()==value,
                            onclick:move |_|send_only.set(value),{icon(glyph)} "{name}"}
                    }
                }
                if !send_only(){
                    h3 {"初回に同名ファイルが異なる場合"}
                    div {class:"segmented",role:"group",aria_label:"初回の優先端末",
                        for (value,name) in [(true,"この端末を優先"),(false,"相手を優先")]{
                            button {class:if prefer_source()==value {"selected"}else{""},aria_pressed:prefer_source()==value,
                                onclick:move |_|prefer_source.set(value),"{name}"}
                        }
                    }
                    p {class:"hint","もう一方の内容も別名で保存。"}
                }
                if folder {super::limits::SendOptions {rules,valid}}
                if let Some(name)=owner {p {class:"hint","除外設定は「{name}」から継承。"}}
                else{
                    details {class:"fold",
                        summary {"除外設定"}
                        FilterOption {label:".gitignore を適用",enabled:filter}
                        FilterOption {label:".git を除外",enabled:git}
                    }
                }
            }
            button {class:"primary full",disabled:*ui.busy.read() || (folder && !valid()),onclick:move |_|{
                let mut next=dest.clone();
                next.source=source();
                next.send_only=source() && send_only();
                next.rules=if folder {rules()}else{Default::default()};
                next.prefer_source=send_only() || prefer_source();
                if source(){next.item.gitignore=filter();next.item.exclude_git=git();}
                ui.modal.set(Modal::Register(Box::new(next)));
            },"機器を選ぶ" {icon("arrow")}}
        }
    }
}

#[component]
fn Register(target: service::PairTarget) -> Element {
    let ui = use_context::<Ui>();
    let prefs = ui.prefs.read();
    let peers = if target.source {
        sharing::devices(&prefs, Some(&target.item))
    } else {
        Vec::new()
    };
    let mut chosen = use_signal(String::new);
    let mut new = use_signal(|| peers.is_empty());
    let name = target.item.label();
    let subtitle = match target.item.sharing {
        Sharing::Files => if !target.source {
            "受信先"
        } else if target.send_only {
            "送信のみ"
        } else {
            "双方向"
        }
        .to_owned(),
        _ => sharing::summary(&target.item),
    };
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let connection = {
        let mut method = use_signal(|| {
            if target.source || !prefs.default_route.lan() {
                Method::Qr
            } else {
                Method::Code
            }
        });
        let link = use_signal(|| {
            if prefs.default_route.lan() {
                Link::Lan
            } else {
                Link::Usb
            }
        });
        let code = use_signal(service::Secret::default);
        let selected = use_signal(String::new);
        let pc = method() == Method::Code;
        let joining = pc && !target.source;
        let wired = !pc && link() == Link::Usb;
        let disabled = if joining {
            code.read().len() != CODE_LENGTH
        } else {
            wired && selected.read().is_empty()
        };
        let item = target.clone();
        rsx! {
            if prefs.default_route.lan() {
                div {class:"segmented devices",role:"group",aria_label:"接続する機器",
                    for (kind,label,glyph) in [(Method::Qr,"スマホと QR","qr"),(Method::Code,"PC とコード","code")]{
                        button {class:if method()==kind {"selected"}else{""},aria_pressed:method()==kind,
                            onclick:move |_|method.set(kind),{icon(glyph)} "{label}"}
                    }
                }
            }
            ConnectionFields {pc,joining,link,selected,code}
            button {class:"primary full",disabled:disabled || *ui.busy.read(),onclick:move |_|{
                let result=if joining{ui.engine.join_target(Some(item.clone()),code.read().to_string())}
                    else{ui.engine.offer_target(item.clone(),method(),wired.then_some(selected()))};
                ui.pairing(result);
            },if joining {"接続"}else if pc {"コードを表示"}else{{icon("qr")} "QR コードを表示"}}
        }
    };
    #[cfg(any(target_os = "android", target_os = "ios"))]
    let connection = {
        let item = target.clone();
        rsx! {
            p {class:"hint","PC の「受け取る」で QR コードを表示。"}
            button {class:"primary full",onclick:move |_|ui.pairing(ui.engine.scan_target(Some(item.clone()))),
                {icon("scan")} "QR コードを読み取る"}
        }
    };
    rsx! {
        div {class:"setup",
            h2 {id:"dialog-title","機器を選んで確認"}
            div {class:"summary-block",
                span {class:"tile",{icon(sharing::glyph(&target.item))}}
                div {class:"grow",strong {"{name}"} span {class:"sub","{subtitle}"}}
                button {class:"plain square",aria_label:"設定に戻る",onclick:move |_|ui.back(),{icon("edit")}}
            }
            if !peers.is_empty(){
                sharing::Known {peers,selected:chosen}
                button {class:"primary full",disabled:chosen.read().is_empty(),
                    onclick:move |_|ui.pairing(ui.engine.attach_item(&chosen(),Some(target.clone()))),
                    {icon("shield")} "登録を依頼"}
                button {class:"plain text-link full",onclick:move |_|{chosen.set(String::new());new.set(true);},
                    {icon("plus")} "新しい機器を登録"}
            }
            if new() && chosen.read().is_empty() { {connection} }
        }
    }
}

#[component]
fn SaveLocation(expires: Instant, keep_expired: bool) -> Element {
    let ui = use_context::<Ui>();
    let keep = use_signal(|| keep_expired);
    let status = ui.status.read();
    let PairView::Destination {
        label,
        kind,
        peer,
        both,
        sharing,
        rules,
        fixed,
        ..
    } = &status.pair
    else {
        return rsx! {};
    };
    let folder = *kind == Kind::Folder;
    #[cfg(target_os = "android")]
    let inbox = rsx! {
        p { class:"path", "内部ストレージ/Documents/N2K/{label}" }
        button { class:"primary full", disabled:*ui.busy.read(),
            onclick:move |_| ui.receive_inbox(expires, keep()), "標準の保存先を使う" }
        p { class:"hint", "初回は Documents または Documents/N2K の利用を許可する。" }
    };
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let inbox = rsx! {};
    #[cfg(target_os = "ios")]
    let inbox = rsx! {
        p { class:"path", "この iPhone 内 / N2K / Sync / {label}" }
        button { class:"primary full", disabled:*ui.busy.read(),
            onclick:move |_| ui.engine.choose_destination(expires,service::SaveTo::Inbox {}, keep()), "標準の保存先を使う" }
    };
    rsx! {
        div { class:"setup",
            h2 { id:"dialog-title", if fixed.is_some() { "受信設定を確認" } else { "保存先を選ぶ" } }
            div { class:"new-path pairing-path",
                strong { "{label}" }
                p { class:"path",
                    "{peer} ・ "
                    if folder { "フォルダー" } else { "ファイル" }
                    if sharing.is_backup() { " ・ バックアップ先" } else if *both { " ・ 双方向" } else { " ・ 受信のみ" }
                }
            }
            if rules.active() {
                super::limits::ReceiveOptions { rules:*rules, keep }
            }
            if let Some(path) = fixed {
                p { class:"path", "{path}" }
                button { class:"primary full", disabled:*ui.busy.read(),
                    onclick:move |_| ui.engine.choose_destination(expires,service::SaveTo::Fixed,keep()), "同期を始める" }
            } else {
                if sharing.is_backup() {
                    p { class:"hint", "同名の別バージョンも残す。送信元での削除は反映しない。" }
                } else if folder {
                    p { class:"hint", "指定したフォルダーの直下に保存する。"
                        if *both { "保存先にあるファイルも「{peer}」に送る。" } }
                } else {
                    p { class:"hint", "保存先の同名ファイルだけを同期する。"
                        if *both { "同名ファイルがある場合はその内容も「{peer}」に送る。" } }
                }
                {inbox}
                button { class:if MOBILE { "outline full" } else { "primary full" }, disabled:*ui.busy.read(),
                    onclick:move |_| ui.pick_as(FolderAction::Receive(expires,keep())),
                    {icon("folder")}
                    if MOBILE { "別のフォルダーを選ぶ" } else { "保存先を指定" }
                }
            }
            Countdown { expires }
        }
    }
}

#[component]
fn Pair() -> Element {
    let ui = use_context::<Ui>();
    let status = ui.status.read();
    rsx! {
        match &status.pair {
            PairView::Show { method, value, second, legacy, expires, tries } => {
                let qr=*method==Method::Qr;
                rsx! {
                    h2 { id:"dialog-title", if qr { "スマホを登録" } else { "PC を登録" } }
                    div { class:"pair",
                        if qr {
                            div { class:"steps",
                                span { class:if !*second {"active"} else {"done"}, "1　接続" }
                                {icon("right")}
                                span { class:if *second {"active"} else {""}, "2　確認" }
                            }
                            Qr { payload:value.clone() }
                            if *second { p { "そのまま 2 枚目を読み取り、受け取る端末で保存先を選ぶ。" } }
                            else { p { "スマホの N2K で QR を読み取り、次の QR が表示されるまでカメラを向けたままにする。" } }
                        } else {
                            div { class:"code output", {grouped_code(value)} }
                            p { "もう一方の PC で「PC から受け取る」を選び、8 文字を続けて入力する。" }
                            if *tries>0 { p { class:"warn", "コードが一致しない。あと {3-tries} 回" } }
                        }
                        if *legacy { p { class:"warn", "相手の N2K が旧版のため登録できない。両方の端末で N2K を更新してから、もう一度登録する。" } }
                        Countdown { expires:*expires }
                    }
                }
            }
            PairView::Destination { expires,peer,sharing:Sharing::Clipboard(clip),.. }=>rsx! {
                sharing::AllowClipboard {peer:peer.clone(),initial:*clip,expires:*expires}
            },
            PairView::Destination { expires, keep_expired, .. } => rsx! {
                SaveLocation { expires:*expires, keep_expired:*keep_expired }
            },
            #[cfg(any(target_os="android",target_os="ios",test))]
            PairView::ExistingFolder { name, peer, expires } => {
                let deadline = *expires;
                rsx! {
                    h2 { id:"dialog-title", "同名のフォルダーがある" }
                    p { class:"path", if cfg!(target_os="ios") { "N2K / Sync / {name}" } else { "内部ストレージ/Documents/N2K/{name}" } }
                    p { class:"hint", "このフォルダーを使うと、双方向の場合は中のファイルも「{peer}」に送る。新しく作成すると、元のフォルダーはそのまま残る。" }
                    button { class:"primary full", onclick:move |_| ui.engine.choose_existing(deadline, false), "新しいフォルダーを作成" }
                    button { class:"outline full", onclick:move |_| ui.engine.choose_existing(deadline, true), "既存のフォルダーを使う" }
                    Countdown { expires:deadline }
                }
            },
            PairView::Failed(message) => rsx! {
                h2 { id:"dialog-title", "機器を登録できない" }
                p { class:"message", "{message}" }
            },
            _ => rsx!{
                h2 { id:"dialog-title", "機器を登録" }
                div { class:"pair", progress {}
                    if let PairView::Joining(text)=&status.pair { p { "{text}" } }
                }
            }
        }
        button { class:"outline full", onclick: move |_| ui.back(),
            if matches!(status.pair, PairView::Failed(_)) { "閉じる" } else { "キャンセル" }
        }
    }
}

#[component]
fn Qr(payload: service::Secret) -> Element {
    // Only the QR encoder's numeric coordinates and fixed SVG markup enter
    // innerHTML. The source string is never included as SVG text.
    let svg = use_memo(use_reactive((&payload,), |(payload,)| {
        qrcode::QrCode::new(payload.as_bytes())
            .map(|code| {
                code.render::<qrcode::render::svg::Color>()
                    .min_dimensions(480, 480)
                    .build()
            })
            .unwrap_or_default()
    }));
    rsx! { div { class:"qr", role:"img", aria_label:"登録用 QR コード", dangerous_inner_html:svg() } }
}

#[component]
pub(super) fn Countdown(expires: std::time::Instant) -> Element {
    let mut secs = use_signal(|| {
        expires
            .saturating_duration_since(std::time::Instant::now())
            .as_secs()
    });
    use_future(move || async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            secs.set(
                expires
                    .saturating_duration_since(std::time::Instant::now())
                    .as_secs(),
            );
        }
    });
    let caption = format!("有効期限まで {}分{:02}秒", secs() / 60, secs() % 60);
    rsx! { span { class:"sub", "{caption}" } }
}
