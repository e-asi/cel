//! Unified Compute & Codec micro-benchmark (`cel_codec_bench`)
//! comparing Cel's `celc-mir` builtins (`json`, `crypto`, `zlib`, `binary`/base64, `OrderedMap`)
//! apples-to-apples against native Rust equivalents on the same machine.

use base64ct::{Base64, Encoding};
use celc_mir::codecs::{execute_builtin, parse as cel_json_parse};
use celc_mir::ordered_map::OrderedMap;
use celc_mir::sum_layout::Value;
use celc_parser::value_builtins::ValueBuiltin;
use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::hint::black_box;
use std::time::Instant;

fn report_ops(domain: &str, name: &str, ops: usize, secs: f64, native_ops_s: Option<f64>) {
    let ops_s = ops as f64 / secs;
    let ns_op = secs * 1e9 / ops as f64;
    match native_ops_s {
        Some(nat) => {
            let pct = (ops_s / nat) * 100.0;
            println!(
                "{{\"domain\":\"{domain}\",\"bench\":\"{name}\",\"ops_s\":{ops_s:.0},\"ns_op\":{ns_op:.1},\"native_ops_s\":{nat:.0},\"pct_native\":{pct:.1}}}"
            );
        }
        None => {
            println!(
                "{{\"domain\":\"{domain}\",\"bench\":\"{name}\",\"ops_s\":{ops_s:.0},\"ns_op\":{ns_op:.1}}}"
            );
        }
    }
}

fn report_mb(domain: &str, name: &str, total_bytes: usize, secs: f64, native_mb_s: Option<f64>) {
    let mb_s = (total_bytes as f64 / (1024.0 * 1024.0)) / secs;
    match native_mb_s {
        Some(nat) => {
            let pct = (mb_s / nat) * 100.0;
            println!(
                "{{\"domain\":\"{domain}\",\"bench\":\"{name}\",\"mb_s\":{mb_s:.1},\"native_mb_s\":{nat:.1},\"pct_native\":{pct:.1}}}"
            );
        }
        None => {
            println!("{{\"domain\":\"{domain}\",\"bench\":\"{name}\",\"mb_s\":{mb_s:.1}}}");
        }
    }
}

fn bench_json() {
    // 1. Small 220B API JSON object
    let small = r#"{"id":123456,"user":"alice_wonder","role":"admin","active":true,"score":98.75,"tags":["rust","cel","actor","perf"],"meta":{"region":"us-west-2","tier":3}}"#;
    let small_val = Value::Text(small.to_string());
    let iters = 50_000usize;

    let t0 = Instant::now();
    for _ in 0..iters {
        let v: serde_json::Value = serde_json::from_str(black_box(small)).unwrap();
        black_box(v);
    }
    let nat_small_ops = iters as f64 / t0.elapsed().as_secs_f64();

    let t0 = Instant::now();
    for _ in 0..iters {
        let v = execute_builtin(ValueBuiltin::JsonParse, &[&small_val]).unwrap();
        black_box(v);
    }
    report_ops("json", "parse_canonical_220b", iters, t0.elapsed().as_secs_f64(), Some(nat_small_ops));

    let t0 = Instant::now();
    for _ in 0..iters {
        let v = cel_json_parse(black_box(small)).unwrap();
        black_box(v);
    }
    report_ops("json", "parse_dom_220b", iters, t0.elapsed().as_secs_f64(), Some(nat_small_ops));

    // 2. Medium ~32 KiB JSON array of 200 objects
    let mut med = String::with_capacity(36_000);
    med.push('[');
    for i in 0..200 {
        if i > 0 {
            med.push(',');
        }
        med.push_str(&format!(
            "{{\"id\":{i},\"name\":\"user_{i}\",\"email\":\"user_{i}@example.com\",\"active\":true,\"balance\":{}.5,\"region\":\"us-west-2\"}}",
            i * 17
        ));
    }
    med.push(']');
    let med_val = Value::Text(med.clone());
    let med_iters = 1_000usize;

    let t0 = Instant::now();
    for _ in 0..med_iters {
        let v: serde_json::Value = serde_json::from_str(black_box(&med)).unwrap();
        black_box(v);
    }
    let nat_med_mb = ((med.len() * med_iters) as f64 / (1024.0 * 1024.0)) / t0.elapsed().as_secs_f64();

    let t0 = Instant::now();
    for _ in 0..med_iters {
        let v = execute_builtin(ValueBuiltin::JsonParse, &[&med_val]).unwrap();
        black_box(v);
    }
    report_mb("json", "parse_canonical_32k", med.len() * med_iters, t0.elapsed().as_secs_f64(), Some(nat_med_mb));

    let t0 = Instant::now();
    for _ in 0..med_iters {
        let v = cel_json_parse(black_box(&med)).unwrap();
        black_box(v);
    }
    report_mb("json", "parse_dom_32k", med.len() * med_iters, t0.elapsed().as_secs_f64(), Some(nat_med_mb));
}

