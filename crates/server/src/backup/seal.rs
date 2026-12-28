//! How a backup's objects are sealed before they leave the server: whoever keeps them can't read
//! one, change one, cut one short or give one for another.
//!
//! An object is `MAGIC`, 16 random bytes, and its content in pieces of 1 MB, each sealed with
//! AES-256-GCM. Its key comes from the recovery key, those random bytes and its name (HKDF), so no
//! two objects have the same; a piece's nonce is its number, and says whether it's the last one.

use std::io::{self, Read, Write};

use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::hkdf::{HKDF_SHA256, Salt};
use ring::rand::{SecureRandom, SystemRandom};

const MAGIC: &[u8; 8] = b"frkbak1\n";
const SALT: usize = 16;
const PIECE: usize = 1 << 20;
const TAG: usize = 16;
/// Without the letters and digits that are read for one another.
const LETTERS: &[u8; 32] = b"abcdefghjkmnpqrstuvwxyz023456789";
const GROUP: usize = 4;

/// What opens a server's backups: shown once, for the owner to keep, and written `abcd-efgh-…`.
#[derive(Clone, PartialEq)]
pub struct Recovery([u8; 20]);

impl Recovery {
    pub fn new() -> Self {
        let mut key = [0; 20];
        SystemRandom::new().fill(&mut key).expect("the system's random numbers");
        Self(key)
    }

    pub fn text(&self) -> String {
        let bits = |at: usize| (0..5).fold(0, |n, i| n << 1 | usize::from(self.0[(at + i) / 8] >> (7 - (at + i) % 8) & 1));
        let letters: Vec<u8> = (0..32).map(|i| LETTERS[bits(i * 5)]).collect();
        letters.chunks(GROUP).map(|g| str::from_utf8(g).expect("ASCII")).collect::<Vec<_>>().join("-")
    }

    /// As it was written down: spaces, dashes and capitals don't matter.
    pub fn read(text: &str) -> Option<Self> {
        let letters: Vec<u8> = text.bytes().filter(|b| b.is_ascii_alphanumeric()).map(|b| b.to_ascii_lowercase()).collect();
        let mut key = [0; 20];
        if letters.len() != 32 {
            return None;
        }
        for (i, letter) in letters.iter().enumerate() {
            let value = LETTERS.iter().position(|l| l == letter)?;
            for bit in 0..5 {
                let at = i * 5 + bit;
                key[at / 8] |= ((value >> (4 - bit) & 1) as u8) << (7 - at % 8);
            }
        }
        Some(Self(key))
    }

    /// The name of a piece of a disk, which is the same whenever its content is, and says nothing of
    /// the content to one without this key.
    pub fn name_of(&self, content: &[u8]) -> String {
        let secret = Salt::new(HKDF_SHA256, &[]).extract(&self.0);
        let key: ring::hmac::Key = secret.expand(&[b"forkrail backup names"], ring::hmac::HMAC_SHA256).expect("one key's length").into();
        ring::hmac::sign(&key, content).as_ref()[..16].iter().map(|b| format!("{b:02x}")).collect()
    }

    fn key_of(&self, salt: &[u8], name: &str) -> LessSafeKey {
        let secret = Salt::new(HKDF_SHA256, salt).extract(&self.0);
        let info = [b"forkrail backup ".as_slice(), name.as_bytes()];
        LessSafeKey::new(UnboundKey::from(secret.expand(&info, &AES_256_GCM).expect("one key's length")))
    }
}

fn nonce(piece: u32, last: bool) -> Nonce {
    let mut nonce = [0; NONCE_LEN];
    nonce[NONCE_LEN - 5..NONCE_LEN - 1].copy_from_slice(&piece.to_be_bytes());
    nonce[NONCE_LEN - 1] = last.into();
    Nonce::assume_unique_for_key(nonce)
}

/// How large an object is with `size` bytes in it.
pub fn sealed(size: u64) -> u64 {
    (MAGIC.len() + SALT) as u64 + size + size.div_ceil(PIECE as u64).max(1) * TAG as u64
}

/// `sealed` the other way: what an object of `size` bytes has in it.
pub fn held(size: u64) -> u64 {
    let pieces = size.saturating_sub((MAGIC.len() + SALT) as u64);
    pieces.saturating_sub(pieces.div_ceil((PIECE + TAG) as u64) * TAG as u64)
}

/// Seals what's written to it as the object `name`, into `out`.
pub struct Sealer<W: Write> {
    out: W,
    key: LessSafeKey,
    piece: Vec<u8>,
    number: u32,
}

impl<W: Write> Sealer<W> {
    pub fn new(mut out: W, recovery: &Recovery, name: &str) -> io::Result<Self> {
        let mut salt = [0; SALT];
        SystemRandom::new().fill(&mut salt).map_err(|_| io::Error::other("no random numbers"))?;
        out.write_all(MAGIC)?;
        out.write_all(&salt)?;
        Ok(Self { out, key: recovery.key_of(&salt, name), piece: Vec::with_capacity(PIECE + TAG), number: 0 })
    }

    fn seal(&mut self, last: bool) -> io::Result<()> {
        self.key.seal_in_place_append_tag(nonce(self.number, last), Aad::empty(), &mut self.piece).map_err(|_| io::Error::other("a piece couldn't be sealed"))?;
        self.number = self.number.checked_add(1).ok_or_else(|| io::Error::other("too large for a backup"))?;
        self.out.write_all(&self.piece)?;
        self.piece.clear();
        Ok(())
    }

