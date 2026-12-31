//! Windows notifications use the per-user AppUserModelId registered by
//! the installer. Portable builds also expose the same status on the tray.
use windows::{
    Data::Xml::Dom::XmlDocument,
    UI::Notifications::{ToastNotification, ToastNotificationManager},
    Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
    core::{HSTRING, Result},
};

fn show(tag: &str, xml: Option<String>, silent: bool) -> Result<()> {
    if cfg!(test) || cfg!(debug_assertions) && std::env::var_os("N2K_TEST_DIR").is_some() {
        return Ok(());
    }
    // SAFETY: called only by native workers. Balance initialization on the
    // same thread after releasing the WinRT objects, also on errors.
    unsafe {
        RoInitialize(RO_INIT_MULTITHREADED)?;
    }
    let result = (|| {
        let id = HSTRING::from("io.n2k.sync");
        let tag = HSTRING::from(tag);
        let group = HSTRING::from("n2k");
        let Some(xml) = xml else {
            return ToastNotificationManager::History()?.RemoveGroupedTagWithId(&tag, &group, &id);
        };
        let document = XmlDocument::new()?;
        document.LoadXml(&HSTRING::from(xml))?;
        let toast = ToastNotification::CreateToastNotification(&document)?;
        toast.SetTag(&tag)?;
        toast.SetGroup(&group)?;
        toast.SetSuppressPopup(silent)?;
        ToastNotificationManager::CreateToastNotifierWithId(&id)?.Show(&toast)
    })();
    unsafe {
        RoUninitialize();
    }
    result
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub(crate) fn show_transfer(title: &str, detail: &str, percent: i32, silent: bool) {
    let xml=(percent>=0).then(||format!(
        r#"<toast><visual><binding template="ToastGeneric"><text>{}</text><progress value="{:.2}" valueStringOverride="{}%" status="{}"/></binding></visual><audio silent="true"/></toast>"#,
        escape(title),percent as f32/100.,percent,escape(detail)));
    let _ = show("transfer", xml, silent);
}

pub(crate) fn notice(kind: crate::data::NoticeKind, message: &str) {
    use crate::data::NoticeKind;
    let tag = match kind {
        NoticeKind::Receipt => "receipt",
        NoticeKind::Approval => "approval",
        NoticeKind::Excluded => "excluded",
        NoticeKind::Error => "error",
        NoticeKind::Connections | NoticeKind::Transfer => return,
    };
    let xml = (!message.is_empty()).then(|| format!(
        r#"<toast><visual><binding template="ToastGeneric"><text>N2K · {}</text><text>{}</text></binding></visual><audio silent="true"/></toast>"#,
        escape(kind.label()), escape(message)
    ));
    let _ = show(tag, xml, message.is_empty());
}
