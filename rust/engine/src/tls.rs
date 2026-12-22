//! TLS client built on `shaped-rustls` (rustls 0.23 fork with ClientHello
//! shaping). Supports normal TLS with webpki roots, explicit insecure mode,
//! and REALITY authentication with the real client-side key exchange, session
//! id sealing, and server temporary certificate verification.

use std::io::{self, Cursor, Read, Write};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::RngCore;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{
    ClientHelloContext, ClientHelloCustomizer, ClientHelloKeySharePlan, ClientHelloPlan,
    ClientHelloSessionId, ClientHelloSupportedGroups, FinalizesClientHello, FixedX25519KeyShare,
};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, Error as TlsError, NamedGroup,
    SignatureScheme,
};
use sha2::{Digest, Sha256, Sha512};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

fn provider() -> Arc<CryptoProvider> {
    // shaped-rustls implements FixedX25519KeyShare for the aws-lc-rs provider.
    // Rebuild kx_groups from the direct re-exports: shaped-rustls compares the
    // hybrid group by fat-pointer identity, and default_provider's static
    // array carries a differently coerced vtable metadata pointer.
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = vec![
        rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768,
        rustls::crypto::aws_lc_rs::kx_group::X25519,
        rustls::crypto::aws_lc_rs::kx_group::SECP256R1,
        rustls::crypto::aws_lc_rs::kx_group::SECP384R1,
    ];
    Arc::new(provider)
}

fn io_tls(e: TlsError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("tls: {e}"))
}

/// A TLS client stream wrapping an already-connected byte stream.
pub struct TlsStream<S> {
    inner: S,
    conn: ClientConnection,
    pending_write: Vec<u8>,
    write_off: usize,
}

struct VecWriter<'a>(&'a mut Vec<u8>);
impl io::Write for VecWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn drain_tls_output(conn: &mut ClientConnection, pending: &mut Vec<u8>) -> io::Result<()> {
    loop {
        if !conn.wants_write() {
            break;
        }
        let mut tmp = Vec::new();
        {
            let mut writer = VecWriter(&mut tmp);
            conn.write_tls(&mut writer)?;
        }
        if tmp.is_empty() {
            break;
        }
        pending.extend_from_slice(&tmp);
    }
    Ok(())
}

impl<S: AsyncRead + AsyncWrite + Unpin> TlsStream<S> {
    fn new(inner: S, conn: ClientConnection) -> Self {
        Self {
            inner,
            conn,
            pending_write: Vec::new(),
            write_off: 0,
        }
    }

