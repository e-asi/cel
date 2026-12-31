//! Bounded cryptographic hashing, HMAC, and constant-time comparison primitives
//! aligned with Erlang `crypto`.
use crate::sum_layout::Value;
use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey, NONCE_LEN};
use ring::{digest, hmac as ring_hmac, pbkdf2};
use std::num::NonZeroU32;

type Result<T> = std::result::Result<T, String>;

/// Zero-allocation stack digest computation into a 64-byte buffer.
/// Uses `ring::digest` hardware-accelerated assembly (SHA-NI / AVX2 / NEON).
#[inline]
pub fn hash_into(algo: &str, data: &[u8], out: &mut [u8; 64]) -> Result<usize> {
    let alg = match algo {
        "sha256" => &digest::SHA256,
        "sha384" => &digest::SHA384,
        "sha512" => &digest::SHA512,
        "sha1" => &digest::SHA1_FOR_LEGACY_USE_ONLY,
        _ => return Err(format!("unsupported crypto hash algorithm '{algo}'")),
    };
    let d = digest::digest(alg, data);
    let bytes = d.as_ref();
    let len = bytes.len();
    out[..len].copy_from_slice(bytes);
    Ok(len)
}

pub fn hash(algo: &str, data: &[u8]) -> Result<Vec<u8>> {
    let mut buf = [0u8; 64];
    let len = hash_into(algo, data, &mut buf)?;
    Ok(buf[..len].to_vec())
}

/// Zero-allocation stack HMAC computation into a 64-byte buffer.
/// Uses `ring::hmac` hardware-accelerated assembly.
#[inline]
pub fn mac_into(algo: &str, key: &[u8], data: &[u8], out: &mut [u8; 64]) -> Result<usize> {
    let alg = match algo {
        "sha256" | "hmac_sha256" => ring_hmac::HMAC_SHA256,
        "sha384" | "hmac_sha384" => ring_hmac::HMAC_SHA384,
        "sha512" | "hmac_sha512" => ring_hmac::HMAC_SHA512,
        "sha1" | "hmac_sha1" => ring_hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
        _ => return Err(format!("unsupported crypto mac algorithm '{algo}'")),
    };
    let k = ring_hmac::Key::new(alg, key);
    let tag = ring_hmac::sign(&k, data);
    let bytes = tag.as_ref();
    let len = bytes.len();
    out[..len].copy_from_slice(bytes);
    Ok(len)
}

pub fn mac(algo: &str, key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    let mut buf = [0u8; 64];
    let len = mac_into(algo, key, data, &mut buf)?;
    Ok(buf[..len].to_vec())
}

/// Constant-time byte slice equality (aligns with Erlang `crypto:hash_equals/2`).
#[inline]
pub fn hash_equals(a: &[u8], b: &[u8]) -> Result<bool> {
    if a.len() != b.len() {
        return Ok(false);
    }
    let len = a.len();
    let mut diff64 = 0u64;
    let mut i = 0usize;
    while i + 8 <= len {
        let wa = unsafe { (a.as_ptr().add(i) as *const u64).read_unaligned() };
        let wb = unsafe { (b.as_ptr().add(i) as *const u64).read_unaligned() };
        diff64 |= std::hint::black_box(wa ^ wb);
        i += 8;
    }
    let mut diff8 = 0u8;
    while i < len {
        diff8 |= std::hint::black_box(a[i] ^ b[i]);
        i += 1;
    }
    Ok(std::hint::black_box(diff64 | u64::from(diff8)) == 0)
}

fn aead_algorithm(cipher: &str) -> Result<&'static aead::Algorithm> {
    match cipher {
        "aes_128_gcm" => Ok(&aead::AES_128_GCM),
        "aes_256_gcm" => Ok(&aead::AES_256_GCM),
        "chacha20_poly1305" => Ok(&aead::CHACHA20_POLY1305),
        _ => Err(format!("unsupported AEAD cipher '{cipher}'")),
    }
}

/// Authenticated encryption aligned with Erlang `crypto:crypto_one_time_aead/6`.
/// Returns `{ciphertext, tag}`.
pub fn aead_encrypt(
    cipher: &str,
    key: &[u8],
    iv: &[u8],
    plaintext: &[u8],
    aad: &[u8],
) -> Result<Value> {
    let alg = aead_algorithm(cipher)?;
    if key.len() != alg.key_len() {
        return Err(format!("invalid key length {} for {cipher} (expected {})", key.len(), alg.key_len()));
    }
    if iv.len() != NONCE_LEN {
        return Err(format!("invalid iv length {} (expected {NONCE_LEN})", iv.len()));
    }
    let unbound = UnboundKey::new(alg, key).map_err(|_| "invalid AEAD key".to_string())?;
    let sealing_key = LessSafeKey::new(unbound);
    let nonce = Nonce::try_assume_unique_for_key(iv).map_err(|_| "invalid AEAD nonce".to_string())?;
    let mut buf = plaintext.to_vec();
    let tag = sealing_key
        .seal_in_place_separate_tag(nonce, Aad::from(aad), &mut buf)
        .map_err(|_| "AEAD encryption failed".to_string())?;
    Ok(Value::Record(vec![Value::Bytes(buf.into()), Value::Bytes(tag.as_ref().to_vec().into())]))
}

