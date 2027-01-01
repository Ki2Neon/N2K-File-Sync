use super::*;

pub(super) fn registration_origin(target: &Target, device: &crate::data::Binding) -> String {
    match &device.via {
        None => "手動登録".into(),
        Some(via) => match via.introducer(target) {
            Some(phone) => format!("紹介元　{}", phone.name),
            None => "紹介元のスマホは登録解除済み".into(),
        },
    }
}

#[component]
pub(super) fn Devices() -> Element {
    let mut ui = use_context::<Ui>();
    let prefs = ui.prefs.read();
    let mut devices = std::collections::BTreeMap::new();
    for t in &prefs.targets {
        for b in &t.devices {
            let (latest, count, active) = devices.entry(&b.peer).or_insert((b, 0, false));
            if b.last > latest.last {
                *latest = b;
            }
            *count += 1;
            *active |= t.enabled && b.enabled;
        }
    }
    let mut rows = devices.into_values().collect::<Vec<_>>();
    rows.sort_by_cached_key(|(b, _, _)| b.name.to_lowercase());
    let selected = ui.machine.read();
    if let Some((b, count, _)) = rows.iter().find(|(b, _, _)| b.peer == *selected) {
        let peer = b.peer.clone();
        let forget = peer.clone();
        let policy = prefs.route(b).label();
        return rsx! {
            button { class:"plain back", onclick:move |_| ui.back(), {icon("back")} "戻る" }
            div { class:"title-block",
                span { class:"tile mint big", {icon(if b.mobile {"phone"} else {"computer"})} }
                div { class:"grow", h1 { "{b.name}" } p { class:"path fingerprint", "{b.peer}" } }
            }
            section {
                div {class:"list",
                    button {class:"row preference",onclick:move |_|ui.modal.set(Modal::Route(Some(peer.clone()))),
                        {icon("wifi")} strong {class:"grow","通信経路"} span {class:"sub","{policy}"} {icon("right")}
                    }
                }
            }
            section {
                h2 { "同期対象" small { "{count}" } }
                div { class:"list",
                    for t in &prefs.targets {
                        if t.binding(&b.peer).is_some() {
                            DeviceItem { key:"{t.id}", target:t.clone(), peer:b.peer.clone() }
                        }
                    }
                }
            }
            div {class:"remove",
                button {class:"plain danger",onclick:move |_|ui.modal.set(Modal::Forget(forget.clone())),{icon("bin")} "機器の登録を解除"}
            }
        };
    }
    rsx! {
        div { class:"heading", h1 { "機器" } }
        if rows.is_empty() {
            div { class:"list start",
                span { class:"tile subtle", {icon("devices")} }
                h3 { "同期する機器はまだない" }
                p { "「同期」からファイルかフォルダーを指定して登録できる。" }
                button { class:"outline", onclick: move |_| ui.switch(Page::Home), "同期対象を開く" {icon("right")} }
            }
        } else {
            div { class:"list",
                for (b, count, active) in rows {
                    {
                        let peer = b.peer.clone();
                        rsx! {
                            button { class:"row machine", key:"{b.peer}", onclick:move |_| ui.machine.set(peer.clone()),
                                span { class:"tile mint", {icon(if b.mobile {"phone"} else {"computer"})} }
                                span { class:"grow",
                                    strong { "{b.name}" }
                                    span { class:"meta",
                                        span { if b.mobile { "スマホ" } else { "PC" } }
                                        span { "同期対象 {count} 件" }
                                    }
                                }
                                if !active { span { class:"tag", "一時停止" } }
                                else if let Some(link)=ui.status.read().online(&b.peer) {span {class:"tag ok","{link.label()} · 接続中"}}
                                else {span {class:"tag","未接続"}}
                                {icon("right")}
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn DeviceItem(target: Target, peer: String) -> Element {
    let ui = use_context::<Ui>();
    let device = target.binding(&peer).unwrap();
    let desc = if let Sharing::Clipboard(c) = target.sharing {
        sharing::direction(c)
    } else {
        device.direction.label(device.host)
    };
    let origin = registration_origin(&target, device);
    let id = target.id.clone();
    rsx! {
        button { class:"row compact", onclick:move |_| ui.open(id.clone()),
            {icon(sharing::glyph(&target))}
            span { class:"grow", strong { "{target.label()}" }
                span { class:"meta", span { "{device.link.label()}" } span { "{desc}" } }
                span { class:"sub cut", title:origin.clone(), "{origin}" }
            }
            if !target.enabled || !device.enabled { span { class:"tag", "停止中" } }
            {icon("right")}
        }
    }
}

#[component]
pub(super) fn History() -> Element {
    let mut ui = use_context::<Ui>();
    let prefs = ui.prefs.read();
    let mut filter = use_signal(|| false);
    let items: Vec<_> = prefs
        .history
        .iter()
        .filter(|e| {
            !filter()
                || e.error.is_some()
                || (!e.backup && e.totals.conflicts > 0)
                || e.totals.protected_reason.is_some()
        })
        .collect();
    rsx! {
        div { class:"heading", h1 { "履歴" }
            if !prefs.history.is_empty() {
                button { class:"plain text-link", onclick:move |_| ui.modal.set(Modal::Clear), {icon("bin")} "消去" }
            }
        }
        if prefs.history.is_empty() {
            div { class:"list start",
                span { class:"tile subtle", {icon("clock")} }
                h3 { "同期履歴はまだない" }
                p { "同期した内容や競合したファイルをここで確認できる。" }
            }
        } else {
            div { class:"segmented filters",
                for (value, text) in [(false,"すべて"),(true,"要確認")] {
                    button { class:if filter()==value {"selected"} else {""}, aria_pressed:"{filter()==value}",
                        onclick:move |_| filter.set(value), "{text}" }
                }
            }
            if items.is_empty() { p { class:"blank", "確認が必要な履歴はない" } }
            else {
                div { class:"list",
                    for item in items { HistoryRow { item: item.clone() } }
                }
                p { class:"hint", "最近の 100 件を表示。変更のない自動同期は省略。" }
            }
        }
    }
}

#[component]
pub(super) fn HistoryRow(item: Entry) -> Element {
    let mut ui = use_context::<Ui>();
    let bad = item.error.is_some()
        || (!item.backup && item.totals.conflicts > 0)
        || item.totals.protected_reason.is_some();
    let text = if item.error.is_some() {
        "失敗".to_owned()
    } else if item.backup && item.totals.protected > 0 {
        format!("保護 {} 件", item.totals.protected)
    } else if item.backup && item.totals.deleted > 0 {
        format!("{} 解放", bytes(item.totals.released))
    } else if item.backup && item.totals.conflicts > 0 {
        format!("別名保存 {} 件", item.totals.conflicts)
    } else if bad {
        format!("競合 {} 件", item.totals.conflicts)
    } else {
        item.totals.caption()
    };
    let t = &item.totals;
    // Keep both counts visible on a phone even for a large initial sync.
    let counts = if !bad
        && !t.excluded
        && (t.sent >= 100 || t.received >= 100 || (t.sent >= 10 && t.received >= 10))
    {
        format!("↑ {}　↓ {}", t.sent, t.received)
    } else {
        text.clone()
    };
    let details = item.clone();
    rsx! {
        button { class:"row history-row", onclick: move |_| ui.modal.set(Modal::Entry(Box::new(details.clone()))),
            span { class:if bad {"warn"} else {"ok"}, {icon(if bad {"alert"} else {"check"})} }
            strong { class:"cut", title:item.profile.label(), "{item.profile.label()}" }
            span { class:"meta", span { title:item.peer.clone(), "{item.peer}" } span { "{item.profile.link.label()}" } }
            time { "{item.at}" }
            span { class:if bad {"summary cut warn"} else {"summary cut"}, title:text.clone(), aria_label:text, "{counts}" }
            {icon("right")}
        }
    }
}

#[component]
pub(super) fn Preferences() -> Element {
    let mut ui = use_context::<Ui>();
    let prefs = ui.prefs.read();
    let theme = prefs.theme;
    let resident = prefs.resident;
    #[cfg(target_os = "android")]
    let platform_controls = android_preferences(ui, &prefs);
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    let platform_controls = rsx! { LoginStartup { resident } };
    #[cfg(not(any(
        target_os = "android",
        windows,
        target_os = "linux",
        target_os = "macos"
    )))]
    let platform_controls = rsx! {};
    rsx! {
        div { class:"heading", h1 { "設定" } }
        section {
            h2 { "外観" }
            div { class:"list",
                div { class:"row preference theme",
                    div { class:"grow", strong { "テーマ" } p { class:"sub", "自動では OS の配色に合わせる" } }
                    div { class:"segmented", role:"group", aria_label:"テーマ",
                        for (mode, text, glyph) in [
                            (Theme::Auto,"自動","auto"),(Theme::Light,"ライト","sun"),(Theme::Dark,"ダーク","moon")
                        ] {
                            button { class:if theme==mode {"selected"} else {""}, aria_pressed:"{theme==mode}", onclick: move |_| {
                                ui.change(|p| {p.theme=mode; Ok(())});
                            }, {icon(glyph)} "{text}" }
                        }
                    }
                }
            }
        }
        section {
            h2 {"通信"}
            div {class:"list",
                button {class:"row preference",onclick:move |_|ui.modal.set(Modal::Route(None)),
                    {icon("wifi")}
                    span {class:"grow",strong {"初期通信と同期"} span {class:"sub","新しく登録する機器に適用"}}
                    span {class:"tag running","{prefs.default_route.label()}"} {icon("right")}
                }
            }
        }
        section {
            h2 { "この端末" }
            div { class:"list",
                button { class:"row preference", onclick:move |_| ui.modal.set(Modal::Name),
                    {icon(if MOBILE {"phone"} else {"computer"})}
                    span { class:"grow", strong { "端末名" } span { class:"sub", "{prefs.name}" } }
                    {icon("edit")}
                }
                div { class:"row preference",
                    {icon("radio")}
                    div { class:"grow",
                        strong { "バックグラウンドで自動同期" }
                        if cfg!(target_os = "ios") { p { class:"sub", "アプリ使用中と、iOS が許可した時間に同期" } }
                        else if MOBILE { p { class:"sub", "通知を表示し、画面を閉じても待ち受ける" } }
                        else if cfg!(target_os = "linux") { p { class:"sub", "トレイを使える環境ではウィンドウを閉じても待ち受ける" } }
                        else if cfg!(target_os = "macos") { p { class:"sub", "ウィンドウを閉じるとメニューバーに常駐" } }
                        else { p { class:"sub", "ウィンドウを閉じるとタスクトレイに常駐" } }
                    }
                    button { class:"toggle", role:"switch", aria_label:"バックグラウンドで自動同期", aria_checked:"{resident}",
                        onclick:move |_| { ui.change(|p| { p.resident = !resident; Ok(()) }); }, i {} }
                }
                div { class:"row preference",
                    {icon("pulse")}
                    div { class:"grow",
                        strong { "変更時にすぐ同期" }
                        p { class:"sub", "片方でオンにすると、変更を次の定期同期より先に反映" }
                    }
                    button { class:"toggle", role:"switch", aria_label:"変更時にすぐ同期", aria_checked:"{prefs.instant}", disabled:!resident,
                        onclick:move |_| { ui.change(|p| { p.instant = !p.instant; Ok(()) }); }, i {} }
                }
                div { class:"row preference",
                    {icon("clock")}
                    label { class:"grow", r#for:"interval", strong { if prefs.instant { "定期確認の間隔" } else { "変更を確認する間隔" } } }
                    select { id:"interval", disabled:!resident, value:"{prefs.interval}",
                        onchange:move |e| if let Ok(secs)=e.value().parse() { ui.change(|p| {p.interval=secs;Ok(())}); },
                        for (sec,name) in [(10,"10 秒"),(30,"30 秒"),(60,"1 分"),(300,"5 分"),(900,"15 分")] {
                            option { value:"{sec}", selected:prefs.interval==sec, "{name}" }
                        }
                    }
                }
                {platform_controls}
            }
        }
        notices::NotificationSettings {}
        section {
            h2 { "アプリ情報" }
            div { class:"list",
                button { class:"row preference", onclick:move |_| ui.modal.set(Modal::RestoreHistory),
                    {icon("clock")}
                    span { class:"grow", strong { "共通履歴を旧形式に変換" }
                        span { class:"sub", "この端末のアプリを旧版に戻すときに使用" }
                    }
                    {icon("right")}
                }
                div { class:"row preference", {icon("shield")}
                    div { class:"grow", strong { "端末間の暗号化" } p { class:"sub", "TLS 1.3 · X25519MLKEM768 · ML-DSA-65" } }
                }
                div { class:"row preference", {icon("lock")}
                    div { class:"grow", strong { "この端末の鍵の識別子" } p { class:"sub fingerprint", "{ui.engine.id}" } }
                }
                details { class:"fold model-license",
                    summary {"クリップボードの個人情報判定"}
                    p {class:"sub","日本語のテキストを端末内で判定。学習データは NVIDIA の Nemotron-PII-Japan（CC BY 4.0）。N2K 用に分類を統合し、学習・量子化した。"}
                    p {class:"sub fingerprint","https://huggingface.co/datasets/nvidia/Nemotron-PII-Japan"}
                    p {class:"sub fingerprint","https://creativecommons.org/licenses/by/4.0/"}
                }
                div { class:"row preference", {icon("info")}
                    span { class:"grow", "N2K" } span { class:"sub", {env!("CARGO_PKG_VERSION")} }
                }
            }
        }
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[component]
fn LoginStartup(resident: bool) -> Element {
    let ui = use_context::<Ui>();
    let label = if cfg!(windows) {
        "Windows へのサインイン時に起動"
    } else {
        "ログイン時に起動"
    };
    let mut status = use_signal(|| crate::startup::enabled().map_err(|e| format!("{e:#}")));
    let on = status.read().as_ref().copied().unwrap_or(false);
    rsx! {
        div { class:"row preference",
            {icon("computer")}
            div { class:"grow",
                strong { "{label}" }
                if let Err(reason)=&*status.read() { p { class:"sub warn", "{reason}" } }
                else if resident && cfg!(target_os = "macos") { p { class:"sub", "次回ログイン時にメニューバーで起動する" } }
                else if resident && cfg!(target_os = "linux") { p { class:"sub", "トレイを使えない場合はウィンドウを表示する" } }
                else if resident { p { class:"sub", "このアプリをタスクトレイで起動する" } }
                else { p { class:"sub", "バックグラウンドでの自動同期がオンのときに起動" } }
            }
            button { class:"toggle", role:"switch", aria_label:label,
                aria_checked:"{on}", disabled:(!resident && !on) || status.read().is_err(),
                onclick:move |_| match crate::startup::set_enabled(!on) {
                    Ok(()) => status.set(crate::startup::enabled().map_err(|e|format!("{e:#}"))),
                    Err(e)=>ui.error(e),
                }, i {}
            }
        }
    }
}

#[cfg(target_os = "android")]
fn android_preferences(ui: Ui, prefs: &Settings) -> Element {
    let platform = ui.platform.read();
    let wifi = prefs.wifi_only;
    let all_files = platform.all_files;
    rsx! {
        if prefs.resident {
            div { class:"row preference",
                {icon("pulse")}
                span { class:"grow", strong { "常駐サービス" }
                    if !platform.resident_error.is_empty() { span { class:"sub warn", "{platform.resident_error}" } }
                    else if platform.resident { span { class:"sub ok", "起動中" } }
                    else { span { class:"sub", "起動待ち" } }
                }
                if !platform.resident {
                    button { class:"outline", onclick:move |_| if let Err(e)=platform::set_resident(true){ui.error(e)}, "再試行" }
                }
            }
        }
        div { class:"row preference",
            {icon("wifi")}
            div { class:"grow", strong { "Wi-Fi に固定" } p { class:"sub", "LAN 接続に Wi-Fi だけを使用" } }
            button { class:"toggle", role:"switch", aria_label:"Wi-Fi に固定", aria_checked:"{wifi}",
                onclick: move |_| { ui.change(|p|{p.wifi_only = !wifi;Ok(())}); }, i {} }
        }
        if !platform.lan {
            button { class:"row preference", onclick:move |_| if let Err(e)=platform::request_lan(){ui.error(e)},
                {icon("alert")} strong { class:"grow", "ローカルネットワークを許可" } {icon("right")} }
        }
        button { class:"row preference", onclick:move |_| if let Err(e)=platform::storage_settings(){ui.error(e)},
            {icon("folder")} span { class:"grow", strong { "すべてのファイルへのアクセス" }
                span { class:"sub", if all_files {"許可済み"} else {"未許可 · 内部ストレージからの単一ファイル選択と範囲外の空フォルダーの削除に必要"} } }
            {icon("right")}
        }
    }
}
