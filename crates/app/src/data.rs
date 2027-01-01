//! Settings and recent runs are kept in the app's private directory, separate
//! from both transferable files and the sync engine's comparison history.
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

mod notifications;
pub use notifications::{NoticeKind, Notifications};
mod sharing;
use anyhow::{Context, Result, ensure};
use n2k_secure::storage::StateDir;
use serde::{Deserialize, Serialize};
pub use sharing::*;
use tempfile::NamedTempFile;
use time::OffsetDateTime;
use zeroize::Zeroizing;

use crate::{lan, platform::Platform};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Link {
    #[default]
    Lan,
    Usb,
}

impl Link {
    pub fn label(self) -> &'static str {
        match self {
            Self::Lan => "LAN",
            Self::Usb => "USB-AOA",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    #[default]
    Both,
    // Wire representation kept for v1 histories. Host and guest may both be PCs.
    Phone,
    Pc,
}

impl Direction {
    pub fn label(self, host: bool) -> &'static str {
        match (self, host) {
            (Self::Both, _) => "双方向",
            (Self::Phone, true) | (Self::Pc, false) => "この端末から送信",
            _ => "この端末で受信",
        }
    }

    pub fn mode(self) -> n2k_sync::Mode {
        match self {
            Self::Both => n2k_sync::Mode::Both,
            Self::Phone => n2k_sync::Mode::HostToGuest,
            Self::Pc => n2k_sync::Mode::GuestToHost,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    /// A native path, or a user-facing location when tree_uri is present.
    /// Never resolve an Android document URI as a filesystem path.
    pub root: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_uri: Option<String>,
    #[cfg(target_os = "ios")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bookmark: Option<String>,
    /// A single filename inside a chosen destination directory. Retain this
    /// limit when a phone forwards a file to a second PC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<String>,
    pub direction: Direction,
    pub link: Link,
    pub address: String,
    pub port: u16,
}

impl Profile {
    pub fn new(platform: &Platform) -> Self {
        Self {
            root: platform.inbox.clone(),
            tree_uri: None,
            #[cfg(target_os = "ios")]
            bookmark: None,
            selected: None,
            direction: Direction::Both,
            link: if platform.usb { Link::Usb } else { Link::Lan },
            address: String::new(),
            port: lan::DEFAULT_PORT,
        }
    }

    pub fn label(&self) -> String {
        if self.root.as_os_str().is_empty() {
            return "クリップボード".into();
        }
        if let Some(file) = &self.selected {
            return file.clone();
        }
        self.root
            .file_name()
            .unwrap_or(self.root.as_os_str())
            .to_string_lossy()
            .into_owned()
    }

    pub fn scope(&self) -> Result<Scope> {
        if let Some(uri) = &self.tree_uri {
            return Ok(Scope {
                resolved: PathBuf::from(uri),
                directory: true,
            });
        }
        let resolved = self.root.canonicalize()?;
        let meta = fs::symlink_metadata(&self.root)?;
        ensure!(meta.is_file() || meta.is_dir(), "同期対象が変更された");
        Ok(Scope {
            resolved,
            directory: meta.is_dir(),
        })
    }

    pub fn validate_path(&self, platform: &Platform) -> Result<()> {
        if let Some(name) = &self.selected {
            n2k_sync::validate_file_name(name)?;
        }
        if let Some(uri) = &self.tree_uri {
            let label = crate::platform::tree_label(uri)?;
            ensure!(
                self.root == Path::new(&label),
                "選択したフォルダーの場所が変わった。保存先を指定し直す"
            );
            return Ok(());
        }
        ensure!(
            self.root.is_absolute(),
            "ファイルまたはフォルダーを選択する"
        );
        ensure!(
            self.root.to_str().is_some(),
            "文字列として扱えるパスを選択する"
        );
        #[cfg(target_os = "ios")]
        crate::platform::check_access(self, platform)?;
        let metadata = fs::symlink_metadata(&self.root)
            .context("同期対象を開けない。保存場所とアクセス権を確認")?;
        ensure!(
            metadata.is_dir() || metadata.is_file(),
            "通常のファイルまたはフォルダーを選択する"
        );
        let root = self.root.canonicalize()?;
        let state = platform.state.canonicalize()?;
        ensure!(root.parent().is_some(), "ドライブ全体は選択できない");
        ensure!(
            !n2k_sync::contains_path(&state, &root) && !n2k_sync::contains_path(&root, &state),
            "N2K の端末鍵・設定を含む場所は選択できない"
        );
        #[cfg(target_os = "android")]
        {
            let shared_file = platform.all_files
                && platform.shared.canonicalize().is_ok_and(|shared| {
                    root.strip_prefix(shared)
                        .ok()
                        .and_then(|relative| relative.components().next())
                        .is_some_and(|part| !part.as_os_str().eq_ignore_ascii_case("Android"))
                });
            ensure!(
                shared_file || crate::platform::is_legacy_inbox(&root)?,
                "共有ストレージへのアクセスを許可するか、保存先のフォルダーを指定し直す"
            );
        }
        Ok(())
    }
}

/// Bind a remembered approval to both the resolved location and its kind.
/// A selected file can later be replaced by a directory with the same name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    pub resolved: PathBuf,
    pub directory: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trust {
    pub id: String,
    pub name: String,
    pub root: PathBuf,
    pub direction: Direction,
    #[serde(default)]
    pub scope: Option<Scope>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    Auto,
    Light,
    Dark,
}

impl Theme {
    pub fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

pub fn random_hex(bytes: usize) -> Result<String> {
    let mut buf = zeroize::Zeroizing::new(vec![0; bytes]);
    getrandom::fill(&mut buf).map_err(|_| anyhow::anyhow!("乱数を生成できない"))?;
    let mut encoded = String::with_capacity(bytes * 2);
    for byte in buf.iter() {
        use std::fmt::Write;
        write!(&mut encoded, "{byte:02x}")?;
    }
    Ok(encoded)
}

/// Item policy set by the device that provided the original selection.
/// It is independent of the TLS client/server role.
/// A mobile relay and an introduced PC can deliver the same policy over
/// different routes. A counter is comparable only for the same source item.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyVersion {
    origin: [u8; 16],
    revision: u64,
}

impl PolicyVersion {
    pub fn check_against(self, previous: Self) -> Result<()> {
        ensure!(
            self.origin != previous.origin || self.revision >= previous.revision,
            "除外設定が古い。設定を変更した機器と同期してから再試行する"
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncPolicy {
    pub exclude_git: bool,
    #[serde(default)]
    pub version: PolicyVersion,
}

/// Chosen by the sender for this particular destination. Never inherited
/// from another binding, even on the same target.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SendRules {
    pub days: Option<u32>,
    pub max_bytes: Option<u64>,
    pub mirror_deletes: bool,
}

impl SendRules {
    pub fn limited(self) -> bool {
        self.days.is_some() || self.max_bytes.is_some()
    }

    pub fn active(self) -> bool {
        self.limited() || self.mirror_deletes
    }

    pub fn validate(self) -> Result<()> {
        ensure!(self.days != Some(0), "日数には1以上の整数を指定する");
        ensure!(self.max_bytes != Some(0), "容量には0より大きい値を指定する");
        Ok(())
    }

    pub fn policy(self) -> Option<n2k_sync::OneWay> {
        self.active().then_some(n2k_sync::OneWay {
            days: self.days,
            max_bytes: self.max_bytes,
            mirror_deletes: self.mirror_deletes,
        })
    }
}

/// Per-setting counters for this grant. A change of capacity at one end
/// must not overwrite a simultaneous retention choice at the other.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RangeRevision {
    days: u64,
    max_bytes: u64,
    mirror_deletes: u64,
    keep_expired: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedRange {
    revision: RangeRevision,
    keep_expired: bool,
}

/// Endpoint capabilities never grant access. A peer from before this field
/// was added still negotiates each operation through the original protocol.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Capabilities {
    pub usb: bool,
    pub clipboard: bool,
    pub backup: bool,
    pub introduction: bool,
    pub background: bool,
}

impl Capabilities {
    pub const LOCAL: Self = Self {
        usb: !cfg!(target_os = "ios"),
        clipboard: cfg!(any(
            windows,
            target_os = "linux",
            target_os = "macos",
            target_os = "android",
            target_os = "ios"
        )),
        backup: true,
        introduction: crate::platform::MOBILE || cfg!(test),
        background: !cfg!(target_os = "ios"),
    };

    pub fn supports(self, sharing: Sharing) -> bool {
        match sharing {
            Sharing::Files => true,
            Sharing::Clipboard(_) => self.clipboard,
            Sharing::Backup(_) => self.backup,
        }
    }
}

/// Last preferences received over the authenticated channel. None on 0.2 peers.
/// Hints used by the scheduler and UI, never a substitute for negotiation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Features {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Capabilities>,
    #[serde(default)]
    pub extensions: bool,
    #[serde(default)]
    pub sharing: Sharing,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub one_way: Option<SendRules>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_range: Option<SharedRange>,
    #[serde(default)]
    pub delta: bool,
    #[serde(default)]
    pub manual_delta: bool,
    #[serde(default)]
    pub window_delta: bool,
    #[serde(default)]
    pub fast_sync: u8,
    pub gitignore: bool,
    pub instant: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<SyncPolicy>,
}

impl Features {
    pub fn check_support(remote: Option<Self>, sharing: Sharing, link: Link) -> Result<()> {
        for endpoint in [
            Some(Capabilities::LOCAL),
            remote.and_then(|f| f.capabilities),
        ]
        .into_iter()
        .flatten()
        {
            ensure!(
                endpoint.supports(sharing),
                "この端末または相手が選んだ共有方法に対応していない"
            );
            ensure!(
                link != Link::Usb || endpoint.usb,
                "この端末または相手が USB に対応していない"
            );
        }
        Ok(())
    }

    pub fn with_rules(mut self, rules: SendRules) -> Self {
        self.one_way = Some(rules);
        self
    }
}

/// A direct LAN grant was introduced by this specific mobile registration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bridge {
    // Keep a paused route paused even if its introducing grant disappears.
    #[serde(default)]
    pub restricted: bool,
    pub peer: String,
    pub grant: String,
    /// Neither PC alone owns the target policy, so both must agree.
    pub check_policy: bool,
    /// Last negotiated policy owner, relative to this PC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_source: Option<bool>,
}

impl Bridge {
    /// A later registration with the same phone key is a different grant.
    pub(crate) fn introducer<'a>(&self, target: &'a Target) -> Option<&'a Binding> {
        target
            .binding(&self.peer)
            .filter(|phone| phone.mobile && phone.via.is_none() && phone.grant == self.grant)
    }

    /// Two upgraded 0.3 listeners may both have supplied the same phone.
    /// A direct connection alone must not take either PC's settings away.
    pub(crate) fn has_local_source(&self, target: &Target) -> bool {
        self.check_policy
            && self
                .introducer(target)
                .is_some_and(|phone| phone.source == Some(true))
    }
}

