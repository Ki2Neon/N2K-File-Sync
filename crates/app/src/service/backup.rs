use super::*;
use n2k_secure::Session;
use n2k_sync::archive::{Archive, Scan};
use protocol::{read, send};
use std::time::SystemTime;

#[derive(Default, Clone, Debug, PartialEq)]
pub struct Preview {
    pub count: u64,
    pub bytes: u64,
}

impl Schedule {
    fn verified_backup(&self, key: &Key, root: Option<[u8; 32]>) -> bool {
        self.backup_proofs
            .get(key)
            .is_some_and(|(at, id)| at.elapsed() < presence::TTL && Some(*id) == root)
    }
}

impl Engine {
    fn backup_root(&self, t: &Target) -> Result<Archive> {
        t.validate(&self.live_platform()?)?;
        ensure!(t.sharing.is_backup(), "バックアップ項目を選ぶ");
        Archive::open(
            &index::inventory_options(t, &self.platform),
            index::tree(&t.profile)?,
            t.profile.selected.as_deref(),
        )
    }

    pub fn preview(&self, t: &Target) -> Result<Preview> {
        let Sharing::Backup(days) = t.sharing else {
            bail!("保持期間が未指定")
        };
        let now = SystemTime::now();
        let mut preview = Preview::default();
        self.backup_root(t)?.scan(
            &AtomicBool::new(false),
            Scan::Preview,
            |_, _| true,
            |_, file| {
                if let Some(file) = file
                    && file.due(now, days)
                {
                    preview.count += 1;
                    preview.bytes = preview.bytes.saturating_add(file.size);
                }
                Ok(())
            },
        )?;
        Ok(preview)
    }

    pub fn set_backup(&self, before: &Target, days: u32, release: bool) -> Result<()> {
        Sharing::Backup(days).validate()?;
        self.edit_checked(|prefs, active| {
            ensure!(
                active.is_none_or(|key| key.0 != before.id),
                "転送完了後に設定する"
            );
            let t = prefs.target_mut(&before.id)?;
            ensure!(
                t.sharing.is_backup()
                    && t.devices.iter().all(Binding::sends)
                    && t.sharing == before.sharing
                    && t.profile == before.profile
                    && t.scope == before.scope
                    && t.devices
                        .iter()
                        .map(|b| &b.grant)
                        .eq(before.devices.iter().map(|b| &b.grant)),
                "バックアップ元または保存先が変わった。確認し直す"
            );
            t.sharing = Sharing::Backup(days);
            t.free_space = release;
            Ok(())
        })?;
        let mut data = self.inner();
        data.schedule.backup_proofs.retain(|k, _| k.0 != before.id);
        data.mark_links(Some(&before.id), None, false);
        self.publish();
        Ok(())
    }

