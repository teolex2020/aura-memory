#[cfg(feature = "python")]
use pyo3::prelude::*;

/// Version of the text → bits encoding. A store written with an older one is
/// re-encoded when it is opened (`AuraStorage::reencode_sdr`).
///
/// 1. Bits were hashed over 262,144 positions and then cast to `u16`, so they
///    wrapped into 65,536: a general text put about 6% of its bits into the
///    protected zone, and the number of bits grew with the text without limit
///    (a 3,000-character text set over half of all positions, a 100 KB one
///    set every position).
/// 2. Each zone is hashed over its own positions, so nothing wraps, and a text
///    keeps at most an eighth of its zone.
pub const SDR_ENCODING_VERSION: u32 = 2;

/// Bit indices are `u16` everywhere: in RAM, in the record file, in the index.
const SPACE: usize = 1 << 16;

/// A text keeps at most this share of its zone (one eighth).
const DENSITY_DIVISOR: usize = 8;

// SDR resolution based on feature flags
#[cfg(feature = "lite")]
const DEFAULT_TOTAL_BITS: usize = 16384; // 16k bits for embedded
#[cfg(feature = "lite")]
const DEFAULT_NUM_ACTIVE: usize = 128;
#[cfg(feature = "lite")]
const DEFAULT_PROTECTED_RANGE: (usize, usize) = (0, 1024);
#[cfg(feature = "lite")]
const DEFAULT_GENERAL_RANGE: (usize, usize) = (1024, 16384);
#[cfg(feature = "lite")]
const LEGACY_GENERAL_ZONE: (usize, usize) = (1024, 15360);

#[cfg(not(feature = "lite"))]
const DEFAULT_TOTAL_BITS: usize = 65536;
#[cfg(not(feature = "lite"))]
const DEFAULT_NUM_ACTIVE: usize = 512;
#[cfg(not(feature = "lite"))]
const DEFAULT_PROTECTED_RANGE: (usize, usize) = (0, 4096);
#[cfg(not(feature = "lite"))]
const DEFAULT_GENERAL_RANGE: (usize, usize) = (4096, 65536);
/// Encoding 1 hashed general text over 258,048 positions from 4096 and let the
/// `u16` cast wrap them.
#[cfg(not(feature = "lite"))]
const LEGACY_GENERAL_ZONE: (usize, usize) = (4096, 258048);

/// SDR Interpreter - Sparse Distributed Representation for semantic encoding.
///
/// Resolution modes:
/// - Full (default): 65,536 bits. Identity and domain text uses the protected
///   zone `0..4096`, everything else `4096..65536`.
/// - Lite (feature: lite): 16k bits - for embedded devices
///
/// A text sets about 23 bits per character, up to an eighth of its zone
/// (7,680 general bits, 512 protected ones). A longer text keeps a sample of
/// its bits chosen the same way for every text, so two texts still overlap in
/// proportion to what they share.
#[derive(Clone, Debug)]
#[cfg_attr(feature = "python", pyclass)]
pub struct SDRInterpreter {
    pub total_bits: usize,
    pub num_active: usize,
    pub protected_range: (usize, usize),
    pub general_range: (usize, usize),
}

impl Default for SDRInterpreter {
    fn default() -> Self {
        Self {
            total_bits: DEFAULT_TOTAL_BITS,
            num_active: DEFAULT_NUM_ACTIVE,
            protected_range: DEFAULT_PROTECTED_RANGE,
            general_range: DEFAULT_GENERAL_RANGE,
        }
    }
}

impl SDRInterpreter {
    /// Create a lite-mode SDR interpreter (16k bits) for embedded devices
    pub fn lite() -> Self {
        Self {
            total_bits: 16384,
            num_active: 128,
            protected_range: (0, 1024),
            general_range: (1024, 16384),
        }
    }

    /// Create a custom resolution SDR interpreter (at most 65,536 bits).
    pub fn with_resolution(total_bits: usize, num_active: usize) -> Self {
        let total_bits = total_bits.min(SPACE);
        let protected_size = total_bits / 64;
        Self {
            total_bits,
            num_active,
            protected_range: (0, protected_size),
            general_range: (protected_size, total_bits),
        }
    }

