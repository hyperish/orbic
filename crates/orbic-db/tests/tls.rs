//! PostgreSQL over TLS (`docs/02-architecture.md` §3, 2026-12-08): sqlx is
//! built with rustls, so `sslmode=require` and `verify-full` work and
//! `prefer` (the default) uses TLS when the server offers it, instead of
//! failing or silently staying in plaintext.
//!
//! The server is `HYPERISH_TEST_POSTGRES_URL`, as for every PostgreSQL test
//! here. In front of it, [`TlsFront`] accepts only TLS, so these tests fail
//! on a build without TLS whatever the server's own `ssl` setting is.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine as _;
use orbic_db::Db;
use orbic_db::testing::POSTGRES_URL_ENV;
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::ring;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

/// The first message of a client asking for TLS: length 8, code 80877103
/// (PostgreSQL protocol, "SSLRequest").
const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];

fn server_url() -> String {
    std::env::var(POSTGRES_URL_ENV)
        .unwrap_or_else(|_| panic!("{POSTGRES_URL_ENV} is not set; PostgreSQL tests need a server"))
}

/// `scheme://user:password@`, `host:port` and the rest (`/db?query`) of a
/// PostgreSQL URL.
fn split(url: &str) -> (String, String, String) {
    let (scheme, rest) = url.split_once("://").expect("a postgres:// URL");
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let (user, host) = match authority.rsplit_once('@') {
        Some((user, host)) => (format!("{user}@"), host),
        None => (String::new(), authority),
    };
    let host = if host.rsplit_once(':').is_some_and(|(_, p)| !p.contains(']')) {
        host.to_owned()
    } else {
        format!("{host}:5432")
    };
    let tail = if tail.is_empty() { "/" } else { tail };
    (format!("{scheme}://{user}"), host, tail.to_owned())
}

/// `url` with one more query parameter.
fn with_param(url: &str, param: &str) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}{param}")
}

fn pem(label: &str, der: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for line in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).unwrap());
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

/// A PostgreSQL server that speaks only TLS. It answers a client's
/// `SSLRequest` with `S`, completes a rustls handshake with a certificate
/// for 127.0.0.1 from a throwaway CA, and relays the decrypted stream to the
/// test server. A client that starts in plaintext is hung up on, as a
/// `hostssl`-only server does.
struct TlsFront {
    /// `scheme://user:password@127.0.0.1:port/db`.
    url: String,
    /// The CA, as a PEM file for `sslrootcert`.
    ca: PathBuf,
    handshakes: Arc<AtomicUsize>,
}

impl TlsFront {
    async fn start() -> TlsFront {
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "orbic test CA");
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let issuer = Issuer::new(ca_params, ca_key);
        let leaf_key = KeyPair::generate().unwrap();
        let leaf = CertificateParams::new(vec!["127.0.0.1".to_owned()])
            .unwrap()
            .signed_by(&leaf_key, &issuer)
            .unwrap();

        let config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
            )
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));

        static N: AtomicUsize = AtomicUsize::new(0);
        let ca = std::env::temp_dir().join(format!(
            "orbic-tls-ca-{}-{}.pem",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&ca, pem("CERTIFICATE", ca_cert.der())).unwrap();

        let (prefix, upstream, tail) = split(&server_url());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handshakes = Arc::new(AtomicUsize::new(0));
        let counted = handshakes.clone();
        tokio::spawn(async move {
            loop {
                let Ok((client, _)) = listener.accept().await else {
                    continue;
                };
                tokio::spawn(relay(
                    client,
                    acceptor.clone(),
                    upstream.clone(),
                    counted.clone(),
                ));
            }
        });
        TlsFront {
            url: format!("{prefix}127.0.0.1:{port}{tail}"),
            ca,
            handshakes,
        }
    }

    fn handshakes(&self) -> usize {
        self.handshakes.load(Ordering::SeqCst)
    }
}

impl Drop for TlsFront {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.ca);
    }
}

