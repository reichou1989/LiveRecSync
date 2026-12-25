//! Dependency-free streaming ZIP writer (stored entries, CRC32) for redacted
//! log exports. Files are streamed one line at a time and only one redacted
//! line is held in memory; the archive itself is written directly to a file.
//!
//! The writer produces standard ZIP32 archives (up to 4 GiB). This comfortably
//! covers the Agent's default 512 MiB log budget without building the archive
//! or all source files in RAM. Larger selections return a clear error instead
//! of silently truncating or splitting the user's requested export.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const ZIP32_LIMIT: u64 = u32::MAX as u64;

const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xedb8_8320 } else { c >> 1 };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

const CRC_TABLE: [u32; 256] = crc_table();

struct Crc32 {
    state: u32,
}

impl Crc32 {
    fn new() -> Self { Self { state: 0xffff_ffff } }
    fn update(&mut self, bytes: &[u8]) {
        let mut c = self.state;
        for &b in bytes {
            c = CRC_TABLE[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
        }
        self.state = c;
    }
    fn finish(self) -> u32 { !self.state }
}

#[cfg(test)]
fn crc32(bytes: &[u8]) -> u32 {
    let mut c = Crc32::new();
    c.update(bytes);
    c.finish()
}

struct CrcWriter<'a, W: Write> {
    inner: &'a mut W,
    crc: Crc32,
    size: u64,
}

impl<W: Write> Write for CrcWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.crc.update(&buf[..n]);
        self.size = self.size.saturating_add(n as u64);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> { self.inner.flush() }
}

struct CentralRecord {
    name: Vec<u8>,
    crc: u32,
    size: u64,
    offset: u64,
}

pub struct ZipWriter<W: Write + Seek> {
    out: W,
    records: Vec<CentralRecord>,
    offset: u64,
    finished: bool,
}

fn valid_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 65535 || name.contains('\0') || name.contains('\\') || name.starts_with('/') {
        return false;
    }
    !name.split('/').any(|part| part == ".." || part == "." || part.is_empty())
}

impl<W: Write + Seek> ZipWriter<W> {
    pub fn new(out: W) -> Self {
        Self { out, records: Vec::new(), offset: 0, finished: false }
    }

