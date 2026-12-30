//! Reproducible packaging: a GPT disk image whose ESP is a FAT16 volume holding
//! `EFI/BOOT/BOOTAA64.EFI`, plus the build reproducibility settings and size report.
//!
//! The output depends only on the EFI bytes and `SOURCE_DATE_EPOCH`. Every GUID, the
//! volume serial and all timestamps are derived from those two inputs.
use crate::content::Entry;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io;
use std::path::Path;

const SECTOR: usize = 512;
/// First LBA of the ESP (1 MiB alignment).
const PART_START: u64 = 2048;
const GPT_ENTRIES: usize = 128;
const GPT_ENTRY_SIZE: usize = 128;
const GPT_ENTRY_SECTORS: u64 = (GPT_ENTRIES * GPT_ENTRY_SIZE / SECTOR) as u64;
const ROOT_ENTRIES: usize = 512;
const ROOT_SECTORS: usize = ROOT_ENTRIES * 32 / SECTOR;
const MIN_CLUSTERS: usize = 4096;
const MAX_CLUSTERS: usize = 65_000;
/// ESP type GUID `C12A7328-F81F-11D2-BA4B-00A0C93EC93B` in on-disk byte order.
const ESP_TYPE_GUID: [u8; 16] = [
    0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B,
];

/// `SOURCE_DATE_EPOCH` from the environment; `0` when unset.
///
/// # Errors
/// Returns a message if the variable is set but is not a non-negative integer.
pub fn source_date_epoch() -> Result<u64, String> {
    match std::env::var("SOURCE_DATE_EPOCH") {
        Ok(v) => v
            .trim()
            .parse()
            .map_err(|_| format!("SOURCE_DATE_EPOCH: `{v}` is not a non-negative integer")),
        Err(_) => Ok(0),
    }
}

/// `RUSTFLAGS` that make compiled output independent of the build location.
#[must_use]
pub fn rustflags(workspace: &Path, cargo_home: Option<&Path>) -> String {
    let mut s = format!(
        "--remap-path-prefix={}=/quack -C codegen-units=1",
        workspace.display()
    );
    if let Some(h) = cargo_home {
        let _ = write!(s, " --remap-path-prefix={}=/cargo", h.display());
    }
    s
}

