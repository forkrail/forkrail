//! What the control function and the worker runtime share of Node apps' code caches (the
//! runtime's codecache.rs, the CLI's): the pack a cache is kept in, and where a production
//! deployment's own is stored while it runs.
//!
//! A deployment's own cache is an object in each of its functions' regions,
//! `code-cache/<worker role's id>:<function>/<deployment>.pack.zst`. Lambda names a function's
//! session after the function, so the middle part is exactly what IAM calls `aws:userid` for it:
//! the workers' one shared role reads `code-cache/${aws:userid}/*`, and with that each function
//! its own project's caches and no other's. Only the control function writes them: a cache is
//! compiled code, which V8 runs as it finds it.

use std::collections::BTreeMap;

/// Where the caches are, in every region's code bucket.
pub const PREFIX: &str = "code-cache/";
/// In a function version's environment, where its deployment's own cache is (`Place`).
pub const PLACE_ENV: &str = "FORKRAIL_CODE_CACHE_OBJECT";
/// In a function version's environment, a secret of its deployment's own that a code cache request
/// must carry (`CodeCacheRequest::token`). It's in the version's configuration, which the control
/// function reads and the routers can't (they may only invoke functions), and the runtime keeps it
/// from the app's environment: whatever else may invoke the function gets no compiled code.
pub const TOKEN_ENV: &str = "FORKRAIL_CODE_CACHE_TOKEN";
/// The queue that times when a deployment's cache is taken, in the home region. The control
/// function's looks at builds under way are timed by it too (the CLI's buildcheck.rs).
pub const QUEUE: &str = "forkrail-code-cache";
/// The most a stored cache holds, unzipped: past it the smallest modules are left out. A cold
/// start downloads it while the app starts, so one that takes long to arrive saves nothing. A
/// site made with Payload CMS has 10 MB on Next's own server, 3 MB of it sent.
pub const MAX_LIVE_BYTES: usize = 16 << 20;

/// The layers a project's code cache is published as (`layer_name`), the one its next deployment
/// starts with.
pub const LAYER_PREFIX: &str = "forkrail-cache-";

/// The layer of `project`'s code cache, a version for each. Not its env layer
/// (envfile::layer_name): Lambda takes one version of a layer per function, and a project whose env
/// vars don't fit Lambda's 4 KB has a version of that one too.
pub fn layer_name(project: &str) -> String {
    format!("{LAYER_PREFIX}{project}")
}

/// The folder of `function`'s caches; `worker_id` is the shared role's id (`AROA…`).
pub fn folder(worker_id: &str, function: &str) -> String {
    format!("{PREFIX}{worker_id}:{function}/")
}

/// The key of `deployment`'s cache.
pub fn key(worker_id: &str, function: &str, deployment: &str) -> String {
    format!("{}{deployment}.pack.zst", folder(worker_id, function))
}

/// Where a deployment's cache is, the same in every region: the install's account and bucket (each
/// region has its own, `install::code_bucket`), and the key. `<account>/<bucket>/<key>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub account: String,
    pub bucket: String,
    pub key: String,
}

impl Place {
    pub fn parse(text: &str) -> Option<Place> {
        let mut parts = text.splitn(3, '/');
        let (account, bucket, key) = (parts.next()?, parts.next()?, parts.next()?);
        let plain = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        (plain(account) && plain(bucket) && key.starts_with(PREFIX)).then(|| Place { account: account.to_owned(), bucket: bucket.to_owned(), key: key.to_owned() })
    }
}

impl std::fmt::Display for Place {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}/{}", self.account, self.bucket, self.key)
    }
}

const MAGIC: &[u8] = b"FRCC1\n";

/// The modules' caches in a pack, by the hash of their source: `MAGIC`, the index's length (u32,
/// little-endian), the index (JSON: name to `[offset, length]` from the index's end), then the
/// caches. As the runtime's shim.mjs `cjsPack` writes it. An error says what's wrong with one that
/// isn't: an app can answer with anything.
pub fn read(pack: &[u8]) -> Result<BTreeMap<String, &[u8]>, String> {
    let rest = pack.strip_prefix(MAGIC).ok_or("not a pack")?;
    let (length, rest) = rest.split_first_chunk::<4>().ok_or("not a pack")?;
    let (index, data) = rest.split_at_checked(u32::from_le_bytes(*length) as usize).ok_or("its index is cut short")?;
    let index: BTreeMap<String, (usize, usize)> = serde_json::from_slice(index).map_err(|e| format!("its index: {e}"))?;
    let mut modules = BTreeMap::new();
    for (name, (offset, length)) in index {
        if name.len() != 40 || !name.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            return Err(format!("its index names {name:?}"));
        }
        let cache = offset.checked_add(length).filter(|_| length > 0).and_then(|end| data.get(offset..end)).ok_or_else(|| format!("{name} is outside it"))?;
        modules.insert(name, cache);
    }
    Ok(modules)
}

