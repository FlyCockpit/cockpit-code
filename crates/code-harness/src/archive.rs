//! Pure-Rust safe archive extractors (`.tar.gz` and `.zip`) for pinned adapter
//! binaries. Rejects path traversal, absolute paths, symlinks, hardlinks,
//! device nodes, entry-count bombs, and cumulative decompressed-size bombs
//! (including discarded/skipped tar payloads) BEFORE writing.

use crate::types::{HarnessError, Result};
use flate2::read::{DeflateDecoder, GzDecoder};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

/// Maximum cumulative uncompressed bytes processed from one adapter archive (512 MiB).
/// Archives are SHA-256 verified before decompression; standalone Bun adapters
/// such as `claude-agent-acp` exceed 256 MiB uncompressed.
pub const MAX_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum archive entries permitted in one adapter archive.
const MAX_ARCHIVE_ENTRIES: usize = 1024;

/// Validate a relative archive member path, rejecting traversal and absolute paths.
pub fn sanitize_archive_path(raw: &str) -> Result<PathBuf> {
    if raw.contains('\0') {
        return Err(HarnessError::AdapterVerification(
            "archive path contains NUL byte".into(),
        ));
    }
    let path = Path::new(raw);
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => {
                #[cfg(windows)]
                if !code_config::windows_path::is_normal_name(part) {
                    return Err(HarnessError::AdapterVerification(format!(
                        "refusing unsafe archive path '{raw}'"
                    )));
                }
                out.push(part);
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(HarnessError::AdapterVerification(format!(
                    "refusing unsafe archive path '{raw}'"
                )));
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err(HarnessError::AdapterVerification(format!(
            "empty archive path '{raw}'"
        )));
    }
    Ok(out)
}

pub fn set_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Pure-Rust POSIX/ustar `.tar.gz` extractor enforcing a single cumulative
/// decompression budget across all headers, files, PAX records, and skipped data.
pub fn extract_tar_gz_safe(archive_bytes: &[u8], dest: &Path) -> Result<()> {
    let mut decoder = GzDecoder::new(archive_bytes);
    let mut header = [0u8; 512];
    let mut total_decompressed: u64 = 0;
    let mut entry_count: usize = 0;
    let mut pax_path: Option<String> = None;
    let mut pax_size: Option<u64> = None;

    let charge = |total: &mut u64, amount: u64| -> Result<()> {
        let next = total
            .checked_add(amount)
            .ok_or_else(|| HarnessError::AdapterVerification("tar size overflow".into()))?;
        if next > MAX_EXTRACTED_BYTES {
            return Err(HarnessError::AdapterVerification(
                "tar archive exceeds cumulative decompression budget".into(),
            ));
        }
        *total = next;
        Ok(())
    };

    loop {
        let mut read_so_far = 0;
        while read_so_far < 512 {
            let n = decoder.read(&mut header[read_so_far..])?;
            if n == 0 {
                if read_so_far == 0 {
                    return Ok(());
                }
                return Err(HarnessError::AdapterVerification(
                    "truncated tar header".into(),
                ));
            }
            read_so_far += n;
        }
        charge(&mut total_decompressed, 512)?;
        if header.iter().all(|b| *b == 0) {
            return Ok(());
        }
        entry_count += 1;
        if entry_count > MAX_ARCHIVE_ENTRIES {
            return Err(HarnessError::AdapterVerification(
                "tar archive exceeds maximum entry count".into(),
            ));
        }
        verify_tar_checksum(&header)?;

        let typeflag = header[156];
        let header_name = tar_header_path(&header)?;
        let header_size = parse_tar_octal(&header[124..136])?;
        let effective_name = pax_path.take().unwrap_or(header_name);
        let size = pax_size.take().unwrap_or(header_size);
        let padding = (512 - (size % 512)) % 512;

        charge(&mut total_decompressed, size)?;
        charge(&mut total_decompressed, padding)?;

        match typeflag {
            b'0' | 0 => {
                let rel = sanitize_archive_path(&effective_name)?;
                let target = dest.join(rel);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut out = fs::File::create(&target)?;
                let mut limited = (&mut decoder).take(size);
                let copied = io::copy(&mut limited, &mut out)?;
                if copied != size {
                    return Err(HarnessError::AdapterVerification(
                        "truncated tar file entry".into(),
                    ));
                }
                #[cfg(unix)]
                if parse_tar_octal(&header[100..108]).unwrap_or(0o644) & 0o111 != 0 {
                    set_executable(&target)?;
                }
            }
            b'5' => {
                if !effective_name.is_empty() && effective_name != "." && effective_name != "./" {
                    let rel = sanitize_archive_path(&effective_name)?;
                    fs::create_dir_all(dest.join(rel))?;
                }
                skip_exact(&mut decoder, size)?;
            }
            b'x' => {
                if size > 64 * 1024 {
                    return Err(HarnessError::AdapterVerification(
                        "PAX extended header exceeds 64 KiB cap".into(),
                    ));
                }
                let mut pax_buf = vec![0u8; size as usize];
                decoder.read_exact(&mut pax_buf)?;
                parse_pax_records_bytes(&pax_buf, &mut pax_path, &mut pax_size)?;
            }
            b'g' => {
                if size > 64 * 1024 {
                    return Err(HarnessError::AdapterVerification(
                        "global PAX header exceeds 64 KiB cap".into(),
                    ));
                }
                let mut pax_buf = vec![0u8; size as usize];
                decoder.read_exact(&mut pax_buf)?;
                let (mut gp, mut gs) = (None, None);
                parse_pax_records_bytes(&pax_buf, &mut gp, &mut gs)?;
                if gp.is_some() || gs.is_some() {
                    return Err(HarnessError::AdapterVerification(
                        "refusing global PAX path/size override".into(),
                    ));
                }
            }
            other => {
                return Err(HarnessError::AdapterVerification(format!(
                    "refusing unsupported tar entry type 0x{other:02x} for '{effective_name}'"
                )));
            }
        }

        if padding > 0 {
            skip_exact(&mut decoder, padding)?;
        }
    }
}

