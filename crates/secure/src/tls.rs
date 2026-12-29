//! Mutual TLS using RFC 7250 raw ML-DSA-65 public keys.

use std::{
    io::{self, BufWriter, Read, Write},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use aws_lc_rs::signature::{ML_DSA_65, ML_DSA_65_SIGNING, ParsedPublicKey};
use rustls::{
    CertificateError, CipherSuite, ClientConfig, ClientConnection, Connection,
    DigitallySignedStruct, DistinguishedName, Error, ProtocolVersion, ServerConfig,
    ServerConnection, SignatureScheme, Stream,
    client::{
        AlwaysResolvesClientRawPublicKeys, Resumption,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    },
    crypto::{
        CryptoProvider, WebPkiSupportedAlgorithms,
        aws_lc_rs::{
            cipher_suite::TLS13_AES_256_GCM_SHA384, default_provider, kx_group::X25519MLKEM768,
        },
        verify_tls13_signature_with_raw_key,
    },
    pki_types::{CertificateDer, ServerName, SubjectPublicKeyInfoDer, UnixTime},
    server::{
        AlwaysResolvesServerRawPublicKeys, NoServerSessionStorage,
        danger::{ClientCertVerified, ClientCertVerifier},
    },
    version::TLS13,
};

use crate::identity::{Id, Identity, fingerprint};

const ALPN: &[u8] = b"n2k-sync/1";
const SCHEME: SignatureScheme = SignatureScheme::ML_DSA_65;

fn provider() -> CryptoProvider {
    CryptoProvider {
        cipher_suites: vec![TLS13_AES_256_GCM_SHA384],
        kx_groups: vec![X25519MLKEM768],
        ..default_provider()
    }
}

/// RFC 7250 has no CA or DNS identity. Check syntax and proof of possession
/// here. Trust in this *specific* key is granted separately by the caller
/// after inspecting the fingerprint and TLS exporter in pairing::confirm.
#[derive(Debug)]
struct DeviceVerifier {
    local: Id,
    algorithms: WebPkiSupportedAlgorithms,
}

impl DeviceVerifier {
    fn check_key(
        &self,
        key: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
    ) -> Result<(), Error> {
        if !intermediates.is_empty()
            || key.len() <= ML_DSA_65_SIGNING.public_key_len()
            || key.len() > 2048
            || ParsedPublicKey::new(&ML_DSA_65, key).is_err()
        {
            return Err(Error::InvalidCertificate(CertificateError::BadEncoding));
        }
        if self.local == fingerprint(key.as_ref()) {
            return Err(Error::General("自分自身の端末鍵には接続できない".into()));
        }
        Ok(())
    }

    fn check_signature(
        &self,
        message: &[u8],
        key: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        if signature.scheme != SCHEME {
            return Err(Error::InvalidCertificate(CertificateError::BadSignature));
        }
        let spki = SubjectPublicKeyInfoDer::from(key.as_ref());
        verify_tls13_signature_with_raw_key(message, &spki, signature, &self.algorithms)
    }
}

// rustls defines these same methods separately on each verifier trait.
macro_rules! require_mldsa {
    () => {
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Err(Error::General("TLS 1.3 が必要".into()))
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            key: &CertificateDer<'_>,
            signature: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            self.check_signature(message, key, signature)
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            vec![SCHEME]
        }

        fn requires_raw_public_keys(&self) -> bool {
            true
        }
    };
}

impl ServerCertVerifier for DeviceVerifier {
    fn verify_server_cert(
        &self,
        key: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.check_key(key, intermediates)?;
        Ok(ServerCertVerified::assertion())
    }

    require_mldsa!();
}

impl ClientCertVerifier for DeviceVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn verify_client_cert(
        &self,
        key: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        self.check_key(key, intermediates)?;
        Ok(ClientCertVerified::assertion())
    }

    require_mldsa!();
}