/// `modules` as a pack, the biggest that fit in `max` bytes. Every cache starts on 8 bytes, which
/// V8 otherwise copies it for. Returns it and how many modules it holds.
pub fn write(modules: &BTreeMap<String, &[u8]>, max: usize) -> (Vec<u8>, usize) {
    // What an index entry takes at most: the name, two numbers and their punctuation.
    const ENTRY: usize = 70;
    let mut biggest: Vec<(&String, &[u8])> = modules.iter().map(|(name, cache)| (name, *cache)).collect();
    biggest.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(b.0)));
    let mut room = max.saturating_sub(64);
    let mut index = BTreeMap::new();
    let mut data = Vec::new();
    for (name, cache) in biggest {
        let takes = cache.len().next_multiple_of(8) + ENTRY;
        if takes > room {
            continue;
        }
        room -= takes;
        index.insert(name, (data.len(), cache.len()));
        data.extend_from_slice(cache);
        data.resize(data.len().next_multiple_of(8), 0);
    }
    let mut json = serde_json::to_vec(&index).expect("names and numbers");
    let head = MAGIC.len() + 4;
    json.resize((head + json.len()).next_multiple_of(8) - head, b' ');
    let mut pack = Vec::with_capacity(head + json.len() + data.len());
    pack.extend_from_slice(MAGIC);
    pack.extend_from_slice(&(json.len() as u32).to_le_bytes());
    pack.extend_from_slice(&json);
    pack.extend_from_slice(&data);
    (pack, index.len())
}

/// Two of a deployment's caches as one: every module either has, and of one both have the bigger,
/// which has more of its functions compiled (each environment compiles what its own requests
/// called, and V8 drops what hasn't run for a while).
pub fn merge<'a>(mut one: BTreeMap<String, &'a [u8]>, other: BTreeMap<String, &'a [u8]>) -> BTreeMap<String, &'a [u8]> {
    for (name, cache) in other {
        let kept = one.entry(name).or_insert(cache);
        if cache.len() > kept.len() {
            *kept = cache;
        }
    }
    one
}

/// `pack` as it's sent and stored: zstd, which makes a pack a quarter smaller than gzip does, and
/// is unzipped in half the time.
#[cfg(feature = "codecache")]
pub fn zipped(pack: &[u8]) -> std::io::Result<Vec<u8>> {
    // The shim's level too: higher ones take many times as long for a few percent.
    zstd::bulk::compress(pack, 9)
}

/// The largest window a zipped pack may use, as a power of two: 16 MB.
#[cfg(feature = "codecache")]
const WINDOW_LOG_MAX: u32 = 24;