/// A grant is for exactly this local target, peer key, peer target, role,
/// transport and direction. Discovery hints are never authorization.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    #[serde(default)]
    pub rules: SendRules,
    #[serde(default)]
    pub keep_expired: bool,
    #[serde(default)]
    pub range_revision: RangeRevision,
    pub peer: String,
    pub name: String,
    pub mobile: bool,
    /// Android registration that introduced this LAN binding.
    /// A directly paired device never carries this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<Bridge>,
    /// Last authenticated remote root ID, for a common mobile baseline
    /// when two introduced PCs have not yet synchronized directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_root: Option<[u8; 32]>,
    pub remote: String,
    pub grant: String,
    pub host: bool,
    /// Was this endpoint the data source during enrollment?
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<bool>,
    /// Limited to the first comparison of this grant and these roots.
    #[serde(default = "yes")]
    pub prefer_source: bool,
    pub direction: Direction,
    pub link: Link,
    pub address: String,
    pub port: u16,
    #[serde(default)]
    pub usb_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_features: Option<Features>,
    #[serde(default)]
    pub excluded: bool,
    pub enabled: bool,
    pub last: Option<String>,
}

impl Binding {
    pub fn available(&self) -> bool {
        self.enabled && !self.via.as_ref().is_some_and(|v| v.restricted)
    }