    /// First position and size of the zone a text is encoded into.
    fn zone(&self, is_identity: bool) -> (usize, usize) {
        let space = self.total_bits.min(SPACE);
        let (start, end) = if is_identity {
            self.protected_range
        } else {
            self.general_range
        };
        let start = start.min(space);
        (start, end.min(space).saturating_sub(start))
    }

    /// The most bits one text sets in a zone.
    pub fn max_active(&self, is_identity: bool) -> usize {
        (self.zone(is_identity).1 / DENSITY_DIVISOR).max(1)
    }

    /// Whether these bits belong to a record of the protected zone.
    pub fn in_protected_zone(&self, sdr: &[u16]) -> bool {
        sdr.first()
            .is_some_and(|&bit| (bit as usize) < self.protected_range.1)
    }
}

/// A query encoded for both zones. The zones share no positions, so a record
/// is compared with the query bits of its own zone.
#[derive(Clone, Debug, Default)]
pub struct QuerySdr {
    pub general: Vec<u16>,
    pub protected: Vec<u16>,
}

impl QuerySdr {
    pub fn is_empty(&self) -> bool {
        self.general.is_empty() && self.protected.is_empty()
    }

    /// Bits of both zones in ascending order, for the index search.
    pub fn all_bits(&self) -> Vec<u16> {
        let mut bits = Vec::with_capacity(self.protected.len() + self.general.len());
        bits.extend_from_slice(&self.protected);
        bits.extend_from_slice(&self.general);
        bits.sort_unstable();
        bits.dedup();
        bits
    }
}