    /// Perform the TLS handshake.
    pub async fn handshake(mut self) -> io::Result<Self> {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            // Queue any pending protocol output (ClientHello, handshake
            // responses, alerts) and flush it before reading.
            drain_tls_output(&mut self.conn, &mut self.pending_write)?;
            while self.write_off < self.pending_write.len() {
                let n = tokio::io::AsyncWriteExt::write(
                    &mut self.inner,
                    &self.pending_write[self.write_off..],
                )
                .await?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "tls handshake write zero",
                    ));
                }
                self.write_off += n;
            }
            self.pending_write.clear();
            self.write_off = 0;
            if !self.conn.is_handshaking() {
                break;
            }
            let n = tokio::io::AsyncReadExt::read(&mut self.inner, &mut buf).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "tls: connection closed during handshake",
                ));
            }
            self.conn.read_tls(&mut Cursor::new(&buf[..n]))?;
            self.conn.process_new_packets().map_err(io_tls)?;
        }
        drain_tls_output(&mut self.conn, &mut self.pending_write)?;
        while self.write_off < self.pending_write.len() {
            let n = tokio::io::AsyncWriteExt::write(
                &mut self.inner,
                &self.pending_write[self.write_off..],
            )
            .await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "tls handshake write zero",
                ));
            }
            self.write_off += n;
        }
        self.pending_write.clear();
        self.write_off = 0;
        Ok(self)
    }

    /// Negotiated ALPN protocol, if any.
    pub fn alpn_protocol(&self) -> Option<&[u8]> {
        self.conn.alpn_protocol()
    }

    fn poll_flush_pending(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.write_off < self.pending_write.len() {
            let n = match Pin::new(&mut self.inner)
                .poll_write(cx, &self.pending_write[self.write_off..])
            {
                Poll::Ready(Ok(n)) => n,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            };
            if n == 0 {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "tls write zero",
                )));
            }
            self.write_off += n;
        }
        self.pending_write.clear();
        self.write_off = 0;
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for TlsStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            // First try to serve buffered plaintext.
            let want = buf.remaining();
            match self.conn.reader().read(buf.initialize_unfilled()) {
                Ok(n) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Poll::Ready(Err(e)),
            }
            let _ = want;
            if !self.conn.wants_read() {
                return Poll::Ready(Ok(()));
            }
            let mut tmp = [0u8; 16 * 1024];
            let mut rb = ReadBuf::new(&mut tmp);
            match Pin::new(&mut self.inner).poll_read(cx, &mut rb) {
                Poll::Ready(Ok(())) => {
                    let n = rb.filled().len();
                    if n == 0 {
                        return Poll::Ready(Ok(()));
                    }
                    if let Err(e) = self.conn.read_tls(&mut Cursor::new(rb.filled())) {
                        return Poll::Ready(Err(e));
                    }
                    if let Err(e) = self.conn.process_new_packets() {
                        return Poll::Ready(Err(io_tls(e)));
                    }
                    if let Err(e) = self.drain_pending_after_read() {
                        return Poll::Ready(Err(e));
                    }
                }
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> TlsStream<S> {
    fn drain_pending_after_read(&mut self) -> io::Result<()> {
        // process_new_packets can queue alerts/key updates; leave them to be
        // written by poll_write/poll_flush unless an alert must be sent.
        while self.conn.wants_write() {
            let before = self.pending_write.len();
            let mut writer = VecWriter(&mut self.pending_write);
            self.conn.write_tls(&mut writer)?;
            if self.pending_write.len() == before {
                break;
            }
        }
        Ok(())
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for TlsStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.write_off < self.pending_write.len() {
            match self.poll_flush_pending(cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
        let n = match self.conn.writer().write(buf) {
            Ok(n) => n,
            Err(e) => return Poll::Ready(Err(e)),
        };
        let this = self.get_mut();
        if let Err(e) = drain_tls_output(&mut this.conn, &mut this.pending_write) {
            return Poll::Ready(Err(e));
        }
        match this.poll_flush_pending(cx) {
            Poll::Ready(Ok(())) | Poll::Pending => Poll::Ready(Ok(n)),
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        while this.conn.wants_write() {
            let before = this.pending_write.len();
            drain_tls_output(&mut this.conn, &mut this.pending_write)?;
            if this.pending_write.len() == before {
                break;
            }
        }
        match this.poll_flush_pending(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut this.inner).poll_flush(cx),
            other => other,
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.conn.send_close_notify();
        while this.conn.wants_write() {
            let before = this.pending_write.len();
            drain_tls_output(&mut this.conn, &mut this.pending_write)?;
            if this.pending_write.len() == before {
                break;
            }
        }
        match this.poll_flush_pending(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut this.inner).poll_shutdown(cx),
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
        }
    }
}

/// Certificate verifier used only when a link explicitly carries
/// `allowInsecure=1`. Handshake signatures are still verified by rustls; only
/// the chain/hostname check is skipped, matching Go's InsecureSkipVerify.
#[derive(Debug)]
struct InsecureVerifier {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for InsecureVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// REALITY server certificate verifier.
///
/// A REALITY server terminates TLS with a temporary Ed25519 certificate whose
/// leaf `signature` field is `HMAC-SHA512(auth_key, ed25519_public_key)`.
/// Anything else (including a fallback handshake forwarded to the real
/// destination) is rejected with a distinct error.
#[derive(Debug)]
struct RealityVerifier {
    auth_key: [u8; 32],
    verified: Arc<AtomicBool>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for RealityVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let der = end_entity.as_ref();
        let (_, cert) = x509_parser::parse_x509_certificate(der)
            .map_err(|_| TlsError::General("REALITY: invalid server certificate".into()))?;
        // Ed25519 OID 1.3.101.112
        let alg = cert.public_key().algorithm.algorithm.as_bytes();
        if alg != [0x2b, 0x65, 0x70] {
            return Err(TlsError::General(
                "REALITY: server certificate is not Ed25519".into(),
            ));
        }
        let pubkey = cert.public_key().subject_public_key.data.as_ref();
        if pubkey.len() != 32 {
            return Err(TlsError::General(
                "REALITY: invalid server public key".into(),
            ));
        }
        let signature = cert.signature_value.data.as_ref();
        if signature.len() != 64 {
            return Err(TlsError::General(
                "REALITY: invalid server certificate signature".into(),
            ));
        }
        let mut mac = <Hmac<Sha512> as Mac>::new_from_slice(&self.auth_key)
            .map_err(|_| TlsError::General("REALITY: hmac init failed".into()))?;
        mac.update(pubkey);
        let digest = mac.finalize().into_bytes();
        if digest.as_slice() != signature {
            return Err(TlsError::General(
                "REALITY: server certificate authentication failed".into(),
            ));
        }
        self.verified.store(true, Ordering::Release);
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Debug)]
struct RealityFinalizer {
    auth_key: [u8; 32],
    short_id: [u8; 8],
    client_version: [u8; 3],
}

impl FinalizesClientHello for RealityFinalizer {
    fn finalize_client_hello(&self, bytes: &mut Vec<u8>) -> Result<(), TlsError> {
        // Handshake message: 4 header + 2 legacy version + 32 random = 38;
        // session id length at 38, session id bytes at 39..71 (32 bytes).
        if bytes.len() < 71 || bytes[0] != 1 || bytes[38] != 32 {
            return Err(TlsError::General(
                "REALITY: unexpected ClientHello layout".into(),
            ));
        }
        let mut random = [0u8; 32];
        random.copy_from_slice(&bytes[6..38]);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as u32)
            .unwrap_or(0);
        let mut plain = [0u8; 16];
        plain[0..3].copy_from_slice(&self.client_version);
        // byte 3 is zero, matching the high byte of the original Unix u64.
        plain[4..8].copy_from_slice(&now.to_be_bytes());
        plain[8..16].copy_from_slice(&self.short_id);

        let cipher = Aes256Gcm::new_from_slice(&self.auth_key)
            .map_err(|_| TlsError::General("REALITY: aes key init failed".into()))?;
        let nonce = &random[20..32];
        let aad = bytes.clone();
        let sealed = cipher
            .encrypt(
                nonce.into(),
                Payload {
                    msg: &plain,
                    aad: &aad,
                },
            )
            .map_err(|_| TlsError::General("REALITY: session id seal failed".into()))?;
        if sealed.len() != 32 {
            return Err(TlsError::General(
                "REALITY: unexpected sealed session id length".into(),
            ));
        }
        bytes[39..71].copy_from_slice(&sealed);
        Ok(())
    }
}

#[derive(Debug)]
struct RealityCustomizer {
    plan: ClientHelloPlan,
}

impl ClientHelloCustomizer for RealityCustomizer {
    fn build_client_hello_plan(
        &self,
        _context: ClientHelloContext<'_>,
    ) -> Result<Option<ClientHelloPlan>, TlsError> {
        Ok(Some(self.plan.clone()))
    }
}

/// Decode a REALITY short id hex string into 8 bytes, zero padded.
pub fn decode_reality_short_id(s: &str) -> io::Result<[u8; 8]> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) || s.len() > 16 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "REALITY: invalid short id",
        ));
    }
    let mut out = [0u8; 8];
    for i in 0..s.len() / 2 {
        let byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "REALITY: invalid short id")
        })?;
        out[i] = byte;
    }
    Ok(out)
}