    pub fn set_range(&mut self, rules: SendRules, keep: bool) -> Result<()> {
        rules.validate()?;
        let mut revision = self.range_revision;
        for (counter, changed) in [
            (&mut revision.days, rules.days != self.rules.days),
            (
                &mut revision.max_bytes,
                rules.max_bytes != self.rules.max_bytes,
            ),
            (
                &mut revision.mirror_deletes,
                rules.mirror_deletes != self.rules.mirror_deletes,
            ),
            (&mut revision.keep_expired, keep != self.keep_expired),
        ] {
            if changed {
                *counter = counter
                    .checked_add(1)
                    .context("同期範囲の更新回数が上限に達した")?;
            }
        }
        self.range_revision = revision;
        self.rules = rules;
        self.keep_expired = keep;
        Ok(())
    }

    /// Both endpoints resolve from the two authenticated snapshots before
    /// scanning. At revision zero the original owners supply migration values.
    pub fn reconcile_range(&mut self, peer: Option<Features>) -> Result<()> {
        let remote = peer.and_then(|f| f.one_way);
        let Some(shared) = peer.and_then(|f| f.shared_range) else {
            // A legacy sender cannot honor a receiver's changes, and an old
            // receiver cannot apply a sender's retention choice.
            let r = self.range_revision;
            ensure!(
                if self.sends() {
                    r.keep_expired == 0
                } else {
                    r.days == 0 && r.max_bytes == 0 && r.mirror_deletes == 0
                },
                "同期範囲を両端で変更するには相手の N2K も更新する"
            );
            if !self.sends() {
                self.rules = remote.unwrap_or_default();
            }
            return self.rules.validate();
        };
        let rules = remote.context("相手の同期範囲が不正")?;
        rules.validate()?;
        let sender = self.sends();
        let rev = &mut self.range_revision;
        let other = shared.revision;
        // Equal counters can reflect offline edits. Keep the sender's
        // selection and the receiver's retention choice in that case.
        fn adopt(local: &mut u64, peer: u64, prefer_peer: bool) -> bool {
            let take = peer > *local || (peer == *local && prefer_peer);
            *local = (*local).max(peer);
            take
        }
        if adopt(&mut rev.days, other.days, !sender) {
            self.rules.days = rules.days;
        }
        if adopt(&mut rev.max_bytes, other.max_bytes, !sender) {
            self.rules.max_bytes = rules.max_bytes;
        }
        if adopt(&mut rev.mirror_deletes, other.mirror_deletes, !sender) {
            self.rules.mirror_deletes = rules.mirror_deletes;
        }
        if adopt(&mut rev.keep_expired, other.keep_expired, sender) {
            self.keep_expired = shared.keep_expired;
        }
        Ok(())
    }
    pub fn sends(&self) -> bool {
        match self.direction {
            Direction::Both => true,
            Direction::Phone => self.host,
            Direction::Pc => !self.host,
        }
    }

