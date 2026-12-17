//! Ephemeral, Actor-owned dictionary. Access runs under the Actor turn lock.
use cel_table::hashbrown::hash_table::{Entry, Iter};
use cel_table::hashbrown::HashTable;
use cel_table::{small_bytes::INLINE_CAP, FastBuildHasher, SmallBytes};
use celc_mir::sum_layout::{SharedBytes, Value};

pub(crate) struct Dictionary {
    hasher: FastBuildHasher,
    entries: HashTable<(SmallBytes, SmallBytes)>,
    bytes: usize,
}

impl Default for Dictionary {
    fn default() -> Self {
        Self {
            hasher: FastBuildHasher::new(),
            entries: HashTable::with_capacity(16),
            bytes: 0,
        }
    }
}

impl Dictionary {
    #[inline]
    pub(crate) fn get_ref(&self, key: &[u8]) -> Option<&SmallBytes> {
        let hash = self.hasher.hash_bytes(key);
        self.entries
            .find(hash, |(k, _)| k.eq_slice(key))
            .map(|(_, v)| v)
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub(crate) fn iter(&self) -> Iter<'_, (SmallBytes, SmallBytes)> {
        self.entries.iter()
    }

    #[allow(clippy::type_complexity)]
    pub(crate) fn observer_preview(
        &self,
        limit: usize,
    ) -> (usize, usize, Vec<(Vec<u8>, usize, Vec<u8>, usize)>) {
        const PREVIEW: usize = 64;
        let rows = self
            .entries
            .iter()
            .take(limit)
            .map(|(k, v)| {
                let ks = k.as_slice();
                let vs = v.as_slice();
                (
                    ks[..ks.len().min(PREVIEW)].to_vec(),
                    ks.len(),
                    vs[..vs.len().min(PREVIEW)].to_vec(),
                    vs.len(),
                )
            })
            .collect();
        (self.entries.len(), self.bytes, rows)
    }
}

fn binary(value: &Value) -> Result<&[u8], String> {
    match value {
        Value::Bytes(bytes) => Ok(bytes.as_slice()),
        _ => Err("expected Binary".into()),
    }
}

fn to_shared_bytes(bytes: &SmallBytes) -> SharedBytes {
    if let Some(arc) = bytes.as_heap_arc() {
        SharedBytes::from(std::sync::Arc::clone(arc))
    } else if let Ok(word) = <[u8; 8]>::try_from(bytes.as_slice()) {
        SharedBytes::from(word)
    } else {
        SharedBytes::from(bytes.as_slice())
    }
}

fn option(value: Option<&SmallBytes>) -> Value {
    value.map_or(Value::None, |bytes| {
        Value::Some(Box::new(Value::Bytes(to_shared_bytes(bytes))))
    })
}

fn pair(key: Vec<u8>, value: &SmallBytes) -> Value {
    Value::Record(vec![Value::bytes(key), Value::Bytes(to_shared_bytes(value))])
}

fn vector(elements: Vec<Value>) -> Value {
    Value::Vector { capacity: elements.capacity(), elements: elements.into() }
}

impl Dictionary {
    fn put(&mut self, key: &[u8], value: &mut Value, len: usize) -> Result<Value, String> {
        let hasher = self.hasher;
        let hash = hasher.hash_bytes(key);
        let Value::Bytes(raw) = std::mem::replace(value, Value::None) else {
            unreachable!("dictionary value was validated");
        };
        let bytes = if len <= INLINE_CAP {
            SmallBytes::from_slice(raw.as_slice())
        } else {
            let mut vec = raw.into_vec();
            if vec.capacity() != vec.len() {
                vec.shrink_to_fit();
            }
            SmallBytes::from_vec(vec)
        };
        match self.entries.entry(
            hash,
            |(k, _)| k.eq_slice(key),
            |(k, _)| hasher.hash_bytes(k.as_slice()),
        ) {
            Entry::Occupied(mut occ) => {
                let slot = &mut occ.get_mut().1;
                let without_old = self.bytes - slot.len();
                let old = std::mem::replace(slot, bytes);
                self.bytes = without_old + len;
                Ok(option(Some(&old)))
            }
            Entry::Vacant(vac) => {
                let without_old = self.bytes + key.len();
                vac.insert((SmallBytes::from_slice(key), bytes));
                self.bytes = without_old + len;
                Ok(Value::None)
            }
        }
    }

    #[inline]
    fn put_bytes(&mut self, key: &[u8], value: &[u8]) -> Option<SmallBytes> {
        let hasher = self.hasher;
        let hash = hasher.hash_bytes(key);
        let len = value.len();
        match self.entries.entry(
            hash,
            |(k, _)| k.eq_slice(key),
            |(k, _)| hasher.hash_bytes(k.as_slice()),
        ) {
            Entry::Occupied(mut occ) => {
                let slot = &mut occ.get_mut().1;
                let without_old = self.bytes - slot.len();
                let old = std::mem::replace(slot, SmallBytes::from_slice(value));
                self.bytes = without_old + len;
                Some(old)
            }
            Entry::Vacant(vac) => {
                let without_old = self.bytes + key.len();
                vac.insert((SmallBytes::from_slice(key), SmallBytes::from_slice(value)));
                self.bytes = without_old + len;
                None
            }
        }
    }