/// The environment variables a reproducible build must set.
#[must_use]
#[allow(dead_code)] // `build` sets the same variables per cargo invocation.
pub fn build_env(workspace: &Path, cargo_home: Option<&Path>, epoch: u64) -> Vec<(String, String)> {
    vec![
        ("SOURCE_DATE_EPOCH".into(), epoch.to_string()),
        ("RUSTFLAGS".into(), rustflags(workspace, cargo_home)),
    ]
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 == 1 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn put16(buf: &mut [u8], at: usize, v: u16) {
    buf[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(buf: &mut [u8], at: usize, v: u32) {
    buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(buf: &mut [u8], at: usize, v: u64) {
    buf[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// A version 4, variant 1 GUID taken from `SHA-256(hash || label)`.
fn derive_guid(hash: &[u8; 32], label: &str) -> [u8; 16] {
    let mut h = Sha256::new();
    h.update(hash);
    h.update(label.as_bytes());
    let d = h.finalize();
    let mut g = [0u8; 16];
    g.copy_from_slice(&d[..16]);
    g[7] = (g[7] & 0x0F) | 0x40;
    g[8] = (g[8] & 0x3F) | 0x80;
    g
}

/// Days since 1970-01-01 to (year, month, day).
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + u64::from(m <= 2), m, d)
}

/// FAT `(date, time)` words for a Unix timestamp, clamped to the FAT range.
fn fat_datetime(epoch: u64) -> (u16, u16) {
    let (y, m, d) = civil_from_days(epoch / 86_400);
    if y < 1980 {
        return (1 | (1 << 5), 0);
    }
    let y = y.min(2107);
    let rem = epoch % 86_400;
    let date = ((y - 1980) << 9) | (m << 5) | d;
    let time = ((rem / 3600) << 11) | ((rem % 3600 / 60) << 5) | (rem % 60 / 2);
    // Each value is masked by construction to 16 bits.
    #[allow(clippy::cast_possible_truncation)]
    (date as u16, time as u16)
}

struct Stamp {
    date: u16,
    time: u16,
}

fn dir_entry(name: &[u8; 11], attr: u8, cluster: u16, size: u32, t: &Stamp) -> [u8; 32] {
    let mut e = [0u8; 32];
    e[..11].copy_from_slice(name);
    e[11] = attr;
    put16(&mut e, 14, t.time);
    put16(&mut e, 16, t.date);
    put16(&mut e, 18, t.date);
    put16(&mut e, 22, t.time);
    put16(&mut e, 24, t.date);
    put16(&mut e, 26, cluster);
    put32(&mut e, 28, size);
    e
}

/// Builds the FAT16 volume holding `EFI/BOOT/BOOTAA64.EFI`.
fn build_fat(efi: &[u8], hash: &[u8; 32], epoch: u64) -> Result<Vec<u8>, String> {
    let size32 = u32::try_from(efi.len()).map_err(|_| "BOOTAA64.EFI exceeds 4 GiB".to_string())?;
    let (date, time) = fat_datetime(epoch);
    let t = Stamp { date, time };
    let spc = [1usize, 2, 4, 8, 16, 32, 64]
        .into_iter()
        .find(|s| 2 + efi.len().div_ceil(s * SECTOR) + 2 <= MAX_CLUSTERS)
        .ok_or("BOOTAA64.EFI is too large for a FAT16 ESP")?;
    let csize = spc * SECTOR;
    let file_clusters = efi.len().div_ceil(csize).max(1);
    let clusters = (file_clusters + 2).max(MIN_CLUSTERS);
    let fat_sectors = ((clusters + 2) * 2).div_ceil(SECTOR);
    let total = 1 + 2 * fat_sectors + ROOT_SECTORS + clusters * spc;
    let mut v = vec![0u8; total * SECTOR];

    // Boot sector.
    v[..3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
    v[3..11].copy_from_slice(b"QUACK   ");
    put16(&mut v, 11, 512);
    v[13] = u8::try_from(spc).map_err(|e| e.to_string())?;
    put16(&mut v, 14, 1);
    v[16] = 2;
    put16(&mut v, 17, u16::try_from(ROOT_ENTRIES).map_err(|e| e.to_string())?);
    if total < 0x1_0000 {
        put16(&mut v, 19, u16::try_from(total).map_err(|e| e.to_string())?);
    }
    v[21] = 0xF8;
    put16(&mut v, 22, u16::try_from(fat_sectors).map_err(|e| e.to_string())?);
    put16(&mut v, 24, 32);
    put16(&mut v, 26, 64);
    put32(&mut v, 28, u32::try_from(PART_START).map_err(|e| e.to_string())?);
    put32(&mut v, 32, u32::try_from(total).map_err(|e| e.to_string())?);
    v[36] = 0x80;
    v[38] = 0x29;
    v[39..43].copy_from_slice(&derive_guid(hash, "fat-serial")[..4]);
    v[43..54].copy_from_slice(b"QUACK ESP  ");
    v[54..62].copy_from_slice(b"FAT16   ");
    v[510] = 0x55;
    v[511] = 0xAA;

    // Cluster allocation: 2 = EFI, 3 = BOOT, 4.. = file (contiguous).
    let fat_at = SECTOR;
    let root_at = (1 + 2 * fat_sectors) * SECTOR;
    let data_at = root_at + ROOT_SECTORS * SECTOR;
    let cluster_at = |c: usize| data_at + (c - 2) * csize;
    let mut fat = vec![0u16; clusters + 2];
    fat[0] = 0xFFF8;
    fat[1] = 0xFFFF;
    fat[2] = 0xFFFF;
    fat[3] = 0xFFFF;
    let first = 4usize;
    for i in 0..file_clusters {
        fat[first + i] = if i + 1 == file_clusters {
            0xFFFF
        } else {
            u16::try_from(first + i + 1).map_err(|e| e.to_string())?
        };
    }
    for copy in 0..2 {
        let base = fat_at + copy * fat_sectors * SECTOR;
        for (i, w) in fat.iter().enumerate() {
            v[base + i * 2..base + i * 2 + 2].copy_from_slice(&w.to_le_bytes());
        }
    }

    // Directories.
    v[root_at..root_at + 32].copy_from_slice(&dir_entry(b"EFI        ", 0x10, 2, 0, &t));
    let efi_dir = cluster_at(2);
    v[efi_dir..efi_dir + 32].copy_from_slice(&dir_entry(b".          ", 0x10, 2, 0, &t));
    v[efi_dir + 32..efi_dir + 64].copy_from_slice(&dir_entry(b"..         ", 0x10, 0, 0, &t));
    v[efi_dir + 64..efi_dir + 96].copy_from_slice(&dir_entry(b"BOOT       ", 0x10, 3, 0, &t));
    let boot_dir = cluster_at(3);
    v[boot_dir..boot_dir + 32].copy_from_slice(&dir_entry(b".          ", 0x10, 3, 0, &t));
    v[boot_dir + 32..boot_dir + 64].copy_from_slice(&dir_entry(b"..         ", 0x10, 2, 0, &t));
    let file_entry = dir_entry(b"BOOTAA64EFI", 0x20, 4, size32, &t);
    v[boot_dir + 64..boot_dir + 96].copy_from_slice(&file_entry);

    // File data.
    let at = cluster_at(first);
    v[at..at + efi.len()].copy_from_slice(efi);
    Ok(v)
}

/// Builds the complete disk image for `efi`.
///
/// # Errors
/// Returns a message if `efi` is too large to package.
pub fn build_image(efi: &[u8], epoch: u64) -> Result<Vec<u8>, String> {
    let hash: [u8; 32] = Sha256::digest(efi).into();
    let fat = build_fat(efi, &hash, epoch)?;
    let fs_sectors = (fat.len() / SECTOR) as u64;
    let total = PART_START + fs_sectors + GPT_ENTRY_SECTORS + 1;
    let mut img = vec![0u8; usize::try_from(total).map_err(|e| e.to_string())? * SECTOR];

    // Protective MBR.
    img[446 + 2] = 2;
    img[446 + 4] = 0xEE;
    img[446 + 5..446 + 8].copy_from_slice(&[0xFF; 3]);
    put32(&mut img, 446 + 8, 1);
    put32(&mut img, 446 + 12, u32::try_from(total - 1).unwrap_or(u32::MAX));
    img[510] = 0x55;
    img[511] = 0xAA;

    // Partition entries.
    let mut entries = vec![0u8; GPT_ENTRIES * GPT_ENTRY_SIZE];
    entries[..16].copy_from_slice(&ESP_TYPE_GUID);
    entries[16..32].copy_from_slice(&derive_guid(&hash, "partition"));
    put64(&mut entries, 32, PART_START);
    put64(&mut entries, 40, PART_START + fs_sectors - 1);
    for (i, c) in "ESP".encode_utf16().enumerate() {
        put16(&mut entries, 56 + i * 2, c);
    }
    let entries_crc = crc32(&entries);
    let disk_guid = derive_guid(&hash, "disk");
    let header = |current: u64, backup: u64, entries_lba: u64| {
        let mut h = [0u8; 92];
        h[..8].copy_from_slice(b"EFI PART");
        put32(&mut h, 8, 0x0001_0000);
        put32(&mut h, 12, 92);
        put64(&mut h, 24, current);
        put64(&mut h, 32, backup);
        put64(&mut h, 40, 2 + GPT_ENTRY_SECTORS);
        put64(&mut h, 48, total - GPT_ENTRY_SECTORS - 2);
        h[56..72].copy_from_slice(&disk_guid);
        put64(&mut h, 72, entries_lba);
        put32(&mut h, 80, 128); // GPT_ENTRIES
        put32(&mut h, 84, 128); // GPT_ENTRY_SIZE
        put32(&mut h, 88, entries_crc);
        let crc = crc32(&h);
        put32(&mut h, 16, crc);
        h
    };
    let backup_entries_lba = total - 1 - GPT_ENTRY_SECTORS;
    let primary = header(1, total - 1, 2);
    let backup = header(total - 1, 1, backup_entries_lba);
    let s = |lba: u64| usize::try_from(lba).map_or(0, |l| l * SECTOR);
    img[s(1)..s(1) + 92].copy_from_slice(&primary);
    img[s(2)..s(2) + entries.len()].copy_from_slice(&entries);
    img[s(backup_entries_lba)..s(backup_entries_lba) + entries.len()].copy_from_slice(&entries);
    img[s(total - 1)..s(total - 1) + 92].copy_from_slice(&backup);
    img[s(PART_START)..s(PART_START) + fat.len()].copy_from_slice(&fat);
    Ok(img)
}

/// Sizes of the embedded Resources grouped by category, plus the Image size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SizeReport {
    pub image_bytes: u64,
    /// Category name to `(file count, total bytes)`, in name order.
    pub categories: BTreeMap<String, (u64, u64)>,
}

fn category(content_type: &str) -> &'static str {
    let mime = content_type.split(';').next().unwrap_or("").trim();
    match mime {
        "text/html" => "html",
        "text/css" => "css",
        "text/javascript" | "application/javascript" => "javascript",
        "application/json" | "application/xml" | "text/plain" | "image/svg+xml" => "text/data",
        "application/wasm" => "wasm",
        m if m.starts_with("image/") => "image",
        m if m.starts_with("font/") => "font",
        _ => "other",
    }
}

/// Builds the size report from the manifest and the final Image size.
///
/// Identity bodies are grouped by content category. Precompressed variants are
/// counted under `precompressed (gzip)` and `precompressed (br)`.
///
/// # Errors
/// Returns an error if a Resource file cannot be read.
pub fn size_report(entries: &[Entry], image_bytes: u64) -> io::Result<SizeReport> {
    let mut categories: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut add = |name: &str, bytes: u64| {
        let e = categories.entry(name.to_string()).or_default();
        e.0 += 1;
        e.1 += bytes;
    };
    for e in entries {
        add(category(e.content_type), std::fs::metadata(&e.file)?.len());
        if let Some(p) = &e.gzip {
            add("precompressed (gzip)", std::fs::metadata(p)?.len());
        }
        if let Some(p) = &e.brotli {
            add("precompressed (br)", std::fs::metadata(p)?.len());
        }
    }
    Ok(SizeReport { image_bytes, categories })
}

impl SizeReport {
    /// Human-readable multi-line report.
    #[must_use]
    pub fn render(&self) -> String {
        let mut s = format!("image size: {} bytes\n", self.image_bytes);
        for (name, (n, bytes)) in &self.categories {
            let _ = writeln!(s, "  {name}: {n} files, {bytes} bytes");
        }
        s
    }
}

/// Writes the disk image for the EFI binary at `efi` to `out`.
///
/// # Errors
/// Returns a message on I/O failure, an invalid `SOURCE_DATE_EPOCH`, or an oversized binary.
pub fn package(efi: &Path, out: &Path) -> Result<u64, String> {
    let bytes = std::fs::read(efi).map_err(|e| format!("{}: {e}", efi.display()))?;
    let img = build_image(&bytes, source_date_epoch()?)?;
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(out, &img).map_err(|e| format!("{}: {e}", out.display()))?;
    Ok(img.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn le32(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    #[test]
    fn identical_inputs_give_identical_images() {
        let efi = vec![0x4D; 10_000];
        assert_eq!(build_image(&efi, 0).unwrap(), build_image(&efi, 0).unwrap());
        assert_ne!(build_image(&efi, 0).unwrap(), build_image(&efi, 946_684_800).unwrap());
        assert_ne!(build_image(&efi, 0).unwrap(), build_image(&[1, 2, 3], 0).unwrap());
    }

    #[test]
    fn gpt_checksums_and_file_location() {
        let efi: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let img = build_image(&efi, 0).unwrap();
        // Header CRC validates with its own CRC field zeroed.
        let mut h = img[512..512 + 92].to_vec();
        let stored = le32(&h, 16);
        h[16..20].fill(0);
        assert_eq!(crc32(&h), stored);
        assert_eq!(&img[512..520], b"EFI PART");
        assert_eq!(crc32(&img[1024..1024 + GPT_ENTRIES * GPT_ENTRY_SIZE]), le32(&img, 512 + 88));
        // Walk FAT: boot dir entry 2 points at cluster 4 with the file size.
        let p = usize::try_from(PART_START).unwrap() * SECTOR;
        let fat_sectors = usize::from(u16::from_le_bytes([img[p + 22], img[p + 23]]));
        let data = p + (1 + 2 * fat_sectors + ROOT_SECTORS) * SECTOR;
        let boot = data + SECTOR; // cluster 3, one sector per cluster
        assert_eq!(&img[boot + 64..boot + 75], b"BOOTAA64EFI");
        assert_eq!(le32(&img, boot + 64 + 28) as usize, efi.len());
        let file = data + 2 * SECTOR;
        assert_eq!(&img[file..file + efi.len()], &efi[..]);
        // Backup header sits in the last sector.
        let last = img.len() - SECTOR;
        assert_eq!(&img[last..last + 8], b"EFI PART");
    }

    #[test]
    fn fat_dates() {
        assert_eq!(fat_datetime(0), (1 | (1 << 5), 0));
        // 2000-01-01 00:00:00 UTC
        assert_eq!(fat_datetime(946_684_800), (20 << 9 | 1 << 5 | 1, 0));
    }

    #[test]
    fn rustflags_remap() {
        let f = rustflags(Path::new("/w"), Some(Path::new("/c")));
        assert!(f.contains("--remap-path-prefix=/w=/quack"));
        assert!(f.contains("codegen-units=1"));
    }

    #[test]
    fn report_groups_by_category() {
        let dir = std::env::temp_dir().join(format!("xtask-pkg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.html"), b"12345").unwrap();
        std::fs::write(dir.join("a.html.gz"), b"123").unwrap();
        std::fs::write(dir.join("b.png"), b"12").unwrap();
        let entries = crate::content::scan(&dir).unwrap();
        let r = size_report(&entries, 99).unwrap();
        assert_eq!(r.categories["html"], (1, 5));
        assert_eq!(r.categories["image"], (1, 2));
        assert_eq!(r.categories["precompressed (gzip)"], (1, 3));
        assert!(r.render().starts_with("image size: 99 bytes"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