/// Order in which a long text's bits are kept. It must not depend on the
/// position (`hash % size`), or every long text would keep the same positions.
#[inline]
fn sample_rank(hash: u64) -> u64 {
    let mut z = hash ^ (hash >> 30);
    z = z.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z ^= z >> 27;
    z = z.wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Collects the bits of one text.
struct Bits {
    base: u64,
    size: u64,
    cap: usize,
    /// More candidate bits than the cap: keep each with its rank.
    sampled: bool,
    positions: Vec<u16>,
    ranked: Vec<(u64, u16)>,
}

impl Bits {
    fn new(base: usize, size: usize, cap: usize, estimated: usize) -> Self {
        let sampled = estimated > cap;
        Self {
            base: base as u64,
            size: size as u64,
            cap,
            sampled,
            positions: Vec::with_capacity(if sampled { 0 } else { estimated }),
            ranked: Vec::with_capacity(if sampled { estimated } else { 0 }),
        }
    }

    #[inline]
    fn push(&mut self, hash: u64) {
        // The cast wraps only for encoding 1, whose zone is wider than u16.
        let position = (self.base + hash % self.size) as u16;
        if self.sampled {
            self.ranked.push((sample_rank(hash), position));
        } else {
            self.positions.push(position);
        }
    }

    /// Sorted unique positions. A long text keeps the `cap` bits of lowest
    /// rank: the same bit is kept or dropped by the same rule in every text,
    /// so what two texts share still shows in what they keep.
    fn finish(mut self) -> Vec<u16> {
        if self.sampled {
            self.ranked.sort_unstable();
            self.ranked.dedup();
            self.ranked.truncate(self.cap);
            self.positions = self.ranked.iter().map(|&(_, position)| position).collect();
        }
        self.positions.sort_unstable();
        self.positions.dedup();
        // The record file stores the count as u16 (encoding 1 could set all
        // 65,536 positions; the count then wrapped to 0 and broke the file).
        self.positions.truncate(u16::MAX as usize);
        self.positions
    }
}

impl SDRInterpreter {
    /// Internal optimized Tanimoto for Rust usage (slices)
    #[inline]
    pub fn tanimoto_sparse(&self, a: &[u16], b: &[u16]) -> f32 {
        if a.is_empty() || b.is_empty() {
            return 0.0;
        }

        // Intersection of two sorted arrays
        let mut intersection = 0;
        let mut i = 0;
        let mut j = 0;

        while i < a.len() && j < b.len() {
            if a[i] < b[j] {
                i += 1;
            } else if a[i] > b[j] {
                j += 1;
            } else {
                intersection += 1;
                i += 1;
                j += 1;
            }
        }

        let union = a.len() + b.len() - intersection;
        if union == 0 {
            0.0
        } else {
            intersection as f32 / union as f32
        }
    }

    /// Convert text to SDR (internal Rust version).
    pub fn text_to_sdr(&self, text: &str, is_identity: bool) -> Vec<u16> {
        let (base, size) = self.zone(is_identity);
        Self::encode(text, base, size, self.max_active(is_identity), false)
    }

    /// Fast path: skip to_lowercase() when caller guarantees input is already lowered.
    #[inline]
    pub fn text_to_sdr_lowered(&self, text: &str, is_identity: bool) -> Vec<u16> {
        let (base, size) = self.zone(is_identity);
        Self::encode(text, base, size, self.max_active(is_identity), true)
    }

    /// A query's bits in both zones.
    pub fn query_sdr(&self, text: &str) -> QuerySdr {
        QuerySdr {
            general: self.text_to_sdr(text, false),
            protected: self.text_to_sdr(text, true),
        }
    }

    /// Tanimoto of a query and a record, in the record's own zone.
    #[inline]
    pub fn query_similarity(&self, query: &QuerySdr, record: &[u16]) -> f32 {
        if self.in_protected_zone(record) {
            self.tanimoto_sparse(&query.protected, record)
        } else {
            self.tanimoto_sparse(&query.general, record)
        }
    }

    /// Encoding 1, as stores written before `SDR_ENCODING_VERSION` 2 hold it.
    /// Only for tests and tools that need to reproduce such a store.
    #[doc(hidden)]
    pub fn text_to_sdr_legacy(&self, text: &str, is_identity: bool) -> Vec<u16> {
        let (base, size) = if is_identity {
            (
                self.protected_range.0,
                self.protected_range.1 - self.protected_range.0,
            )
        } else {
            LEGACY_GENERAL_ZONE
        };
        Self::encode(text, base, size, usize::MAX, false)
    }

    fn encode(text: &str, base: usize, size: usize, cap: usize, pre_lowered: bool) -> Vec<u16> {
        if size == 0 {
            return vec![];
        }

        // ASCII fast path: avoid String allocation + Vec<char> allocation
        let trimmed = text.trim();
        let is_ascii = trimmed.is_ascii();

        if is_ascii {
            // Zero-alloc path for ASCII text (RF-SIG, TGT, frequencies, etc.)
            let bytes = trimmed.as_bytes();
            let len = bytes.len();
            if len == 0 {
                return vec![];
            }

            let estimated = if len >= 4 {
                (len - 3) * 20 + (len - 2) * 2 + (len - 1)
            } else {
                len * 3
            };
            let mut bits = Bits::new(base, size, cap, estimated);
            let mut gram_buf = [0u8; 4];

            // --- 1. Quadgrams (90% signal, 20 bits per gram) ---
            if len >= 4 {
                for i in 0..=(len - 4) {
                    let mut has_digit = false;
                    for j in 0..4 {
                        let b = bytes[i + j];
                        gram_buf[j] = if pre_lowered {
                            b
                        } else {
                            b.to_ascii_lowercase()
                        };
                        if b.is_ascii_digit() {
                            has_digit = true;
                        }
                    }

                    let mut seed = xxhash_rust::xxh3::xxh3_64(&gram_buf[..4]);
                    if has_digit {
                        seed = (seed ^ 0x1234567812345678).rotate_right(3);
                    }

                    for k in 0..20u64 {
                        bits.push(seed.wrapping_add(k.wrapping_mul(9999)));
                    }
                }
            }

            // --- 2. Trigrams (5% signal, 2 bits per gram) ---
            if len >= 3 {
                for i in 0..=(len - 3) {
                    let mut has_digit = false;
                    for j in 0..3 {
                        let b = bytes[i + j];
                        gram_buf[j] = if pre_lowered {
                            b
                        } else {
                            b.to_ascii_lowercase()
                        };
                        if b.is_ascii_digit() {
                            has_digit = true;
                        }
                    }

                    let mut seed = xxhash_rust::xxh3::xxh3_64(&gram_buf[..3]);
                    if has_digit {
                        seed = (seed ^ 0x5F3759DF5F3759DF).rotate_left(7);
                    }

                    for k in 0..2u64 {
                        bits.push(seed.wrapping_add(k.wrapping_mul(1337)));
                    }
                }
            } else {
                // Very short text
                let mut lowered_buf = [0u8; 4];
                for (j, &b) in bytes.iter().enumerate().take(4) {
                    lowered_buf[j] = if pre_lowered {
                        b
                    } else {
                        b.to_ascii_lowercase()
                    };
                }
                let seed = xxhash_rust::xxh3::xxh3_64(&lowered_buf[..bytes.len()]);
                for k in 0..2u64 {
                    bits.push(seed.wrapping_add(k.wrapping_mul(1337)));
                }
            }

            // --- 3. Bigrams (5% signal, 1 bit per gram) ---
            if len >= 2 {
                for i in 0..=(len - 2) {
                    gram_buf[0] = if pre_lowered {
                        bytes[i]
                    } else {
                        bytes[i].to_ascii_lowercase()
                    };
                    gram_buf[1] = if pre_lowered {
                        bytes[i + 1]
                    } else {
                        bytes[i + 1].to_ascii_lowercase()
                    };
                    bits.push(xxhash_rust::xxh3::xxh3_64(&gram_buf[..2]));
                }
            }

            return bits.finish();
        }

        // UTF-8 fallback (non-ASCII text: Cyrillic, CJK, emoji, etc.)
        let text_lower = if pre_lowered {
            trimmed.to_string()
        } else {
            trimmed.to_lowercase()
        };
        let chars: Vec<char> = text_lower.chars().collect();
        let len = chars.len();
        if len == 0 {
            return vec![];
        }

        let estimated = if len >= 4 {
            (len - 3) * 20 + (len - 2) * 2 + (len - 1)
        } else {
            len * 3
        };
        let mut bits = Bits::new(base, size, cap, estimated);
        let mut gram_buf = [0u8; 16];

        // --- 1. Quadgrams ---
        if len >= 4 {
            for w in chars.windows(4) {
                let mut pos = 0;
                let mut has_digit = false;
                for &c in w {
                    let encoded = c.encode_utf8(&mut gram_buf[pos..]);
                    pos += encoded.len();
                    if c.is_ascii_digit() {
                        has_digit = true;
                    }
                }

                let mut seed = xxhash_rust::xxh3::xxh3_64(&gram_buf[..pos]);
                if has_digit {
                    seed = (seed ^ 0x1234567812345678).rotate_right(3);
                }

                for k in 0..20u64 {
                    bits.push(seed.wrapping_add(k.wrapping_mul(9999)));
                }
            }
        }

        // --- 2. Trigrams ---
        if len >= 3 {
            for w in chars.windows(3) {
                let mut pos = 0;
                let mut has_digit = false;
                for &c in w {
                    let encoded = c.encode_utf8(&mut gram_buf[pos..]);
                    pos += encoded.len();
                    if c.is_ascii_digit() {
                        has_digit = true;
                    }
                }

                let mut seed = xxhash_rust::xxh3::xxh3_64(&gram_buf[..pos]);
                if has_digit {
                    seed = (seed ^ 0x5F3759DF5F3759DF).rotate_left(7);
                }

                for k in 0..2u64 {
                    bits.push(seed.wrapping_add(k.wrapping_mul(1337)));
                }
            }
        } else {
            let seed = xxhash_rust::xxh3::xxh3_64(text_lower.as_bytes());
            for k in 0..2u64 {
                bits.push(seed.wrapping_add(k.wrapping_mul(1337)));
            }
        }

        // --- 3. Bigrams ---
        if len >= 2 {
            for w in chars.windows(2) {
                let mut pos = 0;
                for &c in w {
                    let encoded = c.encode_utf8(&mut gram_buf[pos..]);
                    pos += encoded.len();
                }
                bits.push(xxhash_rust::xxh3::xxh3_64(&gram_buf[..pos]));
            }
        }

        bits.finish()
    }

    // Helper used in tests
    #[cfg(test)]
    pub fn to_dense(&self, sparse: &Vec<u16>) -> Vec<u8> {
        let mut dense = vec![0u8; self.total_bits];
        for &idx in sparse {
            // `total_bits as u16` is 0 for 262144, which left the vector empty.
            if (idx as usize) < self.total_bits {
                dense[idx as usize] = 1;
            }
        }
        dense
    }

    #[cfg(test)]
    pub fn tanimoto_dense(&self, a: &[u8], b: &[u8]) -> f32 {
        let mut intersection = 0;
        let mut union = 0;
        for i in 0..self.total_bits {
            if a[i] == 1 && b[i] == 1 {
                intersection += 1;
            }
            if a[i] == 1 || b[i] == 1 {
                union += 1;
            }
        }
        if union == 0 {
            0.0
        } else {
            intersection as f32 / union as f32
        }
    }
}

// ============= PYTHON BINDINGS =============
#[cfg(feature = "python")]
#[allow(unused_imports, non_local_definitions)]
mod python_sdr {
    use super::*;
    use pyo3::prelude::*;

    #[pymethods]
    impl SDRInterpreter {
        #[new]
        #[pyo3(signature = (total_bits=65536, num_active=512))]
        pub fn new(total_bits: usize, num_active: usize) -> Self {
            // Indices are u16: a larger request (262144 was the old default)
            // gets the 65,536 positions that were always really used.
            let total_bits = total_bits.min(SPACE);
            Self {
                total_bits,
                num_active,
                protected_range: (0, 4096.min(total_bits)),
                general_range: (4096.min(total_bits), total_bits),
            }
        }

        /// Convert text to SDR (returns list of active indices).
        #[pyo3(name = "text_to_sdr", signature = (text, is_identity=false))]
        pub fn text_to_sdr_py(&self, text: &str, is_identity: bool) -> Vec<u16> {
            self.text_to_sdr(text, is_identity)
        }

        /// Batch process multiple strings into a list of SDR lists.
        pub fn batch_text_to_sdr(&self, texts: Vec<String>, is_identity: bool) -> Vec<Vec<u16>> {
            texts
                .iter()
                .map(|t| self.text_to_sdr(t, is_identity))
                .collect()
        }

        /// Calculate Tanimoto similarity (Python wrapper).
        #[pyo3(name = "tanimoto_sparse")]
        pub fn tanimoto_sparse_py(&self, a: Vec<u16>, b: Vec<u16>) -> f32 {
            self.tanimoto_sparse(&a, &b)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sdr_generation() {
        let sdr = SDRInterpreter::default();
        let indices1 = sdr.text_to_sdr("Hello World", false);
        let indices2 = sdr.text_to_sdr("Hello World", false);

        assert_eq!(indices1, indices2, "SDR must be deterministic");
        assert!(!indices1.is_empty());
    }

    #[test]
    fn test_similarity() {
        let sdr = SDRInterpreter::default();
        let s1 = sdr.text_to_sdr("Apple", false);
        let s2 = sdr.text_to_sdr("Apple Pie", false); // Overlap
        let s3 = sdr.text_to_sdr("Banana", false); // Different

        let sim1 = sdr.tanimoto_sparse(&s1, &s2);
        let sim2 = sdr.tanimoto_sparse(&s1, &s3);

        assert!(sim1 > sim2, "Similar texts should have higher score");
    }

    #[test]
    fn test_sdr_deterministic() {
        // Verify SDR generation is deterministic
        let sdr = SDRInterpreter::default();
        let s1 = sdr.text_to_sdr("Rust is fast", false);
        let s2 = sdr.text_to_sdr("Rust is fast", false);

        assert_eq!(s1, s2, "Same input should produce identical SDR");
        assert!(!s1.is_empty(), "SDR should not be empty");
    }

    #[test]
    fn test_paraphrase_tanimoto_range() {
        // Verify SDR Tanimoto ranges for claim grouping calibration.
        // Same-topic paraphrases should score > 0.15 (CLAIM_SIMILARITY_THRESHOLD),
        // while cross-topic pairs should score < 0.15.
        let sdr = SDRInterpreter::default();

        // Same-topic pair (near-identical)
        let sa = sdr.text_to_sdr("deploy to staging before production release", false);
        let sb = sdr.text_to_sdr("deploy to staging before production release always", false);
        let sim_identical = sdr.tanimoto_sparse(&sa, &sb);
        assert!(sim_identical > 0.15, "near-identical: {:.3}", sim_identical);

        // Same-topic pair (moderate paraphrase)
        let sa = sdr.text_to_sdr(
            "Always run integration tests before merging pull requests",
            false,
        );
        let sb = sdr.text_to_sdr(
            "Run all integration tests before merging any pull request",
            false,
        );
        let sim_paraphrase = sdr.tanimoto_sparse(&sa, &sb);
        assert!(
            sim_paraphrase > 0.15,
            "moderate paraphrase: {:.3}",
            sim_paraphrase
        );

        // Cross-topic pair (should be low)
        let sa = sdr.text_to_sdr(
            "Configure blue-green deployment pipeline for zero-downtime releases",
            false,
        );
        let sb = sdr.text_to_sdr(
            "Configure PostgreSQL connection pool with maximum twenty-five connections",
            false,
        );
        let sim_cross = sdr.tanimoto_sparse(&sa, &sb);
        assert!(sim_cross < 0.15, "cross-topic: {:.3}", sim_cross);
    }

    /// Deterministic pseudo-random words: text with no repeated phrases.
    fn filler(chars: usize, mut seed: u64) -> String {
        let mut text = String::with_capacity(chars + 12);
        while text.len() < chars {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let mut s = seed;
            for _ in 0..(3 + (seed >> 60) as usize % 7) {
                text.push((b'a' + (s % 26) as u8) as char);
                s /= 26;
            }
            text.push(' ');
        }
        text
    }

    #[test]
    fn to_dense_marks_the_active_bits() {
        let sdr = SDRInterpreter::default();
        let sparse = sdr.text_to_sdr("Hello World", false);
        let dense = sdr.to_dense(&sparse);
        assert_eq!(dense.iter().filter(|&&bit| bit == 1).count(), sparse.len());
    }

    #[test]
    fn each_zone_keeps_to_its_own_positions() {
        let sdr = SDRInterpreter::default();
        for chars in [12usize, 300, 3000, 100 * 1024] {
            let text = filler(chars, 5);
            let general = sdr.text_to_sdr(&text, false);
            assert!(general.iter().all(|&bit| bit >= 4096), "{chars} chars");
            assert!(general.windows(2).all(|pair| pair[0] < pair[1]));
            let protected = sdr.text_to_sdr(&text, true);
            assert!(protected.iter().all(|&bit| bit < 4096), "{chars} chars");
            assert!(sdr.in_protected_zone(&protected) && !sdr.in_protected_zone(&general));
        }
        // Encoding 1 put about 6% of a general text's bits below 4096.
        let legacy = sdr.text_to_sdr_legacy(&filler(3000, 5), false);
        let wrapped = legacy.iter().filter(|&&bit| bit < 4096).count();
        assert!(wrapped * 25 > legacy.len(), "{wrapped} of {}", legacy.len());
    }

    #[test]
    fn a_text_keeps_at_most_an_eighth_of_its_zone() {
        let sdr = SDRInterpreter::default();
        assert_eq!(sdr.max_active(false), 7680);
        assert_eq!(sdr.max_active(true), 512);
        for chars in [3000usize, 30_000, 100 * 1024] {
            let text = filler(chars, 7);
            let general = sdr.text_to_sdr(&text, false).len();
            let protected = sdr.text_to_sdr(&text, true).len();
            assert!((7000..=7680).contains(&general), "{chars} chars: {general}");
            assert!(
                (450..=512).contains(&protected),
                "{chars} chars: {protected}"
            );
        }
        // A short text is not sampled: every bit it sets is kept.
        let short = filler(200, 7);
        assert!(sdr.text_to_sdr(&short, false).len() < 7680);
        // The largest content `store` accepts set all 65,536 positions before,
        // and the record file wrote that count as 0.
        assert_eq!(
            sdr.text_to_sdr_legacy(&filler(100 * 1024, 7), false).len(),
            65535
        );
    }

    #[test]
    fn unrelated_long_texts_no_longer_look_alike() {
        let sdr = SDRInterpreter::default();
        for (chars, before_at_least) in [(3000usize, 0.4f32), (10_000, 0.85), (30_000, 0.99)] {
            let (a, b) = (filler(chars, 11), filler(chars, 99));
            let before = sdr.tanimoto_sparse(
                &sdr.text_to_sdr_legacy(&a, false),
                &sdr.text_to_sdr_legacy(&b, false),
            );
            let after =
                sdr.tanimoto_sparse(&sdr.text_to_sdr(&a, false), &sdr.text_to_sdr(&b, false));
            assert!(
                before > before_at_least,
                "{chars} chars before: {before:.3}"
            );
            // Random words still share most two- and three-letter runs, so
            // this is not zero.
            // Measured: 0.08, 0.10 and 0.15.
            assert!(after < 0.2, "{chars} chars after: {after:.3}");
            // The protected zone is small (4096 positions), so it filled up
            // even sooner.
            let protected =
                sdr.tanimoto_sparse(&sdr.text_to_sdr(&a, true), &sdr.text_to_sdr(&b, true));
            assert!(protected < 0.2, "{chars} chars protected: {protected:.3}");
        }
    }

    #[test]
    fn a_long_text_still_matches_what_it_shares() {
        let sdr = SDRInterpreter::default();
        // Two long texts with the same first half.
        let shared = filler(3000, 21);
        let a = format!("{shared}{}", filler(3000, 31));
        let b = format!("{shared}{}", filler(3000, 41));
        let half = sdr.tanimoto_sparse(&sdr.text_to_sdr(&a, false), &sdr.text_to_sdr(&b, false));
        // Half of each is shared, so the bit sets overlap by about a third
        // (measured 0.40; encoding 1 gave 0.81 for the same pair).
        assert!((0.3..0.5).contains(&half), "half shared: {half:.3}");

        // A short query that one of many long records contains ranks that
        // record first. Measured against encoding 1 on the same texts (8
        // records each, 12 unrelated ones per record): the score of the right
        // record over the mean of the others was 4.7 (4.9 before) for
        // 600-character records, 1.7 (1.5) for 3,000 and 1.2 (1.0) for 10,000.
        let phrase = "zero downtime blue green deployment";
        let query = sdr.text_to_sdr(phrase, false);
        for (chars, margin) in [(600usize, 2.0f32), (3000, 1.0)] {
            let record = format!(
                "{}{phrase} {}",
                filler(chars / 2, 51),
                filler(chars / 2, 61)
            );
            let hit = sdr.tanimoto_sparse(&query, &sdr.text_to_sdr(&record, false));
            for seed in 0..40u64 {
                let other = sdr.text_to_sdr(&filler(chars, 1000 + seed), false);
                let miss = sdr.tanimoto_sparse(&query, &other);
                assert!(
                    hit > miss * margin,
                    "{chars} chars, seed {seed}: hit {hit:.4} miss {miss:.4}"
                );
            }
        }
    }

    #[test]
    fn a_query_is_compared_in_the_zone_of_the_record() {
        let sdr = SDRInterpreter::default();
        let fact = "Teo prefers dark roast coffee in the morning";
        let query = sdr.query_sdr("dark roast coffee");
        let general = sdr.text_to_sdr(fact, false);
        let protected = sdr.text_to_sdr(fact, true);
        // The zones share no positions, so the plain general query sees
        // nothing of a protected record.
        assert_eq!(sdr.tanimoto_sparse(&query.general, &protected), 0.0);
        assert!(sdr.query_similarity(&query, &protected) > 0.1);
        assert!(sdr.query_similarity(&query, &general) > 0.1);
        let all = query.all_bits();
        assert_eq!(all.len(), query.general.len() + query.protected.len());
        assert!(all.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn requested_resolution_is_limited_to_what_u16_holds() {
        let sdr = SDRInterpreter::with_resolution(262144, 512);
        assert_eq!(sdr.total_bits, 65536);
        let bits = sdr.text_to_sdr(&filler(3000, 3), false);
        assert!(bits
            .iter()
            .all(|&bit| bit as usize >= sdr.protected_range.1));
        let lite = SDRInterpreter::lite();
        let bits = lite.text_to_sdr(&filler(3000, 3), false);
        assert!(bits
            .iter()
            .all(|&bit| (1024..16384).contains(&(bit as usize))));
        assert!(bits.len() <= 1920);
    }
}
