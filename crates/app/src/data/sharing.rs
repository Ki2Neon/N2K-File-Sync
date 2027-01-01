use super::{Binding, Link, Settings};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

/// Entries describe the remote end. An address is never an identity.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoutePolicy {
    #[cfg_attr(not(target_os = "ios"), default)]
    Auto,
    #[cfg_attr(target_os = "ios", default)]
    Lan,
    Listed(Vec<Network>),
    Usb,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Network {
    address: Ipv4Addr,
    prefix: u8,
}

impl Network {
    fn mask(self) -> u32 {
        u32::MAX
            .checked_shl(32u32.saturating_sub(self.prefix.into()))
            .unwrap_or_default()
    }

    fn valid(self) -> bool {
        if !(1..=32).contains(&self.prefix) {
            return false;
        }
        let first = Ipv4Addr::from(u32::from(self.address) & self.mask());
        let last = Ipv4Addr::from(u32::from(first) | !self.mask());
        first == self.address
            && ((first.is_private() && last.is_private())
                || (first.is_link_local() && last.is_link_local())
                || (first.is_loopback() && last.is_loopback()))
    }

    pub fn contains(self, ip: Ipv4Addr) -> bool {
        self.valid() && u32::from(ip) & self.mask() == u32::from(self.address)
    }

    pub fn broadcast(self) -> Option<Ipv4Addr> {
        (self.prefix < 31).then(|| Ipv4Addr::from(u32::from(self.address) | !self.mask()))
    }

    pub fn single(self) -> Option<Ipv4Addr> {
        (self.prefix == 32).then_some(self.address)
    }
}

impl std::fmt::Display for Network {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.address)?;
        if self.prefix != 32 {
            write!(f, "/{}", self.prefix)?;
        }
        Ok(())
    }
}

impl RoutePolicy {
    pub fn listed(text: &str) -> Result<Self> {
        let mut entries = Vec::new();
        for raw in text
            .split(|c: char| c.is_whitespace() || matches!(c, ',' | '、' | '，'))
            .filter(|s| !s.is_empty())
        {
            let (ip, prefix) = raw.split_once('/').unwrap_or((raw, "32"));
            let mut entry = Network {
                address: ip.parse().context("IPv4 アドレスを確認する")?,
                prefix: prefix.parse().context("ネットワーク範囲を確認する")?,
            };
            entry.address = Ipv4Addr::from(u32::from(entry.address) & entry.mask());
            ensure!(
                entry.valid(),
                "LAN 内の IPv4 またはネットワーク範囲を指定する"
            );
            if !entries.contains(&entry) {
                entries.push(entry);
            }
            ensure!(entries.len() <= 64, "許可リストは64件まで");
        }
        let policy = Self::Listed(entries);
        policy.validate()?;
        Ok(policy)
    }

    pub fn validate(&self) -> Result<()> {
        if let Self::Listed(entries) = self {
            ensure!(
                (1..=64).contains(&entries.len()) && entries.iter().all(|n| n.valid()),
                "許可する LAN の IP または範囲を指定する"
            );
        }
        Ok(())
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Auto => "自動",
            Self::Lan => "LAN のみ",
            Self::Listed(_) => "指定 LAN のみ",
            Self::Usb => "USB のみ",
        }
    }

    pub fn lan(&self) -> bool {
        !matches!(self, Self::Usb)
    }
    pub fn usb(&self) -> bool {
        super::Capabilities::LOCAL.usb && matches!(self, Self::Usb | Self::Auto)
    }

    pub fn permits(&self, ip: Ipv4Addr) -> bool {
        if !(ip.is_private() || ip.is_link_local() || ip.is_loopback()) {
            return false;
        }
        match self {
            Self::Listed(entries) => entries.iter().any(|n| n.contains(ip)),
            _ => self.lan(),
        }
    }
}

impl Settings {
    // A missing override on a v0.5 registration means the old, single
    // transport. Preserve mixed legacy grants until the user changes them.
    pub fn route(&self, binding: &Binding) -> &RoutePolicy {
        self.routes
            .get(&binding.peer)
            .unwrap_or(match binding.link {
                Link::Lan => &RoutePolicy::Lan,
                Link::Usb => &RoutePolicy::Usb,
            })
    }

    pub fn permits_registration(&self, peer: &str, ip: Option<Ipv4Addr>) -> bool {
        let route = self.routes.get(peer).unwrap_or(&self.default_route);
        ip.map_or_else(|| route.usb(), |ip| route.permits(ip))
    }

    pub fn usb(&self, b: &Binding) -> bool {
        b.via.is_none()
            && b.remote_features
                .and_then(|f| f.capabilities)
                .is_none_or(|c| c.usb)
            && (b.mobile || b.link == Link::Usb || (cfg!(target_os = "android") && !b.host))
            && self.route(b).usb()
    }