async fn relay(
    mut client: TcpStream,
    acceptor: TlsAcceptor,
    upstream: String,
    handshakes: Arc<AtomicUsize>,
) {
    let mut first = [0u8; 8];
    if client.read_exact(&mut first).await.is_err() || first != SSL_REQUEST {
        return;
    }
    if client.write_all(b"S").await.is_err() {
        return;
    }
    let Ok(mut tls) = acceptor.accept(client).await else {
        return;
    };
    handshakes.fetch_add(1, Ordering::SeqCst);
    let Ok(mut server) = TcpStream::connect(upstream.as_str()).await else {
        return;
    };
    let _ = tokio::io::copy_bidirectional(&mut tls, &mut server).await;
}

/// Connects, runs a statement and closes.
async fn round_trip(url: &str) -> Result<(), String> {
    let db = Db::connect(url).await.map_err(|e| e.message().to_owned())?;
    let done = db.execute_script("SELECT 1").await;
    db.close().await;
    done.map_err(|e| e.message().to_owned())
}

#[tokio::test]
async fn require_and_prefer_use_tls() {
    let front = TlsFront::start().await;
    for mode in ["prefer", "require"] {
        let before = front.handshakes();
        round_trip(&with_param(&front.url, &format!("sslmode={mode}")))
            .await
            .unwrap_or_else(|e| panic!("sslmode={mode}: {e}"));
        assert!(
            front.handshakes() > before,
            "sslmode={mode} connected without a TLS handshake"
        );
    }
}

#[tokio::test]
async fn verify_full_checks_the_server_certificate() {
    let front = TlsFront::start().await;
    let trusted = with_param(
        &with_param(&front.url, "sslmode=verify-full"),
        &format!("sslrootcert={}", front.ca.display()),
    );
    round_trip(&trusted)
        .await
        .unwrap_or_else(|e| panic!("verify-full with the CA: {e}"));
    assert!(front.handshakes() > 0);

    // Without the CA the certificate is unknown: refused, not downgraded.
    let before = front.handshakes();
    let e = round_trip(&with_param(&front.url, "sslmode=verify-full"))
        .await
        .expect_err("an untrusted certificate was accepted");
    assert_eq!(front.handshakes(), before, "{e}");
}

/// The test server itself: with `ssl = on` (CI turns it on), `require`
/// connects and the session is encrypted; with it off, `require` fails
/// rather than falling back to plaintext.
#[tokio::test]
async fn require_against_the_server_is_encrypted_or_refused() {
    let url = server_url();
    let encrypted = "DO $$ BEGIN IF NOT (SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()) THEN RAISE EXCEPTION 'this session is not encrypted'; END IF; END $$";
    match Db::connect(&with_param(&url, "sslmode=require")).await {
        Ok(db) => {
            let done = db.execute_script(encrypted).await;
            db.close().await;
            done.unwrap_or_else(|e| panic!("{}", e.message()));
            eprintln!("the test server offers TLS: the session was encrypted");
        }
        Err(refused) => {
            let db = Db::connect(&url).await.unwrap();
            let off = db
                .execute_script(
                    "DO $$ BEGIN IF current_setting('ssl') <> 'off' THEN RAISE EXCEPTION 'ssl is on'; END IF; END $$",
                )
                .await;
            db.close().await;
            off.unwrap_or_else(|_| {
                panic!(
                    "the server offers TLS but sslmode=require failed: {}",
                    refused.message()
                )
            });
            eprintln!("the test server has ssl = off: sslmode=require was refused");
        }
    }
}

#[test]
fn urls_split_into_credentials_host_and_database() {
    assert_eq!(
        split("postgres://u:p@127.0.0.1:5432/postgres"),
        (
            "postgres://u:p@".to_owned(),
            "127.0.0.1:5432".to_owned(),
            "/postgres".to_owned()
        )
    );
    assert_eq!(
        split("postgresql://localhost"),
        (
            "postgresql://".to_owned(),
            "localhost:5432".to_owned(),
            "/".to_owned()
        )
    );
    assert_eq!(
        split("postgres://u@[::1]:6543/db?x=1").1,
        "[::1]:6543".to_owned()
    );
    assert_eq!(split("postgres://u@[::1]/db").1, "[::1]:5432".to_owned());
}
