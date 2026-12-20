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
    for id_entry in level2 {
        if (id_entry.offset_to_data & RESOURCE_SUBDIR_BIT) == 0 {
            continue;
        }
        let Some(level3) = read_resource_entries(
            file,
            layout.rsrc_base,
            id_entry.offset_to_data & RESOURCE_OFFSET_MASK,
        ) else {
            continue;
        };
        for lang_entry in level3 {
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
    let mut payload = vec![0u8; data_size];
    read_exact_at(file, data_offset, &mut payload)?;
    parse_vs_version_info(&payload)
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
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn non_pe_and_malformed_inputs_return_none_without_panicking() {
        let dir = TempDir::new().expect("tempdir");
        for (name, bytes) in [
            ("empty", b"".as_slice()),
            ("shell", b"#!/bin/sh\necho 'Google Chrome 136.0.7103.92'\n"),
            ("elf", b"\x7fELF\x02\x01\x01\x00"),
            ("short_mz", b"MZ\x90\x00"),
            ("bad_pe_sig", &[b'M', b'Z', 0, 0]),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).expect("write fixture");
            assert_eq!(
                read_pe_file_version(&path),
                None,
                "input `{name}` must return None"
            );
        }

        // Valid DOS header pointing past EOF.
        let mut oob_dos = vec![0u8; 64];
        oob_dos[0..2].copy_from_slice(b"MZ");
        oob_dos[0x3C..0x40].copy_from_slice(&0xFFFFu32.to_le_bytes());
        let oob_path = dir.path().join("oob_dos.exe");
        std::fs::write(&oob_path, oob_dos).expect("write oob dos");
        assert_eq!(read_pe_file_version(&oob_path), None);

        // Zeroed VS_FIXEDFILEINFO version (0.0.0.0) must be rejected.
        let mut zero_vi = vec![0u8; VS_VERSIONINFO_MIN_LEN];
        zero_vi[0..2].copy_from_slice(
            &u16::try_from(VS_VERSIONINFO_MIN_LEN)
                .expect("min len fits u16")
                .to_le_bytes(),
        );
        zero_vi[2..4].copy_from_slice(
            &u16::try_from(VS_FIXEDFILEINFO_LEN)
                .expect("ffi len fits u16")
                .to_le_bytes(),
        );
        zero_vi[6..38].copy_from_slice(&VS_VERSION_INFO_KEY_UTF16LE);
        zero_vi[40..44].copy_from_slice(&VS_FFI_SIGNATURE.to_le_bytes());
        assert_eq!(parse_vs_version_info(&zero_vi), None);

        // Corrupt dwSignature must be rejected.
        let mut bad_sig = zero_vi;
        bad_sig[40..44].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        bad_sig[48..52].copy_from_slice(&0x0088_0000u32.to_le_bytes());
        assert_eq!(parse_vs_version_info(&bad_sig), None);
    }
}
