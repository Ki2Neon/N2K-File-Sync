//! Presentation preferences belong to this installation, never to a peer.
use serde::{Deserialize, Serialize};

/// Bit values are also used by the Android notification bridge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum NoticeKind {
    Connections = 1,
    Transfer = 2,
    Receipt = 4,
    Approval = 8,
    Excluded = 16,
    Error = 32,
    Registration = 64,
}

impl NoticeKind {
    pub const ALL: [Self; 7] = [
        Self::Connections,
        Self::Transfer,
        Self::Registration,
        Self::Receipt,
        Self::Approval,
        Self::Excluded,
        Self::Error,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Connections => "接続状況",
            Self::Transfer => "転送進捗",
            Self::Registration => "登録依頼",
            Self::Receipt => "クリップボード受信",
            Self::Approval => "転送の確認依頼",
            Self::Excluded => "個人情報・機密情報の除外",
            Self::Error => "エラー",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Notifications {
    connections: bool,
    transfer: bool,
    registration: bool,
    receipt: bool,
    approval: bool,
    excluded: bool,
    error: bool,
}

impl Default for Notifications {
    fn default() -> Self {
        Self {
            connections: true,
            transfer: true,
            registration: true,
            receipt: true,
            approval: true,
            excluded: true,
            error: true,
        }
    }
}

impl Notifications {
    pub fn enabled(self, kind: NoticeKind) -> bool {
        match kind {
            NoticeKind::Connections => self.connections,
            NoticeKind::Transfer => self.transfer,
            NoticeKind::Registration => self.registration,
            NoticeKind::Receipt => self.receipt,
            NoticeKind::Approval => self.approval,
            NoticeKind::Excluded => self.excluded,
            NoticeKind::Error => self.error,
        }
    }

    pub fn set(&mut self, kind: NoticeKind, enabled: bool) {
        let setting = match kind {
            NoticeKind::Connections => &mut self.connections,
            NoticeKind::Transfer => &mut self.transfer,
            NoticeKind::Registration => &mut self.registration,
            NoticeKind::Receipt => &mut self.receipt,
            NoticeKind::Approval => &mut self.approval,
            NoticeKind::Excluded => &mut self.excluded,
            NoticeKind::Error => &mut self.error,
        };
        *setting = enabled;
    }

    #[cfg(any(target_os = "android", test))]
    pub fn mask(self) -> i32 {
        NoticeKind::ALL
            .iter()
            .filter(|&&n| self.enabled(n))
            .fold(0, |bits, &n| bits | n as i32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_settings_preserve_their_choices_and_enable_notifications() {
        let legacy = r#"{"name":"Test","resident":false,"wifi_only":true,"history":[]}"#;
        let mut prefs: crate::data::Settings = serde_json::from_str(legacy).unwrap();
        assert!(prefs.auto_copy);
        assert!(!prefs.resident && prefs.wifi_only);
        assert_eq!(prefs.notifications.mask(), 127);
        prefs.auto_copy = false;
        for kind in NoticeKind::ALL {
            let mut settings = Notifications::default();
            settings.set(kind, false);
            assert_eq!(settings.mask(), 127 & !(kind as i32));
            prefs.notifications = settings;
            let stored = serde_json::to_string(&prefs).unwrap();
            let restored: crate::data::Settings = serde_json::from_str(&stored).unwrap();
            assert_eq!(restored, prefs);
        }
        let partial: Notifications = serde_json::from_str(r#"{"receipt":false}"#).unwrap();
        assert_eq!(partial.mask(), 123);
    }
}
