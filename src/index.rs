use anyhow::Result;
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};

use parking_lot::RwLock;

// Thread-local search buffer: zero lock overhead on hot path
thread_local! {
    static SEARCH_COUNTS: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
}

/// Inverted Index using Roaring Bitmaps.
pub struct InvertedIndex {
    path: PathBuf,
    bit_index: RwLock<HashMap<u16, RoaringBitmap>>,
    id_map: RwLock<HashMap<String, u32>>,
    reverse_map: RwLock<HashMap<u32, String>>,
    next_doc_id: RwLock<u32>,
    /// Both files go through the store's codec: the bit patterns come from an
    /// unkeyed hash, so in plain form they tell which words a store holds
    /// (E113: 600 of 600 guesses right on an otherwise encrypted store).
    codec: crate::persistence::PersistenceCodec,
}

#[derive(Serialize, Deserialize)]
struct IndexManifest {
    next_doc_id: u32,
    id_map: HashMap<String, u32>,
}

impl InvertedIndex {
    pub fn new<P: AsRef<Path>>(path: P) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            bit_index: RwLock::new(HashMap::new()),
            id_map: RwLock::new(HashMap::new()),
            reverse_map: RwLock::new(HashMap::new()),
            next_doc_id: RwLock::new(0),
            codec: Default::default(),
        }
    }

    pub(crate) fn with_codec(mut self, codec: crate::persistence::PersistenceCodec) -> Self {
        self.codec = codec;
        self
    }

    /// Whether a record is in the index.
    /// Forget every document (the files stay until the next `save`).
    pub fn clear(&self) {
        // Lock order is id_map -> reverse_map -> next_doc_id -> bit_index.
        let mut id_map = self.id_map.write();
        let mut reverse_map = self.reverse_map.write();
        let mut next_doc_id = self.next_doc_id.write();
        let mut bit_index = self.bit_index.write();
        id_map.clear();
        reverse_map.clear();
        *next_doc_id = 0;
        bit_index.clear();
    }

    pub fn contains(&self, external_id: &str) -> bool {
        self.id_map.read().contains_key(external_id)
    }

    pub fn add(&self, external_id: &str, sdr_indices: &[u16]) {
        let mut id_map = self.id_map.write();
        let mut reverse_map = self.reverse_map.write();
        let mut next_id = self.next_doc_id.write();
        let mut bit_index = self.bit_index.write();

        let doc_id = if let Some(&id) = id_map.get(external_id) {
            id
        } else {
            let id = *next_id;
            *next_id += 1;
            id_map.insert(external_id.to_string(), id);
            reverse_map.insert(id, external_id.to_string());
            id
        };

        for &bit in sdr_indices {
            bit_index.entry(bit).or_default().insert(doc_id);
        }
    }

    pub fn add_batch(&self, documents: &[(String, Vec<u16>)]) {
        let mut id_map = self.id_map.write();
        let mut reverse_map = self.reverse_map.write();
        let mut next_id = self.next_doc_id.write();
        let mut bit_index = self.bit_index.write();

        for (external_id, sdr_indices) in documents {
            let doc_id = if let Some(&id) = id_map.get(external_id) {
                id
            } else {
                let id = *next_id;
                *next_id += 1;
                id_map.insert(external_id.clone(), id);
                reverse_map.insert(id, external_id.clone());
                id
            };
            for &bit in sdr_indices {
                bit_index.entry(bit).or_default().insert(doc_id);
            }
        }
    }

    pub fn remove(&self, external_id: &str) -> bool {
        let mut id_map = self.id_map.write();
        let mut reverse_map = self.reverse_map.write();
        if let Some(doc_id) = id_map.remove(external_id) {
            reverse_map.remove(&doc_id);
            let mut bit_index = self.bit_index.write();
            for bitmap in bit_index.values_mut() {
                bitmap.remove(doc_id);
            }
            return true;
        }
        false
    }

    /// Remove many records at once: the same result as calling `remove` for
    /// each, but every bitmap is visited once instead of once per record
    /// (maintenance can drop over a thousand records in one pass).
    pub fn remove_many(&self, external_ids: &[String]) -> usize {
        let mut id_map = self.id_map.write();
        let mut reverse_map = self.reverse_map.write();
        let mut removed = RoaringBitmap::new();
        for external_id in external_ids {
            if let Some(doc_id) = id_map.remove(external_id) {
                reverse_map.remove(&doc_id);
                removed.insert(doc_id);
            }
        }
        if !removed.is_empty() {
            let mut bit_index = self.bit_index.write();
            for bitmap in bit_index.values_mut() {
                *bitmap -= &removed;
            }
        }
        removed.len() as usize
    }

    pub fn search(
        &self,
        query_indices: &[u16],
        top_k: usize,
        min_overlap: u32,
    ) -> Vec<(String, u32)> {
        if query_indices.is_empty() {
            return vec![];
        }
        let max_id = *self.next_doc_id.read() as usize;
        let bit_index = self.bit_index.read();

        let max_bits = if top_k <= 10 {
            128
        } else if top_k <= 50 {
            256
        } else {
            512
        };

        // Collect bitmaps and sort by rarity (smallest first = most selective)
        let mut bitmaps: Vec<&RoaringBitmap> = Vec::with_capacity(query_indices.len());
        for &bit in query_indices {
            if let Some(bm) = bit_index.get(&bit) {
                bitmaps.push(bm);
            }
        }
        if bitmaps.is_empty() {
            return vec![];
        }
        // Only sort by rarity when we need to select a subset
        let processing_count = bitmaps.len().min(max_bits);
        if bitmaps.len() > max_bits {
            bitmaps.sort_unstable_by_key(|bm| bm.len());
        }

        // Thread-local counts buffer: zero lock overhead, sparse cleanup
        let needed = max_id + 1;

        let result = SEARCH_COUNTS.with(|cell| {
            let mut counts = cell.borrow_mut();
            if counts.len() < needed {
                counts.resize(needed, 0);
            }

            let mut active_docs: Vec<u32> = Vec::with_capacity(128);

            for bm in &bitmaps[..processing_count] {
                for doc_id in bm.iter() {
                    let idx = doc_id as usize;
                    if idx < needed {
                        if counts[idx] == 0 {
                            active_docs.push(doc_id);
                        }
                        counts[idx] += 1;
                    }
                }
            }

            if active_docs.is_empty() {
                return vec![];
            }

            // Filter & rank, then sparse-clean
            let mut candidates: Vec<(u32, u32)> = Vec::with_capacity(active_docs.len());
            for &doc_id in &active_docs {
                let count = counts[doc_id as usize];
                if count >= min_overlap {
                    candidates.push((doc_id, count));
                }
                counts[doc_id as usize] = 0;
            }
            candidates
        });

        // Lock order is id_map -> reverse_map -> next_doc_id -> bit_index (see
        // add/remove). Release bit_index before taking reverse_map below.
        drop(bitmaps);
        drop(bit_index);

        if result.is_empty() {
            return vec![];
        }
        let mut candidates = result;

        candidates.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let limit = (top_k * 10).min(500);
        if candidates.len() > limit {
            candidates.truncate(limit);
        }

        // Resolve IDs
        let reverse_map = self.reverse_map.read();
        let mut results = Vec::with_capacity(candidates.len());
        for (doc_id, count) in candidates {
            if let Some(ext_id) = reverse_map.get(&doc_id) {
                results.push((ext_id.clone(), count));
            }
        }

        results
    }

    pub fn save(&self) -> Result<()> {
        use byteorder::{LittleEndian, WriteBytesExt};
        use std::io::Write;

        std::fs::create_dir_all(&self.path)?;
        // Take read locks in the same order as add/remove so the manifest and
        // bitmap file describe one consistent snapshot without deadlocking.
        let id_map = self.id_map.read();
        let next_doc_id = self.next_doc_id.read();
        let bit_index = self.bit_index.read();

        let manifest = IndexManifest {
            next_doc_id: *next_doc_id,
            id_map: id_map.clone(),
        };
        let manifest_path = self.path.join("index_manifest.json");
        let manifest_tmp = manifest_path.with_extension("json.tmp");
        {
            let bytes = self.codec.encode(&serde_json::to_vec(&manifest)?)?;
            let mut writer = BufWriter::new(File::create(&manifest_tmp)?);
            writer.write_all(&bytes)?;
            writer.flush()?;
            writer.get_ref().sync_all()?;
        }

        let index_path = self.path.join("sdr.idx");
        let index_tmp = index_path.with_extension("idx.tmp");
        {
            let mut plain = Vec::new();
            for (bit, bitmap) in bit_index.iter() {
                plain.write_u16::<LittleEndian>(*bit)?;
                let mut buf = Vec::new();
                bitmap.serialize_into(&mut buf)?;
                plain.write_u64::<LittleEndian>(buf.len() as u64)?;
                plain.write_all(&buf)?;
            }
            let bytes = self.codec.encode(&plain)?;
            let mut writer = BufWriter::new(File::create(&index_tmp)?);
            writer.write_all(&bytes)?;
            writer.flush()?;
            writer.get_ref().sync_all()?;
        }
        drop(bit_index);
        drop(next_doc_id);
        drop(id_map);

        std::fs::rename(&index_tmp, &index_path)?;
        std::fs::rename(&manifest_tmp, &manifest_path)?;
        Ok(())
    }

    pub fn load(&self) -> Result<()> {
        let manifest_path = self.path.join("index_manifest.json");
        let index_path = self.path.join("sdr.idx");
        if !manifest_path.exists() || !index_path.exists() {
            return Ok(());
        }
        // Both files are decoded before anything is replaced: an index the
        // codec cannot read (a plain one in an encrypted store) leaves this
        // one empty, and the store rebuilds it from its records.
        let manifest: IndexManifest = serde_json::from_slice(&self.codec.read(&manifest_path)?)?;
        let index_bytes = self.codec.read(&index_path)?;
        *self.next_doc_id.write() = manifest.next_doc_id;
        *self.id_map.write() = manifest.id_map.clone();

        let mut reverse = self.reverse_map.write();
        reverse.clear();
        for (k, v) in manifest.id_map.iter() {
            reverse.insert(*v, k.clone());
        }

        let mut reader = BufReader::new(&index_bytes[..]);
        let mut bit_index = self.bit_index.write();
        bit_index.clear();
        use byteorder::{LittleEndian, ReadBytesExt};
        while let Ok(bit) = reader.read_u16::<LittleEndian>() {
            let size = reader.read_u64::<LittleEndian>()?;
            let mut buf = vec![0u8; size as usize];
            use std::io::Read;
            reader.read_exact(&mut buf)?;
            bit_index.insert(bit, RoaringBitmap::deserialize_from(&buf[..])?);
        }
        Ok(())
    }

    pub fn get_stats(&self) -> (u32, usize) {
        let doc_count = *self.next_doc_id.read();
        let bit_count = self.bit_index.read().len();
        (doc_count, bit_count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_many_matches_removing_one_by_one() {
        let one_by_one = InvertedIndex::new("unused");
        let batched = InvertedIndex::new("unused");
        for index in [&one_by_one, &batched] {
            for n in 0..50u16 {
                let bits: Vec<u16> = (0..20).map(|k| (n * 7 + k * 13) % 97).collect();
                index.add(&format!("r{n}"), &bits);
            }
        }
        let gone: Vec<String> = (0..50)
            .filter(|n| n % 3 == 0)
            .map(|n| format!("r{n}"))
            .chain(["missing".to_string(), "r3".to_string()])
            .collect();
        for id in &gone {
            one_by_one.remove(id);
        }
        assert_eq!(batched.remove_many(&gone), 17);
        assert_eq!(*batched.bit_index.read(), *one_by_one.bit_index.read());
        assert_eq!(*batched.id_map.read(), *one_by_one.id_map.read());
        assert_eq!(*batched.reverse_map.read(), *one_by_one.reverse_map.read());
        assert_eq!(*batched.next_doc_id.read(), *one_by_one.next_doc_id.read());
    }
}
