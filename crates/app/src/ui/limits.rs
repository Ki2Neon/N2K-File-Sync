use super::*;
use crate::data::{Binding, SendRules};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct CapacityUnit {
    label: &'static str,
    bytes: u64,
}

pub(super) const MB: CapacityUnit = CapacityUnit {
    label: "MB",
    bytes: 1_000_000,
};
pub(super) const GB: CapacityUnit = CapacityUnit {
    label: "GB",
    bytes: 1_000 * MB.bytes,
};

impl CapacityUnit {
    pub(super) fn for_bytes(bytes: u64) -> Self {
        if bytes < GB.bytes { MB } else { GB }
    }

    fn digits(self) -> usize {
        self.bytes.ilog10() as usize
    }

    pub(super) fn format(self, bytes: u64) -> String {
        let whole = bytes / self.bytes;
        let remainder = bytes % self.bytes;
        if remainder == 0 {
            return whole.to_string();
        }
        format!("{whole}.{remainder:0width$}", width = self.digits())
            .trim_end_matches('0')
            .into()
    }

    // Concatenate the decimal digits, padding the fraction down to one byte.
    pub(super) fn parse(self, input: &str) -> Option<u64> {
        let (whole, fraction) = input.split_once('.').unwrap_or((input, ""));
        let width = self.digits();
        if fraction.len() > width
            || !whole
                .bytes()
                .chain(fraction.bytes())
                .all(|b| b.is_ascii_digit())
        {
            return None;
        }
        format!("{whole}{fraction:0<width$}")
            .parse()
            .ok()
            .filter(|n| *n != 0)
    }
}

fn summary(rules: SendRules) -> String {
    let mut values = Vec::new();
    if let Some(n) = rules.days {
        values.push(format!("直近{n}日"));
    }
    if let Some(n) = rules.max_bytes {
        let unit = CapacityUnit::for_bytes(n);
        values.push(format!("最大{} {}", unit.format(n), unit.label));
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
    let initial = rules.peek().max_bytes.unwrap_or(10 * GB.bytes);
    let mut unit = use_signal(|| CapacityUnit::for_bytes(initial));
    let mut cap = use_signal(|| unit.peek().format(initial));
    let current = unit();
    use_effect(move || {
        let d = days_on().then(|| days().parse::<u32>().unwrap_or_default());
        let size = cap_on().then(|| unit().parse(&cap()).unwrap_or_default());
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
            p { class:"hint", "送信元で削除したファイルを受信側でも削除する。対象はこの同期で作成した未編集のファイルだけ。" }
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
                div { class:"line limit-input capacity",
                    input { aria_label:"直近の容量（{current.label}）", inputmode:"decimal", value:"{cap}",
                        oninput:move |e| cap.set(e.value()) }
                    select { aria_label:"容量の単位", value:current.label, onchange:move |e| {
                        let next = if e.value() == "MB" { MB } else { GB };
                        if let Some(bytes) = current.parse(&cap()) {
                            cap.set(next.format(bytes));
                        }
                        unit.set(next);
                    },
                        for choice in [GB, MB] {
                            option { value:choice.label, selected:choice == current, "{choice.label}" }
                        }
                    }
                    "まで"
                }
            }
            if days_on() || cap_on() {
                p { class:"hint", "送信元の更新日時が新しい順に、指定した範囲まで送信する。" }
            }
            if !valid() {
                p { class:"warn", "日数は1以上の整数、容量は0より大きい数値で指定する（GBは小数点以下9桁、MBは6桁まで）。" }
            }
        }
    }
}

#[component]
pub(super) fn ReceiveOptions(rules: SendRules, keep: Signal<bool>) -> Element {
    rsx! {
        div { class:"one-way",
            h3 { "同期範囲" }
            p { "{summary(rules)}" }
            if rules.mirror_deletes {
                p { class:"hint", "送信元で削除したファイルをこの端末でも削除する。対象はこの同期で作成した未編集のファイルだけ。" }
            }
            if rules.limited() {
                Retention { keep, receiver:true }
            }
        }
    }
}