/// Decode a REALITY public key (base64url without padding).
pub fn decode_reality_public_key(s: &str) -> io::Result<[u8; 32]> {
    let bytes = URL_SAFE_NO_PAD
        .decode(s.trim())
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(s.trim()))
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "REALITY: invalid public key base64",
            )
        })?;
    if bytes.len() != 32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "REALITY: public key must be 32 bytes",
        ));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

fn parse_reality_client_version(s: &str) -> io::Result<[u8; 3]> {
    if s.trim().is_empty() {
        // Xray/sing-box default client version used when unspecified.
        return Ok([26, 3, 27]);
    }
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() != 3 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "REALITY: invalid client version",
        ));
    }
    let mut out = [0u8; 3];
    for (i, p) in parts.iter().enumerate() {
        let n: u16 = p.parse().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "REALITY: invalid client version",
            )
        })?;
        if n > 255 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "REALITY: invalid client version",
            ));
        }
        out[i] = n as u8;
    }
    Ok(out)
}

pub fn reality_auth_key(
    private_key: &[u8; 32],
    server_public: &[u8; 32],
    random: &[u8; 32],
) -> io::Result<[u8; 32]> {
    let secret = x25519_dalek::StaticSecret::from(*private_key);
    let public = x25519_dalek::PublicKey::from(*server_public);
    let shared = secret.diffie_hellman(&public);
    if shared.as_bytes().iter().all(|&b| b == 0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "REALITY: invalid shared secret",
        ));
    }
    let hk = Hkdf::<Sha256>::new(Some(&random[..20]), shared.as_bytes());
    let mut out = [0u8; 32];
    hk.expand(b"REALITY", &mut out)
        .map_err(|_| io::Error::other("REALITY: hkdf failed"))?;
    Ok(out)
}