    pub fn receives(&self) -> bool {
        self.direction == Direction::Both || !self.sends()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    /// Local, explicit consent following a preview. Never supplied by a peer.
    #[serde(default)]
    pub free_space: bool,
    #[serde(default)]
    pub sharing: Sharing,
    pub id: String,
    pub profile: Profile,
    pub scope: Scope,
    pub enabled: bool,
    #[serde(default)]
    pub gitignore: bool,
    #[serde(default)]
    pub exclude_git: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    policy_version: Option<PolicyVersion>,
    pub devices: Vec<Binding>,
    /// A user who unpairs a PC must not be silently paired again by a phone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_peers: Vec<String>,
}

impl Target {
    pub fn restrict_routes(&mut self, peer: &str, restricted: bool) {
        for b in &mut self.devices {
            if let Some(via) = &mut b.via
                && via.peer == peer
            {
                via.restricted = restricted;
            }
        }
    }

    pub fn create(platform: &Platform, profile: Profile) -> Result<Self> {
        profile.validate_path(platform)?;
        let scope = profile.scope()?;
        Ok(Self {
            id: random_hex(16)?,
            sharing: Sharing::Files,
            free_space: false,
            profile,
            scope,
            enabled: true,
            gitignore: false,
            exclude_git: false,
            policy_version: None,
            devices: vec![],
            blocked_peers: vec![],
        })
    }

    pub fn clipboard(platform: &Platform, clip: Clipboard) -> Result<Self> {
        clip.validate()?;
        let mut profile = Profile::new(platform);
        profile.root.clear();
        Ok(Self {
            id: random_hex(16)?,
            profile,
            sharing: Sharing::Clipboard(clip),
            free_space: false,
            scope: Scope {
                directory: true,
                resolved: PathBuf::new(),
            },
            enabled: true,
            gitignore: false,
            exclude_git: false,
            policy_version: None,
            devices: vec![],
            blocked_peers: vec![],
        })
    }

    pub fn validate(&self, platform: &Platform) -> Result<()> {
        self.sharing.validate()?;
        if self.sharing.is_clipboard() {
            ensure!(
                self.profile.root.as_os_str().is_empty()
                    && self.profile.tree_uri.is_none()
                    && self.profile.selected.is_none(),
                "クリップボードにはパスを指定できない"
            );
            return Ok(());
        }
        #[cfg(target_os = "ios")]
        if self.profile.tree_uri.is_some() {
            ensure!(
                self.sharing.is_backup() && self.devices.iter().all(Binding::sends),
                "写真ライブラリはバックアップ元にのみ指定できる"
            );
        }
        self.profile.validate_path(platform)?;
        ensure!(
            self.profile.scope()? == self.scope,
            "同期対象の種類または参照先が変わった。登録し直す"
        );
        Ok(())
    }

    pub fn label(&self) -> String {
        if self.sharing.is_clipboard() {
            return "クリップボード".into();
        }
        self.profile.label()
    }
    pub fn directory(&self) -> bool {
        self.scope.directory && self.profile.selected.is_none()
    }

    pub fn features(&self, instant: bool) -> Features {
        Features {
            capabilities: Some(Capabilities::LOCAL),
            extensions: true,
            sharing: match self.sharing {
                // Privacy filters are local. Only exchange transfer preferences.
                Sharing::Clipboard(c) => Sharing::Clipboard(Clipboard {
                    exclude_private: false,
                    filters: 0,
                    ..c
                }),
                other => other,
            },
            one_way: Some(SendRules::default()),
            shared_range: None,
            delta: true,
            manual_delta: true,
            window_delta: true,
            fast_sync: 1,
            gitignore: self.gitignore,
            instant: instant || self.sharing.is_clipboard(),
            policy: Some(self.policy()),
        }
    }

