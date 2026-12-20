//! Pure-safe-Rust Windows PE `VS_VERSIONINFO` (`VS_FIXEDFILEINFO`) reader so
//! `goodfetch-bench` probes `chrome.exe` versions without spawning `chrome.exe`
//! (avoiding Chromium's Windows `LOG_TO_FILE` `<exe_dir>\debug.log` mutation
//! inside read-only ADR 0098 Browser caches).

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;

const DOS_HEADER_LEN: usize = 64;
const PE_COFF_HEADER_LEN: usize = 24;
const SECTION_HEADER_LEN: usize = 40;
const RESOURCE_DIR_HEADER_LEN: usize = 16;
const RESOURCE_DIR_ENTRY_LEN: usize = 8;
const RESOURCE_DATA_ENTRY_LEN: usize = 16;
const VS_FIXEDFILEINFO_OFFSET: usize = 40;
const VS_FIXEDFILEINFO_LEN: usize = 52;
const VS_VERSIONINFO_MIN_LEN: usize = VS_FIXEDFILEINFO_OFFSET + VS_FIXEDFILEINFO_LEN;
const VS_FFI_SIGNATURE: u32 = 0xFEEF_04BD;
const RT_VERSION: u32 = 16;
const RESOURCE_SUBDIR_BIT: u32 = 0x8000_0000;
const RESOURCE_OFFSET_MASK: u32 = 0x7FFF_FFFF;
const MAX_OPT_HEADER_LEN: usize = 4096;
const MAX_SECTIONS: usize = 1024;
const MAX_RESOURCE_ENTRIES: usize = 4096;
const MAX_VERSION_DATA_PROBES: usize = 64;
const MAX_VERSION_RESOURCE_BYTES: usize = 1_048_576;

const VS_VERSION_INFO_KEY_UTF16LE: [u8; 32] = [
    b'V', 0, b'S', 0, b'_', 0, b'V', 0, b'E', 0, b'R', 0, b'S', 0, b'I', 0, b'O', 0, b'N', 0, b'_',
    0, b'I', 0, b'N', 0, b'F', 0, b'O', 0, 0, 0,
];

#[derive(Clone, Copy, Debug)]
struct PeSection {
    virtual_size: u32,
    virtual_address: u32,
    size_of_raw_data: u32,
    pointer_to_raw_data: u32,
}

#[derive(Clone, Copy, Debug)]
struct ResourceEntry {
    is_named: bool,
    name_or_id: u32,
    offset_to_data: u32,
}

struct PeResourceLayout {
    file_len: u64,
    rsrc_base: u64,
    sections: Vec<PeSection>,
}

/// Reads the numeric `A.B.C.D` file/product version from a Windows PE32 or
/// PE32+ binary's `RT_VERSION` (`VS_VERSIONINFO` / `VS_FIXEDFILEINFO`) resource
/// without executing the binary.
///
/// Returns `None` for non-PE binaries (ELF, Mach-O, scripts) or PE files
/// lacking a valid non-zero `VS_FIXEDFILEINFO` version resource.
#[must_use]
pub(super) fn read_pe_file_version(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let layout = parse_pe_resource_layout(&mut file)?;
    find_version_in_resource_tree(&mut file, &layout)
}

fn read_exact_at(file: &mut File, offset: u64, buf: &mut [u8]) -> Option<()> {
    file.seek(SeekFrom::Start(offset)).ok()?;
    file.read_exact(buf).ok()
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice: [u8; 2] = bytes.get(offset..offset.checked_add(2)?)?.try_into().ok()?;
    Some(u16::from_le_bytes(slice))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice: [u8; 4] = bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_le_bytes(slice))
}

fn rva_to_file_offset(sections: &[PeSection], rva: u32, len: u32) -> Option<u64> {
    for section in sections {
        let span = section.virtual_size.max(section.size_of_raw_data);
        let Some(rel) = rva.checked_sub(section.virtual_address) else {
            continue;
        };
        if rel >= span {
            continue;
        }
        let end = rel.checked_add(len)?;
        if end > section.size_of_raw_data {
            return None;
        }
        return u64::from(section.pointer_to_raw_data).checked_add(u64::from(rel));
    }
    None
}