fn connection(is_host: bool, local: Identity, provider: CryptoProvider) -> Result<Connection> {
    let verifier = Arc::new(DeviceVerifier {
        local: local.id,
        algorithms: provider.signature_verification_algorithms,
    });
    if is_host {
        let resolver = AlwaysResolvesServerRawPublicKeys::new(local.key);
        let mut config = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&TLS13])?
            .with_client_cert_verifier(verifier)
            .with_cert_resolver(Arc::new(resolver));
        config.alpn_protocols = vec![ALPN.to_vec()];
        config.send_tls13_tickets = 0;
        config.session_storage = Arc::new(NoServerSessionStorage {});
        Ok(ServerConnection::new(Arc::new(config))?.into())
    } else {
        let resolver = AlwaysResolvesClientRawPublicKeys::new(local.key);
        let mut config = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_client_cert_resolver(Arc::new(resolver));
        config.alpn_protocols = vec![ALPN.to_vec()];
        config.resumption = Resumption::disabled();
        config.enable_sni = false;
        let name = ServerName::try_from("n2k.invalid")?;
        Ok(ClientConnection::new(Arc::new(config), name)?.into())
    }
}

pub(super) struct Channel<S> {
    tls: Connection,
    stream: S,
    usb_batching: bool,
    pub peer_id: Id,
}

// Send each TLS handshake flight together even if the underlying stream
// doesn't implement write_vectored. A separate tiny compatibility CCS
// record in each direction could otherwise block both USB endpoints.
struct HandshakeIo<'a, S: Write>(BufWriter<&'a mut S>);

impl<S: Read + Write> Read for HandshakeIo<'_, S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.flush()?;
        self.0.get_mut().read(buf)
    }
}

impl<S: Write> Write for HandshakeIo<'_, S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl<S: Read + Write> Channel<S> {
    pub fn open(mut stream: S, is_host: bool, local: Identity) -> Result<Self> {
        let mut tls = connection(is_host, local, provider())?;
        {
            let mut io = HandshakeIo(BufWriter::with_capacity(16 * 1024, &mut stream));
            tls.complete_io(&mut io)?;
            io.flush()?;
        }
        ensure!(
            !tls.is_handshaking()
                && tls.protocol_version() == Some(ProtocolVersion::TLSv1_3)
                && tls.alpn_protocol() == Some(ALPN)
                && tls.negotiated_cipher_suite().map(|s| s.suite())
                    == Some(CipherSuite::TLS13_AES_256_GCM_SHA384)
                && tls.negotiated_key_exchange_group().map(|g| g.name())
                    == Some(X25519MLKEM768.name()),
            "N2K の耐量子 TLS 設定と一致しない"
        );
        let [key] = tls.peer_certificates().context("相手の端末鍵がない")? else {
            anyhow::bail!("相手の端末鍵の数が不正");
        };
        let peer_id = fingerprint(key.as_ref());
        Ok(Self {
            tls,
            stream,
            usb_batching: false,
            peer_id,
        })
    }

    pub fn enable_usb_batching(&mut self) {
        self.tls.set_buffer_limit(Some(256 * 1024));
        self.usb_batching = true;
    }

    // Stream::write calls complete_io, which drains the underlying USB
    // queue on every write. Submit ciphertext immediately, but keep the
    // last packets in flight while rustls encrypts the next batch. An
    // explicit flush, a read on UsbStream, or close still waits for them.
    fn write_usb(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.tls.writer().write(buf)?;
        while self.tls.wants_write() {
            match self.tls.write_tls(&mut self.stream) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(n)
    }

    pub fn export<const N: usize>(&self, label: &[u8], context: &[u8]) -> Result<[u8; N]> {
        Ok(self
            .tls
            .export_keying_material([0u8; N], label, Some(context))?)
    }

    pub fn close(&mut self, is_host: bool) -> io::Result<()> {
        self.flush()?;
        // Order close_notify to avoid simultaneous OUT transfers on USB.
        if is_host {
            self.expect_close()?;
        }
        self.tls.send_close_notify();
        self.flush()?;
        if !is_host {
            self.expect_close()?;
        }
        Ok(())
    }

    fn expect_close(&mut self) -> io::Result<()> {
        if self.read(&mut [0u8])? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "同期後に余分なデータを受信",
            ));
        }
        Ok(())
    }
}

