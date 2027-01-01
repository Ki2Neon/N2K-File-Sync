//! A new grant between pinned peers still requires an explicit action at
//! both ends. Neither an idle sync listener nor an old item can grant access.
use super::*;

pub(in crate::service) struct Known {
    pub(in crate::service) binding: Binding,
    candidates: Vec<Binding>,
    source: Option<PairTarget>,
    proposal: Option<Proposal>,
    next_hint: Instant,
    pub(super) review_until: Option<Instant>,
}

impl Known {
    pub(super) fn notice(&self, expires: Instant) -> Option<(Proposal, u16)> {
        self.source.as_ref()?;
        let seconds = expires.saturating_duration_since(Instant::now()).as_secs();
        if seconds == 0 {
            return None;
        }
        Some((self.proposal.clone()?, seconds as u16))
    }

    pub(in crate::service) fn hint(
        &mut self,
        prefs: &Settings,
        subscriptions: &lan::Subscriptions,
        now: Instant,
    ) -> Option<String> {
        if self.source.is_none() || now < self.next_hint || !prefs.resident {
            return None;
        }
        let grant = self
            .candidates
            .iter()
            .find(|b| {
                b.host
                    && prefs.route(b).lan()
                    && subscriptions.has_subscriber(&b.grant)
                    && prefs
                        .targets
                        .iter()
                        .filter(|t| t.enabled)
                        .filter_map(|t| t.binding(&b.peer))
                        .any(|current| {
                            current.host
                                && current.available()
                                && current.grant == b.grant
                                && current.via == b.via
                        })
            })?
            .grant
            .clone();
        self.next_hint = now + SECOND * 8;
        Some(grant)
    }

    pub(super) fn live(prefs: &Settings, expected: &Binding) -> bool {
        prefs
            .targets
            .iter()
            .filter_map(|t| t.binding(&expected.peer))
            .any(|b| {
                b.grant == expected.grant
                    && b.host == expected.host
                    && b.via == expected.via
                    && !b.via.as_ref().is_some_and(|v| v.restricted)
            })
    }

    pub(super) fn authorized(&self, prefs: &Settings) -> bool {
        Self::live(prefs, &self.binding)
    }

    pub(in crate::service) fn candidates(&self) -> impl Iterator<Item = &Binding> {
        self.candidates.iter()
    }
}

impl Inner {
    pub(in crate::service) fn awaiting(
        &self,
        peer: &str,
        host: bool,
        transport: Link,
    ) -> Option<&Binding> {
        let pair = self.pair.as_ref()?;
        let known = pair.known.as_ref()?;
        if pair.expires <= Instant::now() || pair.busy || known.binding.peer != peer {
            return None;
        }
        known.candidates().find(|b| {
            b.host == host
                && Known::live(&self.prefs, b)
                && match transport {
                    Link::Usb => self.prefs.usb(b),
                    Link::Lan => self.prefs.route(b).lan(),
                }
        })
    }
}

impl Engine {
    pub fn attach_item(self: &Arc<Self>, peer: &str, source: Option<PairTarget>) -> Result<()> {
        self.start_known(peer, source, None)
    }

