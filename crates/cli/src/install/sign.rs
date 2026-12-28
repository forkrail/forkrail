//! Signed releases. An install's upgrader (deploy/install/upgrade.yaml) takes a release it was
//! never built with: the one an owner picks in the dashboard. A CLI names the one release it
//! installs by its SHA-256, built into it (download.rs `pinned`); the upgrader can't, so it takes
//! only a release whose `.sha256` file is signed with forkrail's release key, whose public half is
//! built into it here. Whoever could change the published files (a GitHub account, a mirror) can't
//! sign them, so they can't put code of theirs in every install that upgrades.
//!
//! The signature is Ed25519 over the exact bytes of `forkrail-release-<version>.tar.sha256`
//! (`<sha256>  forkrail-release-<version>.tar`), as base64 in `<that file>.sig`. The file names
//! the version, so an older release's signature can't be passed off as a newer one's.
//! `forkrail release-key new` makes the key, kept on the machine that publishes; deploy/release/
//! publish.sh signs with it (`forkrail release-key sign`).

use std::path::Path;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};

/// The public key releases are signed with, as base64: deploy/release/release-key.pub, or the
/// `FORKRAIL_RELEASE_KEY` the build was given (a test release's own key).
fn public_key_text() -> &'static str {
    match option_env!("FORKRAIL_RELEASE_KEY") {
        Some(key) if !key.trim().is_empty() => key,
        _ => include_str!("../../../../deploy/release/release-key.pub"),
    }
}

/// The release key's 32 bytes, when this build has one.
pub fn public_key() -> Option<Vec<u8>> {
    let text = public_key_text().lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('#'))?;
    let bytes = base64::engine::general_purpose::STANDARD.decode(text).ok()?;
    (bytes.len() == 32).then_some(bytes)
}

/// The release file's name for `version`, as the `.sha256` file names it.
fn tar_name(version: &str) -> String {
    super::download::file_name(version)
}

/// The SHA-256 of `version`'s release, from its `.sha256` file (`sha256_file`, its exact bytes)
/// once `signature` (the `.sig` file's text) is the release key's over it, and the file names
/// this version's release.
pub fn verify(version: &str, sha256_file: &[u8], signature: &str) -> Result<String> {
    verify_named(&tar_name(version), sha256_file, signature)
}

/// The same for another of a release's files, which its `.sha256` calls `named`.
pub fn verify_named(named: &str, sha256_file: &[u8], signature: &str) -> Result<String> {
    let key = public_key().context("this build has no release key, so it can't check a release's signature")?;
    verify_with(&key, named, sha256_file, signature)
}

fn verify_with(key: &[u8], named: &str, sha256_file: &[u8], signature: &str) -> Result<String> {
    let signature = base64::engine::general_purpose::STANDARD.decode(signature.trim()).context("the release's signature isn't base64")?;
    UnparsedPublicKey::new(&ED25519, key)
        .verify(sha256_file, &signature)
        .map_err(|_| anyhow::anyhow!("the release's signature isn't forkrail's: its files may have been changed since forkrail published them"))?;
    let text = std::str::from_utf8(sha256_file).context("the release's .sha256 isn't text")?;
    let mut words = text.split_whitespace();
    let (Some(sha256), Some(name)) = (words.next(), words.next()) else { bail!("the release's .sha256 says nothing") };
    let name = name.trim_start_matches('*');
    if name != named {
        bail!("the signed .sha256 is {name}'s, not {named}'s");
    }
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        bail!("the signed .sha256 holds no SHA-256");
    }
    Ok(sha256.to_owned())
}

/// `forkrail release-key new DIR`: a new release key, the private half in `DIR/release-key.pk8`
/// (only this user can read it) and the public half in `DIR/release-key.pub`, for
/// deploy/release/release-key.pub.
pub fn new_key(dir: &Path) -> Result<()> {
    let private = dir.join("release-key.pk8");
    if private.exists() {
        bail!("{} exists already: a release key is made once", private.display());
    }
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| anyhow::anyhow!("couldn't make a key"))?;
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).map_err(|_| anyhow::anyhow!("couldn't read the new key"))?;
    std::fs::create_dir_all(dir)?;
    write_private(&private, pkcs8.as_ref())?;
    let public = base64::engine::general_purpose::STANDARD.encode(pair.public_key().as_ref());
    std::fs::write(dir.join("release-key.pub"), format!("{public}\n"))?;
    eprintln!("Release key made: {} (keep it safe, never commit it), public half {public}", private.display());
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path).with_context(|| format!("creating {}", path.display()))?;
    file.write_all(bytes)?;
    Ok(())
}