/// Parse byte-counted PAX records directly on `&[u8]` before UTF-8 decoding so
/// malformed lengths landing inside multi-byte UTF-8 characters never panic.
fn parse_pax_records_bytes(
    mut raw: &[u8],
    out_path: &mut Option<String>,
    out_size: &mut Option<u64>,
) -> Result<()> {
    while !raw.is_empty() {
        let Some(space_idx) = raw.iter().position(|&b| b == b' ') else {
            return Err(HarnessError::AdapterVerification(
                "malformed PAX record".into(),
            ));
        };
        let len_str = std::str::from_utf8(&raw[..space_idx])
            .map_err(|_| HarnessError::AdapterVerification("non-ASCII PAX record length".into()))?;
        let rec_len: usize = len_str
            .parse()
            .map_err(|_| HarnessError::AdapterVerification("bad PAX record length".into()))?;
        if rec_len <= space_idx + 1 || rec_len > raw.len() {
            return Err(HarnessError::AdapterVerification(
                "out-of-bounds PAX record length".into(),
            ));
        }
        let rec = &raw[..rec_len];
        raw = &raw[rec_len..];
        if rec.last() != Some(&b'\n') {
            return Err(HarnessError::AdapterVerification(
                "PAX record missing trailing newline".into(),
            ));
        }
        let body = std::str::from_utf8(&rec[space_idx + 1..rec_len - 1])
            .map_err(|_| HarnessError::AdapterVerification("non-UTF-8 PAX record body".into()))?;
        if let Some((key, val)) = body.split_once('=') {
            match key {
                "path" => *out_path = Some(val.to_owned()),
                "size" => {
                    let parsed: u64 = val
                        .parse()
                        .map_err(|_| HarnessError::AdapterVerification("bad PAX size".into()))?;
                    *out_size = Some(parsed);
                }
                "linkpath" => {
                    return Err(HarnessError::AdapterVerification(
                        "refusing PAX linkpath entry".into(),
                    ));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn verify_tar_checksum(header: &[u8; 512]) -> Result<()> {
    let expected = parse_tar_octal(&header[148..156])?;
    let mut sum: u64 = 0;
    for (idx, &byte) in header.iter().enumerate() {
        sum += if (148..156).contains(&idx) {
            u64::from(b' ')
        } else {
            u64::from(byte)
        };
    }
    if sum != expected {
        return Err(HarnessError::AdapterVerification(
            "invalid tar header checksum".into(),
        ));
    }
    Ok(())
}

fn tar_header_path(header: &[u8; 512]) -> Result<String> {
    let name = cstr_from_slice(&header[0..100])?;
    let is_ustar = &header[257..263] == b"ustar\0";
    let prefix = if is_ustar {
        cstr_from_slice(&header[345..500])?
    } else {
        String::new()
    };
    if prefix.is_empty() {
        Ok(name)
    } else {
        Ok(format!("{prefix}/{name}"))
    }
}

fn cstr_from_slice(slice: &[u8]) -> Result<String> {
    let end = slice.iter().position(|b| *b == 0).unwrap_or(slice.len());
    std::str::from_utf8(&slice[..end])
        .map(ToOwned::to_owned)
        .map_err(|_| HarnessError::AdapterVerification("non-UTF-8 tar entry path".into()))
}

fn parse_tar_octal(slice: &[u8]) -> Result<u64> {
    let text = std::str::from_utf8(slice)
        .map_err(|_| HarnessError::AdapterVerification("invalid tar octal field".into()))?
        .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8)
        .map_err(|_| HarnessError::AdapterVerification(format!("bad tar octal '{text}'")))
}

fn skip_exact(reader: &mut impl Read, count: u64) -> Result<()> {
    let mut limited = reader.take(count);
    let skipped = io::copy(&mut limited, &mut io::sink())?;
    if skipped != count {
        return Err(HarnessError::AdapterVerification(
            "unexpected EOF while skipping tar padding".into(),
        ));
    }
    Ok(())
}

/// Pure-Rust ZIP extractor (Stored + Deflate) using checked offset arithmetic,
/// validating EOCD comment length, Unix & OS X/Darwin mode bits, symlinks,
/// traversal, and decompressed size bounds BEFORE writing any file.
pub fn extract_zip_safe(data: &[u8], dest: &Path) -> Result<()> {
    const EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
    const CD_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
    const LFH_SIG: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];

    if data.len() < 22 {
        return Err(HarnessError::AdapterVerification(
            "zip archive too small".into(),
        ));
    }
    let search_start = data.len().saturating_sub(22 + 65535);
    let eocd_pos = (search_start..=data.len() - 22)
        .rev()
        .find(|&i| {
            if data[i..i + 4] != EOCD_SIG {
                return false;
            }
            let comment_len = u16::from_le_bytes([data[i + 20], data[i + 21]]) as usize;
            i.checked_add(22).and_then(|v| v.checked_add(comment_len)) == Some(data.len())
        })
        .ok_or_else(|| HarnessError::AdapterVerification("missing zip EOCD record".into()))?;

    let entry_count = u16::from_le_bytes([data[eocd_pos + 10], data[eocd_pos + 11]]) as usize;
    if entry_count > MAX_ARCHIVE_ENTRIES {
        return Err(HarnessError::AdapterVerification(
            "zip archive exceeds maximum entry count".into(),
        ));
    }
    let cd_size =
        u32::from_le_bytes(data[eocd_pos + 12..eocd_pos + 16].try_into().unwrap()) as usize;
    let cd_offset =
        u32::from_le_bytes(data[eocd_pos + 16..eocd_pos + 20].try_into().unwrap()) as usize;
    let cd_end = cd_offset
        .checked_add(cd_size)
        .filter(|&end| end <= eocd_pos)
        .ok_or_else(|| {
            HarnessError::AdapterVerification("zip central directory out of bounds".into())
        })?;

    struct ZipEntry {
        rel_path: PathBuf,
        is_dir: bool,
        method: u16,
        compressed_size: usize,
        uncompressed_size: u64,
        local_offset: usize,
        unix_mode: u32,
    }

    let mut entries = Vec::with_capacity(entry_count);
    let mut cursor = cd_offset;
    let mut declared_total: u64 = 0;

    for _ in 0..entry_count {
        let header_end = cursor
            .checked_add(46)
            .filter(|&end| end <= cd_end)
            .ok_or_else(|| {
                HarnessError::AdapterVerification("corrupt zip central directory header".into())
            })?;
        if data[cursor..cursor + 4] != CD_SIG {
            return Err(HarnessError::AdapterVerification(
                "corrupt zip central directory signature".into(),
            ));
        }
        let flags = u16::from_le_bytes([data[cursor + 8], data[cursor + 9]]);
        if flags & 0x0001 != 0 {
            return Err(HarnessError::AdapterVerification(
                "refusing encrypted zip entry".into(),
            ));
        }
        let method = u16::from_le_bytes([data[cursor + 10], data[cursor + 11]]);
        if !matches!(method, 0 | 8) {
            return Err(HarnessError::AdapterVerification(format!(
                "unsupported zip compression method {method}"
            )));
        }
        let compressed_size =
            u32::from_le_bytes(data[cursor + 20..cursor + 24].try_into().unwrap()) as usize;
        let uncompressed_size = u64::from(u32::from_le_bytes(
            data[cursor + 24..cursor + 28].try_into().unwrap(),
        ));
        let name_len = u16::from_le_bytes([data[cursor + 28], data[cursor + 29]]) as usize;
        let extra_len = u16::from_le_bytes([data[cursor + 30], data[cursor + 31]]) as usize;
        let comment_len = u16::from_le_bytes([data[cursor + 32], data[cursor + 33]]) as usize;
        let ext_attr = u32::from_le_bytes(data[cursor + 38..cursor + 42].try_into().unwrap());
        let local_offset =
            u32::from_le_bytes(data[cursor + 42..cursor + 46].try_into().unwrap()) as usize;
        let version_made_by = data[cursor + 5];

        let name_end = header_end
            .checked_add(name_len)
            .ok_or_else(|| HarnessError::AdapterVerification("zip name overflow".into()))?;
        let next_cursor = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .filter(|&end| end <= cd_end)
            .ok_or_else(|| {
                HarnessError::AdapterVerification("zip central directory entry truncated".into())
            })?;
        let raw_name = std::str::from_utf8(&data[header_end..name_end])
            .map_err(|_| HarnessError::AdapterVerification("non-UTF-8 zip entry name".into()))?;
        cursor = next_cursor;

        // Unix (3) and OS X/Darwin (19) store POSIX mode bits in upper 16 bits of external attributes.
        let unix_mode = if matches!(version_made_by, 3 | 19) {
            ext_attr >> 16
        } else {
            0
        };
        let file_type = unix_mode & 0o170000;
        if file_type != 0 && file_type != 0o100000 && file_type != 0o040000 {
            return Err(HarnessError::AdapterVerification(format!(
                "refusing non-regular zip entry '{raw_name}' (mode 0o{unix_mode:o})"
            )));
        }

        let is_dir = raw_name.ends_with('/') || file_type == 0o040000;
        let trimmed = raw_name.trim_end_matches('/');
        if trimmed.is_empty() || trimmed == "." {
            continue;
        }
        let rel_path = sanitize_archive_path(trimmed)?;
        declared_total = declared_total.saturating_add(uncompressed_size);
        if uncompressed_size > MAX_EXTRACTED_BYTES || declared_total > MAX_EXTRACTED_BYTES {
            return Err(HarnessError::AdapterVerification(
                "zip archive exceeds extraction size cap".into(),
            ));
        }
        entries.push(ZipEntry {
            rel_path,
            is_dir,
            method,
            compressed_size,
            uncompressed_size,
            local_offset,
            unix_mode,
        });
    }

    let mut actual_total: u64 = 0;
    for entry in entries {
        let target = dest.join(&entry.rel_path);
        if entry.is_dir {
            fs::create_dir_all(&target)?;
            continue;
        }
        let lfh_end = entry
            .local_offset
            .checked_add(30)
            .filter(|&end| end <= data.len())
            .ok_or_else(|| {
                HarnessError::AdapterVerification("corrupt zip local file header".into())
            })?;
        if data[entry.local_offset..entry.local_offset + 4] != LFH_SIG {
            return Err(HarnessError::AdapterVerification(
                "corrupt zip local file header signature".into(),
            ));
        }
        let lfh_name_len =
            u16::from_le_bytes([data[entry.local_offset + 26], data[entry.local_offset + 27]])
                as usize;
        let lfh_extra_len =
            u16::from_le_bytes([data[entry.local_offset + 28], data[entry.local_offset + 29]])
                as usize;
        let payload_start = lfh_end
            .checked_add(lfh_name_len)
            .and_then(|v| v.checked_add(lfh_extra_len))
            .ok_or_else(|| {
                HarnessError::AdapterVerification("zip payload offset overflow".into())
            })?;
        let payload_end = payload_start
            .checked_add(entry.compressed_size)
            .filter(|&end| end <= data.len())
            .ok_or_else(|| {
                HarnessError::AdapterVerification("zip entry payload out of bounds".into())
            })?;
        let compressed = &data[payload_start..payload_end];

        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out = fs::File::create(&target)?;
        let remaining_cap = MAX_EXTRACTED_BYTES.saturating_sub(actual_total);
        let written = match entry.method {
            0 => {
                if compressed.len() as u64 > remaining_cap {
                    return Err(HarnessError::AdapterVerification(
                        "zip stored entry exceeds extraction size cap".into(),
                    ));
                }
                out.write_all(compressed)?;
                compressed.len() as u64
            }
            8 => {
                let mut inflater = DeflateDecoder::new(compressed).take(remaining_cap + 1);
                let copied = io::copy(&mut inflater, &mut out)?;
                if copied > remaining_cap {
                    return Err(HarnessError::AdapterVerification(
                        "zip deflate entry exceeded extraction size cap".into(),
                    ));
                }
                copied
            }
            _ => unreachable!(),
        };
        if written != entry.uncompressed_size {
            return Err(HarnessError::AdapterVerification(
                "zip decompressed size mismatch".into(),
            ));
        }
        actual_total = actual_total.saturating_add(written);
        if entry.unix_mode & 0o111 != 0 {
            set_executable(&target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pax_parser_rejects_malformed_utf8_slice_without_panicking() {
        let mut path = None;
        let mut size = None;
        // "3 é\n" is 5 bytes total; rec_len=3 would land inside the 2-byte UTF-8 char `é`.
        assert!(parse_pax_records_bytes("3 é\n".as_bytes(), &mut path, &mut size).is_err());
    }
}
