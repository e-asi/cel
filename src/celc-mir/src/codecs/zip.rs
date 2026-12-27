//! Bounded pure-Rust ZIP archive reader/writer (PKZIP 2.0 Store & Deflate).
//!
//! Enforces strict total extracted byte and entry count limits so untrusted
//! archives cannot trigger zip bombs or OOM.
use super::{max_codec_bytes, zlib};
use crate::sum_layout::Value;

type Result<T> = std::result::Result<T, String>;

const LOCAL_FILE_HEADER_SIG: u32 = 0x0403_4B50;
const CENTRAL_DIR_HEADER_SIG: u32 = 0x0201_4B50;
const EOCD_SIG: u32 = 0x0605_4B50;

fn validate_entry_name(name: &str) -> Result<()> {
    if name.is_empty() || u16::try_from(name.len()).is_err() {
        return Err("invalid zip entry name length".into());
    }
    if name.starts_with('/') || name.starts_with('\\') || name.contains("..") || name.contains('\0') {
        return Err(format!("unsafe zip entry path '{name}'"));
    }
    Ok(())
}

/// Build a ZIP archive from `Vec<{String, Binary}>`.
pub fn create(entries: &[Value]) -> Result<Vec<u8>> {
    if entries.len() > u16::MAX as usize {
        return Err("zip archive exceeds u16 entry count".into());
    }
    struct CentralEntry {
        name: Vec<u8>,
        method: u16,
        crc: u32,
        comp_size: u32,
        uncomp_size: u32,
        local_offset: u32,
    }
    let mut out = Vec::new();
    let mut central = Vec::with_capacity(entries.len());

    for entry in entries {
        let Value::Record(fields) = entry else {
            return Err("zip entry must be a {String, Binary} tuple".into());
        };
        let [Value::Text(name), Value::Bytes(data)] = fields.as_slice() else {
            return Err("zip entry must be a {String, Binary} tuple".into());
        };
        validate_entry_name(name)?;
        if data.len() > max_codec_bytes() {
            return Err("zip entry exceeds codec byte limit".into());
        }
        let crc = zlib::crc32(data);
        let deflated = zlib::deflate_raw(data)?;
        let (method, body): (u16, &[u8]) = if deflated.len() < data.len() {
            (8u16, deflated.as_slice())
        } else {
            (0u16, data.as_slice())
        };
        let name_bytes = name.as_bytes();
        let local_offset = out.len() as u32;
        let needed = out.len() + 30 + name_bytes.len() + body.len();
        if needed > max_codec_bytes() {
            return Err("zip archive exceeds codec byte limit".into());
        }

        // Local file header (30 bytes)
        out.extend_from_slice(&LOCAL_FILE_HEADER_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 filename flag
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(body);

        central.push(CentralEntry {
            name: name_bytes.to_vec(),
            method,
            crc,
            comp_size: body.len() as u32,
            uncomp_size: data.len() as u32,
            local_offset,
        });
    }

    let cd_offset = out.len() as u32;
    for item in &central {
        if out.len() + 46 + item.name.len() > max_codec_bytes() {
            return Err("zip archive exceeds codec byte limit".into());
        }
        out.extend_from_slice(&CENTRAL_DIR_HEADER_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version made by
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
        out.extend_from_slice(&item.method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&item.crc.to_le_bytes());
        out.extend_from_slice(&item.comp_size.to_le_bytes());
        out.extend_from_slice(&item.uncomp_size.to_le_bytes());
        out.extend_from_slice(&(item.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
        out.extend_from_slice(&0u16.to_le_bytes()); // disk number
        out.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        out.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        out.extend_from_slice(&item.local_offset.to_le_bytes());
        out.extend_from_slice(&item.name);
    }
    let cd_size = (out.len() as u32) - cd_offset;
    if out.len() + 22 > max_codec_bytes() {
        return Err("zip archive exceeds codec byte limit".into());
    }
    // End of Central Directory (22 bytes)
    out.extend_from_slice(&EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
    out.extend_from_slice(&(central.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len
    Ok(out)
}

struct ParsedEntry<'a> {
    name: String,
    method: u16,
    crc: u32,
    comp_size: usize,
    uncomp_size: usize,
    data: &'a [u8],
}

fn rd_u16(b: &[u8], off: usize) -> Result<u16> {
    let s = b.get(off..off + 2).ok_or("truncated zip archive")?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn rd_u32(b: &[u8], off: usize) -> Result<u32> {
    let s = b.get(off..off + 4).ok_or("truncated zip archive")?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn parse_entries(archive: &[u8]) -> Result<Vec<ParsedEntry<'_>>> {
    if archive.len() > max_codec_bytes() {
        return Err("binary exceeds codec byte limit".into());
    }
    if archive.len() < 22 {
        return Err("invalid zip archive: too short".into());
    }
    // Locate EOCD scanning backwards (max comment 65535)
    let min_eocd = archive.len().saturating_sub(22 + 65535);
    let mut eocd_pos = None;
    for pos in (min_eocd..=archive.len() - 22).rev() {
        if rd_u32(archive, pos)? == EOCD_SIG {
            let comment_len = usize::from(rd_u16(archive, pos + 20)?);
            if pos + 22 + comment_len == archive.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd = eocd_pos.ok_or("invalid zip archive: missing EOCD")?;
    let entry_count = usize::from(rd_u16(archive, eocd + 10)?);
    let cd_size = rd_u32(archive, eocd + 12)? as usize;
    let cd_offset = rd_u32(archive, eocd + 16)? as usize;
    if cd_offset.checked_add(cd_size).is_none_or(|end| end > eocd) {
        return Err("corrupt zip central directory bounds".into());
    }

    let cd_end = cd_offset.checked_add(cd_size).ok_or("zip central directory overflow")?;
    let mut pos = cd_offset;
    let mut entries = Vec::with_capacity(entry_count);
    for _ in 0..entry_count {
        let hdr_end = pos.checked_add(46).ok_or("zip header offset overflow")?;
        if hdr_end > cd_end || rd_u32(archive, pos)? != CENTRAL_DIR_HEADER_SIG {
            return Err("corrupt zip central directory entry".into());
        }
        let method = rd_u16(archive, pos + 10)?;
        let crc = rd_u32(archive, pos + 16)?;
        let comp_size = rd_u32(archive, pos + 20)? as usize;
        let uncomp_size = rd_u32(archive, pos + 24)? as usize;
        let name_len = usize::from(rd_u16(archive, pos + 28)?);
        let extra_len = usize::from(rd_u16(archive, pos + 30)?);
        let comment_len = usize::from(rd_u16(archive, pos + 32)?);
        let local_offset = rd_u32(archive, pos + 42)? as usize;
        let name_end = hdr_end.checked_add(name_len).ok_or("zip entry name offset overflow")?;
        let name_bytes = archive
            .get(hdr_end..name_end)
            .ok_or("truncated zip entry name")?;
        let name = std::str::from_utf8(name_bytes)
            .map_err(|_| "zip entry name is not valid UTF-8")?
            .to_owned();
        validate_entry_name(&name)?;
        pos = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .ok_or("zip entry stride overflow")?;
        if pos > cd_end {
            return Err("zip central directory entry exceeds directory bounds".into());
        }

        let local_hdr_end = local_offset.checked_add(30).ok_or("zip local header overflow")?;
        if local_hdr_end > archive.len() || rd_u32(archive, local_offset)? != LOCAL_FILE_HEADER_SIG {
            return Err("corrupt zip local file header".into());
        }
        let local_name_len = usize::from(rd_u16(archive, local_offset + 26)?);
        let local_extra_len = usize::from(rd_u16(archive, local_offset + 28)?);
        let data_start = local_hdr_end
            .checked_add(local_name_len)
            .and_then(|v| v.checked_add(local_extra_len))
            .ok_or("zip local data start overflow")?;
        let data_end = data_start.checked_add(comp_size).ok_or("zip data offset overflow")?;
        let data = archive.get(data_start..data_end).ok_or("truncated zip entry data")?;
        entries.push(ParsedEntry { name, method, crc, comp_size, uncomp_size, data });
    }
    Ok(entries)
}

/// List entries in a ZIP archive as `Vec<{String, u64, u64, u64}>`
/// (`{name, uncompressed_size, compressed_size, crc32}`).
pub fn list_dir(archive: &[u8]) -> Result<Value> {
    let entries = parse_entries(archive)?;
    let elements = entries
        .into_iter()
        .map(|e| {
            Value::Record(vec![
                Value::Text(e.name),
                Value::U64(e.uncomp_size as u64),
                Value::U64(e.comp_size as u64),
                Value::U64(u64::from(e.crc)),
            ])
        })
        .collect::<Vec<_>>();
    Ok(Value::Vector { capacity: elements.len(), elements: elements.into() })
}

/// Extract all entries from a ZIP archive as `Vec<{String, Binary}>`.
pub fn extract(archive: &[u8]) -> Result<Value> {
    let entries = parse_entries(archive)?;
    // Enforce cumulative extracted byte budget BEFORE decompressing each entry
    // so zip bombs fail immediately without wasting CPU/memory.
    let mut total_bytes = 0usize;
    let mut elements = Vec::with_capacity(entries.len());
    for e in entries {
        if e.method == 0 && e.comp_size != e.uncomp_size {
            return Err(format!("zip stored entry '{}' size mismatch", e.name));
        }
        let projected = total_bytes
            .checked_add(e.uncomp_size)
            .ok_or("zip extracted size overflow")?;
        if projected > max_codec_bytes() {
            return Err("zip extracted output exceeds codec byte limit".into());
        }
        let body = match e.method {
            0 => e.data.to_vec(),
            8 => zlib::inflate_raw(e.data)?,
            m => return Err(format!("unsupported zip compression method {m}")),
        };
        if body.len() != e.uncomp_size {
            return Err(format!("zip entry '{}' size mismatch", e.name));
        }
        if zlib::crc32(&body) != e.crc {
            return Err(format!("zip entry '{}' crc32 mismatch", e.name));
        }
        total_bytes = projected;
        elements.push(Value::Record(vec![Value::Text(e.name), Value::Bytes(body.into())]));
    }
    Ok(Value::Vector { capacity: elements.len(), elements: elements.into() })
}

/// Extract a single named entry directly from the ZIP Central Directory without inflating other files.
pub fn extract_file_bytes(archive: &[u8], target: &str) -> Result<Option<Vec<u8>>> {
    let entries = parse_entries(archive)?;
    for e in entries {
        if e.name != target {
            continue;
        }
        if e.method == 0 && e.comp_size != e.uncomp_size {
            return Err(format!("zip stored entry '{}' size mismatch", e.name));
        }
        if e.uncomp_size > max_codec_bytes() {
            return Err("zip extracted output exceeds codec byte limit".into());
        }
        let body = match e.method {
            0 => e.data.to_vec(),
            8 => zlib::inflate_raw(e.data)?,
            m => return Err(format!("unsupported zip compression method {m}")),
        };
        if body.len() != e.uncomp_size {
            return Err(format!("zip entry '{}' size mismatch", e.name));
        }
        if zlib::crc32(&body) != e.crc {
            return Err(format!("zip entry '{}' crc32 mismatch", e.name));
        }
        return Ok(Some(body));
    }
    Ok(None)
}

#[cfg(test)]
mod zip_security_tests {
    use super::*;

    #[test]
    fn extract_rejects_declared_zip_bomb_before_decompression() {
        // Build a valid 1-entry archive, then inflate its declared uncompressed_size in CD to max_codec_bytes() + 1.
        let mut archive = create(&[Value::Record(vec![
            Value::Text("a.txt".into()),
            Value::Bytes(vec![b'A'; 256].into()),
        ])])
        .expect("create zip");
        // Find central directory header signature and overwrite uncomp_size (offset + 24)
        let cd_pos = archive
            .windows(4)
            .position(|w| w == CENTRAL_DIR_HEADER_SIG.to_le_bytes())
            .expect("cd sig");
        let bomb_size = (max_codec_bytes() as u32) + 1;
        archive[cd_pos + 24..cd_pos + 28].copy_from_slice(&bomb_size.to_le_bytes());
        let err = extract(&archive).expect_err("must reject over-budget zip entry");
        assert!(err.contains("codec byte limit"), "unexpected error: {err}");
    }
}
