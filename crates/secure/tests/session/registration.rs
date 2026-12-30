use super::*;
use anyhow::Result;
use n2k_secure::{Enrollment, Incoming, confirm_qr, verify_code};
const HANDLE: &str = "1234567890abcdef1234567890abcdef";

fn receive<S: Read + Write>(host: PendingSession<S>) -> Result<Enrollment<S>> {
    let Incoming::Pair {
        enrollment,
        handle,
        can_offer,
    } = host.receive(None)?
    else {
        panic!("unexpected access before registration")
    };
    assert_eq!(handle, HANDLE);
    assert!(!can_offer);
    Ok(enrollment)
}

fn start(a: &Path, b: &Path) -> (Enrollment<TcpStream>, Enrollment<TcpStream>) {
    let (host, guest) = connect(a, b, |_| true, |_| true);
    thread::scope(|scope| {
        let h = scope.spawn(move || receive(host.unwrap()).unwrap());
        let guest = guest.unwrap().request_pairing(HANDLE, false).unwrap();
        (h.join().unwrap(), guest)
    })
}

#[test]
fn an_open_invitation_does_not_allow_other_control_frames() {
    let a = tempdir().unwrap();
    let b = tempdir().unwrap();
    let id = local_id(a.path()).unwrap();
    for bytes in [
        b"\"UsbDone\"".as_slice(),
        br#"{"Lane":{"ticket":"x"}}"#,
        br#"{"PairV2":{"handle":"x","can_offer":true}}"#,
        br#"{"PairV2":{"handle":"1234567890abcdef1234567890abcdef","can_offer":false,"path":"private"}}"#,
        br#"{"Pair":{"handle":"x"}}"#,
        br#"{"Pair":{"handle":"1234567890abcdef1234567890abcdef","path":"private"}}"#,
    ] {
        let (host, guest) = connect(a.path(), b.path(), |_| true, |_| true);
        let mut guest = guest.unwrap().authenticate(&id).unwrap();
        guest
            .write_all(&(bytes.len() as u32).to_be_bytes())
            .unwrap();
        guest.write_all(bytes).unwrap();
        guest.flush().unwrap();
        assert!(host.unwrap().receive(None).is_err());
    }
    let (host, guest) = connect(a.path(), b.path(), |_| true, |_| true);
    assert!(host.unwrap().authenticate(&id).is_err());
    assert!(guest.unwrap().request_pairing("bad", true).is_err());
}

#[test]
fn legacy_requests_never_yield_a_session_or_proof_even_for_a_pinned_device() -> Result<()> {
    let a = tempdir()?;
    let b = tempdir()?;
    let host_id = local_id(a.path())?;
    let guest_id = local_id(b.path())?;
    for pin in [None, Some(guest_id.as_str())] {
        let (host, guest) = connect(a.path(), b.path(), |_| true, |_| true);
        let mut guest = guest?.authenticate(&host_id)?;
        let frame = br#"{"Pair":{"handle":"1234567890abcdef1234567890abcdef","can_offer":true}}"#;
        guest.write_all(&(frame.len() as u32).to_be_bytes())?;
        guest.write_all(frame)?;
        guest.flush()?;
        assert!(matches!(host?.receive(pin)?, Incoming::LegacyPair { handle } if handle == HANDLE));
        assert!(!matches!(guest.read(&mut [0]), Ok(n) if n > 0));
    }
    Ok(())
}

#[test]
fn guest_requires_an_explicit_upgrade_ack_before_sending_proofs() -> Result<()> {
    let a = tempdir()?;
    let b = tempdir()?;
    let guest_id = local_id(b.path())?;
    for reject in [false, true] {
        let (host, guest) = connect(a.path(), b.path(), |_| true, |_| true);
        let mut host = host?.authenticate(&guest_id)?;
        assert_eq!(host.peer().name, "N2K");
        thread::scope(|scope| -> Result<()> {
            let guest = scope.spawn(move || guest?.request_pairing(HANDLE, true));
            let mut length = [0; 4];
            host.read_exact(&mut length)?;
            let mut bytes = vec![0; u32::from_be_bytes(length) as usize];
            host.read_exact(&mut bytes)?;
            assert_eq!(
                bytes,
                br#"{"PairV2":{"handle":"1234567890abcdef1234567890abcdef","can_offer":true}}"#
            );
            if reject {
                host.write_all(b"obsolete")?;
                host.flush()?;
            } else {
                drop(host);
            }
            let error = guest.join().unwrap().err().unwrap();
            assert!(error.to_string().contains("更新"));
            Ok(())
        })?;
    }
    Ok(())
}

