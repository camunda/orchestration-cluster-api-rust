//! TLS / mutual-TLS support for the HTTP client.
//!
//! Mirrors the JS / Python / C# SDKs' `CAMUNDA_MTLS_*` surface: a client certificate and
//! key enable mutual TLS, and a CA certificate enables trusting a private certificate
//! authority. Inline PEM values take precedence over `*_PATH` file locations.
//!
//! The TLS backend is selected by crate feature: `rustls` (default, aws-lc-rs provider,
//! prefers the post-quantum hybrid X25519MLKEM768) or `native-tls`. This module never pins
//! TLS versions, key-exchange groups or cipher suites; `tests/tls_pinning_guard.rs` fails
//! if SDK code does.

use super::config::TlsConfig;
use super::errors::{CamundaError, Result};

/// TLS material resolved once from a [`TlsConfig`]: the PEM bytes of the custom CA and the
/// client identity, validated (both halves of the identity, no unsupported passphrase).
///
/// This is the **one** builder input for every transport the SDK opens: [`apply_tls`]
/// feeds it to the reqwest client and [`falcon_rustls_config`] to the Falcon `wss://`
/// connector, so REST and Falcon trust the same CA and present the same client
/// certificate and cannot drift.
#[derive(Default)]
pub(crate) struct TlsMaterial {
    /// Custom CA certificate(s), PEM (`CAMUNDA_MTLS_CA[_PATH]`).
    pub(crate) ca_pem: Option<Vec<u8>>,
    /// Client certificate chain and private key, PEM (`CAMUNDA_MTLS_CERT` / `_KEY`).
    pub(crate) identity: Option<(Vec<u8>, Vec<u8>)>,
}

impl TlsMaterial {
    /// Read and validate the configured material. Fails on unreadable files, on only one
    /// half of a client identity, and on `CAMUNDA_MTLS_KEY_PASSPHRASE` (encrypted keys
    /// are not supported by any backend).
    pub(crate) fn resolve(tls: &TlsConfig) -> Result<Self> {
        if !tls.is_configured() {
            return Ok(Self::default());
        }
        let ca_pem = read_pem(&tls.ca, &tls.ca_path, "CA certificate")?;
        let cert_pem = read_pem(&tls.cert, &tls.cert_path, "client certificate")?;
        let key_pem = read_pem(&tls.key, &tls.key_path, "client key")?;
        let identity = match (cert_pem, key_pem) {
            (Some(cert), Some(key)) => {
                warn_on_weak_key(&key);
                check_passphrase(tls.key_passphrase.as_deref())?;
                Some((cert, key))
            }
            (None, None) => None,
            _ => {
                return Err(CamundaError::config(
                    "mutual TLS requires both a client certificate (CAMUNDA_MTLS_CERT[_PATH]) and key (CAMUNDA_MTLS_KEY[_PATH])",
                ));
            }
        };
        Ok(Self { ca_pem, identity })
    }
}

/// Apply the configured TLS material to a [`reqwest::ClientBuilder`].
///
/// When no TLS material is configured the builder is returned unchanged.
#[cfg(test)]
pub(crate) fn apply_tls(
    builder: reqwest::ClientBuilder,
    tls: &TlsConfig,
) -> Result<reqwest::ClientBuilder> {
    apply_material(builder, &TlsMaterial::resolve(tls)?)
}

/// Apply already-resolved [`TlsMaterial`] to a [`reqwest::ClientBuilder`].
pub(crate) fn apply_material(
    mut builder: reqwest::ClientBuilder,
    material: &TlsMaterial,
) -> Result<reqwest::ClientBuilder> {
    if let Some(ca_pem) = &material.ca_pem {
        let cert = reqwest::Certificate::from_pem(ca_pem).map_err(|e| {
            CamundaError::config(format!("invalid CAMUNDA_MTLS_CA certificate: {e}"))
        })?;
        builder = builder.add_root_certificate(cert);
    }
    if let Some((cert, key)) = &material.identity {
        builder = builder.identity(build_identity(cert, key)?);
    }
    Ok(builder)
}

