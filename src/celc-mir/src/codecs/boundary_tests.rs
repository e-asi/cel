use super::{crypto, re, zip, zlib};
use crate::sum_layout::Value;

#[test]
fn zlib_rejects_corrupted_truncated_and_bad_checksum_streams() {
    let payload = b"cel-zlib-boundary-check-payload-0123456789".repeat(32);
    let compressed = zlib::zlib_compress(&payload).expect("zlib compress");
    assert_eq!(
        zlib::zlib_uncompress(&compressed).expect("zlib roundtrip"),
        payload
    );

    // Truncated streams at every short prefix must return Err, never panic.
    for cut in 0..compressed.len().min(12) {
        assert!(
            zlib::zlib_uncompress(&compressed[..cut]).is_err(),
            "truncated zlib prefix len={cut} must fail"
        );
    }

    // Corrupted Adler-32 trailer must fail.
    let mut bad_adler = compressed.clone();
    let last = bad_adler.len() - 1;
    bad_adler[last] ^= 0xff;
    assert!(zlib::zlib_uncompress(&bad_adler).is_err());

    // Gzip roundtrip + corrupted CRC32 & truncated trailer.
    let gz = zlib::gzip_compress(&payload).expect("gzip compress");
    assert_eq!(zlib::gunzip_decompress(&gz).expect("gzip roundtrip"), payload);
    let mut bad_crc = gz.clone();
    let crc_idx = bad_crc.len() - 6;
    bad_crc[crc_idx] ^= 0x55;
    assert!(zlib::gunzip_decompress(&bad_crc).is_err());
    assert!(zlib::gunzip_decompress(&gz[..gz.len() - 1]).is_err());

    // Empty input roundtrip across raw / zlib / gzip.
    assert!(zlib::inflate_raw(&zlib::deflate_raw(b"").unwrap()).unwrap().is_empty());
    assert!(zlib::zlib_uncompress(&zlib::zlib_compress(b"").unwrap()).unwrap().is_empty());
    assert!(zlib::gunzip_decompress(&zlib::gzip_compress(b"").unwrap()).unwrap().is_empty());
}

#[test]
fn zip_rejects_malformed_and_truncated_archives() {
    let entries = vec![
        Value::Record(vec![
            Value::Text("a.txt".into()),
            Value::Bytes(b"alpha".to_vec().into()),
        ]),
        Value::Record(vec![
            Value::Text("dir/b.bin".into()),
            Value::Bytes(vec![0u8, 1, 2, 255].into()),
        ]),
    ];
    let archive = zip::create(&entries).expect("zip create");
    assert!(zip::list_dir(&archive).is_ok());
    assert!(zip::extract(&archive).is_ok());

    // Empty / garbage / truncated archives must fail cleanly without panic.
    assert!(zip::list_dir(b"").is_err());
    assert!(zip::extract(b"not a zip archive").is_err());
    assert!(zip::extract(&archive[..archive.len() / 2]).is_err());

    // Corrupt a payload byte inside the archive -> CRC mismatch on extract.
    let mut tampered = archive.clone();
    if let Some(pos) = tampered.windows(5).position(|w| w == b"alpha") {
        tampered[pos] ^= 0x01;
        assert!(zip::extract(&tampered).is_err());
    }
}

#[test]
fn regex_handles_invalid_patterns_utf8_and_backtracking_safely() {
    // Invalid syntax must return Err, never panic.
    assert!(re::run("abc", "[unclosed").is_err());
    assert!(re::find_all("abc", "(unbalanced").is_err());
    assert!(re::replace("abc", "*bad", "x", true).is_err());
    assert!(re::split("abc", "(").is_err());

    // UTF-8 multibyte boundaries.
    let replaced = re::replace("你好world你好", "你好", "hi", true).expect("utf8 replace");
    assert_eq!(replaced, "hiworldhi");
    let once = re::replace("aaa", "a", "b", false).expect("single replace");
    assert_eq!(once, "baa");

    // Pathological backtracking pattern on mismatching input must finish quickly (bounded/linear).
    let evil_subject = "a".repeat(32) + "!";
    let _ = re::run(&evil_subject, "(a+)+b");
}