    pub(super) fn backup<S: Read + Write>(
        &self,
        session: &mut Session<S>,
        t: &Target,
        b: &Binding,
        ctl: &Control,
        request: ScanRequest,
    ) -> Result<(Totals, [u8; 32])> {
        let Sharing::Backup(days) = t.sharing else {
            bail!("バックアップではない")
        };
        ensure!(
            b.direction != Direction::Both && b.source == Some(b.sends()) && b.via.is_none(),
            "バックアップは一方向のみ"
        );
        if !b.sends() {
            let root = self.backup_root(t)?;
            let (size, source): (copy::Size, [u8; 32]) = read(session)?;
            let totals = copy::receive(
                self,
                session,
                ctl,
                &root,
                size,
                (request == ScanRequest::Auto).then_some(&self.backup_cache),
                |_, _| true,
            )?;
            session.finish()?;
            return Ok((totals, source));
        }
        let mut batch = copy::Batch::default();
        let fresh = Default::default();
        let cache = if request == ScanRequest::Auto {
            &self.backup_cache
        } else {
            &fresh
        };
        let mode = Scan::Backup {
            cache,
            cutoff: t.free_space.then(|| (SystemTime::now(), days)),
        };
        #[cfg(target_os = "ios")]
        let photos = if t.profile.tree_uri.as_deref() == Some(platform::PHOTOS) {
            t.validate(&self.live_platform()?)?;
            Some(platform::photo_batch(
                Some(
                    self.platform
                        .state
                        .join(format!("photos-{}.cursor", b.grant)),
                ),
                &ctl.stop,
            )?)
        } else {
            None
        };
        let id = if !t.scope.directory
            && t.free_space
            && b.last.is_some()
            && !t.profile.root.try_exists()?
        {
            // A previously released single file has no remaining inventory.
            // Keep the binding strictly scoped and never enumerate siblings.
            *blake3::hash(t.scope.resolved.as_os_str().as_encoded_bytes()).as_bytes()
        } else {
            #[cfg(target_os = "ios")]
            let root = if let Some(snapshot) = &photos {
                Archive::open(
                    &index::inventory_options(t, &self.platform),
                    Some(snapshot.clone()),
                    None,
                )?
            } else {
                self.backup_root(t)?
            };
            #[cfg(not(target_os = "ios"))]
            let root = self.backup_root(t)?;
            let id = root.id();
            batch.collect(root, "", ctl, |_, _| true, mode)?;
            id
        };
        send(session, &(batch.size, id))?;
        let (mut totals, peer_root) = batch.send(self, session, ctl)?;
        session
            .finish()
            .context("バックアップの保存完了を確認できない")?;
        ctl.check()?;
        // The authenticated receipt, not local database work, starts the
        // clock. An active cleanup job itself is not proof of connectivity.
        let confirmed = Instant::now();
        let verified = self.index.backup_receipts(t, b, peer_root, &batch, ctl)?;
        #[cfg(target_os = "ios")]
        if let Some(snapshot) = photos {
            snapshot.finish()?;
        }
        if !t.free_space {
            return Ok((totals, peer_root));
        }
        {
            let mut data = self.inner();
            ctl.check()?;
            data.schedule
                .backup_proofs
                .insert((t.id.clone(), b.peer.clone()), (confirmed, peer_root));
        }
        let ready = || -> Result<MutexGuard<'_, Inner>> {
            let data = self.inner();
            ctl.check()?;
            let current = data.prefs.target(&t.id)?;
            ensure!(
                current == t
                    && t.enabled
                    && t.free_space
                    && data.pair.is_none()
                    && data
                        .task
                        .as_ref()
                        .is_some_and(|(_, active)| active.same(ctl)),
                "設定の変更または登録中"
            );
            for peer in &current.devices {
                let key = (t.id.clone(), peer.peer.clone());
                // The current destination's binding is committed by
                // complete() only after this method returns.
                let expected = if peer.peer == b.peer {
                    Some(peer_root)
                } else {
                    peer.peer_root
                };
                ensure!(
                    peer.available()
                        && data.status.item_online(&t.id, &peer.peer).is_some()
                        && data.schedule.verified_backup(&key, expected),
                    "保存先の停止・切断・未確認"
                );
            }
            Ok(data)
        };
        let mut attempted = false;
        for (archive, file, _) in batch.files().filter(|(_, _, eligible)| *eligible) {
            if !verified.contains(&file.path) || ready().is_err() {
                totals.protected += 1;
                totals.protected_reason = Some("全保存先での確認待ち".into());
                continue;
            }
            attempted = true;
            match archive.remove_verified_source(
                file,
                &ctl.stop,
                || {
                    let guard = ready()?;
                    // The system confirmation sheet must not block the UI on
                    // the engine mutex. PhotoKit will validate the asset again.
                    #[cfg(target_os = "ios")]
                    if t.profile.tree_uri.is_some() {
                        drop(guard);
                        return Ok(None);
                    }
                    Ok(Some(guard))
                },
                #[cfg(windows)]
                index::dispose,
            ) {
                Ok(true) => {
                    totals.deleted += 1;
                    totals.released = totals.released.saturating_add(file.size);
                }
                _ => {
                    totals.protected += 1;
                    totals.protected_reason = Some("変更・停止・削除権限を確認".into());
                }
            }
        }
        if attempted {
            self.inner()
                .schedule
                .backup_proofs
                .retain(|key, _| key.0 != t.id);
        }
        Ok((totals, peer_root))
    }
}

#[test]
fn cleanup_requires_fresh_confirmation_for_each_root_including_current() {
    let mut schedule = Schedule::default();
    let key = ("photos".into(), "peer".into());
    let root = [31; 32];
    assert!(!schedule.verified_backup(&key, Some(root)));
    schedule
        .backup_proofs
        .insert(key.clone(), (Instant::now(), root));
    assert!(schedule.verified_backup(&key, Some(root)));
    assert!(!schedule.verified_backup(&key, None));
    assert!(!schedule.verified_backup(&key, Some([32; 32])));
    schedule.backup_proofs.get_mut(&key).unwrap().0 = Instant::now() - presence::TTL;
    assert!(!schedule.verified_backup(&key, Some(root)));
}