/// Build the rustls client configuration for the Falcon `wss://` command stream from the
/// same [`TlsMaterial`] the reqwest client uses.
///
/// It mirrors reqwest's `rustls` backend: the process-default crypto provider if one is
/// installed, else aws-lc-rs (whose defaults, with `prefer-post-quantum`, offer
/// X25519MLKEM768 first); the platform verifier with the custom CA as an extra root; and
/// the client certificate for mutual TLS. Like [`apply_tls`] it pins no versions, groups
/// or cipher suites.
#[cfg(feature = "rustls")]
pub(crate) fn falcon_rustls_config(
    material: &TlsMaterial,
) -> Result<std::sync::Arc<rustls::ClientConfig>> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use std::sync::Arc;

    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));

    let parse_certs = |pem: &[u8], what: &str| -> Result<Vec<CertificateDer<'static>>> {
        let certs = CertificateDer::pem_slice_iter(pem)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| CamundaError::config(format!("invalid {what}: {e}")))?;
        if certs.is_empty() {
            return Err(CamundaError::config(format!(
                "invalid {what}: no PEM certificate found"
            )));
        }
        Ok(certs)
    };

    let verifier = match &material.ca_pem {
        None => rustls_platform_verifier::Verifier::new(provider.clone()),
        Some(ca) => rustls_platform_verifier::Verifier::new_with_extra_roots(
            parse_certs(ca, "CAMUNDA_MTLS_CA certificate")?,
            provider.clone(),
        ),
    }
    .map_err(|e| CamundaError::config(format!("falcon TLS verifier: {e}")))?;

    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| CamundaError::config(format!("falcon TLS config: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier));

    let config = match &material.identity {
        None => builder.with_no_client_auth(),
        Some((cert, key)) => {
            let chain = parse_certs(cert, "client certificate")?;
            let key = PrivateKeyDer::from_pem_slice(key).map_err(|e| {
                CamundaError::config(format!("invalid client certificate/key: {e}"))
            })?;
            builder
                .with_client_auth_cert(chain, key)
                .map_err(|e| CamundaError::config(format!("invalid client certificate/key: {e}")))?
        }
    };
    Ok(Arc::new(config))
}

/// Resolve PEM bytes from an inline value (preferred) or a file path.
fn read_pem(inline: &Option<String>, path: &Option<String>, what: &str) -> Result<Option<Vec<u8>>> {
    if let Some(pem) = inline {
        return Ok(Some(pem.clone().into_bytes()));
    }
    if let Some(p) = path {
        let bytes = std::fs::read(p)
            .map_err(|e| CamundaError::config(format!("failed to read {what} from {p:?}: {e}")))?;
        return Ok(Some(bytes));
    }
    Ok(None)
}

/// Log one warning when the client key is EC P-256 or RSA under 3072 bits (CNSA 1.0
/// recommends ECDSA P-384 or RSA-3072+). Advisory only: the key is never rejected, and
/// unrecognised or encrypted material is silently skipped.
///
/// This runs inside `CamundaClient::new`, so the warning reaches only a subscriber that
/// is already installed: install your own, or call [`crate::logging::try_init`], before
/// constructing the client. `CamundaClient::init_logging` runs too late to see it.
fn warn_on_weak_key(key_pem: &[u8]) {
    if let Some(kind) = weak_key_kind(key_pem) {
        tracing::warn!(
            key_type = %kind,
            "mTLS client key is {kind}; CNSA 1.0 recommends ECDSA P-384 or RSA-3072+ \
             (Chrome distrusts P-256 CA keys from 2027-03-15). The key is still used."
        );
    }
}

/// Classify a PEM private key. Returns a description when it is weak by CNSA 1.0.
fn weak_key_kind(key_pem: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(key_pem).ok()?;
    let (label, der) = first_pem_block(text)?;
    match label.as_str() {
        "EC PRIVATE KEY" => ec_weak(&der),
        "RSA PRIVATE KEY" => rsa_weak(&der),
        "PRIVATE KEY" => pkcs8_weak(&der),
        _ => None,
    }
}

const OID_EC_PUBLIC_KEY: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
const OID_P256: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];
const OID_RSA_ENCRYPTION: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x01];

