//! The log store (`crates/logs`): what the analytics box is on AWS. It listens on the boxes'
//! network, where the router writes to it in plain HTTP, and the CLI and the dashboard ask it over
//! HTTPS with the certificate pinned, as they do on AWS (`state/analytics/`). One port has both: a
//! TLS connection says so in its first byte.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use forkrail_cli::deploy::Ctx;
use forkrail_common::install::{ANALYTICS_CERT_KEY, ANALYTICS_ENDPOINT_KEY, CLICKHOUSE_BUILDLOG_PARAM, CLICKHOUSE_READER_PARAM};
use forkrail_logs::{Limits, Logs, User, Writes};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tracing::warn;

use crate::setup;

/// The user the CLI and the dashboard ask as, and the database's name: as on the analytics box.
const READER: &str = "reader";
const DATABASE: &str = "forkrail";
/// How long a new connection may take to say what it is.
const GREETING: Duration = Duration::from_secs(10);
/// The first byte of a TLS connection: a handshake record.
const TLS_HANDSHAKE: u8 = 0x16;

pub struct Settings {
    pub listen: SocketAddr,
    /// The password of `ingest`, who writes: the router's.
    pub key: String,
    pub limits: Limits,
}

/// Open the store in `dir`, answer there, and say in the install's state where it is.
pub async fn start(ctx: &Ctx, dir: &Path, settings: Settings) -> Result<(Arc<Logs>, JoinHandle<()>)> {
    let secrets = aws_sdk_ssm::Client::new(&ctx.config);
    let user = |name: &str, password, reads, writes| User { name: name.to_owned(), password, reads, writes };
    let users = vec![
        user("ingest", settings.key, true, Writes::All),
        user(READER, setup::secret(&secrets, CLICKHOUSE_READER_PARAM).await?, true, Writes::Nothing),
        user("buildlog", setup::secret(&secrets, CLICKHOUSE_BUILDLOG_PARAM).await?, false, Writes::One("build_logs".into())),
    ];
    std::fs::create_dir_all(dir).with_context(|| format!("making {}", dir.display()))?;
    let (config, limits) = (dir.join("rows"), settings.limits);
    let logs = tokio::task::spawn_blocking(move || Logs::open(forkrail_logs::Config { dir: config, users, limits })).await?.map_err(anyhow::Error::msg)?;
    let (certificate, acceptor) = tls(&dir.join("tls.pem"), settings.listen).context("the log store's certificate")?;
    let listener = crate::listen(settings.listen).await?;
    let serving = tokio::spawn(answer(listener, acceptor, logs.clone()));

    let endpoint = serde_json::json!({"public_ip": settings.listen.ip(), "https_port": settings.listen.port(), "reader_user": READER, "database": DATABASE});
    ctx.store.put_bytes(ANALYTICS_CERT_KEY, certificate.into_bytes(), "application/x-pem-file").await?;
    ctx.store.put_bytes(ANALYTICS_ENDPOINT_KEY, serde_json::to_vec_pretty(&endpoint)?, "application/json").await?;
    Ok((logs, serving))
}

/// The store's own certificate, made once and kept with its key in `file`, and what it's shown with.
fn tls(file: &Path, address: SocketAddr) -> Result<(String, TlsAcceptor)> {
    let pem = match std::fs::read_to_string(file) {
        Ok(pem) => pem,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut params = rcgen::CertificateParams::new(vec![address.ip().to_string()])?;
            // As `openssl req -x509` makes the analytics box's: it's its own authority.
            params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            let key = rcgen::KeyPair::generate()?;
            let pem = params.self_signed(&key)?.pem() + &key.serialize_pem();
            // Whole or not at all; this process's files are its user's alone (setup.sh's UMask).
            let new = file.with_extension("new");
            std::fs::write(&new, &pem)?;
            std::fs::rename(&new, file)?;
            pem
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", file.display())),
    };
    let certificate = CertificateDer::from_pem_slice(pem.as_bytes())?;
    let key = PrivateKeyDer::from_pem_slice(pem.as_bytes())?;
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider).with_safe_default_protocol_versions()?.with_no_client_auth().with_single_cert(vec![certificate], key)?;
    let end = "-----END CERTIFICATE-----\n";
    let shown = pem.find(end).map(|at| pem[..at + end.len()].to_owned()).context("no certificate in it")?;
    Ok((shown, TlsAcceptor::from(Arc::new(config))))
}

async fn answer(listener: TcpListener, acceptor: TlsAcceptor, logs: Arc<Logs>) {
    loop {
        match listener.accept().await {
            Ok((io, _)) => {
                tokio::spawn(connection(io, acceptor.clone(), logs.clone()));
            }
            Err(e) => {
                warn!(error = %e, "the log store can't take a connection");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn connection(io: TcpStream, acceptor: TlsAcceptor, logs: Arc<Logs>) {
    let _ = io.set_nodelay(true);
    let mut first = [0];
    match tokio::time::timeout(GREETING, io.peek(&mut first)).await {
        Ok(Ok(1)) if first[0] == TLS_HANDSHAKE => {
            if let Ok(Ok(io)) = tokio::time::timeout(GREETING, acceptor.accept(io)).await {
                logs.serve(io).await;
            }
        }
        Ok(Ok(1)) => logs.serve(io).await,
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_certificate_is_made_once_and_its_key_stays_in_the_file() {
        let file = std::env::temp_dir().join(format!("forkrail-logs-tls-{}.pem", std::process::id()));
        let _ = std::fs::remove_file(&file);
        let address = "198.18.0.1:9004".parse().unwrap();
        let (first, _) = tls(&file, address).unwrap();
        let (again, _) = tls(&file, address).unwrap();
        assert_eq!(first, again);
        assert!(first.starts_with("-----BEGIN CERTIFICATE-----") && !first.contains("KEY"), "{first}");
        assert!(std::fs::read_to_string(&file).unwrap().contains("PRIVATE KEY"));
        std::fs::remove_file(&file).unwrap();
    }
}
