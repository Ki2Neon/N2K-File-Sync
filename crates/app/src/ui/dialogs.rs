use super::*;
#[cfg(not(target_os = "android"))]
use crate::data::Direction;

#[component]
pub(super) fn Overlay() -> Element {
    let ui = use_context::<Ui>();
    let modal = ui.modal.read().clone();
    rsx! {
        div { class:"veil", onclick: move |_| ui.back(),
            div { class:"dialog", role:"dialog", aria_modal:"true", aria_labelledby:"dialog-title",
                onclick:move |e| e.stop_propagation(),
                button { class:"plain square close", aria_label:"閉じる", disabled:*ui.busy.read(), onclick:move |_| ui.back(), {icon("close")} }
                match modal {
                    Modal::None=>rsx!{},
                    Modal::Add=>rsx!{
                        h2 { id:"dialog-title", "同期対象を追加" }
                        div { class:"list",
                            button { class:"row", onclick: move |_| ui.pick(true),
                                span { class:"tile", {icon("folder")} } strong { class:"grow", "フォルダーを選択" } {icon("right")}
                            }
                            button { class:"row", onclick: move |_| ui.pick(false),
                                span { class:"tile file", {icon("file")} } strong { class:"grow", "ファイルを選択" } {icon("right")}
                            }
                            home::ReceiveRow {}
                        }
                    },
                    #[cfg(not(target_os="android"))]
                    Modal::Connect(target, receive) => rsx!{ Connect { key:"{target.item.id}", dest:*target, receive } },
                    #[cfg(not(target_os="android"))]
                    Modal::Usb(id,peer) => rsx!{ UsbReconnect { id, peer } },
                    Modal::Pair => rsx!{ Pair {} },
                    Modal::Name => rsx!{ Name {} },
                    Modal::Remove(id,peer)=>rsx!{ Remove {id,peer} },
                    Modal::Clear=>rsx!{ Clear {} },
                    Modal::Entry(item)=>rsx!{ Details { item:*item } },
                    #[cfg(target_os="android")]
                    Modal::Browse=>rsx!{ picker::Picker {} },
                    #[cfg(target_os="android")]
                    Modal::Receive=>rsx!{ Receive {} },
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
fn FilterOption(mut enabled: Signal<bool>) -> Element {
    rsx! {
        div { class:"line pair-filter",
            div {class:"grow",
                strong { ".gitignore を適用" }
                p { class:"sub", "除外された項目と .git を送受信しない" }
            }
            button { class:"toggle", role:"switch", aria_label:".gitignore を適用", aria_checked:"{enabled}",
                onclick:move |_| enabled.toggle(), i {} }
        }
    }
}

#[cfg(target_os = "android")]
#[component]
fn Receive() -> Element {
    let ui = use_context::<Ui>();
    let filter = use_signal(|| false);
    rsx! {
        h2 { id:"dialog-title", "受信先を選択" }
        p { class:"message", "保存先を選び、PC の QR を 2 枚続けて読み取る。" }
        FilterOption { enabled:filter }
        div { class:"list receive-list",
            button { class:"row", onclick:move |_| ui.pick_as(true, FolderAction::Receive(filter())),
                span {class:"tile", {icon("folder")} }
                span { class:"grow",
                    strong { "フォルダーを指定" }
                    span { class:"sub", "直下に保存。送信・双方向なら既存の内容も送る" }
                }
                {icon("right")}
            }
            button { class:"row", onclick:move |_| ui.scan_inbox(filter()),
                span {class:"tile mint", {icon("scan")} }
                span { class:"grow",
                    strong { "標準の保存先で読み取る" }
                    span { class:"sub", "Sync 内に専用フォルダーを作成" }
                }
                {icon("right")}
            }
        }
        p { class:"hint", "再登録時は保存先と有効な除外設定を引き継ぐ。" }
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
    let mut ui = use_context::<Ui>();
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
                    ui.prefs.set(ui.engine.settings());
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
    ];
    rsx! {
        h2 { id:"dialog-title", "同期の詳細" }
        strong { "{item.profile.label()}" }
        p { class:"path", "{item.profile.root.display()}" }
        if let Some(message) = item.error { p { class:"notice warn", "{message}" } }
        if t.excluded { p { class:"notice warn", "一方の端末の .gitignore が同期対象全体を除外した。" } }
        dl {
            for (key,value) in info { dt { "{key}" } dd { "{value}" } }
        }
        if t.conflicts>0 {
            h3 { "競合したファイル · {t.conflicts} 件" }
            for path in &t.copies { p { class:"path", "{path}" } }
        }
    }
}

#[cfg(not(target_os = "android"))]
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

#[cfg(not(target_os = "android"))]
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

#[cfg(not(target_os = "android"))]
#[component]
fn Connect(dest: service::PairTarget, receive: bool) -> Element {
    let mut ui = use_context::<Ui>();
    let target = &dest.item;
    let mut method = use_signal(|| if receive { Method::Code } else { Method::Qr });
    let mut guest = use_signal(|| receive);
    let mut link = use_signal(|| Link::Lan);
    let mut mode = use_signal(|| {
        if receive {
            Direction::Pc
        } else {
            Direction::default()
        }
    });
    let filter = use_signal(|| target.gitignore);
    let mut code = use_signal(String::new);
    let selected = use_signal(String::new);
    let pc = method() == Method::Code;
    let joining = pc && guest();
    let wired = !pc && link() == Link::Usb;
    let path = target.profile.root.display().to_string();
    let current = target.label();
    rsx! {
        h2 { id:"dialog-title", if receive { "受信先を指定" } else { "機器を追加" } }
        div { class:"new-path pairing-path",
            div { class:"line",
                strong { class:"grow", if target.directory() {"この PC のフォルダー"} else {"{current}"} }
                if receive {
                    button { class:"plain text-link", disabled:*ui.busy.read(), onclick:move |_| ui.pick_as(true, FolderAction::Receive(filter())), "選び直す" }
                }
            }
            p { class:"path", "{path}" }
        }
        div { class:"segmented", role:"group", aria_label:"接続する機器",
            for (kind, label, glyph) in [(Method::Qr,"スマホと QR","qr"),(Method::Code,"PC とコード","code")] {
                button { class: if method()==kind {"selected"} else {""}, onclick: move |_| method.set(kind), {icon(glyph)} "{label}" }
            }
        }
        if pc {
            h3 { "この PC の役割" }
            div { class:"segmented",
                for (value, text) in [(false,"待ち受ける"),(true,"接続する")] {
                    button { class:if guest()==value {"selected"} else {""}, onclick:move |_| guest.set(value), "{text}" }
                }
            }
        } else {
            h3 { "通信方法" }
            div { class:"segmented",
                for (value, glyph) in [(Link::Lan,"wifi"),(Link::Usb,"usb")] {
                    button { class:if link()==value {"selected"} else {""}, onclick:move |_| link.set(value), {icon(glyph)} "{value.label()}" }
                }
            }
            if wired {
                UsbPicker { selected }
                p { class:"hint", "選んだ端末をアクセサリーモードに切り替える。接続時に USB の許可が必要。" }
            }
        }
        if joining {
            h3 { "待ち受け側のコード" }
            input { class:"code", aria_label:"4 文字のコード", maxlength:4, placeholder:"AB12", autocomplete:"off", spellcheck: false,
                value:"{code}", oninput:move |e| code.set(e.value().chars().filter(|c| c.is_ascii_alphanumeric()).take(4).collect::<String>().to_ascii_uppercase()) }
            p { class:"hint", "同期方向は待ち受け側で設定。送信・双方向なら保存先の既存ファイルも送る。" }
        } else {
            h3 { "同期方向" }
            select { aria_label:"同期方向", onchange: move |e| mode.set(match e.value().as_str(){
                "send"=>Direction::Phone, "recv"=>Direction::Pc, _=>Direction::Both
            }),
                option { value:"both", selected:mode()==Direction::Both,"双方向" }
                option { value:"send", selected:mode()==Direction::Phone, "この PC から送信" }
                option { value:"recv", selected:mode()==Direction::Pc, "この PC で受信" }
            }
        }
        FilterOption { enabled:filter }
        button { class:"primary full", disabled:*ui.busy.read() || (joining && code.read().len()!=4) || (wired && selected.read().is_empty()),
            onclick:move |_| {
                let mut candidate = dest.clone();
                candidate.item.gitignore = filter();
                let result=if joining {
                    ui.engine.join_target(candidate,code())
                } else {
                    ui.engine.offer_target(candidate,method(), mode(),if wired {Some(selected())} else {None})
                };
                match result {
                    Ok(()) => { ui.refresh(); ui.modal.set(Modal::Pair); }
                    Err(e) => ui.error(e),
                }
            },
            if joining { "接続" } else if pc { "コードを表示" } else { {icon("qr")} "QR コードを表示" }
        }
    }
}

#[component]
fn Pair() -> Element {
    let ui = use_context::<Ui>();
    let status = ui.status.read();
    rsx! {
        match &status.pair {
            PairView::Show { method, value, second, expires, tries } => {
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
                            if *second { p { "そのまま 2 枚目を読み取ると登録完了" } }
                            else { p { "スマホの N2K で QR を読み取り、次の QR が表示されるまでカメラを向けたままにする。" } }
                        } else {
                            div { class:"code output", "{value}" }
                            p { "もう一方の PC で「受信先を指定」を選び、このコードを入力する。" }
                            if *tries>0 { p { class:"warn", "コードが一致しない。あと {3-tries} 回" } }
                        }
                        Countdown { expires:*expires }
                    }
                }
            }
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
fn Qr(payload: String) -> Element {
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
fn Countdown(expires: std::time::Instant) -> Element {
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