fn bench_crypto() {
    let buf64 = vec![0xA5u8; 64 * 1024];
    let val_algo = Value::Text("sha256".to_string());
    let val_buf = Value::bytes(buf64.clone());
    let rounds = 2_000usize; // 128 MiB

    // SHA-256 64 KiB
    let t0 = Instant::now();
    for _ in 0..rounds {
        let d = Sha256::digest(black_box(&buf64));
        black_box(d);
    }
    let nat_sha_mb = ((buf64.len() * rounds) as f64 / (1024.0 * 1024.0)) / t0.elapsed().as_secs_f64();

    let t0 = Instant::now();
    for _ in 0..rounds {
        let r = execute_builtin(ValueBuiltin::CryptoHash, &[&val_algo, &val_buf]).unwrap();
        black_box(r);
    }
    report_mb("crypto", "sha256_64k", buf64.len() * rounds, t0.elapsed().as_secs_f64(), Some(nat_sha_mb));

    // AES-256-GCM encrypt + decrypt 64 KiB
    let key = [0x11u8; 32];
    let iv = [0x22u8; 12];
    let aad = b"header-aad";
    let val_cipher = Value::Text("aes_256_gcm".to_string());
    let val_key = Value::bytes(key.to_vec());
    let val_iv = Value::bytes(iv.to_vec());
    let val_aad = Value::bytes(aad.to_vec());
    let aead_rounds = 1_000usize; // 64 MiB

    // Native ring encrypt (key schedule hoisted outside timed loop)
    let enc_key = LessSafeKey::new(UnboundKey::new(&aead::AES_256_GCM, &key).unwrap());
    let mut ct_sample = buf64.clone();
    let tag_init = enc_key
        .seal_in_place_separate_tag(
            Nonce::try_assume_unique_for_key(&iv).unwrap(),
            Aad::from(aad),
            &mut ct_sample,
        )
        .unwrap();
    let mut tag_sample = [0u8; 16];
    tag_sample.copy_from_slice(tag_init.as_ref());
    let t0 = Instant::now();
    for _ in 0..aead_rounds {
        let nonce = Nonce::try_assume_unique_for_key(&iv).unwrap();
        let mut work = buf64.clone();
        let tag = enc_key.seal_in_place_separate_tag(nonce, Aad::from(aad), &mut work).unwrap();
        let _ = black_box((work, tag.as_ref()));
    }
    let nat_enc_mb = ((buf64.len() * aead_rounds) as f64 / (1024.0 * 1024.0)) / t0.elapsed().as_secs_f64();

    let t0 = Instant::now();
    for _ in 0..aead_rounds {
        let r = execute_builtin(
            ValueBuiltin::CryptoAeadEncrypt,
            &[&val_cipher, &val_key, &val_iv, &val_buf, &val_aad],
        )
        .unwrap();
        black_box(r);
    }
    report_mb("crypto", "aes256gcm_encrypt_64k", buf64.len() * aead_rounds, t0.elapsed().as_secs_f64(), Some(nat_enc_mb));

    // Native ring decrypt (key schedule hoisted outside timed loop)
    let dec_key = LessSafeKey::new(UnboundKey::new(&aead::AES_256_GCM, &key).unwrap());
    let t0 = Instant::now();
    for _ in 0..aead_rounds {
        let nonce = Nonce::try_assume_unique_for_key(&iv).unwrap();
        let mut work = Vec::with_capacity(ct_sample.len() + tag_sample.len());
        work.extend_from_slice(&ct_sample);
        work.extend_from_slice(&tag_sample);
        let plain_len = dec_key.open_in_place(nonce, Aad::from(aad), &mut work).unwrap().len();
        work.truncate(plain_len);
        black_box(work);
    }
    let nat_dec_mb = ((buf64.len() * aead_rounds) as f64 / (1024.0 * 1024.0)) / t0.elapsed().as_secs_f64();

    let val_ct = Value::bytes(ct_sample);
    let val_tag = Value::bytes(tag_sample.to_vec());
    let t0 = Instant::now();
    for _ in 0..aead_rounds {
        let r = execute_builtin(
            ValueBuiltin::CryptoAeadDecrypt,
            &[&val_cipher, &val_key, &val_iv, &val_ct, &val_aad, &val_tag],
        )
        .unwrap();
        black_box(r);
    }
    report_mb("crypto", "aes256gcm_decrypt_64k", buf64.len() * aead_rounds, t0.elapsed().as_secs_f64(), Some(nat_dec_mb));
}

