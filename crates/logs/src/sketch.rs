//! What a rollup keeps instead of the values themselves: a t-digest for percentiles, and a set of
//! hashes for how many different values there were. Both are serialized into a table's rows, so a
//! change to either's bytes needs its first byte (the version) to change too.

use std::collections::HashSet;

const VERSION: u8 = 1;

/// Percentiles, close at the ends and exact for few values (Dunning's merging t-digest, read as
/// ClickHouse reads its own).
#[derive(Clone, Debug, Default)]
pub struct Digest {
    /// (mean, how many), sorted by mean up to `sorted`.
    points: Vec<(f32, f32)>,
    sorted: usize,
    count: f64,
}

/// Points kept before the closest are made one, and how close (ClickHouse's `epsilon`).
const MAX_POINTS: usize = 2048;
const EPSILON: f64 = 0.01;

impl Digest {
    pub fn add(&mut self, v: f64) {
        if v.is_finite() {
            self.push(v as f32, 1.0);
        }
    }

    fn push(&mut self, mean: f32, n: f32) {
        self.points.push((mean, n));
        self.count += f64::from(n);
        if self.points.len() > 2 * MAX_POINTS {
            self.compress();
        }
    }

    pub fn merge(&mut self, other: &Digest) {
        for (mean, n) in &other.points {
            self.push(*mean, *n);
        }
    }

    fn sort(&mut self) {
        if self.sorted != self.points.len() {
            self.points.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
            self.sorted = self.points.len();
        }
    }

    fn compress(&mut self) {
        self.sort();
        let mut kept: Vec<(f32, f32)> = Vec::with_capacity(MAX_POINTS);
        let (mut before, total) = (0.0f64, self.count);
        for &(mean, n) in &self.points {
            if let Some(last) = kept.last_mut() {
                let together = f64::from(last.1) + f64::from(n);
                let q = (before + together * 0.5) / total;
                if together <= 4.0 * total * q * (1.0 - q) * EPSILON {
                    last.0 += (mean - last.0) * (n / together as f32);
                    last.1 = together as f32;
                    continue;
                }
                before += f64::from(last.1);
            }
            kept.push((mean, n));
        }
        self.points = kept;
        self.sorted = self.points.len();
    }

    /// NaN of nothing.
    pub fn quantile(&mut self, level: f64) -> f32 {
        self.sort();
        let Some(&(first, first_n)) = self.points.first() else { return f32::NAN };
        let x = level * self.count;
        let (mut prev_x, mut sum, mut prev_mean, mut prev_n) = (0.0f64, 0.0f64, first, first_n);
        for &(mean, n) in &self.points {
            let here = sum + f64::from(n) * 0.5;
            if here >= x {
                let left = prev_x + if prev_n == 1.0 { 0.5 } else { 0.0 };
                let right = here - if n == 1.0 { 0.5 } else { 0.0 };
                return if x <= left {
                    prev_mean
                } else if x >= right {
                    mean
                } else {
                    let k = (x - left) / (right - left);
                    ((1.0 - k) * f64::from(prev_mean) + k * f64::from(mean)) as f32
                };
            }
            sum += f64::from(n);
            (prev_mean, prev_n, prev_x) = (mean, n, here);
        }
        self.points.last().map_or(f32::NAN, |p| p.0)
    }

    pub fn write(&mut self) -> Vec<u8> {
        if self.points.len() > 64 {
            self.compress();
        }
        self.sort();
        let mut to = Vec::with_capacity(1 + self.points.len() * 5);
        if self.points.is_empty() {
            return to;
        }
        to.push(VERSION);
        for &(mean, n) in &self.points {
            to.extend_from_slice(&mean.to_le_bytes());
            varint(&mut to, n as u64);
        }
        to
    }

    pub fn read(mut from: &[u8]) -> Digest {
        let mut digest = Digest::default();
        if from.split_off_first() != Some(&VERSION) {
            return digest;
        }
        while let Some(mean) = from.split_off(..4) {
            let Some(n) = read_varint(&mut from) else { break };
            digest.points.push((f32::from_le_bytes(mean.try_into().expect("four bytes")), n as f32));
            digest.count += n as f64;
        }
        digest.sorted = digest.points.len();
        digest
    }
}

pub fn varint(to: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        to.push(v as u8 | 0x80);
        v >>= 7;
    }
    to.push(v as u8);
}

pub fn read_varint(from: &mut &[u8]) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *from.split_off_first()?;
        v |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

/// How many different values: their hashes, and once there are many, only those that end in
/// `skip` zeros (each then stands for 2^skip). Exact up to `MAX_HASHES`, within about 1% after.
#[derive(Clone, Debug, Default)]
pub struct Uniq {
    hashes: HashSet<u64, Same>,
    skip: u32,
}

