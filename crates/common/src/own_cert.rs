//! A server's own certificate, inside its boxes. Without a domain a server on the internet has a
//! real certificate for its address, and one on a home's or an office's network only its own word.
//! Browsers warn about that one, but the apps it runs may take it: they ask this very server, for
//! their files and for each other. The router gives a box the certificate in a variable (`ENV`);
//! the runtime, and the builder for a build, makes files of it and says where they are, in the
//! words that Node.js, Python, Go and curl know.
//!
//! It vouches for the server's address alone: it isn't an authority that could sign for others.

use std::path::Path;

/// The certificate, as PEM. Taken out before the app starts.
pub const ENV: &str = "FORKRAIL_SERVER_CERT";
/// The system's certificate authorities: Lambda's own image, then Debian's place for them.
pub const AUTHORITIES: [&str; 2] = ["/etc/pki/tls/certs/ca-bundle.crt", "/etc/ssl/certs/ca-certificates.crt"];

/// Write what makes a program trust `cert` into `dir`, and the variables that say so: Node.js adds
/// it to the authorities it brings; the others take a file instead of the system's, so theirs has
/// all of those too.
pub fn trust(cert: &str, dir: &Path) -> std::io::Result<Vec<(&'static str, String)>> {
    let (own, all) = (dir.join("server-cert.pem"), dir.join("authorities.pem"));
    std::fs::write(&own, cert)?;
    let mut bundle = AUTHORITIES.iter().find_map(|file| std::fs::read(file).ok()).unwrap_or_default();
    bundle.push(b'\n');
    bundle.extend(cert.as_bytes());
    std::fs::write(&all, bundle)?;
    let (own, all) = (own.display().to_string(), all.display().to_string());
    Ok(vec![("NODE_EXTRA_CA_CERTS", own), ("SSL_CERT_FILE", all.clone()), ("REQUESTS_CA_BUNDLE", all)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beside_the_systems_own() {
        let dir = std::env::temp_dir().join(format!("forkrail-own-cert-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let vars = trust("CERT\n", &dir).unwrap();
        assert_eq!(vars.iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["NODE_EXTRA_CA_CERTS", "SSL_CERT_FILE", "REQUESTS_CA_BUNDLE"]);
        assert_eq!(std::fs::read_to_string(&vars[0].1).unwrap(), "CERT\n");
        let all = std::fs::read(&vars[1].1).unwrap();
        assert!(all.ends_with(b"\nCERT\n"));
        assert!(AUTHORITIES.iter().find_map(|f| std::fs::read(f).ok()).is_none_or(|system| all.starts_with(&system)));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