fn bench_zlib() {
    let pattern = b"{\"service\":\"cel-runtime\",\"region\":\"us-west-2\",\"status\":\"ok\",\"latency_us\":142,\"payload\":\"the quick brown fox jumps over the lazy dog\"}\n";
    let mut text64 = Vec::with_capacity(64 * 1024);
    while text64.len() < 64 * 1024 {
        let take = (64 * 1024 - text64.len()).min(pattern.len());
        text64.extend_from_slice(&pattern[..take]);
    }
    let val_raw = Value::bytes(text64.clone());

    // CRC32 64 KiB
    let crc_rounds = 4_000usize; // 256 MiB
    let t0 = Instant::now();
    for _ in 0..crc_rounds {
        let r = execute_builtin(ValueBuiltin::ZlibCrc32, &[&val_raw]).unwrap();
        black_box(r);
    }
    report_mb("zlib", "crc32_64k", text64.len() * crc_rounds, t0.elapsed().as_secs_f64(), None);

    // Zlib compress 64 KiB
    let comp_rounds = 200usize; // 12.8 MiB
    let mut compressed = Value::bytes(Vec::new());
    let t0 = Instant::now();
    for i in 0..comp_rounds {
        let r = execute_builtin(ValueBuiltin::ZlibCompress, &[&val_raw]).unwrap();
        if i == 0 {
            if let Value::Ok(inner) = r {
                compressed = *inner;
            }
        } else {
            black_box(r);
        }
    }
    report_mb("zlib", "compress_64k", text64.len() * comp_rounds, t0.elapsed().as_secs_f64(), None);

    // Zlib uncompress 64 KiB
    let uncomp_rounds = 400usize; // 25.6 MiB
    let t0 = Instant::now();
    for _ in 0..uncomp_rounds {
        let r = execute_builtin(ValueBuiltin::ZlibUncompress, &[&compressed]).unwrap();
        black_box(r);
    }
    report_mb("zlib", "uncompress_64k", text64.len() * uncomp_rounds, t0.elapsed().as_secs_f64(), None);
}