/// PrivateKeyInfo ::= SEQUENCE { version INTEGER, algorithm AlgorithmIdentifier,
/// privateKey OCTET STRING, ... }. Only the AlgorithmIdentifier is inspected for the
/// algorithm and curve, never the private-key bytes.
fn pkcs8_weak(der: &[u8]) -> Option<String> {
    let body = der_seq_body(der)?;
    let ((tag, _), rest) = der_next(body)?;
    if tag != 0x02 {
        return None;
    }
    let ((tag, alg), rest) = der_next(rest)?;
    if tag != 0x30 {
        return None;
    }
    let ((tag, oid), params) = der_next(alg)?;
    if tag != 0x06 {
        return None;
    }
    let ((tag, private_key), _) = der_next(rest)?;
    if tag != 0x04 {
        return None;
    }
    if oid == OID_EC_PUBLIC_KEY {
        let ((tag, curve), _) = der_next(params)?;
        (tag == 0x06 && curve == OID_P256).then(|| "EC P-256".to_string())
    } else if oid == OID_RSA_ENCRYPTION {
        rsa_weak(private_key)
    } else {
        None
    }
}

/// ECPrivateKey ::= SEQUENCE { version INTEGER, privateKey OCTET STRING,
/// parameters [0] ECParameters OPTIONAL, publicKey [1] BIT STRING OPTIONAL }.
/// Only the `[0]` named-curve parameter is inspected.
fn ec_weak(der: &[u8]) -> Option<String> {
    let body = der_seq_body(der)?;
    let ((tag, _), rest) = der_next(body)?;
    if tag != 0x02 {
        return None;
    }
    let ((tag, _), mut rest) = der_next(rest)?;
    if tag != 0x04 {
        return None;
    }
    while !rest.is_empty() {
        let ((tag, value), next) = der_next(rest)?;
        if tag == 0xA0 {
            let ((tag, curve), _) = der_next(value)?;
            return (tag == 0x06 && curve == OID_P256).then(|| "EC P-256".to_string());
        }
        rest = next;
    }
    None
}

/// RSAPrivateKey ::= SEQUENCE { version INTEGER, modulus INTEGER, ... }
fn rsa_weak(der: &[u8]) -> Option<String> {
    let body = der_seq_body(der)?;
    let (_, rest) = der_next(body)?;
    let ((tag, modulus), _) = der_next(rest)?;
    if tag != 0x02 {
        return None;
    }
    let first = modulus.iter().position(|&b| b != 0)?;
    let m = &modulus[first..];
    let bits = (m.len() - 1) * 8 + (8 - m[0].leading_zeros() as usize);
    (bits < 3072).then(|| format!("RSA-{bits}"))
}

fn der_seq_body(der: &[u8]) -> Option<&[u8]> {
    let ((tag, body), _) = der_next(der)?;
    (tag == 0x30).then_some(body)
}

/// One DER element `(tag, content)` followed by the remaining input.
type DerSplit<'a> = ((u8, &'a [u8]), &'a [u8]);

/// Split one DER TLV off the front: `((tag, value), rest)`.
fn der_next(der: &[u8]) -> Option<DerSplit<'_>> {
    let tag = *der.first()?;
    let first = *der.get(1)? as usize;
    let (len, hdr) = if first < 0x80 {
        (first, 2)
    } else {
        let n = first & 0x7F;
        if n == 0 || n > 4 {
            return None;
        }
        let mut len = 0usize;
        for i in 0..n {
            len = (len << 8) | *der.get(2 + i)? as usize;
        }
        (len, 2 + n)
    };
    let end = hdr.checked_add(len)?;
    Some(((tag, der.get(hdr..end)?), &der[end..]))
}

