use super::*;
use crate::data::{Binding, SendRules};

const GB: u64 = 1_000_000_000;

fn gigabytes(bytes: u64) -> String {
    if bytes.is_multiple_of(GB) {
        return (bytes / GB).to_string();
    }
    format!("{}.{:09}", bytes / GB, bytes % GB)
        .trim_end_matches('0')
        .into()
}

// Parse decimal GB without rounding up a user's limit.
fn parse_gb(input: &str) -> Option<u64> {
    let (n, fraction) = input.split_once('.').unwrap_or((input, ""));
    if fraction.len() > 9 || !input.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let integral = if n.is_empty() {
        0
    } else {
        n.parse::<u64>().ok()?
    };
    let tail = format!("{fraction:0<9}").parse::<u64>().ok()?;
    integral
        .checked_mul(GB)?
        .checked_add(tail)
        .filter(|v| *v != 0)
}

fn summary(rules: SendRules) -> String {
    let mut values = Vec::new();
    if let Some(n) = rules.days {
        values.push(format!("直近{n}日"));
    }
    if let Some(n) = rules.max_bytes {
        values.push(format!("最大{} GB", gigabytes(n)));
    }
    if rules.mirror_deletes {
        values.push("削除も同期".into());
    }
    if values.is_empty() {
        values.push("全ファイル".into());
    }
    values.join("・")
}

#[component]
fn Switch(label: &'static str, mut on: Signal<bool>) -> Element {
    rsx! {
        div { class:"line pair-filter",
            strong { class:"grow", "{label}" }
            button { class:"toggle", role:"switch", aria_label:label, aria_checked:"{on}",
                onclick:move |_| on.toggle(), i {} }
        }
    }
}

#[component]
pub(super) fn SendOptions(mut rules: Signal<SendRules>, mut valid: Signal<bool>) -> Element {
    let mirror = use_signal(|| rules.peek().mirror_deletes);
    let days_on = use_signal(|| rules.peek().days.is_some());
    let cap_on = use_signal(|| rules.peek().max_bytes.is_some());
    let mut days = use_signal(|| rules.peek().days.unwrap_or(30).to_string());
    let mut cap = use_signal(|| gigabytes(rules.peek().max_bytes.unwrap_or(10 * GB)));
    use_effect(move || {
        let d = days_on().then(|| days().parse::<u32>().unwrap_or_default());
        let size = cap_on().then(|| parse_gb(&cap()).unwrap_or_default());
        let next = SendRules {
            days: d,
            max_bytes: size,
            mirror_deletes: mirror(),
        };
        valid.set(next.validate().is_ok());
        rules.set(next);
    });
    rsx! {
        div { class:"one-way",
            h3 { "同期する項目" }
            Switch { label:"削除", on: mirror }
            p { class:"hint", "この端末で削除したファイルを相手側でも削除する。" }
            h3 { "最新のファイルのみ同期" }
            Switch { label:"直近の日数", on:days_on }
            if days_on() {
                label { class:"line limit-input",
                    input { aria_label:"直近の日数", inputmode:"numeric", value:"{days}",
                        oninput:move |e| days.set(e.value()) }
                    "日まで"
                }
            }
            Switch { label:"直近の容量", on:cap_on }
            if cap_on() {
                label { class:"line limit-input",
                    input { aria_label:"直近の容量（GB）", inputmode:"decimal", value:"{cap}",
                        oninput:move |e| cap.set(e.value()) }
                    "GBまで"
                }
            }
            if days_on() || cap_on() {
                p { class:"hint", "更新日時が新しい順に、指定した範囲まで送信する。範囲外のコピーを残すかは受信側で設定できる。" }
            }
            if !valid() {
                p { class:"warn", "日数は1以上の整数、容量は0より大きい数値で指定する（小数点以下9桁まで）。" }
            }
        }
    }
}

#[component]
pub(super) fn ReceiveOptions(rules: SendRules, mut keep: Signal<bool>) -> Element {
    rsx! {
        div { class:"one-way",
            h3 { "同期範囲" }
            p { "{summary(rules)}" }
            if rules.mirror_deletes { p { class:"hint", "送信元で削除すると、この端末の受信ファイルも削除する。" } }
            if rules.limited() {
                h3 { "範囲外になったファイル" }
                div { class:"segmented", role:"group", aria_label:"範囲外になったファイル",
                    for (value, text) in [(false,"削除する"),(true,"残す")] {
                        button { class:if keep() == value { "selected" } else { "" },
                            aria_pressed:"{keep() == value}", onclick:move |_| keep.set(value), "{text}" }
                    }
                }
            }
            if (rules.limited() && !keep()) || rules.mirror_deletes {
                p { class:"hint", "削除するのは、この同期で新規作成した未編集のファイルだけ。" }
            }
        }
    }
}

#[component]
pub(super) fn BindingOptions(id: String, device: Binding, busy: bool) -> Element {
    let ui = use_context::<Ui>();
    let mut open = use_signal(|| false);
    let mut rules = use_signal(|| device.rules);
    let mut keep = use_signal(|| device.keep_expired);
    let mut valid = use_signal(|| true);
    let sender = device.sends();
    if !sender && !device.rules.active() {
        return rsx! {};
    }
    rsx! {
        div { class:"one-way",
            div { class:"line",
                span { class:"grow sub", "{summary(device.rules)}"
                    if !sender && device.rules.limited() {
                        if device.keep_expired { "・範囲外は残す" } else { "・範囲外は削除" }
                    }
                }
                if !open() && (sender || device.rules.limited()) {
                    button { class:"plain text-link", disabled:busy, onclick:move |_| {
                        rules.set(device.rules); keep.set(device.keep_expired); valid.set(true); open.set(true);
                    }, "同期範囲" }
                }
            }
            if open() {
                if sender { SendOptions { rules, valid } }
                else { ReceiveOptions { rules:device.rules, keep } }
                div { class:"actions end",
                    button { class:"outline", onclick:move |_| open.set(false), "キャンセル" }
                    button { class:"primary", disabled:busy || !valid(), onclick:move |_| {
                        match ui.engine.set_send_rules(&id, &device.peer, &device.grant, rules(), keep()) {
                            Ok(()) => { open.set(false); ui.refresh(); }
                            Err(e) => ui.error(e),
                        }
                    }, "保存" }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_decimal_gigabytes() {
        for n in [1, 1024, GB, 15 * GB + 2, u64::MAX] {
            assert_eq!(parse_gb(&gigabytes(n)), Some(n));
        }
        assert_eq!(parse_gb("0.5"), Some(500_000_000));
        for s in [
            "",
            "0",
            "-1",
            "1e9",
            "1..0",
            "0.0000000005",
            "18446744073.709551616",
        ] {
            assert_eq!(parse_gb(s), None);
        }
    }
}
