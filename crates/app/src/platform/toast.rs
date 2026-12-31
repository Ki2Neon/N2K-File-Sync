//! Windows notifications use the per-user AppUserModelId registered by
//! the installer. Portable builds also expose the same status on the tray.
use windows::{
    Data::Xml::Dom::XmlDocument,
    Foundation::{PropertyValue, TypedEventHandler},
    UI::Notifications::{ToastNotification, ToastNotificationManager},
    Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
    core::{HSTRING, Interface, Result},
};

// Keep the activation handler and its WinRT apartment alive while the
// request is pending. All registration toasts use the progress worker.
struct ToastThread(std::cell::RefCell<Option<ToastNotification>>);

impl Drop for ToastThread {
    fn drop(&mut self) {
        self.0.get_mut().take();
        // SAFETY: this is the same worker that initialized WinRT.
        unsafe { RoUninitialize() };
    }
}

thread_local! {
    // SAFETY: constructed only on native workers. Drop balances each
    // successful initialization after releasing the retained notification.
    static TOASTS: Result<ToastThread> = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }
        .map(|_| ToastThread(std::cell::RefCell::new(None)));
}

fn show(tag: &str, xml: Option<String>, silent: bool) -> Result<()> {
    if cfg!(test) || cfg!(debug_assertions) && std::env::var_os("N2K_TEST_DIR").is_some() {
        return Ok(());
    }
    TOASTS.with(|worker| {
        let worker = worker.as_ref().map_err(Clone::clone)?;
        let id = HSTRING::from("io.n2k.sync");
        let registration = tag == "registration";
        let tag = HSTRING::from(tag);
        let group = HSTRING::from("n2k");
        let Some(xml) = xml else {
            if registration {
                worker.0.borrow_mut().take();
            }
            return ToastNotificationManager::History()?.RemoveGroupedTagWithId(&tag, &group, &id);
        };
        let document = XmlDocument::new()?;
        document.LoadXml(&HSTRING::from(xml))?;
        let toast = ToastNotification::CreateToastNotification(&document)?;
        toast.SetTag(&tag)?;
        toast.SetGroup(&group)?;
        toast.SetSuppressPopup(silent)?;
        if registration {
            // WinRT counts 100 ns ticks since 1601-01-01 UTC.
            let unix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            let deadline = windows::Foundation::DateTime {
                UniversalTime: (unix.as_secs() as i64 + 11_644_473_600 + 180) * 10_000_000,
            };
            let expires: windows::Foundation::IReference<windows::Foundation::DateTime> =
                PropertyValue::CreateDateTime(deadline)?.cast()?;
            toast.SetExpirationTime(&expires)?;
            let _ = toast.SetExpiresOnReboot(true);
            toast.Activated(&TypedEventHandler::new(|_, _| {
                if let Ok(platform) = crate::platform::info() {
                    crate::tray::restore_existing(&platform.state);
                }
                Ok(())
            }))?;
        }
        ToastNotificationManager::CreateToastNotifierWithId(&id)?.Show(&toast)?;
        if registration {
            worker.0.replace(Some(toast));
        }
        Ok(())
    })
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
        NoticeKind::Registration => "registration",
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
