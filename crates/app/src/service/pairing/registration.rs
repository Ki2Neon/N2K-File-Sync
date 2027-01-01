//! A new item on a pinned link is an invitation, never a grant. Only the
//! kind and a short-lived correlation ID cross the wire before review.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Item {
    File,
    Folder,
    Backup,
    Clipboard,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::service) struct Proposal {
    id: String,
    kind: Item,
}

impl Proposal {
    pub(super) fn new(t: &PairTarget) -> Result<Self> {
        let kind = if t.item.sharing.is_clipboard() {
            Item::Clipboard
        } else if t.item.sharing.is_backup() {
            Item::Backup
        } else if t.kind == Kind::File {
            Item::File
        } else {
            Item::Folder
        };
        Ok(Self {
            id: random_hex(16)?,
            kind,
        })
    }
}

#[derive(Clone)]
pub struct RegistrationRequest {
    pub(in crate::service) key: Key,
    pub name: String,
    grant: String,
    host: bool,
    addr: Option<SocketAddrV4>,
    proposal: Proposal,
    expires: Instant,
    pub(in crate::service) dismissed: bool,
}

impl RegistrationRequest {
    pub fn label(&self) -> &'static str {
        match self.proposal.kind {
            Item::File => "ファイル",
            Item::Folder => "フォルダー",
            Item::Backup => "バックアップ",
            Item::Clipboard => "クリップボード",
        }
    }

    pub fn peer(&self) -> &str {
        &self.key.1
    }

    pub(in crate::service) fn id(&self) -> &str {
        &self.proposal.id
    }

    fn valid(&self, prefs: &Settings) -> bool {
        prefs.target(&self.key.0).is_ok_and(|t| {
            t.enabled
                && t.binding(self.peer())
                    .is_some_and(|b| eligible(prefs, b, self.host, &self.grant, self.addr))
        })
    }

    fn same(&self, other: &Self) -> bool {
        self.peer() == other.peer() && self.proposal == other.proposal
    }
}

fn eligible(
    prefs: &Settings,
    b: &Binding,
    host: bool,
    grant: &str,
    addr: Option<SocketAddrV4>,
) -> bool {
    prefs.resident
        && b.host == host
        && b.available()
        && b.grant == grant
        && prefs.permits(b, addr.map(|a| *a.ip()))
        && (b.via.is_none() || addr.is_some_and(|a| lan::on_link(*a.ip())))
}

impl Inner {
    pub(in crate::service) fn prune_registrations(&mut self) -> bool {
        let now = Instant::now();
        let requests = &mut self.status.registrations;
        let count = requests.len();
        requests.retain(|r| r.expires > now && r.valid(&self.prefs));
        requests.len() != count
    }

    // Only answer an authenticated resume or USB watch for the same live
    // grant. LAN change packets carry no registration information.
    pub(in crate::service) fn outgoing_registration(
        &self,
        peer: &str,
        grant: &str,
        addr: Option<SocketAddrV4>,
    ) -> Option<(Proposal, u16)> {
        let pair = self.pair.as_ref()?;
        let known = pair.known.as_ref()?;
        let link = if addr.is_some() { Link::Lan } else { Link::Usb };
        self.awaiting(peer, true, link)?;
        known
            .candidates()
            .find(|b| b.host && b.grant == grant && Known::live(&self.prefs, b))?;
        self.prefs
            .targets
            .iter()
            .filter(|t| t.enabled)
            .filter_map(|t| t.binding(peer))
            .find(|b| eligible(&self.prefs, b, true, grant, addr))?;
        known.notice(pair.expires)
    }
}

impl Engine {
    // This entry point is only called with the identity from the established
    // TLS session. Never use a network-provided display name or location.
    pub(in crate::service) fn registration_notice(
        &self,
        peer: &str,
        host: bool,
        grant: &str,
        addr: Option<SocketAddrV4>,
        (proposal, seconds): (Proposal, u16),
    ) -> bool {
        let local = crate::data::Capabilities::LOCAL;
        if (proposal.kind == Item::Clipboard && !local.clipboard)
            || (proposal.kind == Item::Backup && !local.backup)
            || !is_hex(&proposal.id, 32)
            || seconds == 0
            || u64::from(seconds) > INVITE_LIFETIME.as_secs()
        {
            return false;
        }
        let mut data = self.inner();
        let Some((key, name)) = data
            .prefs
            .targets
            .iter()
            .filter(|t| t.enabled)
            .find_map(|t| {
                let b = t.binding(peer)?;
                eligible(&data.prefs, b, host, grant, addr)
                    .then(|| ((t.id.clone(), peer.to_owned()), b.name.clone()))
            })
        else {
            return false;
        };
        if data
            .pair
            .as_ref()
            .and_then(|p| p.known.as_ref())
            .is_some_and(|k| k.binding.peer == peer)
        {
            return true;
        }
        // A guest retries every second. Hosts advertise through a slower
        // subscription, USB watch or periodic resume. Lose stale requests
        // quickly on disconnect, even when the peer cannot send a cancel.
        let lifetime = seconds.min(if host { 6 } else { 24 });
        let mut request = RegistrationRequest {
            key,
            name,
            grant: grant.to_owned(),
            host,
            addr,
            proposal,
            expires: Instant::now() + SECOND * u32::from(lifetime),
            dismissed: false,
        };
        let requests = &mut data.status.registrations;
        if let Some(old) = requests.iter_mut().find(|r| r.peer() == peer) {
            let same = old.same(&request);
            request.dismissed = same && old.dismissed;
            *old = request;
            if same {
                return true;
            }
        } else {
            requests.push(request);
        }
        self.publish();
        true
    }

    pub(in crate::service) fn clear_host_notice(&self, peer: &str, grants: &[String]) {
        let mut data = self.inner();
        let requests = &mut data.status.registrations;
        let count = requests.len();
        requests.retain(|r| r.host || r.peer() != peer || !grants.contains(&r.grant));
        if count != requests.len() {
            self.publish();
        }
    }

    pub fn dismiss_registration(&self, request: &RegistrationRequest) {
        let mut data = self.inner();
        if let Some(r) = data
            .status
            .registrations
            .iter_mut()
            .find(|r| r.same(request))
        {
            r.dismissed = true;
            self.publish();
        }
    }

    pub fn review_registration(self: &Arc<Self>, request: &RegistrationRequest) -> Result<()> {
        let data = self.inner();
        let current = data
            .status
            .registrations()
            .find(|r| r.same(request) && r.expires > Instant::now() && r.valid(&data.prefs))
            .context("登録依頼の期限が切れた。相手にもう一度依頼してもらう")?;
        let answer = (current.proposal.clone(), current.grant.clone());
        drop(data);
        self.start_known(request.peer(), None, Some(answer))
    }
}