fn parse_pe_resource_layout(file: &mut File) -> Option<PeResourceLayout> {
    let file_len = file.metadata().ok()?.len();
    let mut dos = [0u8; DOS_HEADER_LEN];
    read_exact_at(file, 0, &mut dos)?;
    if &dos[0..2] != b"MZ" {
        return None;
    }
    let pe_offset = u64::from(read_u32_le(&dos, 0x3C)?);

    let mut pe_coff = [0u8; PE_COFF_HEADER_LEN];
    read_exact_at(file, pe_offset, &mut pe_coff)?;
    if &pe_coff[0..4] != b"PE\0\0" {
        return None;
    }
    let num_sections = usize::from(read_u16_le(&pe_coff, 6)?);
    let opt_size = usize::from(read_u16_le(&pe_coff, 20)?);
    if num_sections == 0
        || num_sections > MAX_SECTIONS
        || !(120..=MAX_OPT_HEADER_LEN).contains(&opt_size)
    {
        return None;
    }

    let opt_offset = pe_offset.checked_add(u64::try_from(PE_COFF_HEADER_LEN).ok()?)?;
    let mut opt = vec![0u8; opt_size];
    read_exact_at(file, opt_offset, &mut opt)?;
    let (num_rva_off, data_dir_off) = match read_u16_le(&opt, 0)? {
        0x010B => (92usize, 96usize),
        0x020B => (108usize, 112usize),
        _ => return None,
    };
    if opt.len() < data_dir_off.checked_add(24)? || read_u32_le(&opt, num_rva_off)? <= 2 {
        return None;
    }
    let rsrc_rva = read_u32_le(&opt, data_dir_off + 16)?;
    let rsrc_size = read_u32_le(&opt, data_dir_off + 20)?;
    if rsrc_rva == 0 || rsrc_size == 0 {
        return None;
    }

    let sec_offset = opt_offset.checked_add(u64::try_from(opt_size).ok()?)?;
    let mut raw_sections = vec![0u8; num_sections.checked_mul(SECTION_HEADER_LEN)?];
    read_exact_at(file, sec_offset, &mut raw_sections)?;
    let mut sections = Vec::with_capacity(num_sections);
    for chunk in raw_sections.as_chunks::<SECTION_HEADER_LEN>().0 {
        sections.push(PeSection {
            virtual_size: read_u32_le(chunk, 8)?,
            virtual_address: read_u32_le(chunk, 12)?,
            size_of_raw_data: read_u32_le(chunk, 16)?,
            pointer_to_raw_data: read_u32_le(chunk, 20)?,
        });
    }

    let rsrc_base = rva_to_file_offset(
        &sections,
        rsrc_rva,
        u32::try_from(RESOURCE_DIR_HEADER_LEN).ok()?,
    )?;
    Some(PeResourceLayout {
        file_len,
        rsrc_base,
        sections,
    })
}

fn read_resource_entries(
    file: &mut File,
    rsrc_base: u64,
    rel_offset: u32,
) -> Option<Vec<ResourceEntry>> {
    let dir_offset = rsrc_base.checked_add(u64::from(rel_offset))?;
    let mut header = [0u8; RESOURCE_DIR_HEADER_LEN];
    read_exact_at(file, dir_offset, &mut header)?;
    let named_count = usize::from(read_u16_le(&header, 12)?);
    let id_count = usize::from(read_u16_le(&header, 14)?);
    let total = named_count.checked_add(id_count)?;
    if total > MAX_RESOURCE_ENTRIES {
        return None;
    }

    let entries_offset = dir_offset.checked_add(u64::try_from(RESOURCE_DIR_HEADER_LEN).ok()?)?;
    let mut raw = vec![0u8; total.checked_mul(RESOURCE_DIR_ENTRY_LEN)?];
    read_exact_at(file, entries_offset, &mut raw)?;
    let mut entries = Vec::with_capacity(total);
    for (idx, chunk) in raw
        .as_chunks::<RESOURCE_DIR_ENTRY_LEN>()
        .0
        .iter()
        .enumerate()
    {
        entries.push(ResourceEntry {
            is_named: idx < named_count,
            name_or_id: read_u32_le(chunk, 0)?,
            offset_to_data: read_u32_le(chunk, 4)?,
        });
    }
    Some(entries)
}