#[derive(Debug, Clone, Default)]
pub struct TlsOptions {
    pub server_name: String,
    pub alpn: Vec<String>,
    pub insecure: bool,
}

/// Connect a normal TLS client stream (webpki roots unless `insecure`).
pub async fn connect_tls<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    stream: S,
    opts: &TlsOptions,
) -> io::Result<TlsStream<S>> {
    let server_name = if opts.server_name.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "tls: missing server name",
        ));
    } else {
        ServerName::try_from(opts.server_name.clone())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "tls: invalid server name"))?
    };
    let prov = provider();
    let builder = ClientConfig::builder_with_provider(prov.clone())
        .with_safe_default_protocol_versions()
        .map_err(io_tls)?;
    let mut config = if opts.insecure {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(InsecureVerifier { provider: prov }))
            .with_no_client_auth()
    } else {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    config.alpn_protocols = opts.alpn.iter().map(|s| s.as_bytes().to_vec()).collect();
    config.enable_early_data = false;
    let conn = ClientConnection::new(Arc::new(config), server_name).map_err(io_tls)?;
    TlsStream::new(stream, conn).handshake().await
}

/// Connect a REALITY TLS stream.
///
/// Generates a fresh X25519 client key, performs the REALITY session id seal
/// with HKDF-SHA256 + AES-256-GCM, shapes the ClientHello through
/// `shaped-rustls`, and verifies the server's temporary Ed25519 certificate
/// against the derived auth key.
pub async fn connect_reality<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    stream: S,
    server_name: &str,
    public_key: &str,
    short_id: &str,
    client_version: &str,
    insecure: bool,
    alpn: Vec<String>,
) -> io::Result<TlsStream<S>> {
    let _ = insecure; // REALITY authentication is never bypassed by allowInsecure.
    let server_pub = decode_reality_public_key(public_key)?;
    let short_id = decode_reality_short_id(short_id)?;
    let client_version = parse_reality_client_version(client_version)?;
    let mut private_key = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut private_key);
    // Derive our public key to make sure the scalar is usable.
    let _ = x25519_dalek::PublicKey::from(&x25519_dalek::StaticSecret::from(private_key));

    let server_name_owned = if server_name.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "REALITY: missing server name (sni)",
        ));
    } else {
        ServerName::try_from(server_name.to_string()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "REALITY: invalid server name")
        })?
    };
    let prov = provider();
    // We need the random bytes before finalizing the session id, but the
    // finalizer sees them in the ClientHello. We also need the auth key for
    // the verifier before the handshake; auth key depends on random[:20]. Use
    // a fixed random generated now and compute the auth key immediately.
    let mut random = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut random);
    let auth_key = reality_auth_key(&private_key, &server_pub, &random)?;
    let verified = Arc::new(AtomicBool::new(false));
    let verifier = Arc::new(RealityVerifier {
        auth_key,
        verified: verified.clone(),
        provider: prov.clone(),
    });
    let plan = ClientHelloPlan::new()
        .with_random(random)
        .with_session_id(
            ClientHelloSessionId::try_from(vec![0u8; 32])
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?,
        )
        // Offer the modern hybrid share and the plain X25519 share with the
        // same fixed X25519 component. Xray REALITY servers select plain
        // X25519 whenever advertised, while newer reference servers require
        // the hybrid entry to be present in the ClientHello.
        .with_supported_groups(
            ClientHelloSupportedGroups::try_from(vec![
                NamedGroup::X25519MLKEM768,
                NamedGroup::X25519,
            ])
            .map_err(io_tls)?,
        )
        .with_key_share_plan(
            ClientHelloKeySharePlan::try_from(vec![NamedGroup::X25519MLKEM768, NamedGroup::X25519])
                .map_err(io_tls)?,
        )
        .with_fixed_x25519(FixedX25519KeyShare::new(private_key))
        .with_finalizer(Arc::new(RealityFinalizer {
            auth_key,
            short_id,
            client_version,
        }));

    let builder = ClientConfig::builder_with_provider(prov)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io_tls)?;
    let mut config = builder
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|s| s.as_bytes().to_vec()).collect();
    config.enable_early_data = false;
    config.resumption = rustls::client::Resumption::disabled();
    config.client_hello_customizer = Some(Arc::new(RealityCustomizer { plan }));

    let conn = ClientConnection::new(Arc::new(config), server_name_owned).map_err(io_tls)?;
    let stream = TlsStream::new(stream, conn).handshake().await?;
    if !verified.load(Ordering::Acquire) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "REALITY: server did not authenticate",
        ));
    }
    Ok(stream)
}