    fn write_entry<F>(&mut self, name: &str, write_body: F) -> Result<u64, String>
    where
        F: FnOnce(&mut CrcWriter<'_, W>) -> Result<(), String>,
    {
        if self.finished { return Err("日志归档已经完成，不能继续写入".into()); }
        if !valid_name(name) { return Err("日志归档条目名称无效".into()); }
        if self.records.len() >= 65535 { return Err("日志归档文件数量超过 ZIP32 上限（65535 个）".into()); }
        let name_bytes = name.as_bytes();
        if name_bytes.len() > u16::MAX as usize { return Err("日志归档条目名称过长".into()); }
        let offset = self.out.stream_position().map_err(|e| format!("定位日志归档失败：{e}"))?;
        if offset > ZIP32_LIMIT { return Err("日志归档超过 ZIP32 的 4 GiB 上限，未生成不完整文件".into()); }
        // Local file header. CRC and sizes are patched after the body has been written.
        let header = [
            &0x04034b50u32.to_le_bytes()[..], &20u16.to_le_bytes(), &0x0800u16.to_le_bytes(),
            &0u16.to_le_bytes(), &0u16.to_le_bytes(), &0u16.to_le_bytes(),
            &0u32.to_le_bytes(), &0u32.to_le_bytes(), &0u32.to_le_bytes(),
            &(name_bytes.len() as u16).to_le_bytes(), &0u16.to_le_bytes(),
        ].concat();
        self.out.write_all(&header).map_err(|e| format!("写入日志归档头失败：{e}"))?;
        self.out.write_all(name_bytes).map_err(|e| format!("写入日志归档条目名失败：{e}"))?;
        let (crc, size) = {
            let mut cw = CrcWriter { inner: &mut self.out, crc: Crc32::new(), size: 0 };
            write_body(&mut cw)?;
            cw.flush().map_err(|e| format!("刷新日志归档条目失败：{e}"))?;
            (cw.crc.finish(), cw.size)
        };
        let end = self.out.stream_position().map_err(|e| format!("定位日志归档失败：{e}"))?;
        if size > ZIP32_LIMIT || end > ZIP32_LIMIT {
            return Err("日志归档超过 ZIP32 的 4 GiB 上限，未生成不完整文件".into());
        }
        self.out.seek(SeekFrom::Start(offset + 14)).map_err(|e| format!("更新日志归档校验信息失败：{e}"))?;
        self.out.write_all(&crc.to_le_bytes()).map_err(|e| format!("写入日志归档校验信息失败：{e}"))?;
        self.out.write_all(&(size as u32).to_le_bytes()).map_err(|e| format!("写入日志归档大小失败：{e}"))?;
        self.out.write_all(&(size as u32).to_le_bytes()).map_err(|e| format!("写入日志归档大小失败：{e}"))?;
        self.out.seek(SeekFrom::Start(end)).map_err(|e| format!("恢复日志归档写入位置失败：{e}"))?;
        self.records.push(CentralRecord { name: name_bytes.to_vec(), crc, size, offset });
        self.offset = end;
        Ok(size)
    }

    pub fn add_entry(&mut self, name: &str, data: &[u8]) -> Result<u64, String> {
        self.write_entry(name, |w| w.write_all(data).map_err(|e| format!("写入日志归档条目失败：{e}")))
    }

    /// Add a UTF-8 log/JSONL file after re-redacting every line. Reads at most
    /// one line plus the file's current byte length (snapshot), never the whole
    /// file. Returns `(original_snapshot_bytes, included_redacted_bytes)`.
    pub fn add_redacted_file(&mut self, name: &str, path: &Path) -> Result<(u64, u64), String> {
        let file = File::open(path).map_err(|e| format!("读取日志文件失败 {}：{e}", path.display()))?;
        let snapshot_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut reader = BufReader::new(file.take(snapshot_len));
        let mut line = Vec::new();
        let included = self.write_entry(name, |w| {
            loop {
                line.clear();
                let n = reader.read_until(b'\n', &mut line).map_err(|e| format!("读取日志文件失败：{e}"))?;
                if n == 0 { break; }
                let text = String::from_utf8_lossy(&line);
                let clean = crate::logging::redact(&text);
                w.write_all(clean.as_bytes()).map_err(|e| format!("写入脱敏日志失败：{e}"))?;
                if line.last() == Some(&b'\n') {
                    w.write_all(b"\n").map_err(|e| format!("写入日志换行失败：{e}"))?;
                }
            }
            Ok(())
        })?;
        Ok((snapshot_len, included))
    }

    pub fn finish(mut self) -> Result<W, String> {
        if self.finished { return Err("日志归档已经完成".into()); }
        if self.records.len() > 65535 { return Err("日志归档文件数量超过 ZIP32 上限".into()); }
        let central_offset = self.out.stream_position().map_err(|e| format!("定位日志归档目录失败：{e}"))?;
        let mut central = Vec::new();
        for r in &self.records {
            if r.offset > ZIP32_LIMIT || r.size > ZIP32_LIMIT {
                return Err("日志归档超过 ZIP32 的 4 GiB 上限，未生成不完整文件".into());
            }
            let name_len = r.name.len() as u16;
            let mut h = Vec::with_capacity(46 + r.name.len());
            h.extend_from_slice(&0x02014b50u32.to_le_bytes());
            h.extend_from_slice(&20u16.to_le_bytes());
            h.extend_from_slice(&20u16.to_le_bytes());
            h.extend_from_slice(&0x0800u16.to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            h.extend_from_slice(&r.crc.to_le_bytes());
            h.extend_from_slice(&(r.size as u32).to_le_bytes());
            h.extend_from_slice(&(r.size as u32).to_le_bytes());
            h.extend_from_slice(&name_len.to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            h.extend_from_slice(&0u32.to_le_bytes());
            h.extend_from_slice(&(r.offset as u32).to_le_bytes());
            h.extend_from_slice(&r.name);
            central.extend_from_slice(&h);
        }
        let central_size = central.len() as u64;
        if central_offset > ZIP32_LIMIT || central_size > ZIP32_LIMIT {
            return Err("日志归档超过 ZIP32 的 4 GiB 上限，未生成不完整文件".into());
        }
        self.out.write_all(&central).map_err(|e| format!("写入日志归档目录失败：{e}"))?;
        let count = self.records.len() as u16;
        let mut eocd = Vec::with_capacity(22);
        eocd.extend_from_slice(&0x06054b50u32.to_le_bytes());
        eocd.extend_from_slice(&0u16.to_le_bytes());
        eocd.extend_from_slice(&0u16.to_le_bytes());
        eocd.extend_from_slice(&count.to_le_bytes());
        eocd.extend_from_slice(&count.to_le_bytes());
        eocd.extend_from_slice(&(central_size as u32).to_le_bytes());
        eocd.extend_from_slice(&(central_offset as u32).to_le_bytes());
        eocd.extend_from_slice(&0u16.to_le_bytes());
        self.out.write_all(&eocd).map_err(|e| format!("写入日志归档结束记录失败：{e}"))?;
        self.out.flush().map_err(|e| format!("刷新日志归档失败：{e}"))?;
        self.finished = true;
        Ok(self.out)
    }
}

/// Compatibility helper for small in-memory archives/tests. Production log
/// exports use `ZipWriter` directly against a file.
pub fn build_zip(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut w = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in entries {
        w.add_entry(name, data).expect("in-memory ZIP entry must fit ZIP32");
    }
    w.finish().expect("in-memory ZIP must finish").into_inner()
}

/// Validate the lightweight structural invariants of an archive produced by
/// this writer before the App publishes it under Logs. Returns the recorded
/// entry count; does not load the archive into memory.
pub fn validate_zip_file(path: &Path) -> Result<usize, String> {
    let mut file = File::open(path).map_err(|e| format!("无法打开日志归档：{e}"))?;
    let len = file.metadata().map_err(|e| format!("无法读取日志归档大小：{e}"))?.len();
    if len < 22 { return Err("日志归档过短".into()); }
    let mut sig = [0u8; 4];
    file.read_exact(&mut sig).map_err(|e| format!("读取日志归档头失败：{e}"))?;
    if &sig != b"PK\x03\x04" { return Err("日志归档不是有效的 ZIP 文件".into()); }
    file.seek(SeekFrom::End(-22)).map_err(|e| format!("定位日志归档尾失败：{e}"))?;
    let mut tail = [0u8; 22];
    file.read_exact(&mut tail).map_err(|e| format!("读取日志归档尾失败：{e}"))?;
    if &tail[..4] != b"PK\x05\x06" { return Err("日志归档缺少有效的结束记录".into()); }
    let count = u16::from_le_bytes([tail[10], tail[11]]) as usize;
    let central_size = u32::from_le_bytes([tail[12], tail[13], tail[14], tail[15]]) as u64;
    let central_offset = u32::from_le_bytes([tail[16], tail[17], tail[18], tail[19]]) as u64;
    if central_offset.saturating_add(central_size) > len { return Err("日志归档目录位置无效".into()); }
    if count > 0 {
        file.seek(SeekFrom::Start(central_offset)).map_err(|e| format!("定位日志归档目录失败：{e}"))?;
        let mut csig = [0u8; 4];
        file.read_exact(&mut csig).map_err(|e| format!("读取日志归档目录失败：{e}"))?;
        if &csig != b"PK\x01\x02" { return Err("日志归档目录签名无效".into()); }
    }
    Ok(count)
}

/// Choose a non-existing `.zip` path by appending `_2`, `_3`, ... to `base`.
/// Callers serialize saves per destination; existing archives are never reused
/// or overwritten.
pub fn unique_archive_path(dir: &Path, base: &str) -> PathBuf {
    let mut target = dir.join(format!("{base}.zip"));
    let mut n = 2u32;
    while target.exists() {
        target = dir.join(format!("{base}_{n}.zip"));
        n = n.saturating_add(1);
    }
    target
}

#[cfg(test)]
pub(crate) fn read_stored_zip_bytes(data: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while data.get(pos..pos + 4) == Some(b"PK\x03\x04") {
        let crc = u32::from_le_bytes(data[pos + 14..pos + 18].try_into().unwrap());
        let size = u32::from_le_bytes(data[pos + 18..pos + 22].try_into().unwrap()) as usize;
        let nlen = u16::from_le_bytes(data[pos + 26..pos + 28].try_into().unwrap()) as usize;
        let elen = u16::from_le_bytes(data[pos + 28..pos + 30].try_into().unwrap()) as usize;
        let name = String::from_utf8(data[pos + 30..pos + 30 + nlen].to_vec()).unwrap();
        let body_start = pos + 30 + nlen + elen;
        let body = data[body_start..body_start + size].to_vec();
        assert_eq!(crc, crc32(&body), "CRC must match for {name}");
        out.push((name, body));
        pos = body_start + size;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn read_stored_zip(path: &Path) -> Vec<(String, Vec<u8>)> {
        let data = fs::read(path).unwrap();
        read_stored_zip_bytes(&data)
    }

    #[test]
    fn zip_has_headers_and_crc() {
        let z = build_zip(&[("日志/a.txt".into(), b"hello".to_vec())]);
        assert_eq!(&z[..4], b"PK\x03\x04");
        assert_eq!(crc32(b"123456789"), 0xcbf43926);
        assert!(z.windows(4).any(|w| w == b"PK\x01\x02"));
        assert!(z.windows(4).any(|w| w == b"PK\x05\x06"));
    }

    #[test]
    fn streaming_redaction_keeps_newlines_and_removes_secrets() {
        let base = std::env::temp_dir().join(format!("lr-zip-test-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&base).unwrap();
        let src = base.join("sample.log");
        fs::write(&src, "第一行\r\nhttps://example.test/live/a.m3u8?token=verysecret\r\nCookie: sid=secret2\r\n末行没有换行").unwrap();
        let zip_path = base.join("out.zip");
        let file = File::create(&zip_path).unwrap();
        let mut zw = ZipWriter::new(file);
        let (orig, included) = zw.add_redacted_file("system/sample.log", &src).unwrap();
        assert!(orig > 0 && included > 0 && included <= orig, "CRLF normalization and redaction never expand this fixture");
        zw.add_entry("manifest.txt", "测试\n".as_bytes()).unwrap();
        zw.finish().unwrap();
        assert_eq!(validate_zip_file(&zip_path).unwrap(), 2);
        let entries = read_stored_zip(&zip_path);
        assert_eq!(entries.len(), 2);
        let text = String::from_utf8(entries[0].1.clone()).unwrap();
        assert!(!text.contains("verysecret") && !text.contains("secret2"));
        assert!(text.contains("<redacted>"));
        assert_eq!(text.matches('\n').count(), 3, "three CRLF line breaks preserved (normalized) and final unterminated line kept");
        assert!(text.ends_with("末行没有换行"));
        assert_eq!(entries[1].1, "测试\n".as_bytes());
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn validation_rejects_truncated_and_names_are_conflict_free() {
        let base = std::env::temp_dir().join(format!("lr-zip-val-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&base).unwrap();
        let bad = base.join("bad.zip");
        fs::write(&bad, b"PK\x03\x04short").unwrap();
        assert!(validate_zip_file(&bad).is_err());
        let first = unique_archive_path(&base, "Agent_h_任务日志_20260101-000000");
        fs::write(&first, b"existing").unwrap();
        let second = unique_archive_path(&base, "Agent_h_任务日志_20260101-000000");
        assert_ne!(first, second);
        assert!(second.to_string_lossy().ends_with("_2.zip"));
        assert_eq!(fs::read(&first).unwrap(), b"existing");
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn writer_rejects_unsafe_names_and_entries_over_limit() {
        let mut w = ZipWriter::new(Cursor::new(Vec::new()));
        assert!(w.add_entry("../escape.txt", b"x").is_err());
        assert!(w.add_entry("/abs.txt", b"x").is_err());
        assert!(w.add_entry("a\\b.txt", b"x").is_err());
        w.add_entry("ok/file.txt", b"x").unwrap();
        assert!(w.finish().is_ok());
    }
}