const MAX_HASHES: usize = 16_384;

/// The hashes are hashes already.
#[derive(Clone, Copy, Debug, Default)]
pub struct Same(u64);

impl std::hash::BuildHasher for Same {
    type Hasher = Same;
    fn build_hasher(&self) -> Same {
        Same(0)
    }
}

impl std::hash::Hasher for Same {
    fn finish(&self) -> u64 {
        self.0.rotate_left(32)
    }
    fn write(&mut self, _: &[u8]) {
        unreachable!("only hashes go in");
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = v;
    }
}

impl Uniq {
    pub fn add(&mut self, hash: u64) {
        if hash.trailing_zeros() >= self.skip && self.hashes.insert(hash) {
            while self.hashes.len() > MAX_HASHES {
                self.skip += 1;
                let skip = self.skip;
                self.hashes.retain(|h| h.trailing_zeros() >= skip);
            }
        }
    }

    pub fn merge(&mut self, other: &Uniq) {
        if other.skip > self.skip {
            self.skip = other.skip;
            let skip = self.skip;
            self.hashes.retain(|h| h.trailing_zeros() >= skip);
        }
        for h in &other.hashes {
            self.add(*h);
        }
    }

    pub fn count(&self) -> u64 {
        (self.hashes.len() as u64) << self.skip
    }

    pub fn write(&self) -> Vec<u8> {
        if self.hashes.is_empty() {
            return Vec::new();
        }
        let mut sorted: Vec<u64> = self.hashes.iter().copied().collect();
        sorted.sort_unstable();
        let mut to = vec![VERSION, self.skip as u8];
        for h in sorted {
            to.extend_from_slice(&h.to_le_bytes());
        }
        to
    }

    pub fn read(from: &[u8]) -> Uniq {
        match from {
            [VERSION, skip, hashes @ ..] => Uniq { skip: u32::from(*skip), hashes: hashes.as_chunks::<8>().0.iter().map(|h| u64::from_le_bytes(*h)).collect() },
            _ => Uniq::default(),
        }
    }
}

/// A hash that stays the same from version to version, since states of it are kept.
pub fn hash(bytes: &[u8]) -> u64 {
    let mix = |a: u64, b: u64| {
        let wide = u128::from(a) * u128::from(b);
        wide as u64 ^ (wide >> 64) as u64
    };
    let mut h = 0x9e37_79b9_7f4a_7c15 ^ bytes.len() as u64;
    let (chunks, rest) = bytes.as_chunks::<8>();
    for chunk in chunks {
        h = mix(h ^ u64::from_le_bytes(*chunk), 0xe703_7ed1_a0b4_28db);
    }
    let mut last = [0u8; 8];
    last[..rest.len()].copy_from_slice(rest);
    h = mix(h ^ u64::from_le_bytes(last), 0x8ebc_6af0_9c88_c6e3);
    mix(h ^ (h >> 32), 0x5899_65cc_7537_4cc3)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_of_few_are_exact_and_of_many_close() {
        let mut few = Digest::default();
        for v in [5.0, 1.0, 3.0] {
            few.add(v);
        }
        assert_eq!(few.quantile(0.5), 3.0);
        assert!(Digest::default().quantile(0.5).is_nan());
        let mut parts: Vec<Vec<u8>> = Vec::new();
        for part in 0..20 {
            let mut d = Digest::default();
            for i in 0..5000 {
                d.add(f64::from((i * 7919 + part * 13) % 100_000));
            }
            parts.push(d.write());
        }
        let mut all = Digest::default();
        for p in &parts {
            all.merge(&Digest::read(p));
        }
        assert_eq!(all.count, 100_000.0);
        for (level, value) in [(0.5, 50_000.0), (0.95, 95_000.0), (0.99, 99_000.0)] {
            let got = all.quantile(level);
            assert!((got - value as f32).abs() < 700.0, "{level}: {got}");
        }
        assert!(all.write().len() < 12_000, "{}", all.write().len());
    }

    #[test]
    fn different_values_are_counted() {
        let mut a = Uniq::default();
        let mut b = Uniq::default();
        for i in 0..10_000u64 {
            a.add(hash(&i.to_le_bytes()));
            a.add(hash(&i.to_le_bytes()));
            b.add(hash(&(i + 5_000).to_le_bytes()));
        }
        assert_eq!(a.count(), 10_000);
        a.merge(&Uniq::read(&b.write()));
        assert_eq!(a.count(), 15_000);
        for i in 0..1_000_000u64 {
            b.add(hash(&i.to_le_bytes()));
        }
        assert!((b.count() as f64 / 1e6 - 1.0).abs() < 0.03, "{}", b.count());
    }
}
