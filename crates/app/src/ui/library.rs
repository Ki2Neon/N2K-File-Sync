use super::*;

#[component]
pub(super) fn Devices() -> Element {
    let ui = use_context::<Ui>();
    let prefs = ui.prefs.read();
    let mut devices = std::collections::BTreeMap::new();
    for t in &prefs.targets {
        for b in &t.devices {
            devices.entry(&b.peer).or_insert(b);
        }
    }
    rsx! {
        div { class:"heading", h1 { "機器" } }
        section {
            h2 { "この端末" }
            div { class:"list",
                button { class:"row", onclick:move |_| ui.switch(Page::Settings),
                    span { class:"tile", {icon(if MOBILE {"phone"} else {"computer"})} }
                    span { class:"grow", strong { "{prefs.name}" } span { class:"sub", "同期対象 {prefs.targets.len()} 件" } }
                    {icon("right")}
                }
            }
        }
        section {
            h2 { "登録した機器" small { "{devices.len()}" } }
            if devices.is_empty() {
                div { class:"list start",
                    span { class:"tile subtle", {icon("devices")} }
                    h3 { "登録した機器はまだない" }
                    p { "同期したいフォルダーやファイルから機器を追加できる。" }
                    button { class:"outline", onclick: move |_| ui.switch(Page::Home), "同期対象を開く" {icon("right")} }
                }
            }
            for (_, b) in devices {
                div { class:"list machine", key:"{b.peer}",
                    div { class:"row",
                        span { class:"tile mint", {icon(if b.mobile {"phone"} else {"computer"})} }
                        div { class:"grow",
                            strong { "{b.name}" }
                            span { class:"sub fingerprint", title:b.peer.clone(), {b.peer.chars().take(16).collect::<String>()} }
                        }
                    }
                    for t in prefs.targets.iter() {
                        if let Some(device)=t.binding(&b.peer) {
                            DeviceItem { target:t.clone(), peer:device.peer.clone() }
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
    let desc = device.direction.label(device.host);
    let id = target.id.clone();
    rsx! {
        button { class:"row compact", onclick:move |_| ui.open(id.clone()),
            {icon(if target.directory() {"folder"} else {"file"})}
            span { class:"grow", strong { "{target.label()}" }
                span { class:"meta", span { "{device.link.label()}" } span { "{desc}" } }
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
        .filter(|e| !filter() || e.error.is_some() || e.totals.conflicts > 0)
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
    let bad = item.error.is_some() || item.totals.conflicts > 0;
    let text = if item.error.is_some() {
        "失敗".to_owned()
    } else if bad {
        format!("競合 {} 件", item.totals.conflicts)
    } else {
        item.totals.caption()
    };
    let details = item.clone();
    rsx! {
        button { class:"row", onclick: move |_| ui.modal.set(Modal::Entry(Box::new(details.clone()))),
            span { class:if bad {"tile warn"} else {"tile mint"}, {icon(if bad {"alert"} else {"check"})} }
            span { class:"grow",
                strong { "{item.profile.label()}" }
                span { class:"meta", span { "{item.peer}" } span { "{item.profile.link.label()}" } }
                span { class:"sub", "{item.at}" }
            }
            span { class:if bad {"summary warn"} else {"summary"}, "{text}" }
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
    #[cfg(windows)]
    let platform_controls = rsx! { LoginStartup { resident } };
    #[cfg(not(any(target_os = "android", windows)))]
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
                        if MOBILE { p { class:"sub", "通知を表示し、画面を閉じても待ち受ける" } }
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
        section {
            h2 { "アプリ情報" }
            div { class:"list",
                div { class:"row preference", {icon("shield")}
                    div { class:"grow", strong { "端末間の暗号化" } p { class:"sub", "TLS 1.3 · X25519MLKEM768 · ML-DSA-65" } }
                }
                div { class:"row preference", {icon("lock")}
                    div { class:"grow", strong { "この端末の鍵の識別子" } p { class:"sub fingerprint", "{ui.engine.id}" } }
                }
                div { class:"row preference", {icon("info")}
                    span { class:"grow", "N2K" } span { class:"sub", {env!("CARGO_PKG_VERSION")} }
                }
            }
        }
    }
}

#[cfg(windows)]
#[component]
fn LoginStartup(resident: bool) -> Element {
    let ui = use_context::<Ui>();
    let mut status = use_signal(|| crate::startup::enabled().map_err(|e| format!("{e:#}")));
    let on = status.read().as_ref().copied().unwrap_or(false);
    rsx! {
        div { class:"row preference",
            {icon("computer")}
            div { class:"grow",
                strong { "Windows へのサインイン時に起動" }
                if let Err(reason)=&*status.read() { p { class:"sub warn", "{reason}" } }
                else if resident { p { class:"sub", "このアプリをタスクトレイで起動する" } }
                else { p { class:"sub", "バックグラウンドでの自動同期がオンのときに起動" } }
            }
            button { class:"toggle", role:"switch", aria_label:"Windows へのサインイン時に起動",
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
                span { class:"sub", if all_files {"許可済み"} else {"未許可 · フォルダー単位の同期には不要"} } }
            {icon("right")}
        }
    }
}