impl<S: Read + Write> Read for Channel<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.tls {
            Connection::Client(c) => Stream::new(c, &mut self.stream).read(buf),
            Connection::Server(c) => Stream::new(c, &mut self.stream).read(buf),
        }
    }
}

impl<S: Read + Write> Write for Channel<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.usb_batching {
            return self.write_usb(buf);
        }
        match &mut self.tls {
            Connection::Client(c) => Stream::new(c, &mut self.stream).write(buf),
            Connection::Server(c) => Stream::new(c, &mut self.stream).write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.tls {
            Connection::Client(c) => Stream::new(c, &mut self.stream).flush(),
            Connection::Server(c) => Stream::new(c, &mut self.stream).flush(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity;
    use rustls::crypto::aws_lc_rs::{cipher_suite::TLS13_AES_128_GCM_SHA256, kx_group::X25519};
    use tempfile::tempdir;

    fn handoff(from: &mut Connection, to: &mut Connection) -> Result<()> {
        let mut pending = Vec::new();
        while from.wants_write() {
            ensure!(from.write_tls(&mut pending)? != 0, "stalled write");
        }
        let mut data = pending.as_slice();
        while !data.is_empty() {
            ensure!(to.read_tls(&mut data)? != 0, "stalled read");
            to.process_new_packets()?;
        }
        Ok(())
    }

    fn negotiate(host_provider: CryptoProvider, guest_provider: CryptoProvider) -> Result<()> {
        let root = tempdir()?;
        let host_id = identity::load(&root.path().join("a"))?;
        let guest_id = identity::load(&root.path().join("b"))?;
        let mut host = connection(true, host_id, host_provider)?;
        let mut guest = connection(false, guest_id, guest_provider)?;
        for _ in 0..5 {
            handoff(&mut guest, &mut host)?;
            handoff(&mut host, &mut guest)?;
            if !host.is_handshaking() && !guest.is_handshaking() {
                return Ok(());
            }
        }
        anyhow::bail!("no handshake progress")
    }

    #[test]
    fn incompatible_tls_options_do_not_negotiate_in_either_direction() {
        negotiate(provider(), provider()).unwrap();
        let classical = CryptoProvider {
            kx_groups: vec![X25519],
            ..provider()
        };
        let smaller_key = CryptoProvider {
            cipher_suites: vec![TLS13_AES_128_GCM_SHA256],
            ..provider()
        };
        for alternate in [classical, smaller_key] {
            for result in [
                negotiate(provider(), alternate.clone()),
                negotiate(alternate, provider()),
            ] {
                let error = result.unwrap_err();
                assert!(
                    matches!(
                        error.downcast_ref::<Error>(),
                        Some(Error::PeerIncompatible(_))
                    ),
                    "unexpected error {error:?}"
                );
            }
        }
    }

    #[test]
    fn require_one_mldsa65_key_and_no_certificate_chain() {
        let root = tempdir().unwrap();
        let local = identity::load(&root.path().join("a")).unwrap();
        let peer = identity::load(&root.path().join("b")).unwrap();
        let verifier = DeviceVerifier {
            local: local.id,
            algorithms: provider().signature_verification_algorithms,
        };
        assert_eq!(
            ClientCertVerifier::supported_verify_schemes(&verifier),
            [SCHEME]
        );
        assert_eq!(
            ServerCertVerifier::supported_verify_schemes(&verifier),
            [SCHEME]
        );
        assert!(ClientCertVerifier::client_auth_mandatory(&verifier));
        let key = peer.key.end_entity_cert().unwrap();
        verifier.check_key(key, &[]).unwrap();
        assert!(verifier.check_key(key, std::slice::from_ref(key)).is_err());
        assert!(
            verifier
                .check_key(&CertificateDer::from(vec![0; key.len()]), &[])
                .is_err()
        );
        assert!(
            verifier
                .check_key(&CertificateDer::from(vec![0; 2049]), &[])
                .is_err()
        );
    }
}
