use super::*;
use crate::data::NoticeKind;

#[component]
pub(super) fn NotificationSettings() -> Element {
    let ui = use_context::<Ui>();
    let prefs = ui.prefs.read();
    let enabled = prefs.notifications;
    let copy = prefs.auto_copy;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let automatic = platform::automatic();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let automatic = true;
    let counts = enabled.enabled(NoticeKind::Connections);
    let transfer = enabled.enabled(NoticeKind::Transfer);
    let transferring = u8::from(transfer);
    rsx! {
        if MOBILE || cfg!(any(target_os = "linux", target_os = "macos")) {
            section {
                h2 { "クリップボード" }
                div { class:"list",
                    button {
                        class:"row preference notice-option", role:"switch",
                        aria_label:"受信した内容を自動でコピー", aria_checked:"{copy && automatic}", disabled:!automatic,
                        onclick:move |_| {ui.change(|p| {p.auto_copy = !copy; Ok(())});},
                        {icon("clipboard")}
                        span { class:"grow",
                            strong { "受信した内容を自動でコピー" }
                            span { class:"sub",
                                if cfg!(target_os="ios") { "N2K が前面にある間のみ反映。受信後に同期画面からコピーも可能" }
                                else if !automatic { "この環境では同期画面から手動でコピーする" }
                                else if !MOBILE && !copy { "同期画面で「コピー」を選ぶ" }
                                else if copy { "ロック中も反映。ほかのアプリでコピーした内容を上書きする場合がある" }
                                else if enabled.enabled(NoticeKind::Receipt) { "受信通知または同期画面で「コピー」を選ぶ" }
                                else { "受信通知はオフ。同期画面で「コピー」を選ぶ" }
                            }
                        }
                        span { class:"toggle", aria_hidden:"true", i {} }
                    }
                }
            }
        }
        section { class:"notification-settings",
            div { class:"line section-head",
                h2 { "通知" }
                {system_settings(ui)}
            }
            div { class:"list",
                div { class:"notice-preview",
                    div { class:"line", {icon("bell")} strong { "N2K" }
                        span { class:"grow" }
                        span { class:"sub","プレビュー" }
                    }
                    if counts { strong { "転送中({transferring})・接続中(2)・中断中(0)" } }
                    if transfer {
                        div { class:"line", span { class:"grow", i {} } strong { "64%" } }
                        span { class:"sub", "12 MB/s · 残り 8 秒 · 経過 14 秒" }
                    } else if MOBILE {
                        span { class:"sub", "自動同期を待機中" }
                    } else if !counts {
                        span { class:"sub", "タスクトレイにはアプリ名のみ表示" }
                    }
                }
                for kind in NoticeKind::ALL {
                    NotificationRow { key:"{kind:?}", kind, checked:enabled.enabled(kind) }
                }
            }
            if cfg!(target_os="android") && !counts && !transfer {
                p { class:"hint", "自動同期中は停止ボタン付きの常駐通知が残る。" }
            }
        }
    }
}

#[cfg(target_os = "android")]
fn system_settings(ui: Ui) -> Element {
    rsx! {
        button { class:"plain text-link", onclick:move |_| if let Err(e) = platform::notification_settings() {ui.error(e);},
            "Android の設定" {icon("open")}
        }
    }
}
#[cfg(target_os = "ios")]
fn system_settings(_: Ui) -> Element {
    rsx! { button { class:"plain text-link", onclick:move |_| platform::notifications(), "iOS の通知を許可" {icon("bell")} } }
}
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn system_settings(_: Ui) -> Element {
    rsx! {}
}

#[component]
fn NotificationRow(kind: NoticeKind, checked: bool) -> Element {
    let ui = use_context::<Ui>();
    let (glyph, detail) = match kind {
        NoticeKind::Connections => ("radio", "転送中・接続中・中断中の台数"),
        NoticeKind::Transfer => (
            "transfer",
            if cfg!(target_os = "android") {
                "速度・残り時間・Live Updates"
            } else if cfg!(any(target_os = "linux", target_os = "macos")) {
                "トレイのメニューに速度・残り時間を表示"
            } else {
                "速度・残り時間・進捗バー"
            },
        ),
        NoticeKind::Registration => ("devices", "登録済みの機器からの依頼。アプリ内には常に表示"),
        NoticeKind::Receipt => (
            "clipboard",
            if cfg!(target_os = "android") {
                "コピー・ZIPとしてコピー"
            } else if cfg!(any(target_os = "linux", target_os = "macos")) {
                "受信・コピー完了のお知らせ"
            } else {
                "コピー完了のお知らせ"
            },
        ),
        NoticeKind::Approval => (
            "shield",
            if checked {
                "大きなデータの許可・拒否"
            } else {
                "アプリ内か相手端末で確認が必要"
            },
        ),
        NoticeKind::Excluded => ("filter", "送信を見送ったとき"),
        NoticeKind::Error => ("alert", "同期・コピーに失敗したとき"),
    };
    let label = kind.label();
    rsx! {
        button {class:"row preference notice-option",role:"switch",aria_label:"{label}",aria_checked:"{checked}",
            onclick:move |_| {ui.change(|p| {p.notifications.set(kind, !checked); Ok(())});},
            {icon(glyph)}
            span {class:"grow",strong {"{label}"} span {class:"sub","{detail}"}}
            span {class:"toggle",aria_hidden:"true",i {}}
        }
    }
}

#[component]
pub(super) fn RegistrationBanner() -> Element {
    let ui = use_context::<Ui>();
    let status = ui.status.read();
    let mut requests = status.registrations();
    let Some(request) = requests.next() else {
        return rsx! {};
    };
    let others = requests.count();
    let label = request.label();
    let name = &request.name;
    let fingerprint = request.peer().chars().take(8).collect::<String>();
    let review = request.clone();
    let dismiss = request.clone();
    rsx! {
        div { class:"registration-banner",
            div { class:"wrap line",
                {icon("devices")}
                div { class:"grow", role:"alert", aria_atomic:"true",
                    strong { "登録依頼 · {label}" if others > 0 { "（ほか {others} 件）" } }
                    span { class:"sub line", title:"{name} · {fingerprint}",
                        bdi { class:"cut", "{name}" }
                        small { "ID {fingerprint}" }
                    }
                }
                button { class:"primary", disabled:*ui.busy.read(),
                    onclick:move |_| ui.pairing(ui.engine.review_registration(&review)), "内容を確認"
                }
                button { class:"plain square", aria_label:"この登録依頼を非表示", title:"この依頼を非表示",
                    onclick:move |_| ui.engine.dismiss_registration(&dismiss), {icon("close")}
                }
            }
        }
    }
}