    pub fn permits(&self, b: &Binding, ip: Option<Ipv4Addr>) -> bool {
        match ip {
            Some(ip) => self.route(b).permits(ip),
            None => self.usb(b),
        }
    }
}

pub const TEXT: u8 = 1;
pub const MEDIA: u8 = 2;
pub const FILES: u8 = 4;
pub const FOLDERS: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Clipboard {
    pub send: bool,
    pub receive: bool,
    pub kinds: u8,
    pub confirm_bytes: u64,
    pub exclude_private: bool,
    pub filters: u8,
}

impl Default for Clipboard {
    fn default() -> Self {
        Self {
            send: true,
            receive: true,
            kinds: TEXT,
            confirm_bytes: 100_000_000,
            exclude_private: true,
            filters: 31,
        }
    }
}

impl Clipboard {
    /// Only matching directions and types are transferable. A folder is a
    /// container and requires at least one shared kind for its contents.
    pub fn agreed(self, remote: Self) -> Self {
        let mut kinds = self.kinds & remote.kinds;
        if kinds & (MEDIA | FILES) == 0 {
            kinds &= !FOLDERS;
        }
        Self {
            send: kinds != 0 && self.send && remote.receive,
            receive: kinds != 0 && self.receive && remote.send,
            kinds,
            ..self
        }
    }

    pub fn last_agreement(self, binding: &Binding) -> Option<Self> {
        match binding.remote_features?.sharing {
            Sharing::Clipboard(peer) => Some(self.agreed(peer)),
            _ => None,
        }
    }

    pub fn validate(self) -> Result<()> {
        ensure!(self.send || self.receive, "送受信の方向を選ぶ");
        ensure!(
            (1..=15).contains(&self.kinds)
                && (self.kinds & FOLDERS == 0 || self.kinds & (FILES | MEDIA) != 0),
            "同期するデータの種類を選ぶ"
        );
        ensure!(
            self.filters <= 31 && (!self.exclude_private || self.filters != 0),
            "除外する個人情報を選ぶ"
        );
        ensure!(
            (1..=1_000_000_000_000).contains(&self.confirm_bytes),
            "確認する容量を設定する"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sharing {
    #[default]
    Files,
    Backup(u32),
    Clipboard(Clipboard),
}

impl Sharing {
    pub fn normal(self) -> bool {
        self == Self::Files
    }
    pub fn is_clipboard(self) -> bool {
        matches!(self, Self::Clipboard(_))
    }
    pub fn is_backup(self) -> bool {
        matches!(self, Self::Backup(_))
    }
    pub fn compatible(self, other: Self) -> bool {
        std::mem::discriminant(&self) == std::mem::discriminant(&other)
    }
    pub fn validate(self) -> Result<()> {
        match self {
            Self::Backup(days) => ensure!(
                (1..=36500).contains(&days),
                "保持期間は1〜36500日で指定する"
            ),
            Self::Clipboard(clip) => clip.validate()?,
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capabilities_do_not_change_legacy_negotiation() {
        use crate::data::{Capabilities, Features};
        let old: Features = serde_json::from_str(r#"{"gitignore":false,"instant":false}"#).unwrap();
        let backup = Sharing::Backup(30);
        assert!(Features::check_support(Some(old), backup, Link::Lan).is_ok());
        assert!(
            serde_json::to_value(old)
                .unwrap()
                .get("capabilities")
                .is_none()
        );
        let restricted = Some(Features {
            capabilities: Some(Capabilities::default()),
            ..old
        });
        assert!(Features::check_support(restricted, Sharing::Files, Link::Lan).is_ok());
        assert!(Features::check_support(restricted, Sharing::Files, Link::Usb).is_err());
        assert!(Features::check_support(restricted, backup, Link::Lan).is_err());
        assert!(
            Features::check_support(
                restricted,
                Sharing::Clipboard(Clipboard::default()),
                Link::Lan
            )
            .is_err()
        );
    }

    #[test]
    fn restrict_lan_by_address_and_prefix() {
        let p = RoutePolicy::listed("192.168.10.12, 10.9.7.11/24\n192.168.10.12").unwrap();
        assert!(
            p.permits(Ipv4Addr::new(10, 9, 7, 100)) && p.permits(Ipv4Addr::new(192, 168, 10, 12))
        );
        assert!(
            !p.permits(Ipv4Addr::new(10, 9, 8, 11))
                && !p.permits(Ipv4Addr::new(192, 168, 10, 11))
                && !p.usb()
        );
        for bad in [
            "",
            "192.168.0.0/12",
            "10.0.0.0/7",
            "0.0.0.0/0",
            "10.0.0.1/33",
            "10.0.0.1/255",
            "8.8.8.8",
            "not-an-ip",
        ] {
            assert!(RoutePolicy::listed(bad).is_err(), "{bad}");
        }
    }
}
