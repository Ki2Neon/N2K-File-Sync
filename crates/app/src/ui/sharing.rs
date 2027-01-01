use super::*;
use crate::data::{Binding, FILES, FOLDERS, MEDIA, TEXT};
use limits::{CapacityUnit, GB, MB};
use std::collections::BTreeMap;

pub(super) fn glyph(t: &Target) -> &'static str {
    match t.sharing {
        Sharing::Clipboard(_) => "clipboard",
        Sharing::Backup(_) => "backup",
        _ if t.directory() => "folder",
        _ => "file",
    }
}

pub(super) fn direction(c: Clipboard) -> &'static str {
    match (c.send, c.receive) {
        (true, true) => "双方向",
        (true, false) => "送信のみ",
        (false, true) => "受信のみ",
        _ => "オフ",
    }
}

const TYPES: [(u8, &str, &str); 4] = [
    (TEXT, "テキスト", "text"),
    (MEDIA, "メディア", "media"),
    (FILES, "ファイル", "file"),
    (FOLDERS, "フォルダー", "folder"),
];

fn types(c: Clipboard) -> String {
    TYPES
        .iter()
        .filter_map(|(bit, name, _)| (c.kinds & bit != 0).then_some(*name))
        .collect::<Vec<_>>()
        .join("・")
}

pub(super) fn agreement(local: Clipboard, peer: &Binding) -> Option<String> {
    let shared = local.last_agreement(peer)?;
    if local == shared {
        return None;
    }
    if !shared.send && !shared.receive {
        Some("共有できる設定なし · 両端の方向と種類を確認".into())
    } else {
        Some(format!(
            "共通の設定 · {} · {}",
            direction(shared),
            types(shared)
        ))
    }
}

pub(super) fn summary(t: &Target) -> String {
    match t.sharing {
        Sharing::Clipboard(c) => format!("{} · {}", direction(c), types(c)),
        Sharing::Backup(_) if t.devices.first().is_some_and(|b| !b.sends()) => {
            "バックアップ先 · 全世代を保存".into()
        }
        Sharing::Backup(days) if t.free_space => {
            format!("バックアップ · {days}日経過後に容量を解放")
        }
        Sharing::Backup(_) => "バックアップ · 元のファイルも保持".into(),
        Sharing::Files => if t.directory() {
            "フォルダー"
        } else {
            "ファイル"
        }
        .into(),
    }
}

#[component]
pub(super) fn Pick(backup: bool) -> Element {
    let ui = use_context::<Ui>();
    rsx! {
        h2 { id:"dialog-title", if backup {"バックアップ元を選ぶ"} else {"同期する項目を選ぶ"} }
        div {class:"list choose-kind",
            if cfg!(target_os="ios") && backup {
                button {class:"row",onclick:move |_|{
                    #[cfg(target_os="ios")]
                    ui.ios_pick(FolderAction::Sync(Kind::Folder,true),true);
                },
                    span {class:"tile",{icon("media")}}
                    span {class:"grow",strong {"写真とビデオ"} span {class:"sub","写真アプリで許可した端末内の原本。iCloud のみの項目は保留"}}
                    {icon("right")}
                }
            }
            for (kind,name,glyph) in [(Kind::Folder,"フォルダー","folder"),(Kind::File,"ファイル","file")]{
                button {class:"row",onclick:move |_|ui.pick_as(FolderAction::Sync(kind,backup)),
                    span {class:"tile",{icon(glyph)}}
                    span {class:"grow",strong {"{name}"} span {class:"sub",if kind==Kind::Folder {"サブフォルダーを含む"} else {"1つのファイルのみ"}}}
                    {icon("right")}
                }
            }
        }
    }
}

pub(super) fn devices(prefs: &Settings, source: Option<&Target>) -> Vec<Binding> {
    let mut known = BTreeMap::new();
    for b in prefs.targets.iter().flat_map(|t| &t.devices) {
        if b.via.as_ref().is_some_and(|v| v.restricted)
            || source.is_some_and(|t| {
                t.binding(&b.peer).is_some()
                    || b.remote_features
                        .and_then(|f| f.capabilities)
                        .is_some_and(|c| !c.supports(t.sharing))
                    || t.sharing.is_clipboard()
                        && prefs
                            .targets
                            .iter()
                            .any(|t| t.sharing.is_clipboard() && t.binding(&b.peer).is_some())
            })
        {
            continue;
        }
        known.entry(&b.peer).or_insert(b.clone());
    }
    let mut list = known.into_values().collect::<Vec<_>>();
    list.sort_by_cached_key(|b| b.name.to_lowercase());
    list
}