fn find_version_in_resource_tree(file: &mut File, layout: &PeResourceLayout) -> Option<String> {
    let level1 = read_resource_entries(file, layout.rsrc_base, 0)?;
    let version_dir = level1.into_iter().find(|entry| {
        !entry.is_named
            && entry.name_or_id == RT_VERSION
            && (entry.offset_to_data & RESOURCE_SUBDIR_BIT) != 0
    })?;
    let level2 = read_resource_entries(
        file,
        layout.rsrc_base,
        version_dir.offset_to_data & RESOURCE_OFFSET_MASK,
    )?;
    let mut level2_dirs_visited = 0usize;
    let mut level3_entries_visited = 0usize;
    for id_entry in level2 {
        if (id_entry.offset_to_data & RESOURCE_SUBDIR_BIT) == 0 {
            continue;
        }
        level2_dirs_visited += 1;
        if level2_dirs_visited > MAX_VERSION_DATA_PROBES {
            return None;
        }
        let Some(level3) = read_resource_entries(
            file,
            layout.rsrc_base,
            id_entry.offset_to_data & RESOURCE_OFFSET_MASK,
        ) else {
            continue;
        };
        for lang_entry in level3 {
            level3_entries_visited += 1;
            if level3_entries_visited > MAX_VERSION_DATA_PROBES {
                return None;
            }
            if (lang_entry.offset_to_data & RESOURCE_SUBDIR_BIT) != 0 {
                continue;
            }
            if let Some(version) = read_version_data_entry(file, layout, lang_entry.offset_to_data)
            {
                return Some(version);
            }
        }
    }
    None
}

fn read_version_data_entry(
    file: &mut File,
    layout: &PeResourceLayout,
    data_entry_rel: u32,
) -> Option<String> {
    let entry_offset = layout.rsrc_base.checked_add(u64::from(data_entry_rel))?;
    let mut entry = [0u8; RESOURCE_DATA_ENTRY_LEN];
    read_exact_at(file, entry_offset, &mut entry)?;
    let data_rva = read_u32_le(&entry, 0)?;
    let data_size_u32 = read_u32_le(&entry, 4)?;
    let data_size = usize::try_from(data_size_u32).ok()?;
    if !(VS_VERSIONINFO_MIN_LEN..=MAX_VERSION_RESOURCE_BYTES).contains(&data_size) {
        return None;
    }
    let data_offset = rva_to_file_offset(&layout.sections, data_rva, data_size_u32)?;
    let data_end = data_offset.checked_add(u64::from(data_size_u32))?;
    if data_end > layout.file_len {
        return None;
    }
    let mut header = [0u8; VS_VERSIONINFO_MIN_LEN];
    read_exact_at(file, data_offset, &mut header)?;
    parse_vs_version_info(&header)
}