    pub fn resume_features(&self, instant: bool, binding: &Binding) -> Features {
        let mut features = self.features(instant);
        if self.sharing.normal()
            && self.directory()
            && binding.direction != Direction::Both
            && binding.via.is_none()
        {
            features.one_way = Some(binding.rules);
            features.shared_range = Some(SharedRange {
                revision: binding.range_revision,
                keep_expired: binding.keep_expired,
            });
        }
        features
    }

    pub fn policy(&self) -> SyncPolicy {
        SyncPolicy {
            exclude_git: self.exclude_git,
            version: self.policy_version.unwrap_or_else(|| self.local_version(0)),
        }
    }

    fn local_version(&self, revision: u64) -> PolicyVersion {
        let mut origin = [0; 16];
        origin.copy_from_slice(&blake3::hash(self.id.as_bytes()).as_bytes()[..16]);
        PolicyVersion { origin, revision }
    }

    pub fn revise_policy(&mut self) -> Result<()> {
        let next = self
            .policy()
            .version
            .revision
            .checked_add(1)
            .context("除外設定の更新回数が上限に達した")?;
        self.policy_version = Some(self.local_version(next));
        Ok(())
    }

    pub fn set_policy(&mut self, gitignore: bool, policy: SyncPolicy) {
        self.gitignore = gitignore;
        self.exclude_git = policy.exclude_git;
        self.policy_version = Some(policy.version);
    }

    /// A phone forwarding an existing item uses its upstream settings.
    /// An introduced computer never becomes a second configuration owner.
    pub fn upstream(&self) -> Option<&Binding> {
        self.devices
            .iter()
            .find(|b| b.via.is_none() && b.source == Some(false))
            .or_else(|| {
                self.devices.iter().find(|b| {
                    b.via.as_ref().is_some_and(|via| {
                        !via.has_local_source(self) && via.last_source.or(b.source) == Some(false)
                    })
                })
            })
    }

    /// A single native file is watched and opened through its parent.
    /// A selected filename on a directory or a SAF tree stays scoped to it.
    pub fn folder(&self) -> Result<(&Path, Option<&str>)> {
        if self.scope.directory {
            return Ok((&self.profile.root, self.profile.selected.as_deref()));
        }
        let file = &self.profile.root;
        let parent = file.parent().context("ファイルの保存先が見つからない")?;
        let name = file
            .file_name()
            .and_then(|s| s.to_str())
            .context("ファイル名が無効")?;
        Ok((parent, Some(name)))
    }

    /// Local path for overlap checks only. An Android document tree must
    /// always be read and written via its persisted URI grant.
    pub fn location(&self) -> Result<PathBuf> {
        #[cfg(target_os = "android")]
        if let Some(uri) = &self.profile.tree_uri {
            return crate::platform::tree_path(uri);
        }
        Ok(self.scope.resolved.clone())
    }

    /// Compare the actual selected entry. Different single files may share
    /// one native parent or persisted tree without sharing an authorization.
    fn comparison_path(path: &Path) -> PathBuf {
        if cfg!(target_vendor = "apple") {
            PathBuf::from(n2k_sync::file_name_key(&path.to_string_lossy()))
        } else if cfg!(any(target_os = "android", windows)) {
            PathBuf::from(path.to_string_lossy().to_lowercase())
        } else {
            path.to_owned()
        }
    }

    fn selected_path(&self) -> Result<PathBuf> {
        let mut path = self.location()?;
        if let Some(name) = &self.profile.selected {
            path.push(name);
        }
        Ok(Self::comparison_path(&path))
    }

    #[cfg(any(target_os = "android", target_os = "ios", test))]
    pub fn contains_folder(&self, path: &Path) -> Result<bool> {
        // Clipboard registrations have no filesystem root. The empty
        // placeholder would otherwise be a prefix of every inbox path.
        Ok(!self.sharing.is_clipboard()
            && self.directory()
            && Self::comparison_path(path).starts_with(self.selected_path()?))
    }

    /// Never replace a working registration with a destination where the
    /// selected filename is already a directory, a link or an alias.
    pub fn validate_destination_file(&self) -> Result<()> {
        let Some(name) = self.profile.selected.as_deref() else {
            return Ok(());
        };
        #[cfg(target_os = "android")]
        if let Some(uri) = self.profile.tree_uri.as_deref() {
            return crate::platform::validate_document_file(uri, name);
        }
        n2k_sync::validate_destination_file(&self.profile.root, name)
    }