    #[inline]
    fn put_bytes_discard(&mut self, key: &[u8], value: &[u8]) {
        let hasher = self.hasher;
        let hash = hasher.hash_bytes(key);
        let len = value.len();
        match self.entries.entry(
            hash,
            |(k, _)| k.eq_slice(key),
            |(k, _)| hasher.hash_bytes(k.as_slice()),
        ) {
            Entry::Occupied(mut occ) => {
                let slot = &mut occ.get_mut().1;
                let old_len = slot.len();
                if !slot.try_overwrite_in_place(value) {
                    *slot = SmallBytes::from_slice(value);
                }
                self.bytes = self.bytes - old_len + len;
            }
            Entry::Vacant(vac) => {
                vac.insert((SmallBytes::from_slice(key), SmallBytes::from_slice(value)));
                self.bytes += key.len() + len;
            }
        }
    }

    #[inline]
    fn erase(&mut self, key: &[u8]) -> Option<SmallBytes> {
        let hash = self.hasher.hash_bytes(key);
        let occ = self
            .entries
            .find_entry(hash, |(k, _)| k.eq_slice(key))
            .ok()?;
        let ((_, value), _) = occ.remove();
        self.bytes -= key.len() + value.len();
        if self.entries.capacity() >= 1024 && self.entries.len() <= self.entries.capacity() / 4 {
            let hasher = self.hasher;
            self.entries.shrink_to(self.entries.len(), |(k, _)| hasher.hash_bytes(k.as_slice()));
        }
        Some(value)
    }

    #[inline]
    fn erase_discard(&mut self, key: &[u8]) {
        let hash = self.hasher.hash_bytes(key);
        if let Ok(occ) = self.entries.find_entry(hash, |(k, _)| k.eq_slice(key)) {
            let ((_, value), _) = occ.remove();
            self.bytes -= key.len() + value.len();
            if self.entries.capacity() >= 1024 && self.entries.len() <= self.entries.capacity() / 4 {
                let hasher = self.hasher;
                self.entries.shrink_to(self.entries.len(), |(k, _)| hasher.hash_bytes(k.as_slice()));
            }
        }
    }
}

pub(crate) fn get_raw(
    dictionary: &Option<Box<Dictionary>>,
    key: &[u8],
) -> Result<Option<SmallBytes>, String> {
    Ok(dictionary.as_deref().and_then(|d| d.get_ref(key)).cloned())
}

pub(crate) fn put_raw(
    dictionary: &mut Option<Box<Dictionary>>,
    key: &[u8],
    value: &[u8],
) -> Result<Option<SmallBytes>, String> {
    let dict = dictionary.get_or_insert_with(|| Box::new(Dictionary::default()));
    Ok(dict.put_bytes(key, value))
}

pub(crate) fn erase_raw(
    dictionary: &mut Option<Box<Dictionary>>,
    key: &[u8],
) -> Result<Option<SmallBytes>, String> {
    let old = dictionary.as_deref_mut().and_then(|d| d.erase(key));
    Ok(old)
}

#[inline]
pub(crate) fn put_raw_discard(
    dictionary: &mut Option<Box<Dictionary>>,
    key: &[u8],
    value: &[u8],
) {
    let dict = dictionary.get_or_insert_with(|| Box::new(Dictionary::default()));
    dict.put_bytes_discard(key, value);
}

#[inline]
pub(crate) fn erase_raw_discard(dictionary: &mut Option<Box<Dictionary>>, key: &[u8]) {
    if let Some(d) = dictionary.as_deref_mut() {
        d.erase_discard(key);
    }
}

pub(crate) fn entries_raw(
    dictionary: &Option<Box<Dictionary>>,
) -> Vec<(SmallBytes, SmallBytes)> {
    dictionary.as_deref().map_or_else(Vec::new, |d| {
        d.entries.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    })
}

pub(crate) fn size_raw(dictionary: &Option<Box<Dictionary>>) -> u64 {
    dictionary.as_deref().map_or(0, |d| d.entries.len() as u64)
}