/// The first PEM block whose label ends in `PRIVATE KEY`, base64-decoded.
fn first_pem_block(text: &str) -> Option<(String, Vec<u8>)> {
    let mut lines = text.lines().map(str::trim);
    let label = loop {
        let line = lines.next()?;
        if let Some(l) = line
            .strip_prefix("-----BEGIN ")
            .and_then(|l| l.strip_suffix("-----"))
        {
            if l.ends_with("PRIVATE KEY") {
                break l.to_string();
            }
        }
    };
    let mut b64 = String::new();
    for line in lines {
        if line.starts_with("-----END ") {
            break;
        }
        if line.contains(':') {
            // Encrypted legacy PEM headers (Proc-Type / DEK-Info): cannot inspect.
            return None;
        }
        b64.push_str(line);
    }
    Some((label, base64_decode(&b64)?))
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut nbits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        } as u32;
        acc = (acc << 6) | v;
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            out.push((acc >> nbits) as u8);
            acc &= (1 << nbits) - 1;
        }
    }
    Some(out)
}

/// Encrypted client keys are not supported by any backend; name the reason.
#[cfg(feature = "native-tls")]
fn check_passphrase(passphrase: Option<&str>) -> Result<()> {
    if passphrase.is_some() {
        return Err(CamundaError::config(
            "CAMUNDA_MTLS_KEY_PASSPHRASE (encrypted client keys) is not supported with the native-tls backend; provide an unencrypted PEM key or build with the `rustls` feature",
        ));
    }
    Ok(())
}

/// Encrypted client keys are not supported by any backend; name the reason.
#[cfg(not(feature = "native-tls"))]
fn check_passphrase(passphrase: Option<&str>) -> Result<()> {
    if passphrase.is_some() {
        return Err(CamundaError::config(
            "CAMUNDA_MTLS_KEY_PASSPHRASE (encrypted client keys) is not supported; provide an unencrypted PEM key",
        ));
    }
    Ok(())
}

#[cfg(feature = "native-tls")]
fn build_identity(cert: &[u8], key: &[u8]) -> Result<reqwest::Identity> {
    reqwest::Identity::from_pkcs8_pem(cert, key)
        .map_err(|e| CamundaError::config(format!("invalid client certificate/key: {e}")))
}

#[cfg(all(feature = "rustls", not(feature = "native-tls")))]
fn build_identity(cert: &[u8], key: &[u8]) -> Result<reqwest::Identity> {
    // rustls expects the certificate chain and private key concatenated in one PEM buffer.
    let mut pem = Vec::with_capacity(cert.len() + key.len() + 1);
    pem.extend_from_slice(cert);
    pem.push(b'\n');
    pem.extend_from_slice(key);
    reqwest::Identity::from_pem(&pem)
        .map_err(|e| CamundaError::config(format!("invalid client certificate/key: {e}")))
}