fn bench_binary_base64() {
    let buf64 = vec![0x5Au8; 64 * 1024];
    let val_buf = Value::bytes(buf64.clone());
    let rounds = 2_000usize; // 128 MiB

    let t0 = Instant::now();
    let mut b64_sample = String::new();
    for i in 0..rounds {
        let s = Base64::encode_string(black_box(&buf64));
        if i == 0 {
            b64_sample = s.clone();
        }
        black_box(s);
    }
    let nat_enc_mb = ((buf64.len() * rounds) as f64 / (1024.0 * 1024.0)) / t0.elapsed().as_secs_f64();

    let t0 = Instant::now();
    for _ in 0..rounds {
        let r = execute_builtin(ValueBuiltin::BinaryBase64Encode, &[&val_buf]).unwrap();
        black_box(r);
    }
    report_mb("binary", "base64_encode_64k", buf64.len() * rounds, t0.elapsed().as_secs_f64(), Some(nat_enc_mb));

    let t0 = Instant::now();
    for _ in 0..rounds {
        let d = Base64::decode_vec(black_box(&b64_sample)).unwrap();
        black_box(d);
    }
    let nat_dec_mb = ((buf64.len() * rounds) as f64 / (1024.0 * 1024.0)) / t0.elapsed().as_secs_f64();

    let val_b64 = Value::Text(b64_sample);
    let t0 = Instant::now();
    for _ in 0..rounds {
        let r = execute_builtin(ValueBuiltin::BinaryBase64Decode, &[&val_b64]).unwrap();
        black_box(r);
    }
    report_mb("binary", "base64_decode_64k", buf64.len() * rounds, t0.elapsed().as_secs_f64(), Some(nat_dec_mb));
}

fn bench_maps() {
    let n = 10_000usize;
    let keys_str: Vec<String> = (0..n).map(|i| format!("key_{i:06}")).collect();
    let keys_val: Vec<Value> = keys_str.iter().map(|s| Value::Text(s.clone())).collect();

    // Native HashMap insert 10K
    let t0 = Instant::now();
    let mut nat_map: HashMap<String, i64> = HashMap::new();
    for (i, k) in keys_str.iter().enumerate() {
        nat_map.insert(k.clone(), i as i64);
    }
    let nat_ins_ops = n as f64 / t0.elapsed().as_secs_f64();

    // Cel OrderedMap insert 10K
    let t0 = Instant::now();
    let mut cel_map = OrderedMap::default();
    for (i, k) in keys_val.iter().enumerate() {
        cel_map.put(k.clone(), Value::I64(i as i64));
    }
    report_ops("maps", "ordered_map_insert_10k", n, t0.elapsed().as_secs_f64(), Some(nat_ins_ops));

    // Native HashMap lookup 100K (10 rounds x 10K)
    let rounds = 10usize;
    let t0 = Instant::now();
    let mut sum = 0i64;
    for _ in 0..rounds {
        for k in &keys_str {
            if let Some(&v) = nat_map.get(k) {
                sum = sum.wrapping_add(v);
            }
        }
    }
    black_box(sum);
    let nat_get_ops = (n * rounds) as f64 / t0.elapsed().as_secs_f64();

    // Cel OrderedMap lookup 100K
    let t0 = Instant::now();
    let mut sum2 = 0i64;
    for _ in 0..rounds {
        for k in &keys_val {
            if let Some(Value::I64(v)) = cel_map.get(k) {
                sum2 = sum2.wrapping_add(*v);
            }
        }
    }
    black_box(sum2);
    report_ops("maps", "ordered_map_lookup_10k", n * rounds, t0.elapsed().as_secs_f64(), Some(nat_get_ops));

    // Cel OrderedMap persistent clone + 1 update (100K ops)
    let clone_ops = 100_000usize;
    let t0 = Instant::now();
    for i in 0..clone_ops {
        let mut forked = cel_map.clone();
        forked.put(keys_val[i % n].clone(), Value::I64(i as i64));
        black_box(forked);
    }
    report_ops("maps", "ordered_map_cow_fork_update", clone_ops, t0.elapsed().as_secs_f64(), None);
}

fn main() {
    bench_json();
    bench_crypto();
    bench_zlib();
    bench_binary_base64();
    bench_maps();
}