    pub(super) fn start_known(
        self: &Arc<Self>,
        peer: &str,
        mut source: Option<PairTarget>,
        answer: Option<(Proposal, String)>,
    ) -> Result<()> {
        let prefs = self.settings();
        if let Some(t) = &mut source {
            ensure!(
                t.source && t.item.enabled && t.item.binding(peer).is_none(),
                "追加する機器を選び直す"
            );
            t.finalize_selection()?;
            t.item.validate(&self.live_platform()?)?;
            if t.item.sharing.is_clipboard() {
                ensure!(
                    !prefs
                        .targets
                        .iter()
                        .any(|item| item.sharing.is_clipboard() && item.binding(peer).is_some()),
                    "この機器のクリップボードは登録済み"
                );
            }
        }
        // Grants are revoked independently at each end. A new item may use
        // any remaining common grant for this exact pinned identity, never
        // a name or IP match. The selected grant is checked again on commit.
        let mut candidates: Vec<_> = prefs
            .targets
            .iter()
            .filter_map(|t| t.binding(peer))
            .filter(|b| {
                !b.via.as_ref().is_some_and(|v| v.restricted)
                    && source.as_ref().is_none_or(|t| {
                        b.remote_features
                            .and_then(|f| f.capabilities)
                            .is_none_or(|c| c.supports(t.item.sharing))
                    })
                    && answer
                        .as_ref()
                        .is_none_or(|(_, grant)| b.grant == *grant && b.available())
                    && (prefs.route(b).lan() || prefs.usb(b))
            })
            .cloned()
            .collect();
        candidates.sort_by(|a, b| (a.via.is_some(), &a.grant).cmp(&(b.via.is_some(), &b.grant)));
        let b = candidates
            .first()
            .context("登録した機器と通信経路を確認する")?
            .clone();
        let prompt = if source.is_some() {
            "登録依頼を確認するか、「受け取る」でこの端末を選ぶ"
        } else {
            "共有する項目とこの端末を選ぶ"
        };
        let review_until = answer.as_ref().map(|_| Instant::now() + SECOND * 15);
        let proposal = source
            .as_ref()
            .map(Proposal::new)
            .transpose()?
            .or_else(|| answer.map(|(p, _)| p));
        let message = if source.is_none() && proposal.is_some() {
            format!("{} の登録依頼を確認中", b.name)
        } else {
            format!("{} で{prompt}", b.name)
        };
        let control = self.begin(None, PairView::Joining(message))?;
        let sending = source.is_some();
        {
            let mut data = self.inner();
            let pair = data
                .pair
                .as_mut()
                .filter(|p| p.control.same(&control))
                .context("登録を中止した")?;
            pair.known = Some(Known {
                binding: b.clone(),
                candidates: candidates.clone(),
                source,
                proposal,
                next_hint: Instant::now(),
                review_until,
            });
            data.status.registrations.retain(|r| r.peer() != peer);
            data.last_usb_check = None;
            self.publish();
        }
        if candidates.iter().any(|b| !b.host) {
            let engine = self.clone();
            thread::spawn(move || {
                // With registrations in both roles, give one side a head
                // start so both listeners don't accept at the same time.
                if candidates.iter().any(|b| b.host) && engine.id > b.peer {
                    thread::sleep(SECOND);
                }
                while control.check().is_ok() {
                    let prefs = engine.settings();
                    for b in candidates
                        .iter()
                        .filter(|b| !b.host && Known::live(&prefs, b))
                    {
                        if control.check().is_err() {
                            return;
                        }
                        #[cfg(target_os = "android")]
                        if prefs.usb(b)
                            && engine.live_platform().is_ok_and(|p| p.usb)
                            && let Ok(mut stream) = control.open_usb()
                            && let Ok(pending) = {
                                if prefs.route(b).lan() {
                                    stream.first_response_timeout(Duration::from_secs(6));
                                }
                                engine.connect_peer(stream, Link::Usb, &b.peer, &control)
                            }
                            && engine.request_known(pending, b, None, &control, sending)
                        {
                            return;
                        }
                        if prefs.route(b).lan() {
                            let endpoints = lan::parse(&b.address, b.port)
                                .into_iter()
                                .filter(|a| b.via.is_none() || lan::on_link(*a.ip()))
                                .collect::<Vec<_>>();
                            if let Ok((pending, addr)) =
                                engine.dial(&endpoints, b.port, &b.peer, prefs.wifi_only, &control)
                                && (b.via.is_none() || lan::on_link(*addr.ip()))
                                && engine.request_known(pending, b, Some(addr), &control, sending)
                            {
                                return;
                            }
                        }
                    }
                    thread::sleep(SECOND);
                }
            });
        }
        Ok(())
    }