/// The pack in `zipped`, if it is one, of at most `max` bytes.
#[cfg(feature = "codecache")]
pub fn unzipped(zipped: &[u8], max: usize) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut pack = Vec::new();
    zstd::stream::read::Decoder::new(zipped)
        .and_then(|mut unzip| {
            // The memory a frame may ask for: our own levels use 4 MB at most (`zipped`, the
            // shim's), and a frame from an app could otherwise ask for 128 MB before a byte is out.
            unzip.window_log_max(WINDOW_LOG_MAX)?;
            unzip.take(max as u64 + 1).read_to_end(&mut pack)
        })
        .map_err(|e| format!("unzipping it: {e}"))?;
    if pack.len() > max {
        return Err(format!("it's over {} MB", max >> 20));
    }
    read(&pack)?;
    Ok(pack)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(digit: char) -> String {
        std::iter::repeat_n(digit, 40).collect()
    }

    #[cfg(feature = "codecache")]
    #[test]
    fn only_a_pack_is_taken() {
        let cache = vec![7u8; 3000];
        let (pack, _) = write(&[(name('a'), cache.as_slice())].into(), 1 << 20);
        let sent = zipped(&pack).unwrap();
        assert_eq!(unzipped(&sent, 1 << 20).unwrap(), pack);
        assert!(unzipped(&pack, 1 << 20).is_err(), "not zipped");
        assert!(unzipped(&zipped(b"something else").unwrap(), 1 << 20).is_err());
        assert!(unzipped(&sent[..40], 1 << 20).is_err(), "cut short");
        assert!(unzipped(b"", 1 << 20).is_err());
        assert!(unzipped(&zipped(&vec![0; (1 << 20) + 1]).unwrap(), 1 << 20).unwrap_err().contains("over"));
    }

    /// A frame may say how much memory it needs to be read: an app's that asks for more than ours
    /// ever do is refused before that memory is taken.
    #[cfg(feature = "codecache")]
    #[test]
    fn a_frame_that_wants_much_memory_is_refused() {
        use std::io::Write;
        let (pack, _) = write(&[(name('a'), [7u8; 3000].as_slice())].into(), 1 << 20);
        let framed = |log: u32| {
            let mut zip = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
            zip.window_log(log).unwrap();
            zip.write_all(&pack).unwrap();
            zip.finish().unwrap()
        };
        assert_eq!(unzipped(&framed(WINDOW_LOG_MAX), 1 << 20).unwrap(), pack);
        assert!(unzipped(&framed(27), 1 << 20).unwrap_err().contains("unzipping"));
    }

    fn modules<'a>(of: &[(char, &'a [u8])]) -> BTreeMap<String, &'a [u8]> {
        of.iter().map(|(digit, cache)| (name(*digit), *cache)).collect()
    }

    #[test]
    fn a_pack_reads_as_it_was_written() {
        let given = modules(&[('a', b"one"), ('b', b"twelve bytes"), ('c', b"x")]);
        let (pack, held) = write(&given, 1 << 20);
        assert_eq!(held, 3);
        assert_eq!(read(&pack).unwrap(), given);
        // Each on 8 bytes from the start of the pack.
        for cache in read(&pack).unwrap().values() {
            assert_eq!((cache.as_ptr() as usize - pack.as_ptr() as usize) % 8, 0);
        }
        assert_eq!(read(&write(&BTreeMap::new(), 1 << 20).0).unwrap().len(), 0);
    }

    #[test]
    fn the_smallest_are_left_out_of_a_full_one() {
        let (big, middle, small) = (vec![1u8; 4000], vec![2u8; 2000], vec![3u8; 100]);
        let given = modules(&[('a', &small), ('b', &big), ('c', &middle)]);
        let (pack, held) = write(&given, 6300);
        assert_eq!(held, 2);
        assert!(pack.len() <= 6300);
        assert_eq!(read(&pack).unwrap().into_keys().collect::<Vec<_>>(), [name('b'), name('c')]);
    }

    #[test]
    fn the_bigger_of_two_is_kept() {
        let merged = merge(modules(&[('a', b"longer"), ('b', b"b")]), modules(&[('a', b"short"), ('b', b"more"), ('c', b"new")]));
        assert_eq!(merged, modules(&[('a', b"longer"), ('b', b"more"), ('c', b"new")]));
    }

    #[test]
    fn what_isnt_a_pack_is_refused() {
        let pack = |index: &str, data: &[u8]| {
            let mut pack = MAGIC.to_vec();
            pack.extend((index.len() as u32).to_le_bytes());
            pack.extend(index.as_bytes());
            pack.extend(data);
            pack
        };
        let a = name('a');
        assert_eq!(read(&pack(&format!(r#"{{"{a}":[0,2]}}"#), b"v8")).unwrap(), modules(&[('a', b"v8")]));
        for bad in [
            Vec::new(),
            b"FRCC2\n\0\0\0\0{}".to_vec(),
            pack(&format!(r#"{{"{a}":[0,3]}}"#), b"v8"),
            pack(&format!(r#"{{"{a}":[1,0]}}"#), b"v8"),
            pack(&format!(r#"{{"{a}":[-1,1]}}"#), b"v8"),
            pack(&format!(r#"{{"{a}":[{},2]}}"#, usize::MAX), b"v8"),
            pack(r#"{"../x":[0,2]}"#, b"v8"),
            pack("not json", b"v8"),
            [MAGIC, &200u32.to_le_bytes(), b"{}"].concat(),
        ] {
            assert!(read(&bad).is_err(), "{:?}", String::from_utf8_lossy(&bad));
        }
    }

    #[test]
    fn where_a_cache_is() {
        let key = key("AROA5EXAMPLE", "forkrail-app-shop", "shop-1a2b3c4d");
        assert_eq!(key, "code-cache/AROA5EXAMPLE:forkrail-app-shop/shop-1a2b3c4d.pack.zst");
        assert!(key.starts_with(&folder("AROA5EXAMPLE", "forkrail-app-shop")));
        let place = Place { account: "123456789012".into(), bucket: "forkrail-artifacts-123456789012".into(), key };
        assert_eq!(Place::parse(&place.to_string()), Some(place));
        for bad in ["", "1/b", "1/b/state/settings.json", "1//code-cache/x", "a.b/evil.example/code-cache/x", "1/evil.example/code-cache/x"] {
            assert_eq!(Place::parse(bad), None, "{bad}");
        }
    }
}
