//! A Let's Encrypt certificate for a bare address, so that a server's dashboard has HTTPS before it
//! has a domain (phase 0 of the server version proves it; `acme.rs` will do it).
//!
//!     address-certificate ADDRESS OUT_DIR [production]
//!
//! It answers the HTTP-01 challenge on port 80 itself and writes `cert.pem` and `key.pem`. Such
//! certificates only come with Let's Encrypt's `shortlived` profile: valid for 6 days.

use std::io::{Read, Write};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use instant_acme::{Account, AuthorizationStatus, ChallengeType, Identifier, LetsEncrypt, NewAccount, NewOrder, OrderStatus, RetryPolicy};

type Error = Box<dyn std::error::Error + Send + Sync>;

#[tokio::main]
async fn main() -> Result<(), Error> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [address, out, rest @ ..] = args.as_slice() else { return Err("address-certificate ADDRESS OUT_DIR [production]".into()) };
    let address: IpAddr = address.parse()?;
    let directory = if rest == ["production"] { LetsEncrypt::Production } else { LetsEncrypt::Staging };
    let _ = rustls::crypto::ring::default_provider().install_default();
    let started = Instant::now();

    let answer: Arc<Mutex<Option<(String, String)>>> = Arc::default();
    let listener = std::net::TcpListener::bind(("0.0.0.0", 80))?;
    let served = answer.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut head = [0; 4096];
            let n = stream.read(&mut head).unwrap_or(0);
            let head = String::from_utf8_lossy(&head[..n]).into_owned();
            let found = served.lock().unwrap().clone().filter(|(token, _)| head.starts_with(&format!("GET /.well-known/acme-challenge/{token} ")));
            let (status, body) = found.map_or(("404 Not Found", String::new()), |(_, body)| ("200 OK", body));
            let _ = write!(stream, "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
        }
    });

    let new = NewAccount { contact: &[], terms_of_service_agreed: true, only_return_existing: false };
    let (account, _) = Account::builder()?.create(&new, directory.url().to_owned(), None).await?;
    println!("profiles: {:?}", account.profiles().map(|p| p.name.to_owned()).collect::<Vec<_>>());
    let mut order = account.new_order(&NewOrder::new(&[Identifier::Ip(address)]).profile("shortlived")).await?;
    {
        let mut authorizations = order.authorizations();
        while let Some(authorization) = authorizations.next().await {
            let mut authorization = authorization?;
            if authorization.status == AuthorizationStatus::Valid {
                continue;
            }
            let mut challenge = authorization.challenge(ChallengeType::Http01).ok_or("no http-01 challenge was offered")?;
            *answer.lock().unwrap() = Some((challenge.token.clone(), challenge.key_authorization().as_str().to_owned()));
            challenge.set_ready().await?;
        }
    }
    let status = order.poll_ready(&RetryPolicy::new().timeout(Duration::from_secs(120))).await?;
    if status != OrderStatus::Ready {
        return Err(format!("the order is {status:?}: {:?}", order.state().error).into());
    }
    let key = rcgen::KeyPair::generate()?;
    let mut params = rcgen::CertificateParams::new(vec![address.to_string()])?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    order.finalize_csr(params.serialize_request(&key)?.der()).await?;
    let cert = order.poll_certificate(&RetryPolicy::new().timeout(Duration::from_secs(120))).await?;
    std::fs::write(format!("{out}/cert.pem"), cert)?;
    let mut file = std::os::unix::fs::OpenOptionsExt::mode(std::fs::OpenOptions::new().create(true).write(true).truncate(true), 0o600).open(format!("{out}/key.pem"))?;
    file.write_all(key.serialize_pem().as_bytes())?;
    println!("a certificate for {address} in {:.1} s", started.elapsed().as_secs_f32());
    Ok(())
}