#[component]
fn Retention(mut keep: Signal<bool>, receiver: bool) -> Element {
    rsx! {
        h3 { "範囲外になったファイルとフォルダー" }
        div { class:"segmented", role:"group", aria_label:"範囲外になったファイルとフォルダー",
            for (value, text) in [(false,"削除する"),(true,"残す")] {
                button { class:if keep() == value { "selected" } else { "" },
                    aria_pressed:"{keep() == value}", onclick:move |_| keep.set(value), "{text}" }
            }
        }
        if !keep() {
            p { class:"hint", "受信側で、この同期が作成した未編集のファイルと空のフォルダーだけを削除する。" }
            if receiver && MOBILE { FolderAccess {} }
        }
    }
}

#[component]
fn FolderAccess() -> Element {
    #[cfg(target_os = "android")]
    {
        let ui = use_context::<Ui>();
        if !ui.platform.read().all_files {
            return rsx! {
                p { class:"hint", "空のフォルダーも削除するには、作成前に「すべてのファイルへのアクセス」を許可する。未許可のままでもファイルは整理できる。" }
                button { class:"outline", onclick:move |_| {
                    if let Err(e) = platform::storage_settings() { ui.error(e); }
                }, {icon("lock")} "アクセス設定を開く" }
            };
        }
    }
    rsx! {}
}

#[component]
pub(super) fn BindingOptions(id: String, device: Binding, busy: bool) -> Element {
    let ui = use_context::<Ui>();
    let mut editing = use_signal(|| None::<Binding>);
    let mut rules = use_signal(|| device.rules);
    let mut keep = use_signal(|| device.keep_expired);
    let mut valid = use_signal(|| true);
    let sender = device.sends();
    let access = MOBILE && !sender && device.rules.limited() && !device.keep_expired;
    rsx! {
        div { class:"one-way",
            div { class:"line",
                span { class:"grow sub", "{summary(device.rules)}"
                    if device.rules.limited() {
                        if device.keep_expired { "・範囲外は残す" } else { "・範囲外は削除" }
                    }
                }
                if editing.read().is_none() {
                    button { class:"plain text-link", disabled:busy, onclick:move |_| {
                        rules.set(device.rules); keep.set(device.keep_expired); valid.set(true);
                        editing.set(Some(device.clone()));
                    }, "同期範囲" }
                }
            }
            if let Some(snapshot) = editing() {
                p { class:"hint",
                    if sender { "この端末から「{snapshot.name}」へ送信する。" }
                    else { "この端末は「{snapshot.name}」から受信する。" }
                    "両端で設定を変更でき、次回の同期で共有する。削除は受信側だけで行う。"
                }
                SendOptions { rules, valid }
                if rules().limited() { Retention { keep, receiver:!sender } }
                div { class:"actions end",
                    button { class:"outline", onclick:move |_| editing.set(None), "キャンセル" }
                    button { class:"primary", disabled:busy || !valid(), onclick:move |_| {
                        match ui.engine.save_sync_range(&id, &snapshot, rules(), keep()) {
                            Ok(()) => { editing.set(None); ui.refresh(); }
                            Err(e) => ui.error(e),
                        }
                    }, "保存" }
                }
            } else if access { FolderAccess {} }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_decimal_limits_in_both_units() {
        for n in [1, 1024, MB.bytes, GB.bytes, 15 * GB.bytes + 2, u64::MAX] {
            for unit in [GB, MB] {
                assert_eq!(unit.parse(&unit.format(n)), Some(n));
            }
        }
        assert_eq!(GB.parse("0.5"), Some(500_000_000));
        assert_eq!(GB.format(MB.parse("1.000001").unwrap()), "0.001000001");
        assert_eq!(MB.format(GB.parse("1.25").unwrap()), "1250");
        for s in [
            "",
            "0",
            ".",
            "-1",
            "1e9",
            "1..0",
            "0.0000000005",
            "18446744073709.551616",
        ] {
            assert_eq!(GB.parse(s), None);
            assert_eq!(MB.parse(s), None);
        }
        assert_eq!(GB.parse("18446744073.709551616"), None);
        assert_eq!(MB.parse("0.0000005"), None);
    }

    #[test]
    fn capacity_summary_uses_mb_below_one_gb() {
        let limit = |n| {
            summary(SendRules {
                max_bytes: Some(n),
                ..Default::default()
            })
        };
        assert_eq!(limit(1), "最大0.000001 MB");
        assert_eq!(limit(MB.bytes), "最大1 MB");
        assert_eq!(limit(GB.bytes - 1), "最大999.999999 MB");
        assert_eq!(limit(GB.bytes), "最大1 GB");
        assert_eq!(limit(GB.bytes + 1), "最大1.000000001 GB");
    }
}