    fn request_known<S: Read + Write>(
        &self,
        pending: n2k_secure::PendingSession<S>,
        b: &Binding,
        addr: Option<SocketAddrV4>,
        control: &Control,
        sending: bool,
    ) -> bool {
        let Ok(mut session) = pending.authenticate(&b.peer) else {
            return false;
        };
        let registration = {
            let data = self.inner();
            let Some(pair) = data
                .pair
                .as_ref()
                .filter(|p| p.control.same(control) && !p.busy)
            else {
                return false;
            };
            let Some(known) = &pair.known else {
                return false;
            };
            if sending {
                known.notice(pair.expires)
            } else {
                // A banner review is bound to that particular request. An
                // explicit manual receive also works with older senders.
                known.proposal.clone().map(|p| (p, 0))
            }
        };
        if send(
            &mut session,
            &protocol::Hello::Add {
                grant: b.grant.clone(),
                source: sending,
                registration,
            },
        )
        .is_err()
            || !matches!(read::<_, bool>(&mut session), Ok(true))
        {
            return false;
        }
        let result = (|| -> Result<()> {
            let source = {
                let mut data = self.inner();
                let pair = data
                    .pair
                    .as_mut()
                    .filter(|p| p.control.same(control))
                    .context("登録を中止した")?;
                pair.busy = true;
                let k = pair.known.as_mut().context("許可がない")?;
                k.binding = b.clone();
                k.source.take()
            };
            self.exchange_known(&mut session, source, b, addr, control)
        })();
        if let Err(e) = result {
            self.fail_pair(control, format!("{e:#}"));
        }
        true
    }

    pub(in crate::service) fn host_known<S: Read + Write>(
        &self,
        session: &mut Session<S>,
        addr: Option<SocketAddrV4>,
        control: &Control,
        grant: &str,
        sending: bool,
        registration: Option<(Proposal, u16)>,
    ) -> Result<()> {
        let (b, source) = {
            let mut data = self.inner();
            let link = if addr.is_some() { Link::Lan } else { Link::Usb };
            let Some(b) = data
                .awaiting(&session.peer().id, true, link)
                .and_then(|_| {
                    data.pair.as_ref()?.known.as_ref()?.candidates().find(|b| {
                        b.host
                            && b.grant == grant
                            && Known::live(&data.prefs, b)
                            && data.prefs.permits(b, addr.map(|a| *a.ip()))
                            && (b.via.is_none() || addr.is_some_and(|a| lan::on_link(*a.ip())))
                    })
                })
                .cloned()
            else {
                drop(data);
                if sending
                    && let Some(request) = registration
                    && self.registration_notice(&session.peer().id, true, grant, addr, request)
                {
                    control.authorize()?;
                }
                return send(session, &false);
            };
            let pair = data.pair.as_mut().unwrap();
            let k = pair.known.as_mut().unwrap();
            let received = registration.as_ref().map(|(p, _)| p);
            let (answer, request) = if sending {
                (k.proposal.as_ref(), received)
            } else {
                (received, k.proposal.as_ref())
            };
            if k.source.is_some() == sending || (answer.is_some() && answer != request) {
                drop(data);
                return send(session, &false);
            }
            control.authorize()?;
            pair.busy = true;
            if !pair.control.same(control) {
                pair.control.cancel();
            }
            pair.control = control.clone();
            k.binding = b.clone();
            let source = k.source.take();
            #[cfg(not(target_os = "android"))]
            {
                data.usb_host.deadline = None;
            }
            (b, source)
        };
        let result = send(session, &true)
            .and_then(|_| self.exchange_known(session, source, &b, addr, control));
        if let Err(e) = &result {
            self.fail_pair(control, format!("{e:#}"));
        }
        result
    }

    fn exchange_known<S: Read + Write>(
        &self,
        session: &mut Session<S>,
        source: Option<PairTarget>,
        b: &Binding,
        addr: Option<SocketAddrV4>,
        control: &Control,
    ) -> Result<()> {
        control.check()?;
        control.timeout(180)?;
        let route = Route {
            host: b.host,
            qr: b.mobile || platform::MOBILE,
            addr,
            usb_key: b.usb_key.clone(),
        };
        match source {
            Some(local) => self.send_offer(session, local, route, control),
            None => {
                let offer = read(session)?;
                self.accept_offer(session, offer, None, route, control)
            }
        }
    }
}