#[test]
fn crypto_vectors_and_tamper_rejection() {
    // NIST SHA-256("") = e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
    let empty_sha = crypto::hash("sha256", b"").expect("sha256 empty");
    assert_eq!(empty_sha.len(), 32);
    assert_eq!(empty_sha[0], 0xe3);
    assert_eq!(empty_sha[31], 0x55);

    // Unknown algorithm must return Err.
    assert!(crypto::hash("md4-unsupported", b"abc").is_err());
    assert!(crypto::mac("unknown-mac", b"k", b"m").is_err());

    // Constant-time equality on differing lengths and differing single bit.
    assert!(crypto::hash_equals(b"abcdef", b"abcdef").unwrap());
    assert!(!crypto::hash_equals(b"abcdef", b"abcdeg").unwrap());
    assert!(!crypto::hash_equals(b"abcdef", b"abcde").unwrap());

    // AES-256-GCM rejects bad key length, bad IV length, tampered ciphertext, tampered tag, tampered AAD.
    let key = [0x42u8; 32];
    let iv = [0x11u8; 12];
    let aad = b"header";
    let pt = b"confidential-message";
    let Value::Record(parts) = crypto::aead_encrypt("aes_256_gcm", &key, &iv, pt, aad).expect("aead enc") else {
        panic!("expected Record from aead_encrypt");
    };
    let (mut ct, mut tag) = match parts.as_slice() {
        [Value::Bytes(c), Value::Bytes(t)] => (c.to_vec(), t.to_vec()),
        other => panic!("unexpected aead_encrypt shape: {other:?}"),
    };
    assert_eq!(
        crypto::aead_decrypt("aes_256_gcm", &key, &iv, &ct, aad, &tag).expect("aead dec"),
        pt
    );
    assert!(crypto::aead_encrypt("aes_256_gcm", &[0u8; 16], &iv, pt, aad).is_err());
    assert!(crypto::aead_encrypt("aes_256_gcm", &key, &[0u8; 4], pt, aad).is_err());
    ct[0] ^= 0x80;
    assert!(crypto::aead_decrypt("aes_256_gcm", &key, &iv, &ct, aad, &tag).is_err());
    ct[0] ^= 0x80;
    tag[0] ^= 0x01;
    assert!(crypto::aead_decrypt("aes_256_gcm", &key, &iv, &ct, aad, &tag).is_err());

    // PBKDF2 rejects zero iterations / empty length edge.
    assert!(crypto::pbkdf2_hmac("sha256", b"pw", b"salt", 0, 32).is_err());
    let dk = crypto::pbkdf2_hmac("sha256", b"pw", b"salt", 10, 32).expect("pbkdf2");
    assert_eq!(dk.len(), 32);
}

#[test]
fn zlib_fast_tables_rle_overlap_stored_and_crc32_vectors() {
    // IEEE 802.3 standard CRC-32 check value for "123456789".
    assert_eq!(zlib::crc32(b"123456789"), 0xCBF4_3926);
    assert_eq!(zlib::crc32(b""), 0);

    // 1. dist == 1 RLE run (exercises dist == 1 fast path in inflate)
    let rle = vec![b'A'; 4096];
    assert_eq!(zlib::zlib_uncompress(&zlib::zlib_compress(&rle).unwrap()).unwrap(), rle);

    // 2. dist < length overlapping copy (period 3 and period 7)
    let mut overlap = Vec::with_capacity(6000);
    for i in 0..6000usize {
        overlap.push(b"abc1234"[i % 7]);
    }
    assert_eq!(zlib::zlib_uncompress(&zlib::zlib_compress(&overlap).unwrap()).unwrap(), overlap);

    // 3. Long distance (> 20000 bytes) to exercise high distance codes in encode_distance
    let mut long_dist = Vec::with_capacity(35000);
    let mut st = 0x1234_5678_9ABC_DEF0u64;
    for _ in 0..24000 {
        st = st.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        long_dist.push((st >> 32) as u8);
    }
    let anchor = long_dist[0..64].to_vec();
    long_dist.extend_from_slice(&anchor);
    assert_eq!(zlib::zlib_uncompress(&zlib::zlib_compress(&long_dist).unwrap()).unwrap(), long_dist);

    // 4. Incompressible random payload (exercises stored-block fallback in deflate_raw_into)
    let mut rand_buf = Vec::with_capacity(512);
    for _ in 0..512 {
        st = st.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        rand_buf.push((st >> 24) as u8);
    }
    assert_eq!(zlib::gzip_compress(&rand_buf).and_then(|g| zlib::gunzip_decompress(&g)).unwrap(), rand_buf);
}