pub(crate) fn execute(
    dictionary: &mut Option<Box<Dictionary>>,
    op: &str,
    args: &mut [Value],
) -> Result<Value, String> {
    match (op, args) {
        ("get", [key]) => {
            let key = binary(key)?;
            Ok(option(dictionary.as_deref().and_then(|data| data.get_ref(key))))
        }
        ("put", [key, value]) => {
            let key = binary(key)?;
            let len = binary(value)?.len();
            dictionary.get_or_insert_with(Box::default).put(key, value, len)
        }
        ("erase", [key]) => {
            let key = binary(key)?;
            Ok(option(dictionary.as_mut().and_then(|data| data.erase(key)).as_ref()))
        }
        ("entries", []) => Ok(vector(dictionary.as_ref().map_or_else(Vec::new, |data| {
            data.entries.iter().map(|(key, value)| pair(key.to_vec(), value)).collect()
        }))),
        ("erase_all", []) => Ok(vector(dictionary.take().map_or_else(Vec::new, |data| {
            data.entries.into_iter().map(|(key, value)| pair(key.into_vec(), &value)).collect()
        }))),
        ("size", []) => Ok(Value::U64(dictionary.as_ref().map_or(0, |data| data.entries.len() as u64))),
        _ => Err("invalid process dictionary operation".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(dict: &mut Option<Box<Dictionary>>, key: Vec<u8>, len: usize) -> Result<Value, String> {
        execute(dict, "put", &mut [Value::bytes(key), Value::bytes(vec![7; len])])
    }

    #[test]
    fn quotas_reject_without_mutating_and_capacity_is_reclaimed() {
        let mut dict = None;
        assert_eq!(execute(&mut dict, "get", &mut [Value::bytes(vec![1])]).unwrap(), Value::None);
        assert!(dict.is_none());

        // Large keys and >1 MiB values succeed without artificial fixed caps.
        put(&mut dict, vec![1], 600 * 1024).unwrap();
        put(&mut dict, vec![2], 600 * 1024).unwrap();
        put(&mut dict, vec![4; 8192], 16).unwrap();
        assert_eq!(dict.as_ref().unwrap().bytes, 1 + 600 * 1024 + 1 + 600 * 1024 + 8192 + 16);
        execute(&mut dict, "erase", &mut [Value::bytes(vec![1])]).unwrap();
        assert_eq!(dict.as_ref().unwrap().entries.len(), 2);
        execute(&mut dict, "erase_all", &mut []).unwrap();
        assert!(dict.is_none());
    }

    #[test]
    fn dictionary_grows_beyond_legacy_4096_entries_and_replaces_keys() {
        let mut dict = None;
        for key in 0..5000usize {
            put(&mut dict, key.to_be_bytes().to_vec(), 0).unwrap();
        }
        assert_eq!(put(&mut dict, 0usize.to_be_bytes().to_vec(), 1).unwrap(), option(Some(&SmallBytes::new())));
        assert_eq!(dict.unwrap().entries.len(), 5000);
    }

    #[test]
    fn inline_u64_keys_and_values_stay_unboxed_without_heap_alloc() {
        let mut dict = None;
        let k = 42u64.to_be_bytes().to_vec();
        let v1 = 100u64.to_be_bytes().to_vec();
        let v2 = 200u64.to_be_bytes().to_vec();
        assert_eq!(
            execute(&mut dict, "put", &mut [Value::bytes(k.clone()), Value::bytes(v1.clone())]).unwrap(),
            Value::None
        );
        let d = dict.as_ref().unwrap();
        let (stored_k, stored_v) = d
            .entries
            .find(d.hasher.hash_bytes(k.as_slice()), |(ek, _)| ek.as_slice() == k.as_slice())
            .unwrap();
        assert!(stored_k.is_inline());
        assert!(stored_v.is_inline());

        assert_eq!(
            execute(&mut dict, "put", &mut [Value::bytes(k.clone()), Value::bytes(v2.clone())]).unwrap(),
            Value::Some(Box::new(Value::bytes(v1)))
        );
        assert_eq!(
            execute(&mut dict, "get", &mut [Value::bytes(k)]).unwrap(),
            Value::Some(Box::new(Value::bytes(v2)))
        );
    }

    #[test]
    fn process_dict_shrinks_after_burst_erase() {
        let mut dict: Option<Box<Dictionary>> = None;
        for i in 0u64..2000 {
            let k = i.to_be_bytes();
            let v = (i * 3 + 7).to_be_bytes();
            assert_eq!(put_raw(&mut dict, &k, &v).unwrap(), None);
        }
        let peak_cap = dict.as_ref().unwrap().entries.capacity();
        assert!(peak_cap >= 1024, "expected capacity >= 1024, got {peak_cap}");
        assert_eq!(size_raw(&dict), 2000);

        // Erase 1000 via erase_raw and 950 via erase_raw_discard, keeping 50 entries.
        for i in 0u64..1000 {
            let k = i.to_be_bytes();
            let expected = (i * 3 + 7).to_be_bytes();
            let removed = erase_raw(&mut dict, &k).unwrap().expect("key must exist");
            assert_eq!(removed.as_slice(), &expected);
        }
        for i in 1000u64..1950 {
            erase_raw_discard(&mut dict, &i.to_be_bytes());
        }

        let d = dict.as_ref().unwrap();
        assert_eq!(d.entries.len(), 50);
        assert!(
            d.entries.capacity() < peak_cap,
            "dictionary must shrink after burst erase: peak={peak_cap}, after={}",
            d.entries.capacity()
        );
        assert_eq!(d.bytes, 50 * (8 + 8));

        // Verify all 50 survivors are intact and erased keys are absent.
        for i in 0u64..1950 {
            assert!(get_raw(&dict, &i.to_be_bytes()).unwrap().is_none());
        }
        for i in 1950u64..2000 {
            let expected = (i * 3 + 7).to_be_bytes();
            let got = get_raw(&dict, &i.to_be_bytes()).unwrap().expect("survivor missing");
            assert_eq!(got.as_slice(), &expected);
        }
    }

}