const INVITE: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

// Drop each peer's session immediately upon error, as required by the API.
fn enroll(
    host_dir: &Path,
    guest_dir: &Path,
    host_action: impl FnOnce(Enrollment<TcpStream>) -> Result<Session<TcpStream>> + Send,
    guest_action: impl FnOnce(Enrollment<TcpStream>) -> Result<Session<TcpStream>>,
) -> (Result<()>, Result<()>) {
    let (host, guest) = start(host_dir, guest_dir);
    thread::scope(|s| {
        let h = s.spawn(move || host_action(host).map(drop));
        let g = guest_action(guest).map(drop);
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
                let host = receive(establish(host, true, host_dir, "PC", |_| true)?)?;
                let mut host = if qr {
                    confirm_qr(host, INVITE, |image| {
                        assert!(image.is_ascii() && image.starts_with("N2K2:"));
                        assert_eq!(image.len(), 134);
                        display.send(image.to_owned())?;
                        Ok("ignored".to_owned())
                    })?
                } else {
                    verify_code(host, "AZ09Q3K7")?
                };
                host.write_all(b"private")?;
                host.flush()?;
                Ok(host.finish()?)
            });
            let guest = establish(guest, false, b.path(), "Guest", |p| p.id == host_id).unwrap();
            let guest = guest.request_pairing(HANDLE, false).unwrap();
            let mut guest = if qr {
                confirm_qr(guest, INVITE, |prompt| {
                    assert!(prompt.is_empty());
                    Ok(camera.recv_timeout(Duration::from_secs(3))?)
                })
                .unwrap()
            } else {
                verify_code(guest, "AZ09Q3K7").unwrap()
            };
            let mut data = [0; 7];
            guest.read_exact(&mut data).unwrap();
            assert_eq!(&data, b"private");
            guest.finish().unwrap();
            h.join().unwrap().unwrap();
        });
    }
}

#[test]
fn incorrect_code_rejects_both_peers_and_blocks_sync() {
    let a = tempdir().unwrap();
    let b = tempdir().unwrap();
    let (host, guest) = enroll(
        a.path(),
        b.path(),
        |s| verify_code(s, "AB12B579"),
        |s| verify_code(s, "AB12B57Q"),
    );
    assert!(host.is_err() && guest.is_err());
}

#[test]
fn invalid_codes_and_invitations_fail_before_exchange() {
    let a = tempdir().unwrap();
    let b = tempdir().unwrap();
    for code in [
        "",
        "AB12",
        "AB12CDE",
        "AB12CDE34",
        "aB12CD34",
        "AB#2CD34",
        "１ABC12",
        "AB12 CD34",
        "AB12 CD3",
    ] {
        let (host, _guest) = start(a.path(), b.path());
        let error = verify_code(host, code).err().unwrap();
        assert!(error.to_string().contains("半角"));
    }
    for value in [
        INVITE.to_uppercase(),
        INVITE[..63].to_owned(),
        "g".repeat(64),
    ] {
        let (host, _guest) = start(a.path(), b.path());
        let error = confirm_qr(host, &value, |_| panic!("unexpected display"))
            .err()
            .unwrap();
        assert!(error.to_string().contains("形式"));
    }
}

#[test]
fn wrong_first_qr_or_different_methods_never_open_second_scan() {
    let a = tempdir().unwrap();
    let b = tempdir().unwrap();
    let qr = |s: Enrollment<TcpStream>| confirm_qr(s, INVITE, |_| panic!("unexpected QR step"));
    let code = |s: Enrollment<TcpStream>| verify_code(s, "1A2B3C4D");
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