fn parse_vs_version_info(data: &[u8]) -> Option<String> {
    if data.len() < VS_VERSIONINFO_MIN_LEN {
        return None;
    }
    let value_len = usize::from(read_u16_le(data, 2)?);
    if value_len < VS_FIXEDFILEINFO_LEN || data.get(6..38) != Some(&VS_VERSION_INFO_KEY_UTF16LE) {
        return None;
    }
    if read_u32_le(data, VS_FIXEDFILEINFO_OFFSET)? != VS_FFI_SIGNATURE {
        return None;
    }
    let file_high = read_u32_le(data, VS_FIXEDFILEINFO_OFFSET + 8)?;
    let file_low = read_u32_le(data, VS_FIXEDFILEINFO_OFFSET + 12)?;
    let product_high = read_u32_le(data, VS_FIXEDFILEINFO_OFFSET + 16)?;
    let product_low = read_u32_le(data, VS_FIXEDFILEINFO_OFFSET + 20)?;
    let (high, low) = if (file_high | file_low) != 0 {
        (file_high, file_low)
    } else if (product_high | product_low) != 0 {
        (product_high, product_low)
    } else {
        return None;
    };
    Some(format!(
        "{}.{}.{}.{}",
        high >> 16,
        high & 0xFFFF,
        low >> 16,
        low & 0xFFFF
    ))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use rstest::rstest;
    use tempfile::TempDir;

    use super::*;

    fn pack_u16_pair(hi: u16, lo: u16) -> u32 {
        (u32::from(hi) << 16) | u32::from(lo)
    }

    fn write_pe64_headers(buf: &mut [u8], rsrc_off: usize, rsrc_rva: u32, rsrc_size: usize) {
        let pe_off: usize = 0x80;
        let coff_off = pe_off + 4;
        let opt_off = coff_off + 20;
        let opt_size: usize = 240;
        let sec_off = opt_off + opt_size;

        buf[0..2].copy_from_slice(b"MZ");
        buf[0x3C..0x40].copy_from_slice(&u32::try_from(pe_off).expect("pe_off").to_le_bytes());
        buf[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");
        buf[coff_off..coff_off + 2].copy_from_slice(&0x8664u16.to_le_bytes());
        buf[coff_off + 2..coff_off + 4].copy_from_slice(&1u16.to_le_bytes());
        buf[coff_off + 16..coff_off + 18]
            .copy_from_slice(&u16::try_from(opt_size).expect("opt_size").to_le_bytes());

        buf[opt_off..opt_off + 2].copy_from_slice(&0x020Bu16.to_le_bytes());
        buf[opt_off + 108..opt_off + 112].copy_from_slice(&16u32.to_le_bytes());
        buf[opt_off + 128..opt_off + 132].copy_from_slice(&rsrc_rva.to_le_bytes());
        buf[opt_off + 132..opt_off + 136]
            .copy_from_slice(&u32::try_from(rsrc_size).expect("rsrc_size").to_le_bytes());

        buf[sec_off..sec_off + 5].copy_from_slice(b".rsrc");
        let rsrc_size_u32 = u32::try_from(rsrc_size).expect("rsrc_size");
        buf[sec_off + 8..sec_off + 12].copy_from_slice(&rsrc_size_u32.to_le_bytes());
        buf[sec_off + 12..sec_off + 16].copy_from_slice(&rsrc_rva.to_le_bytes());
        buf[sec_off + 16..sec_off + 20].copy_from_slice(&rsrc_size_u32.to_le_bytes());
        buf[sec_off + 20..sec_off + 24]
            .copy_from_slice(&u32::try_from(rsrc_off).expect("rsrc_off").to_le_bytes());
    }

    fn build_pe64_with_version_info(
        value_len: u16,
        ffi_signature: u32,
        file_ver: (u16, u16, u16, u16),
        prod_ver: (u16, u16, u16, u16),
    ) -> Vec<u8> {
        let rsrc_off: usize = 0x400;
        let rsrc_rva: u32 = 0x2000;
        let version_rel: u32 = 0xA0;
        let version_len = VS_VERSIONINFO_MIN_LEN;
        let rsrc_size = usize::try_from(version_rel).expect("rel") + version_len;
        let mut buf = vec![0u8; rsrc_off + rsrc_size];
        write_pe64_headers(&mut buf, rsrc_off, rsrc_rva, rsrc_size);

        // Level 1 (RT_VERSION = 16 -> +0x40) -> Level 2 (ID = 1 -> +0x60) -> Level 3 (0x0409 -> +0x80)
        buf[rsrc_off + 14..rsrc_off + 16].copy_from_slice(&1u16.to_le_bytes());
        buf[rsrc_off + 16..rsrc_off + 20].copy_from_slice(&RT_VERSION.to_le_bytes());
        buf[rsrc_off + 20..rsrc_off + 24]
            .copy_from_slice(&(RESOURCE_SUBDIR_BIT | 0x40).to_le_bytes());

        buf[rsrc_off + 0x40 + 14..rsrc_off + 0x40 + 16].copy_from_slice(&1u16.to_le_bytes());
        buf[rsrc_off + 0x40 + 16..rsrc_off + 0x40 + 20].copy_from_slice(&1u32.to_le_bytes());
        buf[rsrc_off + 0x40 + 20..rsrc_off + 0x40 + 24]
            .copy_from_slice(&(RESOURCE_SUBDIR_BIT | 0x60).to_le_bytes());

        buf[rsrc_off + 0x60 + 14..rsrc_off + 0x60 + 16].copy_from_slice(&1u16.to_le_bytes());
        buf[rsrc_off + 0x60 + 16..rsrc_off + 0x60 + 20].copy_from_slice(&0x0409u32.to_le_bytes());
        buf[rsrc_off + 0x60 + 20..rsrc_off + 0x60 + 24].copy_from_slice(&0x80u32.to_le_bytes());

        buf[rsrc_off + 0x80..rsrc_off + 0x84]
            .copy_from_slice(&(rsrc_rva + version_rel).to_le_bytes());
        buf[rsrc_off + 0x84..rsrc_off + 0x88]
            .copy_from_slice(&u32::try_from(version_len).expect("len").to_le_bytes());

        let vi = rsrc_off + usize::try_from(version_rel).expect("rel");
        buf[vi..vi + 2].copy_from_slice(&u16::try_from(version_len).expect("u16").to_le_bytes());
        buf[vi + 2..vi + 4].copy_from_slice(&value_len.to_le_bytes());
        buf[vi + 6..vi + 38].copy_from_slice(&VS_VERSION_INFO_KEY_UTF16LE);
        let ffi = vi + VS_FIXEDFILEINFO_OFFSET;
        buf[ffi..ffi + 4].copy_from_slice(&ffi_signature.to_le_bytes());
        buf[ffi + 4..ffi + 8].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        buf[ffi + 8..ffi + 12]
            .copy_from_slice(&pack_u16_pair(file_ver.0, file_ver.1).to_le_bytes());
        buf[ffi + 12..ffi + 16]
            .copy_from_slice(&pack_u16_pair(file_ver.2, file_ver.3).to_le_bytes());
        buf[ffi + 16..ffi + 20]
            .copy_from_slice(&pack_u16_pair(prod_ver.0, prod_ver.1).to_le_bytes());
        buf[ffi + 20..ffi + 24]
            .copy_from_slice(&pack_u16_pair(prod_ver.2, prod_ver.3).to_le_bytes());
        buf
    }

    fn build_oob_dos_header() -> Vec<u8> {
        let mut oob_dos = vec![0u8; DOS_HEADER_LEN];
        oob_dos[0..2].copy_from_slice(b"MZ");
        oob_dos[0x3C..0x40].copy_from_slice(&0xFFFFu32.to_le_bytes());
        oob_dos
    }

    fn build_self_aliasing_bomb_pe(entries_per_level: usize) -> Vec<u8> {
        let rsrc_off: usize = 0x400;
        let rsrc_rva: u32 = 0x2000;
        let l2_rel: usize = 0x40;
        let dir_bytes = RESOURCE_DIR_HEADER_LEN + entries_per_level * RESOURCE_DIR_ENTRY_LEN;
        let l3_rel = l2_rel + dir_bytes;
        let de_rel = l3_rel + dir_bytes;
        let vi_rel = de_rel + RESOURCE_DATA_ENTRY_LEN;
        let rsrc_size = vi_rel + VS_VERSIONINFO_MIN_LEN;
        let mut buf = vec![0u8; rsrc_off + rsrc_size];
        write_pe64_headers(&mut buf, rsrc_off, rsrc_rva, rsrc_size);

        // Level 1: RT_VERSION -> Level 2.
        buf[rsrc_off + 14..rsrc_off + 16].copy_from_slice(&1u16.to_le_bytes());
        buf[rsrc_off + 16..rsrc_off + 20].copy_from_slice(&RT_VERSION.to_le_bytes());
        buf[rsrc_off + 20..rsrc_off + 24].copy_from_slice(
            &(RESOURCE_SUBDIR_BIT | u32::try_from(l2_rel).expect("l2_rel")).to_le_bytes(),
        );

        // Level 2: `entries_per_level` subdirs all aliasing the same Level 3 directory.
        let l2 = rsrc_off + l2_rel;
        let count_u16 = u16::try_from(entries_per_level).expect("entries fit u16");
        let l3_ptr = RESOURCE_SUBDIR_BIT | u32::try_from(l3_rel).expect("l3_rel");
        buf[l2 + 14..l2 + 16].copy_from_slice(&count_u16.to_le_bytes());
        for idx in 0..entries_per_level {
            let entry = l2 + RESOURCE_DIR_HEADER_LEN + idx * RESOURCE_DIR_ENTRY_LEN;
            let id = u32::try_from(idx + 1).expect("id");
            buf[entry..entry + 4].copy_from_slice(&id.to_le_bytes());
            buf[entry + 4..entry + 8].copy_from_slice(&l3_ptr.to_le_bytes());
        }

        // Level 3: `entries_per_level` leaves all aliasing one zeroed VS_VERSIONINFO data entry.
        let l3 = rsrc_off + l3_rel;
        let de_rel_u32 = u32::try_from(de_rel).expect("de_rel");
        buf[l3 + 14..l3 + 16].copy_from_slice(&count_u16.to_le_bytes());
        for idx in 0..entries_per_level {
            let entry = l3 + RESOURCE_DIR_HEADER_LEN + idx * RESOURCE_DIR_ENTRY_LEN;
            let lang = u32::try_from(idx + 1).expect("lang");
            buf[entry..entry + 4].copy_from_slice(&lang.to_le_bytes());
            buf[entry + 4..entry + 8].copy_from_slice(&de_rel_u32.to_le_bytes());
        }

        // Data entry pointing to a valid-header but zeroed (0.0.0.0) VS_VERSIONINFO payload.
        let de = rsrc_off + de_rel;
        let vi_rva = rsrc_rva + u32::try_from(vi_rel).expect("vi_rel");
        buf[de..de + 4].copy_from_slice(&vi_rva.to_le_bytes());
        buf[de + 4..de + 8].copy_from_slice(
            &u32::try_from(VS_VERSIONINFO_MIN_LEN)
                .expect("len")
                .to_le_bytes(),
        );

        let vi = rsrc_off + vi_rel;
        buf[vi..vi + 2].copy_from_slice(
            &u16::try_from(VS_VERSIONINFO_MIN_LEN)
                .expect("u16")
                .to_le_bytes(),
        );
        buf[vi + 2..vi + 4].copy_from_slice(
            &u16::try_from(VS_FIXEDFILEINFO_LEN)
                .expect("u16")
                .to_le_bytes(),
        );
        buf[vi + 6..vi + 38].copy_from_slice(&VS_VERSION_INFO_KEY_UTF16LE);
        buf[vi + VS_FIXEDFILEINFO_OFFSET..vi + VS_FIXEDFILEINFO_OFFSET + 4]
            .copy_from_slice(&VS_FFI_SIGNATURE.to_le_bytes());
        buf
    }

    #[rstest]
    #[case::empty(Vec::new())]
    #[case::shell(b"#!/bin/sh\necho 'Google Chrome 136.0.7103.92'\n".to_vec())]
    #[case::elf(b"\x7fELF\x02\x01\x01\x00".to_vec())]
    #[case::short_mz(b"MZ\x90\x00".to_vec())]
    #[case::bad_pe_sig(vec![b'M', b'Z', 0, 0])]
    #[case::oob_dos(build_oob_dos_header())]
    #[case::zeroed_version(build_pe64_with_version_info(52, VS_FFI_SIGNATURE, (0, 0, 0, 0), (0, 0, 0, 0)))]
    #[case::corrupt_ffi_signature(build_pe64_with_version_info(52, 0xDEAD_BEEF, (136, 0, 7103, 92), (136, 0, 7103, 92)))]
    #[case::short_value_length(build_pe64_with_version_info(51, VS_FFI_SIGNATURE, (136, 0, 7103, 92), (136, 0, 7103, 92)))]
    fn non_pe_and_malformed_inputs_return_none_without_panicking(#[case] bytes: Vec<u8>) {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("fixture.exe");
        std::fs::write(&path, bytes).expect("write fixture");
        assert_eq!(read_pe_file_version(&path), None);
    }

    #[test]
    fn self_aliasing_resource_tree_bomb_fails_closed_fast() {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("bomb_4096x4096.exe");
        std::fs::write(&path, build_self_aliasing_bomb_pe(MAX_RESOURCE_ENTRIES))
            .expect("write bomb fixture");

        let started = Instant::now();
        let version = read_pe_file_version(&path);
        let elapsed = started.elapsed();

        assert_eq!(version, None);
        assert!(
            elapsed < Duration::from_secs(1),
            "4096x4096 self-aliasing PE bomb must fail closed within 1s, took {elapsed:?}"
        );
    }
}