/// `forkrail release-key sign --key KEY FILE`: `FILE.sig`, the signature of FILE's bytes. Only
/// with the key this build names (deploy/release/release-key.pub): a mixed-up key file is caught
/// here, not by every install that refuses the release.
pub fn sign_file(key: &Path, file: &Path) -> Result<()> {
    let pkcs8 = std::fs::read(key).with_context(|| format!("reading {}", key.display()))?;
    let pair = Ed25519KeyPair::from_pkcs8(&pkcs8).map_err(|_| anyhow::anyhow!("{} isn't a release key", key.display()))?;
    if public_key().as_deref() != Some(pair.public_key().as_ref()) {
        bail!("{} isn't the key deploy/release/release-key.pub names: installs would refuse this release", key.display());
    }
    let bytes = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    let mut out = file.as_os_str().to_owned();
    out.push(".sig");
    std::fs::write(&out, format!("{}\n", signature(&pair, &bytes)))?;
    eprintln!("signed {} -> {}", file.display(), Path::new(&out).display());
    Ok(())
}

fn signature(pair: &Ed25519KeyPair, bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(pair.sign(bytes).as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forkrail_has_a_release_key() {
        // Builds made without FORKRAIL_RELEASE_KEY take deploy/release/release-key.pub's.
        if option_env!("FORKRAIL_RELEASE_KEY").is_none() {
            assert_eq!(public_key().map(|k| k.len()), Some(32), "deploy/release/release-key.pub holds a 32-byte Ed25519 key");
        }
    }

    fn pair() -> Ed25519KeyPair {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap()
    }

    fn signed(pair: &Ed25519KeyPair, text: &str) -> String {
        signature(pair, text.as_bytes())
    }

    #[test]
    fn a_signed_release_gives_its_sha256() {
        let pair = pair();
        let sha = "ab".repeat(32);
        let file = format!("{sha}  forkrail-release-0.2.0.tar\n");
        let sig = signed(&pair, &file);
        assert_eq!(verify_with(pair.public_key().as_ref(), &tar_name("0.2.0"), file.as_bytes(), &sig).unwrap(), sha);
        // shasum's binary mark.
        let starred = format!("{sha} *forkrail-release-0.2.0.tar\n");
        assert_eq!(verify_with(pair.public_key().as_ref(), &tar_name("0.2.0"), starred.as_bytes(), &signed(&pair, &starred)).unwrap(), sha);
    }

    #[test]
    fn anything_else_is_refused() {
        let (pair, other) = (pair(), pair());
        let sha = "ab".repeat(32);
        let file = format!("{sha}  forkrail-release-0.2.0.tar\n");
        let key = pair.public_key().as_ref();
        // Another key's signature.
        assert!(verify_with(key, &tar_name("0.2.0"), file.as_bytes(), &signed(&other, &file)).is_err());
        // A changed file.
        let changed = format!("{}  forkrail-release-0.2.0.tar\n", "cd".repeat(32));
        assert!(verify_with(key, &tar_name("0.2.0"), changed.as_bytes(), &signed(&pair, &file)).is_err());
        // An older release's signed file, offered as a newer one's.
        assert!(verify_with(key, &tar_name("0.3.0"), file.as_bytes(), &signed(&pair, &file)).is_err());
        // Not a SHA-256.
        let short = "abc  forkrail-release-0.2.0.tar\n";
        assert!(verify_with(key, &tar_name("0.2.0"), short.as_bytes(), &signed(&pair, short)).is_err());
        assert!(verify_with(key, &tar_name("0.2.0"), file.as_bytes(), "not base64!").is_err());
    }

    #[test]
    fn keys_are_made_and_sign() {
        let dir = crate::package::TempDir::new("release-key-test").unwrap();
        new_key(dir.path()).unwrap();
        assert!(new_key(dir.path()).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(std::fs::metadata(dir.path().join("release-key.pk8")).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let public = std::fs::read_to_string(dir.path().join("release-key.pub")).unwrap();
        let key = base64::engine::general_purpose::STANDARD.decode(public.trim()).unwrap();
        let file = dir.path().join("forkrail-release-0.2.0.tar.sha256");
        let sha = "ef".repeat(32);
        std::fs::write(&file, format!("{sha}  forkrail-release-0.2.0.tar\n")).unwrap();
        // This build's key is another: refused, nothing written.
        assert!(sign_file(&dir.path().join("release-key.pk8"), &file).is_err());
        assert!(!dir.path().join("forkrail-release-0.2.0.tar.sha256.sig").exists());
        let pair = Ed25519KeyPair::from_pkcs8(&std::fs::read(dir.path().join("release-key.pk8")).unwrap()).unwrap();
        let sig = signature(&pair, &std::fs::read(&file).unwrap());
        assert_eq!(verify_with(&key, &tar_name("0.2.0"), &std::fs::read(&file).unwrap(), &sig).unwrap(), sha);
    }
}
