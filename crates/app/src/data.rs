//! Settings and recent runs are kept in the app's private directory, separate
//! from both transferable files and the sync engine's comparison history.
use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use time::OffsetDateTime;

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
            selected: None,
            direction: Direction::Both,
            link: if platform.usb { Link::Usb } else { Link::Lan },
            address: String::new(),
            port: lan::DEFAULT_PORT,
        }
    }

    pub fn label(&self) -> String {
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
                "選択したフォルダーの場所が変わった。「フォルダーを選択」で指定し直す"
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
            !root.starts_with(&state) && !state.starts_with(&root),
            "N2K の端末鍵・設定を含む場所は選択できない"
        );
        if crate::platform::MOBILE {
            let in_inbox = platform
                .inbox
                .canonicalize()
                .is_ok_and(|p| root.starts_with(p));
            let shared = platform.shared.canonicalize()?;
            ensure!(
                in_inbox
                    || (platform.all_files
                        && root.starts_with(&shared)
                        && root != shared
                        && !root.starts_with(shared.join("Android"))),
                "標準の Sync フォルダーか、許可した共有ストレージ内の項目を選ぶ"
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
    let mut buf = vec![0; bytes];
    getrandom::fill(&mut buf).map_err(|_| anyhow::anyhow!("乱数を生成できない"))?;
    Ok(buf.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Last preferences received over the authenticated channel. None on 0.2 peers.
/// Hints used by the scheduler and UI, never a substitute for negotiation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Features {
    #[serde(default)]
    pub delta: bool,
    pub gitignore: bool,
    pub instant: bool,
}

/// A grant is for exactly this local target, peer key, peer target, role,
/// transport and direction. Discovery hints are never authorization.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub peer: String,
    pub name: String,
    pub mobile: bool,
    pub remote: String,
    pub grant: String,
    pub host: bool,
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
    pub fn sends(&self) -> bool {
        match self.direction {
            Direction::Both => true,
            Direction::Phone => self.host,
            Direction::Pc => !self.host,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub id: String,
    pub profile: Profile,
    pub scope: Scope,
    pub enabled: bool,
    #[serde(default)]
    pub gitignore: bool,
    pub devices: Vec<Binding>,
}

impl Target {
    pub fn create(platform: &Platform, profile: Profile) -> Result<Self> {
        profile.validate_path(platform)?;
        let scope = profile.scope()?;
        Ok(Self {
            id: random_hex(16)?,
            profile,
            scope,
            enabled: true,
            gitignore: false,
            devices: vec![],
        })
    }

    pub fn validate(&self, platform: &Platform) -> Result<()> {
        self.profile.validate_path(platform)?;
        ensure!(
            self.profile.scope()? == self.scope,
            "同期対象の種類または参照先が変わった。登録し直す"
        );
        Ok(())
    }

    pub fn label(&self) -> String {
        self.profile.label()
    }
    pub fn directory(&self) -> bool {
        self.scope.directory && self.profile.selected.is_none()
    }

    pub fn features(&self, instant: bool) -> Features {
        Features {
            delta: true,
            gitignore: self.gitignore,
            instant,
        }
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
        if cfg!(any(target_os = "android", windows)) {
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

    pub fn contains_folder(&self, path: &Path) -> Result<bool> {
        Ok(self.directory() && Self::comparison_path(path).starts_with(self.selected_path()?))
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
            ".gitignore で対象全体を除外".into()
        } else if self.sent + self.received == 0 && self.folders == 0 && self.conflicts == 0 {
            "変更なし".into()
        } else {
            format!("送信 {} 件　受信 {} 件", self.sent, self.received)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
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
    pub name: String,
    pub wifi_only: bool,
    #[serde(default)]
    pub theme: Theme,
    #[serde(default = "yes")]
    pub resident: bool,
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
        let path = candidate.selected_path()?;
        for other in &self.targets {
            if replacing == Some(other.id.as_str()) {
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
        let path = platform.state.join("settings.json");
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    name: platform.device.chars().take(32).collect(),
                    wifi_only: false,
                    theme: Theme::Auto,
                    resident: true,
                    interval: interval(),
                    instant: false,
                    targets: Vec::new(),
                    last: None,
                    migrated: false,
                    trusted: Vec::new(),
                    history: Vec::new(),
                });
            }
            Err(e) => return Err(e.into()),
        };
        ensure!(
            file.metadata()?.len() <= 16 * 1024 * 1024,
            "設定ファイルが大きすぎる"
        );
        let mut settings: Self = serde_json::from_reader(file)
            .context("設定を読み込めない。settings.json の内容を確認")?;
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
        let mut tmp = NamedTempFile::new_in(state)?;
        let bytes = serde_json::to_vec_pretty(self)?;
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
        let mut targets = std::collections::HashSet::new();
        let mut links = std::collections::HashSet::new();
        for t in &self.targets {
            ensure!(
                valid_id(&t.id, 32) && targets.insert(&t.id),
                "同期対象の識別子が不正または重複している"
            );
            if let Some(file) = &t.profile.selected {
                ensure!(t.scope.directory, "ファイル専用の保存先が無効");
                n2k_sync::validate_file_name(file)?;
            }
            let mut devices = std::collections::HashSet::new();
            for b in &t.devices {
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
