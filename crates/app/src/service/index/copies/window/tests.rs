use super::*;
use crate::service::index::tests::fixture;

fn report(selected: &[&str]) -> DeltaReport {
    let modified = UNIX_EPOCH + Duration::from_secs(10);
    DeltaReport {
        source_time: Some(modified),
        source_files: Some(
            selected
                .iter()
                .map(|&path| n2k_sync::SourceFile {
                    path: path.into(),
                    size: 4,
                    modified,
                    selected: true,
                })
                .collect(),
        ),
        receiver_existing: Some(selected.iter().map(|&path| path.to_owned()).collect()),
        ..Default::default()
    }
}

#[test]
fn selection_is_atomic_and_does_not_rewrite_stable_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (p, mut t) = fixture(dir.path())?;
    t.devices[0].rules.days = Some(2);
    t.devices[0].peer_root = Some([1; 32]);
    let b = &t.devices[0];
    let index = Index::open(&p.state)?;
    let mut db = index.db.lock().unwrap();
    bind(&db, &t)?;
    let replace = "INSERT OR REPLACE INTO windows(id,grant_id,config) VALUES(?,?,?)";
    db.execute(replace, params![t.id, b.grant, config(b)?])?;
    let save = |db: &Connection, report: &DeltaReport| {
        finish_window(db, &t.id, &b.grant, b.peer_root.as_ref(), report)
    };
    assert_eq!(window_due(&db, &t, b)?, None);
    let first = report(&["a", "b"]);
    save(&db, &first)?;
    let changes = db.total_changes();
    save(&db, &first)?;
    save(&db, &DeltaReport::default())?;
    assert_eq!(db.total_changes(), changes);
    assert_eq!(window_due(&db, &t, b)?, Some(false));
    db.execute("UPDATE windows SET due=0", [])?;
    assert_eq!(window_due(&db, &t, b)?, Some(true));
    let mut other = b.clone();
    other.peer_root = Some([2; 32]);
    assert!(baseline(&db, &t, &other)?.is_none());
    other.peer_root = b.peer_root;
    other.keep_expired = true;
    assert_eq!(window_due(&db, &t, &other)?, None);
    let tx = db.transaction()?;
    save(&tx, &report(&["b", "c"]))?;
    assert!(!baseline(&tx, &t, b)?.unwrap().selected.contains_key("a"));
    tx.rollback()?;
    assert_eq!(
        baseline(&db, &t, b)?.unwrap().selected["a"],
        (4, 10_000_000_000)
    );
    save(&db, &report(&[]))?;
    assert!(baseline(&db, &t, b)?.unwrap().selected.is_empty());
    // A legacy selection must not leave a modern snapshot behind.
    db.execute(replace, params![t.id, b.grant, config(b)?])?;
    assert!(baseline(&db, &t, b)?.is_none());
    Ok(())
}

#[test]
fn sparse_selection_updates_receipts_and_preserves_shared_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (p, mut t) = fixture(dir.path())?;
    t.devices[0].direction = Direction::Pc;
    t.devices[0].rules.mirror_deletes = true;
    let mut other = t.devices[0].clone();
    other.grant = "grant2".into();
    t.devices.push(other);
    let index = Index::open(&p.state)?;
    {
        let db = index.db.lock().unwrap();
        bind(&db, &t)?;
        for (name, b) in ["ours", "shared"].into_iter().zip(&t.devices) {
            db.execute(
                "INSERT INTO copies(id,grant_id,peer_root,path,size,source_ns,version,digest)
                 VALUES(?,?,?,?,4,0,zeroblob(32),zeroblob(32))",
                params![t.id, b.grant, [1u8; 32], name],
            )?;
        }
    }
    let reconcile = |data: &DeltaReport| {
        index.reconcile_copies(Reconcile {
            target: &t,
            device: &t.devices[0],
            options: &inventory_options(&t, &p),
            report: data,
            peer_root: [1; 32],
            started: Instant::now(),
            source_times: HashMap::new(),
            control: &Control::default(),
            counts: &mut (0, 0),
        })
    };
    let mut data = report(&["ours", "shared"]);
    let existing = data.receiver_existing.take();
    assert!(reconcile(&data).is_err());
    data.receiver_existing = existing;
    reconcile(&data)?;
    let db = index.db.lock().unwrap();
    let owned = load(&db, &t, &t.devices[0], &[1; 32], &data)?;
    assert_eq!(owned["ours"].source_ns, Some(10_000_000_000));
    assert!(load(&db, &t, &t.devices[1], &[1; 32], &data)?.is_empty());
    Ok(())
}
