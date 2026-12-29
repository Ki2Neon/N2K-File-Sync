use super::*;
use anyhow::Result;
use n2k_secure::{confirm_qr, verify_code};

const INVITE: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

// Drop each peer's session immediately upon error, as required by the API.
fn enroll(
    host_dir: &Path,
    guest_dir: &Path,
    host_action: impl FnOnce(&mut Session<TcpStream>) -> Result<()> + Send,
    guest_action: impl FnOnce(&mut Session<TcpStream>) -> Result<()>,
) -> (Result<()>, Result<()>) {
    let (host, guest) = connect(host_dir, guest_dir, |_| true, |_| true);
    thread::scope(|s| {
        let h = s.spawn(move || host_action(&mut host.unwrap()));
        let g = guest_action(&mut guest.unwrap());
        (h.join().unwrap(), g)
    })
}

#[test]
fn both_methods_allow_data_on_blocking_half_duplex_after_registration() {
    let a = tempdir().unwrap();
    let b = tempdir().unwrap();
    let host_id = local_id(a.path()).unwrap();
    for qr in [false, true] {
        let (host, guest) = Rendezvous::pair();
        let (display, camera) = mpsc::channel();
        thread::scope(|s| {
            let host_dir = a.path();
            let h = s.spawn(move || -> Result<()> {
                let mut host = establish(host, true, host_dir, "PC", |_| true)?;
                let mut handle = [0; 6];
                host.read_exact(&mut handle)?;
                assert_eq!(&handle, b"public");
                if qr {
                    confirm_qr(&mut host, INVITE, |image| {
                        assert!(image.is_ascii() && image.starts_with("N2K2:"));
                        assert_eq!(image.len(), 134);
                        display.send(image.to_owned())?;
                        Ok("ignored".to_owned())
                    })?;
                } else {
                    verify_code(&mut host, "AZ09")?;
                }
                host.write_all(b"private")?;
                host.flush()?;
                Ok(host.finish()?)
            });
            let mut guest =
                establish(guest, false, b.path(), "Guest", |p| p.id == host_id).unwrap();
            guest.write_all(b"public").unwrap();
            guest.flush().unwrap();
            if qr {
                confirm_qr(&mut guest, INVITE, |prompt| {
                    assert!(prompt.is_empty());
                    Ok(camera.recv_timeout(Duration::from_secs(3))?)
                })
                .unwrap();
            } else {
                verify_code(&mut guest, "AZ09").unwrap();
            }
            let mut data = [0; 7];
            guest.read_exact(&mut data).unwrap();
            assert_eq!(&data, b"private");
            guest.finish().unwrap();
            h.join().unwrap().unwrap();
        });
    }
}

fn assert_closed(session: &mut Session<TcpStream>) {
    assert_eq!(
        session.read(&mut [0]).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        session.write(&[0]).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert!(session.flush().is_err());
    assert!(verify_code(session, "ABCD").is_err());
    assert!(session.finish().is_err());
}

#[test]
fn incorrect_code_rejects_both_peers_and_blocks_sync() {
    let a = tempdir().unwrap();
    let b = tempdir().unwrap();
    let attempt = |session: &mut Session<TcpStream>, code: &str| {
        let result = verify_code(session, code);
        assert_closed(session);
        result
    };
    let (host, guest) = enroll(
        a.path(),
        b.path(),
        |s| attempt(s, "B579"),
        |s| attempt(s, "B57Q"),
    );
    assert!(host.is_err() && guest.is_err());
}

#[test]
fn invalid_codes_and_invitations_fail_before_exchange() {
    let a = tempdir().unwrap();
    let b = tempdir().unwrap();
    for code in ["", "ABC", "ABCDE", "aBCD", "AB#D", "１A", "A 01"] {
        let (host, guest) = connect(a.path(), b.path(), |_| true, |_| true);
        let mut host = host.unwrap();
        let error = verify_code(&mut host, code).unwrap_err();
        assert!(error.to_string().contains("半角"));
        assert_closed(&mut host);
        drop(guest.unwrap());
    }
    for value in [
        INVITE.to_uppercase(),
        INVITE[..63].to_owned(),
        "g".repeat(64),
    ] {
        let (host, guest) = connect(a.path(), b.path(), |_| true, |_| true);
        let mut host = host.unwrap();
        let error = confirm_qr(&mut host, &value, |_| panic!("unexpected display")).unwrap_err();
        assert!(error.to_string().contains("形式"));
        assert_closed(&mut host);
        drop(guest.unwrap());
    }
}

#[test]
fn wrong_first_qr_or_different_methods_never_open_second_scan() {
    let a = tempdir().unwrap();
    let b = tempdir().unwrap();
    let qr = |s: &mut Session<TcpStream>| confirm_qr(s, INVITE, |_| panic!("unexpected QR step"));
    let code = |s: &mut Session<TcpStream>| verify_code(s, "1A2B");
    for (host, guest) in [
        enroll(a.path(), b.path(), qr, |s| {
            confirm_qr(s, &"1".repeat(64), |_| panic!("unexpected camera"))
        }),
        enroll(a.path(), b.path(), qr, code),
        enroll(a.path(), b.path(), code, qr),
    ] {
        assert!(host.is_err() && guest.is_err());
    }
}

#[test]
fn second_qr_requires_a_fresh_scan_on_the_same_connection() {
    let a = tempdir().unwrap();
    let b = tempdir().unwrap();
    let (display, camera) = mpsc::channel();
    let mut saved = String::new();
    let (host, guest) = enroll(
        a.path(),
        b.path(),
        |s| {
            confirm_qr(s, INVITE, |image| {
                display.send(image.to_owned())?;
                Ok(String::new())
            })
        },
        |s| {
            confirm_qr(s, INVITE, |_| {
                saved = camera.recv_timeout(Duration::from_secs(3))?;
                Ok(saved.clone())
            })
        },
    );
    host.unwrap();
    guest.unwrap();
    for scan in [Some(saved), Some("N2K2:短い".to_owned()), None] {
        let (host, guest) = enroll(
            a.path(),
            b.path(),
            |s| confirm_qr(s, INVITE, |_| Ok(String::new())),
            |s| {
                confirm_qr(s, INVITE, |_| {
                    scan.ok_or_else(|| anyhow::anyhow!("camera cancelled"))
                })
            },
        );
        assert!(host.is_err() && guest.is_err());
    }
}