    /// The last piece, without which nobody opens the object.
    pub fn finish(mut self) -> io::Result<W> {
        self.seal(true)?;
        Ok(self.out)
    }
}

impl<W: Write> Write for Sealer<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        // A full one waits for what comes after it: it may be the last.
        if self.piece.len() == PIECE && !data.is_empty() {
            self.seal(false)?;
        }
        let taken = data.len().min(PIECE - self.piece.len());
        self.piece.extend_from_slice(&data[..taken]);
        Ok(taken)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Reads what the object `name` holds.
pub struct Opener<R: Read> {
    from: R,
    key: LessSafeKey,
    /// The piece that's read out, from `at` on, and the one after it, sealed.
    open: Vec<u8>,
    at: usize,
    next: Vec<u8>,
    number: u32,
    done: bool,
}

fn refused() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "the recovery key doesn't open it, or it was changed")
}

impl<R: Read> Opener<R> {
    pub fn new(mut from: R, recovery: &Recovery, name: &str) -> io::Result<Self> {
        let mut head = [0; MAGIC.len() + SALT];
        from.read_exact(&mut head)?;
        if head[..MAGIC.len()] != *MAGIC {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "it isn't one of Forkrail's backups"));
        }
        let mut opener = Self { from, key: recovery.key_of(&head[MAGIC.len()..], name), open: Vec::new(), at: 0, next: Vec::new(), number: 0, done: false };
        opener.next = opener.piece()?;
        Ok(opener)
    }

    /// The next piece as it's kept, shorter only at the end.
    fn piece(&mut self) -> io::Result<Vec<u8>> {
        let mut piece = Vec::with_capacity(PIECE + TAG);
        self.from.by_ref().take((PIECE + TAG) as u64).read_to_end(&mut piece)?;
        Ok(piece)
    }
}

impl<R: Read> Read for Opener<R> {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        while self.at == self.open.len() && !self.done {
            let after = self.piece()?;
            let mut piece = std::mem::replace(&mut self.next, after);
            self.done = self.next.is_empty();
            let len = self.key.open_in_place(nonce(self.number, self.done), Aad::empty(), &mut piece).map_err(|_| refused())?.len();
            piece.truncate(len);
            (self.open, self.at) = (piece, 0);
            self.number = self.number.checked_add(1).ok_or_else(refused)?;
        }
        let read = into.len().min(self.open.len() - self.at);
        into[..read].copy_from_slice(&self.open[self.at..self.at + read]);
        self.at += read;
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seal(key: &Recovery, name: &str, text: &[u8]) -> Vec<u8> {
        let mut sealer = Sealer::new(Vec::new(), key, name).unwrap();
        sealer.write_all(text).unwrap();
        sealer.finish().unwrap()
    }

    fn open(key: &Recovery, name: &str, sealed: &[u8]) -> io::Result<Vec<u8>> {
        let mut text = Vec::new();
        Opener::new(sealed, key, name)?.read_to_end(&mut text)?;
        Ok(text)
    }

    #[test]
    fn what_goes_in_comes_out_at_every_length() {
        let key = Recovery::new();
        for len in [0, 1, PIECE - 1, PIECE, PIECE + 1, 2 * PIECE, 2 * PIECE + 7] {
            let text: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let object = seal(&key, "files/a", &text);
            assert_eq!(object.len() as u64, sealed(len as u64), "{len}");
            assert_eq!(held(object.len() as u64), len as u64);
            assert!(open(&key, "files/a", &object).unwrap() == text, "{len}");
        }
    }

    #[test]
    fn nothing_else_opens() {
        let key = Recovery::new();
        let object = seal(&key, "files/a", &vec![7; 2 * PIECE]);
        assert!(open(&Recovery::new(), "files/a", &object).is_err(), "another key");
        assert!(open(&key, "files/b", &object).is_err(), "given for another");
        let mut changed = object.clone();
        changed[PIECE + 100] ^= 1;
        assert!(open(&key, "files/a", &changed).is_err(), "changed");
        // Cut where a piece ends, and anywhere.
        let head = MAGIC.len() + SALT;
        for len in [head + PIECE + TAG, object.len() - 1, head, 3] {
            assert!(open(&key, "files/a", &object[..len]).is_err(), "cut at {len}");
        }
        // Two pieces in the other order.
        let mut swapped = object[..head].to_vec();
        swapped.extend(&object[head + PIECE + TAG..]);
        swapped.extend(&object[head..head + PIECE + TAG]);
        assert!(open(&key, "files/a", &swapped).is_err(), "in another order");
    }

    #[test]
    fn a_piece_is_named_by_its_content_and_the_key() {
        let key = Recovery::new();
        let name = key.name_of(b"abc");
        assert!(name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(name, key.name_of(b"abc"));
        assert!(name != key.name_of(b"abd") && name != Recovery::new().name_of(b"abc"));
    }

    #[test]
    fn a_recovery_key_is_read_as_people_write_it() {
        let key = Recovery::new();
        let text = key.text();
        assert_eq!((text.len(), text.split('-').count()), (39, 8));
        assert!(Recovery::read(&text) == Some(key.clone()));
        assert!(Recovery::read(&format!(" {} ", text.to_uppercase().replace('-', " "))) == Some(key));
        assert!(Recovery::read(&text[1..]).is_none());
        assert!(Recovery::read(&text.replace(|c: char| c != '-', "1")).is_none(), "no 1 in it");
    }
}
