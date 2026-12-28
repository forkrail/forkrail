//! Secrets on disk: encrypted and authenticated with a key that only the store can read, in a file
//! next to its database. A backup or a copy of the database without that file tells nothing.

use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};

pub struct Seal(LessSafeKey);

const FILE: &str = "store.key";
/// What a sealed value starts with: how it was sealed, should that ever change.
const FORM: u8 = 1;

impl Seal {
    /// The key in `dir`, made on the first start. `new` says there's nothing sealed yet: without
    /// the key's file, what is sealed is lost, and a new key would hide that.
    pub fn open(dir: &Path, new: bool) -> Result<Self, String> {
        let path = dir.join(FILE);
        let failed = |e: std::io::Error| format!("{}: {e}", path.display());
        let mut key = [0; 32];
        match std::fs::File::open(&path) {
            Ok(mut file) => file.read_exact(&mut key).map_err(failed)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && new => {
                SystemRandom::new().fill(&mut key).map_err(|_| "no random numbers".to_owned())?;
                let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path).map_err(failed)?;
                file.write_all(&key).and_then(|()| file.sync_all()).map_err(failed)?;
                std::fs::File::open(dir).and_then(|d| d.sync_all()).map_err(failed)?;
            }
            Err(e) => return Err(format!("{}: {e}. It's the key to every secret kept here: put it back from a backup.", path.display())),
        }
        Ok(Self(LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key).expect("a key of the right length"))))
    }

    /// `text` sealed for one place (`what`): nowhere else will it open.
    pub fn seal(&self, what: &str, text: &[u8]) -> Vec<u8> {
        let mut nonce = [0; NONCE_LEN];
        SystemRandom::new().fill(&mut nonce).expect("the system's random numbers");
        let mut sealed = text.to_vec();
        self.0.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(what), &mut sealed).expect("shorter than AES-GCM's limit");
        [&[FORM][..], &nonce, &sealed].concat()
    }

    pub fn open_sealed(&self, what: &str, sealed: &[u8]) -> Option<Vec<u8>> {
        let (form, rest) = sealed.split_first()?;
        if *form != FORM || rest.len() < NONCE_LEN {
            return None;
        }
        let (nonce, text) = rest.split_at(NONCE_LEN);
        let mut text = text.to_vec();
        let len = self.0.open_in_place(Nonce::try_assume_unique_for_key(nonce).ok()?, Aad::from(what), &mut text).ok()?.len();
        text.truncate(len);
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_opens_only_where_it_was_sealed_and_with_its_key() {
        let dir = std::env::temp_dir().join(format!("forkrail-seal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _ = std::fs::remove_file(dir.join(FILE));
        assert!(Seal::open(&dir, false).is_err());
        let seal = Seal::open(&dir, true).unwrap();
        let sealed = seal.seal("a", b"secret");
        assert_eq!(Seal::open(&dir, false).unwrap().open_sealed("a", &sealed).as_deref(), Some(&b"secret"[..]));
        assert_eq!(seal.open_sealed("b", &sealed), None);
        let mut changed = sealed.clone();
        *changed.last_mut().unwrap() ^= 1;
        assert_eq!(seal.open_sealed("a", &changed), None);
        assert_ne!(seal.seal("a", b"secret"), sealed);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