    pub fn limit_to(&mut self, name: &str) -> Result<()> {
        n2k_sync::validate_file_name(name)?;
        if self.directory() {
            ensure!(
                self.devices.is_empty(),
                "すでにフォルダー全体を同期している。ファイル専用の保存先を選択する"
            );
            self.profile.selected = Some(name.to_owned());
        }
        ensure!(
            self.label() == name,
            "ファイル名が一致しない。同名ファイルか新しい保存先を選択する"
        );
        Ok(())
    }
    pub fn binding(&self, peer: &str) -> Option<&Binding> {
        self.devices.iter().find(|b| b.peer == peer)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Totals {
    #[serde(default)]
    pub released: u64,
    #[serde(default)]
    pub protected_reason: Option<String>,
    #[serde(default)]
    pub deleted: u64,
    #[serde(default)]
    pub protected: u64,
    #[serde(default)]
    pub excluded: bool,
    pub sent: u64,
    pub received: u64,
    pub sent_bytes: u64,
    pub received_bytes: u64,
    pub reused: u64,
    pub skipped: u64,
    pub folders: u64,
    pub conflicts: u64,
    pub copies: Vec<String>,
}

impl From<n2k_sync::Summary> for Totals {
    fn from(value: n2k_sync::Summary) -> Self {
        Self {
            released: 0,
            protected_reason: None,
            deleted: 0,
            protected: 0,
            excluded: value.excluded,
            sent: value.sent_files,
            received: value.received_files,
            sent_bytes: value.sent_bytes,
            received_bytes: value.received_bytes,
            reused: value.reused_bytes,
            skipped: value.skipped_files,
            folders: value.created_dirs,
            conflicts: value.conflicts,
            copies: value.conflict_paths,
        }
    }
}

impl Totals {
    pub fn bytes(&self) -> u64 {
        self.sent_bytes.saturating_add(self.received_bytes)
    }

    pub fn caption(&self) -> String {
        if self.excluded {
            "対象全体を除外".into()
        } else if self.released > 0 || self.protected_reason.is_some() {
            format!(
                "送信 {}件　解放 {}件（{}）　保護 {}件",
                self.sent,
                self.deleted,
                bytes(self.released),
                self.protected
            )
        } else if self.deleted + self.protected > 0 {
            format!(
                "受信 {} 件　削除 {} 件　保護 {} 件",
                self.received, self.deleted, self.protected
            )
        } else if self.sent + self.received == 0 && self.folders == 0 && self.conflicts == 0 {
            "変更なし".into()
        } else {
            format!("送信 {} 件　受信 {} 件", self.sent, self.received)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    #[serde(default)]
    pub backup: bool,
    pub at: String,
    pub profile: Profile,
    pub peer: String,
    pub duration_ms: u64,
    pub totals: Totals,
    pub error: Option<String>,
}

impl Entry {
    pub fn time() -> String {
        let local = OffsetDateTime::now_local();
        let suffix = if local.is_err() { " UTC" } else { "" };
        let now = local.unwrap_or_else(|_| OffsetDateTime::now_utc());
        format!(
            "{:04}/{:02}/{:02} {:02}:{:02}{}",
            now.year(),
            u8::from(now.month()),
            now.day(),
            now.hour(),
            now.minute(),
            suffix
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub default_route: RoutePolicy,
    #[serde(default)]
    pub routes: std::collections::BTreeMap<String, RoutePolicy>,
    pub name: String,
    pub wifi_only: bool,
    #[serde(default)]
    pub theme: Theme,
    #[serde(default = "yes")]
    pub resident: bool,
    #[serde(default)]
    pub notifications: Notifications,
    #[serde(default = "yes")]
    pub auto_copy: bool,
    #[serde(default = "interval")]
    pub interval: u64,
    #[serde(default)]
    pub instant: bool,
    #[serde(default)]
    pub targets: Vec<Target>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last: Option<Profile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    trusted: Vec<Trust>,
    #[serde(default)]
    pub migrated: bool,
    pub history: Vec<Entry>,
}

fn yes() -> bool {
    true
}
fn interval() -> u64 {
    30
}

impl Settings {
    /// Check new and changed registrations, not old settings at startup.
    /// Overlapping roots can feed a received copy back into a second target
    /// at a different depth and create ever deeper copies on the next pass.
    pub fn check_destination(&self, candidate: &Target, replacing: Option<&str>) -> Result<()> {
        if candidate.sharing.is_clipboard() {
            return Ok(());
        }
        let path = candidate.selected_path()?;
        for other in &self.targets {
            if other.sharing.is_clipboard() || replacing == Some(other.id.as_str()) {
                continue;
            }
            let other_path = other.selected_path()?;
            ensure!(
                !path.starts_with(&other_path) && !other_path.starts_with(&path),
                "「{}」の同期範囲と重なる。別の保存先を選ぶか、その項目から機器を追加する",
                other.label()
            );
        }
        Ok(())
    }

    pub fn target(&self, id: &str) -> Result<&Target> {
        self.targets
            .iter()
            .find(|t| t.id == id)
            .context("対象が見つからない")
    }

    pub fn target_mut(&mut self, id: &str) -> Result<&mut Target> {
        self.targets
            .iter_mut()
            .find(|t| t.id == id)
            .context("対象が見つからない")
    }

    pub fn load(platform: &Platform) -> Result<Self> {
        let file = match StateDir::open(&platform.state)?.settings()? {
            Some(file) => file,
            None => {
                return Ok(Self {
                    default_route: RoutePolicy::default(),
                    routes: Default::default(),
                    name: platform.device.chars().take(32).collect(),
                    wifi_only: false,
                    theme: Theme::Auto,
                    resident: true,
                    notifications: Notifications::default(),
                    auto_copy: true,
                    interval: interval(),
                    instant: false,
                    targets: Vec::new(),
                    last: None,
                    migrated: false,
                    trusted: Vec::new(),
                    history: Vec::new(),
                });
            }
        };
        let len = file.metadata()?.len();
        ensure!(len <= 16 * 1024 * 1024, "設定ファイルが大きすぎる");
        let mut encoded = Zeroizing::new(Vec::with_capacity(len as usize + 1));
        file.take(len + 1).read_to_end(&mut encoded)?;
        ensure!(
            encoded.len() as u64 == len,
            "読み込み中に設定ファイルが変更された"
        );
        let mut settings: Self = serde_json::from_slice(&encoded)
            .context("設定を読み込めない。settings.json の内容を確認")?;
        drop(encoded);
        // v1 had no reciprocal target IDs. Preserve local selections, but
        // never infer authority to expose a folder to a newly paired peer.
        if let Some(last) = settings.last.take() {
            let mut profiles = vec![last.clone()];
            for entry in settings.trusted.drain(..) {
                if let Some(scope) = entry.scope {
                    let mut old = last.clone();
                    old.root = entry.root;
                    old.tree_uri = scope
                        .resolved
                        .to_str()
                        .filter(|v| v.starts_with("content://"))
                        .map(str::to_owned);
                    old.direction = entry.direction;
                    if old.scope().ok().as_ref() == Some(&scope) {
                        profiles.push(old);
                    }
                }
            }
            for profile in profiles {
                if let Ok(target) = Target::create(platform, profile)
                    && !settings.targets.iter().any(|t| t.scope == target.scope)
                {
                    settings.targets.push(target);
                }
            }
            settings.migrated = true;
        }
        // Through 0.3 the listener chose direction and enabling either
        // endpoint's rules also excluded .git. Preserve that effective
        // policy once. New registrations keep the two switches independent.
        for t in &mut settings.targets {
            // Up to 0.3 an item could be saved before pairing a device.
            // A new filter edit always writes a policy revision, including
            // edits made after removing the last peer.
            if t.devices.is_empty() && t.policy_version.is_none() {
                t.exclude_git |= t.gitignore;
            }
            for b in &mut t.devices {
                if b.source.is_none() {
                    b.source = Some(if b.direction == Direction::Both {
                        b.host
                    } else {
                        b.sends()
                    });
                    t.gitignore |= b.remote_features.is_some_and(|remote| remote.gitignore);
                    t.exclude_git |= t.gitignore;
                }
            }
        }
        #[cfg(target_os = "ios")]
        crate::platform::restore(&mut settings, platform)?;
        settings.interval = settings.interval.clamp(10, 3600);
        settings.validate()?;
        Ok(settings)
    }

    pub fn save(&self, state: &Path) -> Result<()> {
        self.stage(state)?.persist(state.join("settings.json"))?;
        Ok(())
    }

    /// Flush a candidate configuration without replacing the last good file.
    /// Dropping the handle abandons an interrupted enrollment.
    pub fn stage(&self, state: &Path) -> Result<NamedTempFile> {
        self.validate()?;
        let directory = StateDir::open(state)?;
        directory.settings()?;
        let mut tmp = directory.temporary()?;
        let bytes = Zeroizing::new(serde_json::to_vec_pretty(self)?);
        ensure!(bytes.len() <= 16 * 1024 * 1024, "設定ファイルが大きすぎる");
        tmp.write_all(&bytes)?;
        tmp.as_file().sync_all()?;
        Ok(tmp)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.name.trim().is_empty()
                && self.name.len() <= 128
                && !self.name.chars().any(char::is_control),
            "端末名を 1〜32 文字で入力する"
        );
        ensure!(self.name.chars().count() <= 32, "端末名は 32 文字まで");
        ensure!((10..=3600).contains(&self.interval), "同期間隔を確認する");
        let valid_id = |s: &str, len| {
            s.len() == len
                && s.bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        };
        self.default_route.validate()?;
        for (id, policy) in &self.routes {
            ensure!(valid_id(id, 64), "経路設定の端末 ID が無効");
            policy.validate()?;
        }
        let mut clips = std::collections::HashSet::new();
        let mut targets = std::collections::HashSet::new();
        let mut links = std::collections::HashSet::new();
        for t in &self.targets {
            ensure!(
                valid_id(&t.id, 32) && targets.insert(&t.id),
                "同期対象の識別子が不正または重複している"
            );
            ensure!(
                t.blocked_peers.iter().all(|peer| valid_id(peer, 64)),
                "登録解除した機器の識別子が無効"
            );
            if let Some(file) = &t.profile.selected {
                ensure!(t.scope.directory, "ファイル専用の保存先が無効");
                n2k_sync::validate_file_name(file)?;
            }
            t.sharing.validate()?;
            ensure!(
                !t.free_space || (t.sharing.is_backup() && t.devices.iter().all(Binding::sends)),
                "送信側のみ容量を解放できる"
            );
            if t.sharing.is_clipboard() {
                ensure!(
                    t.profile.root.as_os_str().is_empty()
                        && t.profile.tree_uri.is_none()
                        && t.profile.selected.is_none()
                        && t.devices.len() <= 1,
                    "クリップボードの登録内容が無効"
                );
            }
            let mut devices = std::collections::HashSet::new();
            for b in &t.devices {
                b.rules.validate()?;
                if !t.sharing.normal() {
                    ensure!(
                        b.via.is_none() && !b.rules.active(),
                        "追加機能には通常同期の削除や中継を適用できない"
                    );
                    if t.sharing.is_backup() {
                        ensure!(
                            b.direction != Direction::Both
                                && b.source == Some(b.sends())
                                && (b.sends() || t.devices.len() == 1),
                            "バックアップは一方向のみ"
                        );
                    } else {
                        ensure!(
                            clips.insert(&b.peer) && b.direction == Direction::Both,
                            "クリップボードは同じ機器に複数登録できない"
                        );
                    }
                }
                ensure!(
                    !b.rules.active()
                        || (t.directory() && b.direction != Direction::Both && b.via.is_none()),
                    "日数・容量・削除は片方向のフォルダー同期でのみ指定できる"
                );
                ensure!(
                    valid_id(&b.peer, 64)
                        && valid_id(&b.remote, 32)
                        && valid_id(&b.grant, 32)
                        && devices.insert(&b.peer)
                        && links.insert((&b.peer, &b.remote)),
                    "機器の登録情報が不正または重複している"
                );
                ensure!(
                    b.link != Link::Lan || b.port >= 1024,
                    "LAN の同期ポートが無効"
                );
                ensure!(
                    b.direction == Direction::Both
                        || (b.source.is_none_or(|source| source == b.sends()) && b.prefer_source),
                    "一方向の同期では送信する端末を優先する"
                );
                if let Some(via) = &b.via {
                    ensure!(
                        !b.mobile
                            && b.link == Link::Lan
                            && b.source == Some(b.host)
                            && !t.blocked_peers.contains(&b.peer)
                            && valid_id(&via.peer, 64)
                            && valid_id(&via.grant, 32)
                            && via.peer != b.peer,
                        "直接接続の登録内容が無効"
                    );
                }
            }
        }
        Ok(())
    }

    pub fn record(&mut self, mut entry: Entry) {
        // Keep the full details in the completion screen. Limit persistent
        // history so a very large conflict list cannot fill the settings file.
        entry.totals.copies.truncate(16);
        self.history.insert(0, entry);
        self.history.truncate(100);
    }
}

pub fn bytes(n: u64) -> String {
    if n < 1024 {
        return format!("{n} B");
    }
    let mut value = n as f64 / 1024.;
    for unit in ["KiB", "MiB", "GiB", "TiB", "PiB"] {
        if value < 1024. || unit == "PiB" {
            return if value >= 100. {
                format!("{value:.0} {unit}")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.;
    }
    unreachable!()
}

pub fn speed(n: u64, elapsed_ms: u64) -> String {
    if n == 0 || elapsed_ms == 0 {
        return "—".into();
    }
    let rate = (n as f64 * 1000. / elapsed_ms as f64) as u64;
    format!("{}/s", bytes(rate))
}