#[cfg(not(any(feature = "native-tls", feature = "rustls")))]
fn build_identity(_cert: &[u8], _key: &[u8]) -> Result<reqwest::Identity> {
    Err(CamundaError::config(
        "mutual TLS requires a TLS backend; build with the `rustls` (default) or `native-tls` feature",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PEM-shaped but not valid material. Enough to reach the backend's parser, which is
    /// the branch under test; a real key would prove nothing extra here.
    const GARBAGE_PEM: &str =
        "-----BEGIN CERTIFICATE-----\nbm90LWEtY2VydA==\n-----END CERTIFICATE-----\n";

    /// A path that cannot exist, for the unreadable-file branch. Under the system temp
    /// directory so nothing is created anywhere surprising if the assumption ever breaks.
    fn missing_path(label: &str) -> String {
        std::env::temp_dir()
            .join(format!(
                "camunda-tls-absent-{}-{label}/material.pem",
                std::process::id()
            ))
            .to_string_lossy()
            .into_owned()
    }

    fn apply(tls: &TlsConfig) -> Result<reqwest::ClientBuilder> {
        apply_tls(reqwest::Client::builder(), tls)
    }

    /// How a path appears inside `read_pem`'s error message.
    ///
    /// `read_pem` formats the path with `{p:?}`, which quotes it and escapes separators. On
    /// unix that is the raw path in quotes, so a naive substring check passes; on Windows
    /// `C:\dir\material.pem` becomes `"C:\\dir\\material.pem"` and the same check fails
    /// against correct behaviour. Comparing against the Debug form keeps these assertions
    /// about the message and not about the platform's separator.
    fn as_reported(path: &str) -> String {
        format!("{path:?}")
    }

    /// Unwrap the message of a `CamundaError::Config`, failing the test on any other
    /// variant — every misconfiguration branch in this module is a configuration error, and
    /// a branch that started returning something else would be a behaviour change worth
    /// catching.
    fn config_error_message(result: Result<reqwest::ClientBuilder>) -> String {
        match result {
            Err(CamundaError::Config(msg)) => msg,
            Err(other) => panic!("expected CamundaError::Config, got {other:?}"),
            Ok(_) => panic!("expected the misconfiguration to be rejected"),
        }
    }

    fn key_pem(alg: &'static rcgen::SignatureAlgorithm) -> String {
        rcgen::KeyPair::generate_for(alg).unwrap().serialize_pem()
    }

    #[test]
    fn p256_key_is_flagged_as_weak() {
        assert_eq!(
            weak_key_kind(key_pem(&rcgen::PKCS_ECDSA_P256_SHA256).as_bytes()).as_deref(),
            Some("EC P-256")
        );
    }

    #[test]
    fn p384_and_ed25519_keys_are_not_flagged() {
        assert_eq!(
            weak_key_kind(key_pem(&rcgen::PKCS_ECDSA_P384_SHA384).as_bytes()),
            None
        );
        assert_eq!(
            weak_key_kind(key_pem(&rcgen::PKCS_ED25519).as_bytes()),
            None
        );
    }

    /// Minimal PKCS#1 / PKCS#8 RSA shells: only the modulus length matters here.
    fn rsa_pkcs1(bits: usize) -> Vec<u8> {
        let mut modulus = vec![0x00, 0x80];
        modulus.extend(std::iter::repeat_n(0u8, bits / 8 - 1));
        let mut body = vec![0x02, 0x01, 0x00];
        body.extend(tlv(0x02, &modulus));
        tlv(0x30, &body)
    }

    fn tlv(tag: u8, value: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        let len = value.len();
        if len < 0x80 {
            out.push(len as u8);
        } else {
            out.extend([0x82, (len >> 8) as u8, len as u8]);
        }
        out.extend_from_slice(value);
        out
    }

    fn pem(label: &str, der: &[u8]) -> String {
        const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut b = String::new();
        for chunk in der.chunks(3) {
            let n = chunk.iter().fold(0u32, |a, &x| (a << 8) | x as u32) << (8 * (3 - chunk.len()));
            for i in 0..4 {
                b.push(if i <= chunk.len() {
                    T[(n >> (18 - 6 * i)) as usize & 63] as char
                } else {
                    '='
                });
            }
        }
        format!("-----BEGIN {label}-----\n{b}\n-----END {label}-----\n")
    }

    #[test]
    fn rsa_key_size_is_classified() {
        let weak = pem("RSA PRIVATE KEY", &rsa_pkcs1(2048));
        assert_eq!(weak_key_kind(weak.as_bytes()).as_deref(), Some("RSA-2048"));
        let strong = pem("RSA PRIVATE KEY", &rsa_pkcs1(3072));
        assert_eq!(weak_key_kind(strong.as_bytes()), None);
        // PKCS#8 wrapping of the same 2048-bit key.
        let mut alg = tlv(0x06, OID_RSA_ENCRYPTION);
        alg.extend([0x05, 0x00]);
        let mut body = vec![0x02, 0x01, 0x00];
        body.extend(tlv(0x30, &alg));
        body.extend(tlv(0x04, &rsa_pkcs1(2048)));
        let pkcs8 = pem("PRIVATE KEY", &tlv(0x30, &body));
        assert_eq!(weak_key_kind(pkcs8.as_bytes()).as_deref(), Some("RSA-2048"));
    }

    /// Private-key bytes that happen to contain algorithm/curve OIDs must not drive the
    /// classification: only the AlgorithmIdentifier / SEC1 parameters count.
    #[test]
    fn oid_bytes_inside_private_key_are_ignored() {
        let mut planted = tlv(0x06, OID_EC_PUBLIC_KEY);
        planted.extend(tlv(0x06, OID_P256));
        planted.extend(tlv(0x06, OID_RSA_ENCRYPTION));
        // PKCS#8 P-384 whose scalar contains the P-256 OID.
        let p384: &[u8] = &[0x2B, 0x81, 0x04, 0x00, 0x22];
        let mut alg = tlv(0x06, OID_EC_PUBLIC_KEY);
        alg.extend(tlv(0x06, p384));
        let mut sec1 = vec![0x02, 0x01, 0x01];
        sec1.extend(tlv(0x04, &planted));
        let mut body = vec![0x02, 0x01, 0x00];
        body.extend(tlv(0x30, &alg));
        body.extend(tlv(0x04, &tlv(0x30, &sec1)));
        let key = pem("PRIVATE KEY", &tlv(0x30, &body));
        assert_eq!(weak_key_kind(key.as_bytes()), None);
        // PKCS#8 Ed25519 whose seed contains both EC OIDs and the RSA OID.
        let alg = tlv(0x06, &[0x2B, 0x65, 0x70]);
        let mut body = vec![0x02, 0x01, 0x00];
        body.extend(tlv(0x30, &alg));
        body.extend(tlv(0x04, &tlv(0x04, &planted)));
        let key = pem("PRIVATE KEY", &tlv(0x30, &body));
        assert_eq!(weak_key_kind(key.as_bytes()), None);
        // SEC1 P-384 whose private key contains the P-256 OID.
        let mut sec1 = vec![0x02, 0x01, 0x01];
        sec1.extend(tlv(0x04, &planted));
        sec1.extend(tlv(0xA0, &tlv(0x06, p384)));
        let key = pem("EC PRIVATE KEY", &tlv(0x30, &sec1));
        assert_eq!(weak_key_kind(key.as_bytes()), None);
        // Same SEC1 shape with a P-256 parameter is flagged.
        let mut sec1 = vec![0x02, 0x01, 0x01];
        sec1.extend(tlv(0x04, &[1u8; 32]));
        sec1.extend(tlv(0xA0, &tlv(0x06, OID_P256)));
        let key = pem("EC PRIVATE KEY", &tlv(0x30, &sec1));
        assert_eq!(weak_key_kind(key.as_bytes()).as_deref(), Some("EC P-256"));
    }

    #[test]
    fn unparseable_key_is_not_flagged() {
        assert_eq!(weak_key_kind(GARBAGE_PEM.as_bytes()), None);
        assert_eq!(weak_key_kind(b"not pem"), None);
    }

    /// Run `f` under a scoped subscriber and return everything it logged.
    fn captured_logs(f: impl FnOnce()) -> String {
        use std::sync::{Arc, Mutex};
        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let sink = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || sink.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        let out = buf.0.lock().unwrap().clone();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn weak_client_key_emits_a_warning() {
        let logs = captured_logs(|| {
            warn_on_weak_key(key_pem(&rcgen::PKCS_ECDSA_P256_SHA256).as_bytes());
            warn_on_weak_key(&pem("RSA PRIVATE KEY", &rsa_pkcs1(2048)).into_bytes());
        });
        assert!(logs.contains("WARN"), "{logs}");
        assert!(logs.contains("mTLS client key is EC P-256"), "{logs}");
        assert!(logs.contains("mTLS client key is RSA-2048"), "{logs}");
    }

    #[test]
    fn strong_client_key_emits_no_warning() {
        let logs = captured_logs(|| {
            warn_on_weak_key(key_pem(&rcgen::PKCS_ECDSA_P384_SHA384).as_bytes());
            warn_on_weak_key(key_pem(&rcgen::PKCS_ED25519).as_bytes());
        });
        assert!(logs.is_empty(), "{logs}");
    }

    /// A P-256 client identity is a warning, never a rejection.
    #[cfg(any(feature = "native-tls", feature = "rustls"))]
    #[test]
    fn p256_client_identity_is_accepted() {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = rcgen::CertificateParams::new(vec!["client".to_string()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        assert!(apply(&TlsConfig {
            cert: Some(cert.pem()),
            key: Some(key.serialize_pem()),
            ..TlsConfig::default()
        })
        .is_ok());
    }

    #[test]
    fn no_tls_material_is_a_no_op() {
        assert!(
            apply(&TlsConfig::default()).is_ok(),
            "an unconfigured TlsConfig must leave the builder alone"
        );
    }

    /// Half an identity is a misconfiguration, not a partial one: sending a certificate
    /// with no key (or the reverse) cannot authenticate anything, so it must fail loudly at
    /// construction rather than at the first request.
    #[test]
    fn certificate_without_key_is_rejected() {
        let msg = config_error_message(apply(&TlsConfig {
            cert: Some(GARBAGE_PEM.to_string()),
            ..TlsConfig::default()
        }));
        assert!(
            msg.contains("CAMUNDA_MTLS_CERT") && msg.contains("CAMUNDA_MTLS_KEY"),
            "the error should name both variables the user needs to set: {msg}"
        );
    }

    #[test]
    fn key_without_certificate_is_rejected() {
        let msg = config_error_message(apply(&TlsConfig {
            key: Some(GARBAGE_PEM.to_string()),
            ..TlsConfig::default()
        }));
        assert!(
            msg.contains("CAMUNDA_MTLS_CERT") && msg.contains("CAMUNDA_MTLS_KEY"),
            "the error should name both variables the user needs to set: {msg}"
        );
    }

    /// A `*_PATH` pointing at a file that is missing or unreadable must say which file and
    /// what went wrong — this is the single most common mTLS misconfiguration, and a bare
    /// "invalid configuration" would send the user looking in the wrong place.
    #[test]
    fn unreadable_ca_path_names_the_file() {
        let path = missing_path("ca");
        let msg = config_error_message(apply(&TlsConfig {
            ca_path: Some(path.clone()),
            ..TlsConfig::default()
        }));
        assert!(
            msg.contains(&as_reported(&path)),
            "the error should name the unreadable file: {msg}"
        );
        assert!(
            msg.contains("CA certificate"),
            "the error should say which piece of material it is: {msg}"
        );
    }

    #[test]
    fn unreadable_client_certificate_path_names_the_file() {
        let path = missing_path("cert");
        let msg = config_error_message(apply(&TlsConfig {
            cert_path: Some(path.clone()),
            key: Some(GARBAGE_PEM.to_string()),
            ..TlsConfig::default()
        }));
        assert!(
            msg.contains(&as_reported(&path)) && msg.contains("client certificate"),
            "the error should name the unreadable client certificate: {msg}"
        );
    }

    #[test]
    fn unreadable_client_key_path_names_the_file() {
        let path = missing_path("key");
        let msg = config_error_message(apply(&TlsConfig {
            cert: Some(GARBAGE_PEM.to_string()),
            key_path: Some(path.clone()),
            ..TlsConfig::default()
        }));
        assert!(
            msg.contains(&as_reported(&path)) && msg.contains("client key"),
            "the error should name the unreadable client key: {msg}"
        );
    }

    /// On `native-tls`, `reqwest::Certificate::from_pem` parses eagerly, so a malformed CA
    /// is caught at configuration time and named.
    #[cfg(feature = "native-tls")]
    #[test]
    fn malformed_ca_pem_is_rejected() {
        let msg = config_error_message(apply(&TlsConfig {
            ca: Some("not a pem at all".to_string()),
            ..TlsConfig::default()
        }));
        assert!(
            msg.contains("CAMUNDA_MTLS_CA"),
            "the error should name the variable holding the bad material: {msg}"
        );
    }

    /// The same input on the `rustls` backend is **accepted** at configuration time:
    /// `reqwest::Certificate::from_pem` does not parse eagerly there, so `apply_tls`
    /// returns `Ok` and nothing reports that the configured CA is unusable.
    ///
    /// This is a real divergence between the two backends, not a quirk of the test — the
    /// same `CAMUNDA_MTLS_CA` value is a startup error under `native-tls` and silence under
    /// `rustls`, where it surfaces later as a connection failure or as a root that was never
    /// added. Which behaviour is correct (and whether the SDK should validate the PEM itself
    /// so both backends agree) is a decision beyond this test-coverage change, so the test
    /// pins what actually happens today and makes any future change to it visible in a diff.
    /// CI builds default features (`rustls`) only, so the `native-tls` test above runs only in
    /// a `--no-default-features --features native-tls` build.
    #[cfg(all(feature = "rustls", not(feature = "native-tls")))]
    #[test]
    fn malformed_ca_pem_is_accepted_at_configuration_time_on_rustls() {
        assert!(
            apply(&TlsConfig {
                ca: Some("not a pem at all".to_string()),
                ..TlsConfig::default()
            })
            .is_ok(),
            "documenting current rustls behaviour: a malformed CA is not caught here"
        );
    }

    /// Reaching the backend's identity parser with unusable material must surface as a
    /// configuration error, not a panic and not a success that fails later at connect time.
    /// Both backends produce the same message, so this holds whichever feature is enabled.
    #[cfg(any(feature = "native-tls", feature = "rustls"))]
    #[test]
    fn malformed_client_identity_is_rejected() {
        let msg = config_error_message(apply(&TlsConfig {
            cert: Some(GARBAGE_PEM.to_string()),
            key: Some(GARBAGE_PEM.to_string()),
            ..TlsConfig::default()
        }));
        assert!(
            msg.contains("client certificate/key"),
            "the error should point at the identity material: {msg}"
        );
    }

    /// Inline PEM takes precedence over `*_PATH`. Pinned by pairing a present inline value
    /// with a path that cannot be read: if precedence were the other way round — or if both
    /// were read — this would fail with a file error instead of reaching the parser.
    #[cfg(any(feature = "native-tls", feature = "rustls"))]
    #[test]
    fn inline_pem_takes_precedence_over_path() {
        let path = missing_path("precedence");
        let msg = config_error_message(apply(&TlsConfig {
            cert: Some(GARBAGE_PEM.to_string()),
            cert_path: Some(path.clone()),
            key: Some(GARBAGE_PEM.to_string()),
            key_path: Some(path.clone()),
            ..TlsConfig::default()
        }));
        assert!(
            !msg.contains(&as_reported(&path)),
            "the unreadable path must never have been opened: {msg}"
        );
        assert!(
            msg.contains("client certificate/key"),
            "the inline material should be what reached the parser: {msg}"
        );
    }

    /// Encrypted client keys are rejected on both backends today, and which backend is
    /// compiled in is a `#[cfg]` choice — so a feature-flag change could flip this
    /// behaviour with nothing to catch it. Asserting the rejection on whichever backend is
    /// built keeps that honest.
    #[cfg(any(feature = "native-tls", feature = "rustls"))]
    #[test]
    fn key_passphrase_is_rejected_with_a_named_reason() {
        let msg = config_error_message(apply(&TlsConfig {
            cert: Some(GARBAGE_PEM.to_string()),
            key: Some(GARBAGE_PEM.to_string()),
            key_passphrase: Some("hunter2".to_string()),
            ..TlsConfig::default()
        }));
        assert!(
            msg.contains("CAMUNDA_MTLS_KEY_PASSPHRASE"),
            "the error should name the unsupported variable: {msg}"
        );
    }

    /// Documents current behaviour rather than endorsing it: `TlsConfig::is_configured`
    /// deliberately ignores `key_passphrase`, so a passphrase set on its own skips the whole
    /// TLS block and `apply_tls` returns `Ok` — the passphrase is silently ignored rather
    /// than reported. That is a reasonable reading (a passphrase alone configures nothing to
    /// apply it to) and an unhelpful one (the user asked for something and got silence), and
    /// choosing between them is a behaviour decision this test does not make. It exists so
    /// that whichever way it is decided, the change is deliberate and visible in a diff.
    #[test]
    fn passphrase_alone_is_currently_ignored_not_rejected() {
        let tls = TlsConfig {
            key_passphrase: Some("hunter2".to_string()),
            ..TlsConfig::default()
        };
        assert!(
            !tls.is_configured(),
            "is_configured ignores key_passphrase by design"
        );
        assert!(
            apply(&tls).is_ok(),
            "a passphrase with no certificate or key is currently accepted and ignored"
        );
    }
}