#[component]
pub(super) fn Known(peers: Vec<Binding>, mut selected: Signal<String>) -> Element {
    let ui = use_context::<Ui>();
    let status = ui.status.read();
    rsx! {
        if !peers.is_empty(){
            h3 {"登録済みの機器"}
            div {class:"list peers",
                for b in peers {
                    {
                        let current=*selected.read()==b.peer;
                        let peer=b.peer.clone();
                        let state=status.online(&peer).map_or("未接続",Link::label);
                        let fingerprint=b.peer.get(..8).unwrap_or_default();
                        rsx!{
                            button {class:if current {"row picked"}else{"row"},key:"{peer}",aria_pressed:current,
                                onclick:move |_|selected.set(peer.clone()),
                                span {class:"tile mint",{icon(if b.mobile {"phone"}else{"computer"})}}
                                span {class:"grow", strong {"{b.name}"} span {class:"sub","{state} · {fingerprint}"} }
                                {icon(if current {"check"}else{"shield"})}
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
pub(super) fn Inbox() -> Element {
    let ui = use_context::<Ui>();
    let peers = devices(&ui.prefs.read(), None);
    let selected = use_signal(String::new);
    let pc = ui.prefs.read().default_route.lan();
    rsx! {
        div { class:"setup",
            h2 {id:"dialog-title","受け取る"}
            if !peers.is_empty() {
                Known {peers,selected}
                button {class:"primary full",disabled:selected.read().is_empty(),onclick:move |_|ui.pairing(ui.engine.attach_item(&selected(),None)),
                    {icon("receive")} "この機器から受け取る"
                }
            }
            h3 {"新しい機器"}
            div {class:"list",
                button {class:"row",onclick:move |_|ui.receive(Method::Qr),
                    span {class:"tile",{icon(if MOBILE {"scan"}else{"qr"})}}
                    strong {class:"grow", if MOBILE {"QR コードを読み取る"}else{"スマホから受け取る"}}
                    {icon("right")}
                }
                if !MOBILE && pc {
                    button {class:"row",onclick:move |_|ui.receive(Method::Code),
                        span {class:"tile",{icon("code")}} strong {class:"grow","PC から受け取る"} {icon("right")}
                    }
                }
            }
        }
    }
}

#[component]
pub(super) fn Outline(chosen: String) -> Element {
    let mut ui = use_context::<Ui>();
    let prefs = ui.prefs.read();
    rsx! {
        aside {class:"outline-list",aria_label:"同期対象一覧",
            div {class:"line",h2 {class:"grow","同期対象"}
                button {class:"plain square",aria_label:"追加",onclick:move |_|ui.modal.set(Modal::Add),{icon("plus")}}
            }
            for t in &prefs.targets {
                {
                    let id=t.id.clone();
                    let detail=match (t.sharing, t.devices.first()) {
                        (Sharing::Clipboard(_), Some(b)) => b.name.clone(),
                        _ => summary(t),
                    };
                    rsx!{
                        button {class:if id==chosen {"row picked"}else{"row"},aria_current:if id==chosen {"true"}else{"false"},
                            onclick:move |_|ui.open(id.clone()),
                            {icon(glyph(t))}
                            span {class:"grow",strong {"{t.label()}"} span {class:"cut sub", title:detail.clone(), "{detail}"}}
                        }
                    }
                }
            }
        }
    }
}

#[component]
pub(super) fn Approval(
    token: String,
    peer: String,
    sending: bool,
    count: u32,
    size: u64,
    expires: Instant,
) -> Element {
    let ui = use_context::<Ui>();
    let reject = token.clone();
    rsx! {
        div {class:"veil",
            div {class:"dialog",role:"alertdialog",aria_modal:"true",aria_labelledby:"dialog-title",
                h2 {id:"dialog-title","クリップボード転送"}
                div {class:"summary-block",
                    span {class:"tile",{icon("clipboard")}}
                    div {class:"grow",strong {"{peer}"} p {class:"sub","{bytes(size)} · {count} 項目 · " if sending {"送信"}else{"受信"}}}
                }
                p {class:"hint","いずれかの端末で許可すると転送を開始。"}
                dialogs::Countdown {expires}
                div {class:"actions end",
                    button {class:"outline",onclick:move |_|ui.engine.decide(&reject,false),"拒否"}
                    button {class:"primary",onclick:move |_|ui.engine.decide(&token,true),"転送を許可"}
                }
            }
        }
    }
}

#[component]
fn ClipControls(mut config: Signal<Clipboard>, limit: Option<Clipboard>) -> Element {
    let mut unit = use_signal(|| CapacityUnit::for_bytes(config().confirm_bytes));
    let mut size = use_signal(|| unit().format(config().confirm_bytes));
    let c = config();
    rsx! {
        h3 {"同期方向"}
        div {class:"segmented directions",role:"group",aria_label:"同期方向",
            for (send,receive,name,glyph) in [(true,true,"双方向","transfer"),(true,false,"送信のみ","arrow"),(false,true,"受信のみ","back")] {
                {
                    let on=c.send==send && c.receive==receive;
                    rsx!{
                        button {class:if on {"selected"}else{""},aria_pressed:on,
                            disabled:limit.is_some_and(|l|(send && !l.send)||(receive && !l.receive)),
                            onclick:move |_|config.with_mut(|v|{v.send=send;v.receive=receive;}),
                            {icon(glyph)} "{name}"
                        }
                    }
                }
            }
        }
        h3 {"データの種類"}
        div {class:"choice-grid",
            for (bit,name,glyph) in TYPES {
                {
                    let on=c.kinds&bit!=0;
                    rsx!{
                        button {class:if on {"option picked"}else{"option"},aria_pressed:on,
                            disabled:limit.is_some_and(|l|l.kinds&bit==0),
                            onclick:move |_|config.with_mut(|v|{
                                v.kinds^=bit;
                                if bit==FOLDERS && v.kinds&FOLDERS!=0 && v.kinds&(MEDIA|FILES)==0 {
                                    v.kinds|=limit.map_or(MEDIA|FILES,|l|l.kinds&(MEDIA|FILES));
                                }
                            }),
                            {icon(glyph)} span {class:"grow","{name}"} if on {{icon("check")}}
                        }
                    }
                }
            }
        }
        if c.kinds&FOLDERS!=0 {p {class:"hint","フォルダー内も選択した種類だけを転送。"}}
        if c.kinds&(FILES|MEDIA)!=0 { p {class:"hint","画像・動画・音声は「メディア」、それ以外は「ファイル」。"} }
        if c.send && c.kinds&TEXT!=0{
            div {class:"line setting-head",
                {icon("shield")} strong {class:"grow","個人情報は除外"}
                button { class:"toggle", role:"switch",aria_label:"個人情報は除外",aria_checked:c.exclude_private,
                    onclick:move |_|config.with_mut(|v|{v.exclude_private= !v.exclude_private;if v.filters==0{v.filters=31;}}), i {} }
            }
            if c.exclude_private {
                details {class:"fold",
                    summary {"除外する情報 · {c.filters.count_ones()} 種類"}
                    div {class:"chips",
                        for (i,name) in ["電話番号","住所","人名","組織・施設名","メール"].into_iter().enumerate(){
                            button {class:if c.filters&(1<<i)!=0 {"chip picked"}else{"chip"}, aria_pressed:c.filters&(1<<i)!=0,
                                onclick:move |_|config.with_mut(|v|v.filters^=1<<i),
                                if c.filters&(1<<i)!=0 {{icon("check")}} "{name}"
                            }
                        }
                    }
                    p {class:"hint","端末内で日本語を判定。誤判定や見逃しがある。"}
                }
            }
        }
        if c.receive {
            h3 {"受信前に確認する容量"}
            div {class:"line threshold",
                input {aria_label:"確認する容量",inputmode:"decimal",value:"{size}",oninput:move |e|{
                    let input=e.value();
                    config.with_mut(|v|v.confirm_bytes=unit().parse(&input).unwrap_or(0));
                    size.set(input);
                }}
                div {class:"segmented",
                    for (value,label) in [(MB,"MB"),(GB,"GB")]{
                        button {class:if value==unit() {"selected"}else{""},aria_pressed:value==unit(),onclick:move |_|{
                            unit.set(value);
                            size.set(value.format(config().confirm_bytes));
                        },"{label}"}
                    }
                }
                span {class:"sub","以上"}
            }
        }
        if let Err(e)=c.validate(){ p {class:"hint warn",role:"alert","{e}"} }
        if cfg!(target_os="android") && c.send {p {class:"hint","コピー後に N2K を開くか、共有メニューから送信。"}}
        if cfg!(target_os="ios") {p {class:"hint","N2K を開いている間だけコピーを反映。送信時にペーストの許可が必要な場合がある。"}}
    }
}

#[component]
pub(super) fn ClipSetup(dest: service::PairTarget, edit: bool) -> Element {
    let mut ui = use_context::<Ui>();
    let Sharing::Clipboard(initial) = dest.item.sharing else {
        return rsx! {};
    };
    let config = use_signal(|| initial);
    let agreed = dest
        .item
        .devices
        .first()
        .and_then(|b| agreement(config(), b));
    rsx! {
        div {class:"setup",
            h2 {id:"dialog-title","クリップボード"}
            ClipControls {config,limit:None}
            if let Some(text) = agreed {
                p {class:"hint", role:"status","{text}"}
            }
            button {class:"primary full",disabled:config().validate().is_err(),onclick:move |_|{
                if edit {
                    match ui.engine.set_clipboard(&dest.item.id,config()){
                        Ok(())=>{ui.modal.set(Modal::None);ui.notify("クリップボード設定を保存した".into());}
                        Err(e)=>ui.error(e)
                    }
                } else {
                    let mut next=dest.clone();
                    next.item.sharing=Sharing::Clipboard(config());
                    ui.modal.set(Modal::Register(Box::new(next)));
                }
            }, if edit {"保存"}else{"機器を選ぶ" {icon("arrow")}} }
        }
    }
}

#[component]
pub(super) fn AllowClipboard(peer: String, initial: Clipboard, expires: Instant) -> Element {
    let ui = use_context::<Ui>();
    let config = use_signal(|| initial);
    rsx! {
        div {class:"setup",
            h2 {id:"dialog-title","クリップボードを許可"}
            div {class:"summary-block",{icon("shield")} strong {class:"grow","{peer}"}}
            ClipControls {config,limit:Some(initial)}
            dialogs::Countdown {expires}
            button {class:"primary full",disabled:config().validate().is_err(),
                onclick:move |_|ui.engine.choose_destination(expires,service::SaveTo::Clipboard(config()),false),
                "この設定で許可"
            }
        }
    }
}

#[component]
pub(super) fn BackupSetup(dest: service::PairTarget, edit: bool) -> Element {
    let mut ui = use_context::<Ui>();
    let Sharing::Backup(initial) = dest.item.sharing else {
        return rsx! {};
    };
    let mut days = use_signal(|| initial.to_string());
    let mut preview = use_signal(|| None::<service::Preview>);
    let mut release = use_signal(|| dest.item.free_space);
    let mut accepted = use_signal(|| false);
    let days_value = days
        .read()
        .parse::<u32>()
        .ok()
        .filter(|v| (1..=36500).contains(v));
    let selected = dest.item.clone();
    let path = selected.profile.root.display().to_string();
    let new = dest.is_new();
    let configure = edit || new;
    let busy = *ui.busy.read();
    let kind = dest.kind;
    rsx! {
        div {class:"setup",
            h2 {id:"dialog-title",if edit {"保持期間の設定"}else{"バックアップ"}}
            div {class:"summary-block",
                span {class:"tile mint",{icon("backup")}}
                div {class:"grow",strong {"{selected.label()}"} p {class:"path","{path}"}}
                if new {button {class:"plain square",aria_label:"選び直す",disabled:busy,
                    onclick:move |_|ui.pick_as(FolderAction::Sync(kind,true)),{icon("edit")}}}
            }
            div {class:"flow", "この端末" {icon("arrow")} "保存先" span {class:"tag ok","全世代を保持"} }
            if configure {
                div {class:"line setting-head",
                    strong {class:"grow","転送後に元の容量を空ける"}
                    button {class:"toggle",role:"switch",aria_label:"転送後に元の容量を空ける",aria_checked:release(),disabled:busy,
                        onclick:move |_|{release.toggle();accepted.set(false);}, i {}}
                }
                if release() {
                    div {class:"line days",
                        label {r#for:"days",class:"grow","最終更新から"}
                        input {id:"days",inputmode:"numeric",disabled:busy,value:"{days}",oninput:move |e|{
                            days.set(e.value());preview.set(None);accepted.set(false);
                        }}
                        span {"日経過"}
                    }
                    p {class:"hint","全保存先で内容を確認したファイルのみ削除。フォルダーは残す。"}
                    if cfg!(target_os="ios") && selected.profile.tree_uri.is_some() {
                        p {class:"hint","写真アプリの削除には iOS の確認が必要。複数の原本や編集情報を持つ項目は残す。"}
                    }
                    if let Some(p)=preview.read().as_ref() {
                        div {class:"cleanup-preview",
                            strong {"現在の削除候補　{p.count} 件 · {bytes(p.bytes)}"}
                            label {class:"line",input {r#type:"checkbox",checked:accepted(),onchange:move |e|accepted.set(e.checked())}
                                "初回と今後の自動削除を許可"
                            }
                        }
                    }else{
                        button {class:"outline full",disabled:busy||days_value.is_none(),onclick:move |_|{
                            let Some(days)=days_value else{return;};
                            let mut t=selected.clone();
                            t.sharing=Sharing::Backup(days);
                            ui.busy.set(true);
                            spawn(async move{
                                let result=tokio::task::spawn_blocking(move||ui.engine.preview(&t)).await;
                                ui.busy.set(false);
                                match result {
                                    Ok(Ok(value))=>preview.set(Some(value)),
                                    Ok(Err(e))=>ui.error(e),Err(e)=>ui.error(e),
                                }
                            });
                        }, if busy {"確認中…"}else{"削除候補を確認"} }
                    }
                    if days_value.is_none(){p {class:"hint warn","1〜36500日の範囲で入力"}}
                }else{
                    p {class:"hint","元のファイルを残す。保存先を追加してから解放を有効にできる。"}
                }
            }else{
                p {class:"hint","{summary(&selected)}"}
            }
            button {class:"primary full",disabled:busy || (configure && release() && (!accepted() || days_value.is_none())),onclick:move |_|{
                let days=days_value.unwrap_or(initial);
                if edit {
                    match ui.engine.set_backup(&dest.item,days,release()) {
                        Ok(())=>{ui.modal.set(Modal::None);ui.notify("バックアップ設定を保存した".into());}
                        Err(e)=>ui.error(e)
                    }
                }else{
                    let mut next=dest.clone();
                    next.item.sharing=Sharing::Backup(days);
                    next.item.free_space=release();
                    ui.modal.set(Modal::Register(Box::new(next)));
                }
            },if edit {"保存"}else{"機器を選ぶ" {icon("arrow")}}}
        }
    }
}

#[component]
pub(super) fn Network(peer: Option<String>) -> Element {
    let mut ui = use_context::<Ui>();
    let prefs = ui.prefs.read();
    let device = peer
        .as_deref()
        .and_then(|id| prefs.targets.iter().find_map(|t| t.binding(id)));
    let can_usb = crate::data::Capabilities::LOCAL.usb
        && device.is_none_or(|d| {
            (MOBILE || d.mobile)
                && d.remote_features
                    .and_then(|f| f.capabilities)
                    .is_none_or(|c| c.usb)
        });
    let policy = device.map_or(&prefs.default_route, |b| prefs.route(b));
    let mut choice = use_signal(|| match policy {
        RoutePolicy::Auto => 0,
        RoutePolicy::Lan => 1,
        RoutePolicy::Listed(_) => 2,
        RoutePolicy::Usb => 3,
    });
    let mut addresses = use_signal(|| match policy {
        RoutePolicy::Listed(entries) => entries
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    });
    let current = match choice() {
        0 => Ok(RoutePolicy::Auto),
        1 => Ok(RoutePolicy::Lan),
        2 => RoutePolicy::listed(&addresses.read()),
        _ => Ok(RoutePolicy::Usb),
    };
    rsx! {
        div {class:"setup",
            h2 {id:"dialog-title","通信経路"}
            if let Some(b)=device {p {class:"hint","{b.name} · すべての同期項目"}}
            else {p {class:"hint","新規登録と、その後の同期に使用。登録済み機器は「機器」で変更。"}}
            div {class:"list choose-kind",
                for (i,name,glyph,description) in [(0,"自動","auto",if can_usb {"USB を優先、未接続なら LAN"}else{"LAN を使用"}),
                    (1,"LAN のみ","wifi","ローカルネットワーク"),(2,"指定 LAN のみ","shield","許可した相手の IPv4・CIDR"),(3,"USB のみ","usb","Android と PC の有線接続")] {
                    if i!=3 || can_usb {
                        button {class:if choice()==i {"row picked"}else{"row"},aria_pressed:choice()==i,onclick:move |_|choice.set(i),
                            {icon(glyph)} span {class:"grow",strong {"{name}"} span {class:"sub","{description}"} }
                            if choice()==i {{icon("check")}}
                        }
                    }
                }
            }
            if choice()==2 {
                h3 {"許可するアドレス"}
                textarea {class:"networks",aria_label:"許可するアドレス",rows:"4",placeholder:"192.168.1.8\n10.0.0.0/24",value:"{addresses}",oninput:move |e|addresses.set(e.value())}
                if let Err(e)=&current {p {class:"warn hint","{e}"}}
            }
            button {class:"primary full",disabled:current.is_err(),onclick:move |_| {
                if let Ok(p)=&current {
                    match ui.engine.set_route(peer.as_deref(),p.clone()){
                        Ok(())=>{ui.modal.set(Modal::None);ui.notify("通信経路を保存した".into());}
                        Err(e)=>ui.error(e),
                    }
                }
            },"保存"}
        }
    }
}

#[component]
pub(super) fn Forget(peer: String) -> Element {
    let mut ui = use_context::<Ui>();
    let prefs = ui.prefs.read();
    let devices: Vec<_> = prefs
        .targets
        .iter()
        .filter_map(|t| t.binding(&peer))
        .collect();
    let name = devices.first().map_or("", |b| b.name.as_str());
    rsx! {
        h2 {id:"dialog-title","機器の登録を解除"}
        p {class:"message","「{name}」との {devices.len()} 件の共有を解除する。保存済みファイルは残る。"}
        div {class:"actions end",
            button {class:"outline",onclick:move |_|ui.back(),"キャンセル"}
            button {class:"destructive",onclick:move |_|match ui.engine.forget_peer(&peer){
                Ok(())=>{ui.modal.set(Modal::None);ui.machine.set(String::new());}
                Err(e)=>ui.error(e),
            },"登録解除"}
        }
    }
}

#[component]
pub(super) fn Received(#[props(default)] target: String) -> Element {
    #[cfg(target_os = "android")]
    {
        let ui = use_context::<Ui>();
        let status = ui.status.read();
        let Some(receipt) = status.receipt.as_ref() else {
            return rsx! {};
        };
        let count = receipt.files;
        let serial = receipt.serial;
        if (!target.is_empty() && receipt.target != target)
            || (count == 0 && ui.prefs.read().auto_copy)
        {
            return rsx! {};
        }
        rsx! {
            div {class:"notice received",
                div {class:"line",
                    {icon("clipboard")}
                    strong {class:"grow",if count == 0 {"テキストを受信"}else{"{count} 項目を受信"}}
                }
                div {class:"receipt-actions", class:if receipt.has_folders {"folders"},
                    button {class:"plain text-link",onclick:move |_|if let Err(e)=platform::copy_clip(serial,false){ui.error(e);},{icon("clipboard")} "コピー"}
                    if receipt.has_folders {
                        button {class:"plain text-link",onclick:move |_|if let Err(e)=platform::copy_clip(serial,true){ui.error(e);},{icon("backup")} "ZIPとしてコピー"}
                    }
                    if count > 0 {
                        button {class:"plain text-link",onclick:move |_|if let Err(e)=platform::save_clip(serial){ui.error(e);},{icon("save")} "保存"}
                        button {class:"plain text-link",onclick:move |_|if let Err(e)=platform::share_clip(serial){ui.error(e);},{icon("open")} "共有"}
                    }
                }
            }
        }
    }
    #[cfg(target_os = "ios")]
    {
        let ui = use_context::<Ui>();
        let status = ui.status.read();
        let Some(item) = status
            .receipt
            .as_ref()
            .filter(|r| target.is_empty() || r.target == target)
        else {
            return rsx! {};
        };
        let serial = item.serial;
        let files = item.files > 0;
        let label = if item.has_folders {
            "フォルダーを受信"
        } else {
            "クリップボードを受信"
        };
        rsx! {
            div {class:"notice received",
                strong {"{label}"}
                button {class:"plain text-link",onclick:move |_|if let Err(e)=platform::use_clip(serial,false){ui.error(e);},{icon("clipboard")} "コピー"}
                if files {
                    button {class:"plain text-link",onclick:move |_|if let Err(e)=platform::use_clip(serial,true){ui.error(e);},{icon("open")} "保存・共有"}
                }
            }
        }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let ui = use_context::<Ui>();
        let status = ui.status.read();
        let Some(item) = status
            .receipt
            .as_ref()
            .filter(|r| target.is_empty() || r.target == target)
        else {
            return rsx! {};
        };
        let serial = item.serial;
        let summary = match (item.files, item.has_folders) {
            (0, _) => "テキストを受信".to_string(),
            (count, true) => format!("フォルダーを含む {count} 項目を受信"),
            (count, false) => format!("{count} 項目を受信"),
        };
        rsx! {
            div {class:"notice received",
                div {class:"line",
                    {icon("clipboard")} strong {class:"grow", "{summary}"}
                    button {class:"plain text-link",onclick:move |_|{
                        match platform::copy_clipboard(ui.engine, serial, false) {
                            Ok(()) => ui.notify("コピーした".into()),
                            Err(e) => ui.error(e),
                        }
                    },{icon("clipboard")} "コピー"}
                }
            }
        }
    }
    #[cfg(not(any(
        target_os = "android",
        target_os = "ios",
        target_os = "linux",
        target_os = "macos"
    )))]
    {
        let _ = target;
        rsx! {}
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn desktop_controls(ui: Ui, target: &Target, busy: bool) -> Element {
    let Sharing::Clipboard(c) = target.sharing else {
        return rsx! {};
    };
    let Some(agreed) = target.devices.first().and_then(|b| c.last_agreement(b)) else {
        return rsx! {};
    };
    let available = ui.engine.target_clip_mask(&target.id) != 0;
    let send_id = target.id.clone();
    let file_id = target.id.clone();
    let folder_id = target.id.clone();
    rsx! {
        if !platform::automatic() {
            p {class:"hint","この環境では自動監視を使わない。N2K を開いて送信・コピーする。"}
        } else if agreed.send {
            p {class:"hint","接続後にコピーしたテキスト・画像を自動送信。ファイルとフォルダーはここで選んで送信する。"}
        }
        if agreed.send {
            div {class:"line wrap",
                if agreed.kinds & (TEXT | MEDIA) != 0 {
                    button {class:"outline", disabled:busy || !available, onclick:move |_|{
                        if let Err(e) = platform::send_clip(ui.engine, &send_id) { ui.error(e); }
                    }, {icon("clipboard")} "コピーした内容を送信"}
                }
                if agreed.kinds & (FILES | MEDIA) != 0 {
                    button {class:"outline", disabled:busy || !available, onclick:move |_|{
                        let id = file_id.clone();
                        async move { if let Err(e) = platform::send_paths(ui.engine, id, false).await { ui.error(e); } }
                    }, {icon("file")} "ファイルを送信"}
                }
                if agreed.kinds & FOLDERS != 0 {
                    button {class:"outline", disabled:busy || !available, onclick:move |_|{
                        let id = folder_id.clone();
                        async move { if let Err(e) = platform::send_paths(ui.engine, id, true).await { ui.error(e); } }
                    }, {icon("folder")} "フォルダーを送信"}
                }
            }
        }
    }
}

#[cfg(target_os = "ios")]
fn ios_controls(ui: Ui, target: &Target, busy: bool) -> Element {
    let Sharing::Clipboard(c) = target.sharing else {
        return rsx! {};
    };
    let Some(allowed) = target.devices.first().and_then(|b| c.last_agreement(b)) else {
        return rsx! {};
    };
    let blocked = busy || ui.engine.target_clip_mask(&target.id) == 0;
    let copy_id = target.id.clone();
    let file_id = target.id.clone();
    let folder_id = target.id.clone();
    rsx! {
        if allowed.send {
            div { class:"line wrap",
                if allowed.kinds & (TEXT|MEDIA|FILES) != 0 {
                    button {class:"outline", disabled:blocked, onclick:move |_|{
                        if let Err(e)=platform::read_clip(&copy_id){ui.error(e);}
                    }, {icon("clipboard")} "コピーした内容を送信"}
                }
                if allowed.kinds & (FILES|MEDIA) != 0 {
                    button {class:"outline", disabled:blocked, onclick:move |_|{
                        let id = file_id.clone();
                        async move {if let Err(e)=platform::send_items(id,false).await{ui.error(e);}}
                    }, {icon("file")} "ファイルを送信"}
                }
                if allowed.kinds & FOLDERS != 0 {
                    button {class:"outline", disabled:blocked, onclick:move |_|{
                        let id = folder_id.clone();
                        async move {if let Err(e)=platform::send_items(id,true).await{ui.error(e);}}
                    }, {icon("folder")} "フォルダーを送信"}
                }
            }
        }
    }
}

#[component]
pub(super) fn SettingsCard(target: Target, busy: bool) -> Element {
    let mut ui = use_context::<Ui>();
    let target_id = target.id.clone();
    let clip = target.sharing.is_clipboard();
    let sends = target.devices.first().is_some_and(Binding::sends);
    let desc = summary(&target);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let desktop = desktop_controls(ui, &target, busy);
    #[cfg(target_os = "ios")]
    let desktop = {
        let _status = ui.status.read();
        ios_controls(ui, &target, busy)
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "ios")))]
    let desktop = rsx! {};
    let folder = matches!(target.sharing, Sharing::Clipboard(c)
        if target.devices.first().and_then(|b| c.last_agreement(b))
            .is_some_and(|agreed| agreed.send && agreed.kinds & FOLDERS != 0));
    #[cfg(target_os = "ios")]
    let photo_state = target
        .profile
        .tree_uri
        .as_deref()
        .filter(|uri| *uri == platform::PHOTOS)
        .map(|_| platform::photo_state());
    #[cfg(not(target_os = "ios"))]
    let photo_state = None::<String>;
    let subtitle = match target.sharing {
        Sharing::Clipboard(c) => {
            let mut hints = Vec::new();
            if c.send && c.kinds & TEXT != 0 {
                hints.push(if c.exclude_private {
                    "個人情報を除外".to_owned()
                } else {
                    "除外オフ".to_owned()
                });
            }
            if c.receive {
                let unit = CapacityUnit::for_bytes(c.confirm_bytes);
                hints.push(format!(
                    "{} {} 以上で確認",
                    unit.format(c.confirm_bytes),
                    if unit == MB { "MB" } else { "GB" }
                ));
            }
            if hints.is_empty() {
                "データの種類を設定".into()
            } else {
                hints.join(" · ")
            }
        }
        Sharing::Backup(_) if sends && !target.free_space => {
            "バックアップ後も元のファイルを保持".into()
        }
        Sharing::Backup(_) if sends => "全保存先で照合後、元のファイルを削除".into(),
        _ => "元のファイルが消えても保持".into(),
    };
    rsx! {
        section {
            h2 {if clip {"クリップボード設定"}else{"バックアップ設定"}}
            if let Some(state) = photo_state {
                p { class:"hint", "{state}" }
            }
            div {class:"list",
                button {class:"row",disabled:busy,onclick:move |_|{
                    let t=Box::new(target.clone());
                    if clip {ui.modal.set(Modal::Clip(t));}
                    else if sends {ui.modal.set(Modal::Backup(t));}
                    else {ui.pick_as(FolderAction::Relocate(t));}
                },
                    {icon("sliders")}
                    span {class:"grow",strong {class:"setting-summary","{desc}"} span {class:"sub","{subtitle}"}}
                    {icon("edit")}
                }
            }
            if clip {
                {desktop}
                if !ui.prefs.read().resident {p {class:"notice warn","クリップボードの自動転送には自動同期をオンにする。"}}
                if cfg!(target_os="android") && folder {
                    button {class:"outline share-folder",disabled:busy,onclick:move |_|{
                        #[cfg(target_os="android")]
                        if let Err(e)=platform::send_clip_folder(){ui.error(e);}
                    },{icon("folder")} "フォルダーを共有"}
                }
                Received {target:target_id}
            }
        }
    }
}