/// Authenticated decryption aligned with Erlang `crypto:crypto_one_time_aead/7`.
pub fn aead_decrypt(
    cipher: &str,
    key: &[u8],
    iv: &[u8],
    ciphertext: &[u8],
    aad: &[u8],
    tag: &[u8],
) -> Result<Vec<u8>> {
    let alg = aead_algorithm(cipher)?;
    if key.len() != alg.key_len() {
        return Err(format!("invalid key length {} for {cipher} (expected {})", key.len(), alg.key_len()));
    }
    if iv.len() != NONCE_LEN {
        return Err(format!("invalid iv length {} (expected {NONCE_LEN})", iv.len()));
    }
    if tag.len() != alg.tag_len() {
        return Err(format!("invalid tag length {} (expected {})", tag.len(), alg.tag_len()));
    }
    let unbound = UnboundKey::new(alg, key).map_err(|_| "invalid AEAD key".to_string())?;
    let opening_key = LessSafeKey::new(unbound);
    let nonce = Nonce::try_assume_unique_for_key(iv).map_err(|_| "invalid AEAD nonce".to_string())?;
    let mut buf = Vec::with_capacity(ciphertext.len() + tag.len());
    buf.extend_from_slice(ciphertext);
    buf.extend_from_slice(tag);
    let plain_len = opening_key
        .open_in_place(nonce, Aad::from(aad), &mut buf)
        .map_err(|_| "AEAD authentication failed".to_string())?
        .len();
    buf.truncate(plain_len);
    Ok(buf)
}

/// PBKDF2-HMAC key derivation aligned with Erlang `crypto:pbkdf2_hmac/5`.
pub fn pbkdf2_hmac(
    algo: &str,
    password: &[u8],
    salt: &[u8],
    iterations: u64,
    key_len: u64,
) -> Result<Vec<u8>> {
    let iters = u32::try_from(iterations)
        .ok()
        .and_then(NonZeroU32::new)
        .ok_or("pbkdf2 iterations must be in 1..=u32::MAX")?;
    let out_len = usize::try_from(key_len).map_err(|_| "invalid pbkdf2 key_len")?;
    if out_len == 0 {
        return Err("pbkdf2 key_len must be positive".into());
    }
    let alg = match algo {
        "sha256" => pbkdf2::PBKDF2_HMAC_SHA256,
        "sha384" => pbkdf2::PBKDF2_HMAC_SHA384,
        "sha512" => pbkdf2::PBKDF2_HMAC_SHA512,
        "sha1" => pbkdf2::PBKDF2_HMAC_SHA1,
        _ => return Err(format!("unsupported pbkdf2 algorithm '{algo}'")),
    };
    let mut out = vec![0u8; out_len];
    pbkdf2::derive(alg, iters, salt, password, &mut out);
    Ok(out)
}

// State layout uses a one-byte algorithm tag and the version-locked digest
// crate's serialized core and partial block. Bound the core's block counter
// before resuming a user-supplied state, including in overflow-checked builds.
pub(super) fn initial(algo: &str) -> Result<Vec<u8>> {
    use sha2_stream::digest::common::hazmat::SerializableState;
    fn tagged(tag: u8, state: &[u8]) -> Vec<u8> { [&[tag], state].concat() }
    Ok(match algo {
        "sha1" => tagged(1, &sha1_stream::Sha1::default().serialize()),
        "sha256" => tagged(2, &sha2_stream::Sha256::default().serialize()),
        "sha384" => tagged(3, &sha2_stream::Sha384::default().serialize()),
        "sha512" => tagged(4, &sha2_stream::Sha512::default().serialize()),
        _ => return Err("unknown hash algorithm".into()),
    })
}
pub(super) fn resume(encoded: &[u8], data: Option<&[u8]>) -> Result<Vec<u8>> {
    use sha2_stream::digest::common::hazmat::{SerializableState, SerializedState};
    let (&tag, state) = encoded.split_first().ok_or("empty hash state")?;
    fn step<D: sha2_stream::Digest + SerializableState>(tag: u8, state: &[u8], data: Option<&[u8]>,
        offset: usize, wide: bool) -> Result<Vec<u8>> {
        let raw: &SerializedState<D> = state.try_into().map_err(|_| "incorrect hash state size")?;
        let count = if wide { u128::from_le_bytes(state[offset..offset+16].try_into().unwrap()) }
            else { u64::from_le_bytes(state[offset..offset+8].try_into().unwrap()).into() };
        let block: u128 = if wide { 128 } else { 64 };
        let max = if wide { u128::MAX } else { u64::MAX.into() };
        if count > (max/8 - block - data.map_or(0, |v| v.len() as u128))/block { return Err("hash message too large".into()); }
        let mut hash = D::deserialize(raw).map_err(|_|"invalid hash state")?;
        if let Some(next) = data {
            hash.update(next);
            let mut out = vec![tag]; out.extend_from_slice(&hash.serialize()); Ok(out)
        } else { Ok(hash.finalize().to_vec()) }
    }
    match tag {
        1 => step::<sha1_stream::Sha1>(tag,state,data,20,false),
        2 => step::<sha2_stream::Sha256>(tag,state,data,32,false),
        3 => step::<sha2_stream::Sha384>(tag,state,data,64,true),
        4 => step::<sha2_stream::Sha512>(tag,state,data,64,true),
        _ => Err("unknown hash state".into()),
    }
}