/// Minimal pure helper for tests: derive auth key independently (same math)
/// and compute what a REALITY server expects for a ClientHello.
pub fn reality_auth_key_for_test(
    private_key: &[u8; 32],
    server_pub: &[u8; 32],
    random: &[u8; 32],
) -> io::Result<[u8; 32]> {
    reality_auth_key(private_key, server_pub, random)
}

/// Hash a password with SHA-256 (used by AnyTLS auth framing).
pub fn sha256_digest(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::CertifiedKey;

    #[test]
    fn reality_auth_key_is_symmetric_and_finalizer_matches_server_decryption() {
        let server_secret = x25519_dalek::StaticSecret::from([7u8; 32]);
        let server_public = x25519_dalek::PublicKey::from(&server_secret);
        let client_secret = x25519_dalek::StaticSecret::from([9u8; 32]);
        let client_public = x25519_dalek::PublicKey::from(&client_secret);
        let mut random = [0u8; 32];
        for (i, b) in random.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(3).wrapping_add(1);
        }
        let client_auth = reality_auth_key(&[9u8; 32], server_public.as_bytes(), &random).unwrap();
        let server_auth = reality_auth_key(&[7u8; 32], client_public.as_bytes(), &random).unwrap();
        assert_eq!(client_auth, server_auth);
        assert_ne!(client_auth, [0u8; 32]);

        // Build a synthetic ClientHello handshake message with a 32-byte zero
        // session id at the expected offsets.
        let mut hello = vec![0u8; 160];
        hello[0] = 1;
        hello[38] = 32;
        hello[6..38].copy_from_slice(&random);
        hello[71..].fill(0x5a);
        let aad = hello.clone();
        let finalizer = RealityFinalizer {
            auth_key: client_auth,
            short_id: [0x4d, 0x04, 0, 0, 0, 0, 0, 0],
            client_version: [26, 3, 27],
        };
        finalizer.finalize_client_hello(&mut hello).unwrap();
        assert_ne!(&hello[39..71], &[0u8; 32][..]);

        // Server-side decryption using the same REALITY algorithm.
        let cipher = Aes256Gcm::new_from_slice(&server_auth).unwrap();
        let plain = cipher
            .decrypt(
                (&random[20..32]).into(),
                Payload {
                    msg: &hello[39..71],
                    aad: &aad,
                },
            )
            .expect("server must decrypt sealed session id");
        assert_eq!(plain.len(), 16);
        assert_eq!(&plain[0..3], &[26, 3, 27]);
        assert_eq!(plain[3], 0);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as u32;
        let seal_time = u32::from_be_bytes([plain[4], plain[5], plain[6], plain[7]]);
        assert!(now.abs_diff(seal_time) <= 5);
        assert_eq!(&plain[8..16], &[0x4d, 0x04, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn reality_short_id_and_public_key_decoding_rejects_bad_input() {
        assert_eq!(
            decode_reality_short_id("4d04").unwrap(),
            [0x4d, 0x04, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(decode_reality_short_id("").unwrap(), [0u8; 8]);
        assert!(decode_reality_short_id("abc").is_err());
        assert!(decode_reality_short_id("001122334455667788").is_err());
        assert!(decode_reality_public_key("not-base64!!!").is_err());
        // Valid 32-byte base64url without padding.
        let key = URL_SAFE_NO_PAD.encode([5u8; 32]);
        assert_eq!(decode_reality_public_key(&key).unwrap(), [5u8; 32]);
    }

    #[test]
    fn reality_verifier_rejects_non_reality_certificate() {
        let CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let _ = signing_key;
        let provider = provider();
        let verified = Arc::new(AtomicBool::new(false));
        let verifier = RealityVerifier {
            auth_key: [1u8; 32],
            verified: verified.clone(),
            provider: provider.clone(),
        };
        let name = ServerName::try_from("localhost".to_string()).unwrap();
        let now = UnixTime::now();
        let res = verifier.verify_server_cert(cert.der(), &[], &name, &[], now);
        assert!(res.is_err());
        assert!(!verified.load(Ordering::Acquire));
    }
}
