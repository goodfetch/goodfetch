//! Strict `O(N)` MS-CFB (OLE2) container preflight validator guarding
//! `cfb 0.17.0` against FAT, `MiniFAT`, DIFAT, and directory-tree cycles
//! (including rho/lasso-shaped cycles) before opening `.xls` streams
//! (spec #4755, #4855).

use crate::bounded_io::{limit_exceeded_error, unreadable_document_error};
use crate::convert_error::ConvertError;

const CFB_MAGIC: &[u8; 8] = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1";
const MAX_REG_SECT: u32 = 0xFFFF_FFFA;
const DIFSECT: u32 = 0xFFFF_FFFC;
const FATSECT: u32 = 0xFFFF_FFFD;
const ENDOFCHAIN: u32 = 0xFFFF_FFFE;
const FREESECT: u32 = 0xFFFF_FFFF;
const NOSTREAM: u32 = 0xFFFF_FFFF;
const MAX_DIR_ENTRIES: usize = 65_536;

/// Validates an MS-CFB container in `O(N)` time, rejecting malformed headers,
/// DIFAT cycles, FAT cycles, `MiniFAT` cycles, and directory-tree cycles.
pub(super) fn preflight_cfb(bytes: &[u8]) -> Result<(), ConvertError> {
    if bytes.len() < 512 || !bytes.starts_with(CFB_MAGIC) {
        return Err(unreadable_document_error(
            "invalid OLE2/CFB header or magic bytes".to_owned(),
        ));
    }

    let major_version = read_u16(bytes, 26)?;
    let byte_order = read_u16(bytes, 28)?;
    let sector_shift = read_u16(bytes, 30)?;
    let mini_sector_shift = read_u16(bytes, 32)?;
    if byte_order != 0xFFFE {
        return Err(unreadable_document_error(
            "invalid OLE2/CFB byte order marker".to_owned(),
        ));
    }
    let sector_size: usize = match (major_version, sector_shift) {
        (3, 9) => 512,
        (4, 12) => 4096,
        _ => {
            return Err(unreadable_document_error(format!(
                "unsupported OLE2/CFB version {major_version} (sector shift {sector_shift})"
            )));
        }
    };
    if mini_sector_shift != 6 {
        return Err(unreadable_document_error(format!(
            "unsupported OLE2/CFB mini-sector shift {mini_sector_shift}"
        )));
    }
    if bytes.len() < sector_size {
        return Err(unreadable_document_error(
            "truncated OLE2/CFB header sector".to_owned(),
        ));
    }

    let total_sectors = (bytes.len() - sector_size) / sector_size;
    let num_fat_sectors = usize::try_from(read_u32(bytes, 44)?).unwrap_or(usize::MAX);
    let first_dir_sector = read_u32(bytes, 48)?;
    let first_minifat_sector = read_u32(bytes, 60)?;
    let num_minifat_sectors = usize::try_from(read_u32(bytes, 64)?).unwrap_or(usize::MAX);
    let first_difat_sector = read_u32(bytes, 68)?;
    let num_difat_sectors = usize::try_from(read_u32(bytes, 72)?).unwrap_or(usize::MAX);

    if num_fat_sectors == 0 || num_fat_sectors > total_sectors {
        return Err(unreadable_document_error(
            "OLE2/CFB FAT sector count is invalid or exceeds container size".to_owned(),
        ));
    }
    if num_difat_sectors > total_sectors || num_minifat_sectors > total_sectors {
        return Err(unreadable_document_error(
            "OLE2/CFB DIFAT or MiniFAT sector count exceeds container size".to_owned(),
        ));
    }

    let fat_sectors = collect_fat_sectors(
        bytes,
        sector_size,
        total_sectors,
        num_fat_sectors,
        first_difat_sector,
    )?;

    let fat = read_fat_table(bytes, sector_size, &fat_sectors)?;
    check_table_acyclic(&fat, "FAT")?;

    let minifat = read_chain_u32_table(
        bytes,
        sector_size,
        total_sectors,
        &fat,
        first_minifat_sector,
        "MiniFAT",
    )?;
    check_table_acyclic(&minifat, "MiniFAT")?;

    validate_directory_tree(bytes, sector_size, total_sectors, &fat, first_dir_sector)?;
    Ok(())
}

fn collect_fat_sectors(
    bytes: &[u8],
    sector_size: usize,
    total_sectors: usize,
    num_fat_sectors: usize,
    first_difat_sector: u32,
) -> Result<Vec<usize>, ConvertError> {
    const HEADER_DIFAT_ENTRIES: usize = 109;

    // Mirror cfb 0.17.0 header parsing: stop at the first FREESECT and reject
    // any special sector id (> MAX_REG_SECT) in the initial 109-entry array.
    let mut difat = vec![FREESECT; HEADER_DIFAT_ENTRIES];
    for (i, slot) in difat.iter_mut().enumerate() {
        let sid = read_u32(bytes, 76 + i * 4)?;
        if sid == FREESECT {
            break;
        }
        if sid > MAX_REG_SECT {
            return Err(unreadable_document_error(format!(
                "OLE2/CFB header DIFAT has invalid sector id 0x{sid:08X}"
            )));
        }
        *slot = sid;
    }

    let entries_per_difat = (sector_size / 4).saturating_sub(1);
    let mut seen_difat = vec![false; total_sectors];
    let mut cur = first_difat_sector;
    let mut visited_difat = 0_usize;

    while cur != ENDOFCHAIN && cur != FREESECT {
        visited_difat += 1;
        if visited_difat > total_sectors {
            return Err(unreadable_document_error(
                "OLE2/CFB DIFAT chain exceeded container sector count".to_owned(),
            ));
        }
        let idx = checked_sector_index(cur, total_sectors, "DIFAT")?;
        if seen_difat[idx] {
            return Err(unreadable_document_error(
                "OLE2/CFB DIFAT chain contains a cycle".to_owned(),
            ));
        }
        seen_difat[idx] = true;

        let sector = sector_slice(bytes, sector_size, idx)?;
        for i in 0..entries_per_difat {
            let sid = read_u32(sector, i * 4)?;
            if sid != FREESECT && sid > MAX_REG_SECT {
                return Err(unreadable_document_error(format!(
                    "OLE2/CFB DIFAT sector has invalid sector id 0x{sid:08X}"
                )));
            }
            difat.push(sid);
        }
        cur = read_u32(sector, entries_per_difat * 4)?;
    }

    // Mirror cfb 0.17.0 Permissive trimming: strip trailing 0s only from DIFAT
    // sectors beyond num_fat_sectors, then strip trailing FREESECT padding.
    while difat.len() > HEADER_DIFAT_ENTRIES
        && difat.len() > num_fat_sectors
        && difat.last() == Some(&0)
    {
        difat.pop();
    }
    while difat.last() == Some(&FREESECT) {
        difat.pop();
    }

    let mut fat_sectors = Vec::with_capacity(difat.len().min(total_sectors));
    let mut seen_fat = vec![false; total_sectors];
    for sid in difat {
        push_unique_sector(sid, total_sectors, &mut seen_fat, &mut fat_sectors, "FAT")?;
    }

    if fat_sectors.is_empty() {
        return Err(unreadable_document_error(
            "OLE2/CFB container declares no readable FAT sectors".to_owned(),
        ));
    }
    Ok(fat_sectors)
}

fn read_fat_table(
    bytes: &[u8],
    sector_size: usize,
    fat_sectors: &[usize],
) -> Result<Vec<u32>, ConvertError> {
    let per_sector = sector_size / 4;
    let mut fat = Vec::with_capacity(fat_sectors.len().saturating_mul(per_sector));
    for &idx in fat_sectors {
        let sector = sector_slice(bytes, sector_size, idx)?;
        for chunk in sector.as_chunks::<4>().0 {
            fat.push(u32::from_le_bytes(*chunk));
        }
    }
    Ok(fat)
}

fn read_chain_u32_table(
    bytes: &[u8],
    sector_size: usize,
    total_sectors: usize,
    fat: &[u32],
    start: u32,
    label: &str,
) -> Result<Vec<u32>, ConvertError> {
    let mut table = Vec::new();
    let mut cur = start;
    let mut steps = 0_usize;

    while cur != ENDOFCHAIN && cur != FREESECT {
        steps += 1;
        if steps > total_sectors {
            return Err(unreadable_document_error(format!(
                "OLE2/CFB {label} chain exceeded container sector count"
            )));
        }
        let idx = checked_sector_index(cur, total_sectors, label)?;
        let sector = sector_slice(bytes, sector_size, idx)?;
        for chunk in sector.as_chunks::<4>().0 {
            table.push(u32::from_le_bytes(*chunk));
        }
        cur = fat.get(idx).copied().unwrap_or(ENDOFCHAIN);
    }

    Ok(table)
}

/// Three-color (`0 = unvisited`, `1 = active path`, `2 = verified acyclic`)
/// `O(N)` cycle detector over a FAT or `MiniFAT` next-sector array.
fn check_table_acyclic(table: &[u32], label: &str) -> Result<(), ConvertError> {
    let mut color = vec![0_u8; table.len()];
    let mut path = Vec::new();

    for start in 0..table.len() {
        if color[start] != 0 {
            continue;
        }
        let mut cur = start;
        loop {
            match color[cur] {
                1 => {
                    return Err(unreadable_document_error(format!(
                        "OLE2/CFB {label} contains a sector chain cycle"
                    )));
                }
                2 => break,
                _ => {
                    color[cur] = 1;
                    path.push(cur);
                }
            }
            let next = table[cur];
            if matches!(next, ENDOFCHAIN | FREESECT | FATSECT | DIFSECT) || next > MAX_REG_SECT {
                break;
            }
            let Ok(next_idx) = usize::try_from(next) else {
                break;
            };
            if next_idx >= table.len() {
                break;
            }
            cur = next_idx;
        }
        for node in path.drain(..) {
            color[node] = 2;
        }
    }

    Ok(())
}

fn validate_directory_tree(
    bytes: &[u8],
    sector_size: usize,
    total_sectors: usize,
    fat: &[u32],
    first_dir_sector: u32,
) -> Result<(), ConvertError> {
    let mut dir_bytes = Vec::new();
    let mut cur = first_dir_sector;
    let mut steps = 0_usize;

    while cur != ENDOFCHAIN && cur != FREESECT {
        steps += 1;
        if steps > total_sectors {
            return Err(unreadable_document_error(
                "OLE2/CFB directory chain exceeded container sector count".to_owned(),
            ));
        }
        let idx = checked_sector_index(cur, total_sectors, "directory")?;
        let sector = sector_slice(bytes, sector_size, idx)?;
        if (dir_bytes.len() + sector.len()) / 128 > MAX_DIR_ENTRIES {
            return Err(limit_exceeded_error(format!(
                "OLE2/CFB directory entry count exceeded limit ({MAX_DIR_ENTRIES})"
            )));
        }
        dir_bytes.extend_from_slice(sector);
        cur = fat.get(idx).copied().unwrap_or(ENDOFCHAIN);
    }

    let entry_count = dir_bytes.len() / 128;
    if entry_count == 0 {
        return Err(unreadable_document_error(
            "OLE2/CFB container has an empty directory stream".to_owned(),
        ));
    }

    let mut visited = vec![false; entry_count];
    let mut stack = vec![0_usize];
    while let Some(idx) = stack.pop() {
        if visited[idx] {
            return Err(unreadable_document_error(
                "OLE2/CFB directory tree contains a cycle or shared node".to_owned(),
            ));
        }
        visited[idx] = true;
        let base = idx * 128;
        for field_off in [68_usize, 72, 76] {
            let link = read_u32(&dir_bytes, base + field_off)?;
            if link == NOSTREAM {
                continue;
            }
            let child_idx = usize::try_from(link).map_err(|_| {
                unreadable_document_error("OLE2/CFB directory link overflow".to_owned())
            })?;
            if child_idx >= entry_count {
                return Err(unreadable_document_error(format!(
                    "OLE2/CFB directory link {child_idx} is out of bounds ({entry_count} entries)"
                )));
            }
            stack.push(child_idx);
        }
    }

    Ok(())
}

fn push_unique_sector(
    sid: u32,
    total_sectors: usize,
    seen: &mut [bool],
    out: &mut Vec<usize>,
    label: &str,
) -> Result<(), ConvertError> {
    let idx = checked_sector_index(sid, total_sectors, label)?;
    if seen[idx] {
        return Err(unreadable_document_error(format!(
            "OLE2/CFB {label} references duplicate sector {idx}"
        )));
    }
    seen[idx] = true;
    out.push(idx);
    Ok(())
}

fn checked_sector_index(
    sid: u32,
    total_sectors: usize,
    label: &str,
) -> Result<usize, ConvertError> {
    if sid > MAX_REG_SECT {
        return Err(unreadable_document_error(format!(
            "OLE2/CFB {label} has invalid sector id 0x{sid:08X}"
        )));
    }
    let idx = usize::try_from(sid)
        .map_err(|_| unreadable_document_error(format!("OLE2/CFB {label} sector id overflow")))?;
    if idx >= total_sectors {
        return Err(unreadable_document_error(format!(
            "OLE2/CFB {label} sector {idx} is out of bounds ({total_sectors} sectors)"
        )));
    }
    Ok(idx)
}

fn sector_slice(bytes: &[u8], sector_size: usize, idx: usize) -> Result<&[u8], ConvertError> {
    let start = idx
        .checked_add(1)
        .and_then(|n| n.checked_mul(sector_size))
        .ok_or_else(|| unreadable_document_error("OLE2/CFB sector offset overflow".to_owned()))?;
    let end = start
        .checked_add(sector_size)
        .ok_or_else(|| unreadable_document_error("OLE2/CFB sector end overflow".to_owned()))?;
    bytes
        .get(start..end)
        .ok_or_else(|| unreadable_document_error("truncated OLE2/CFB sector".to_owned()))
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, ConvertError> {
    let slice = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| unreadable_document_error("truncated OLE2/CFB u16 field".to_owned()))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, ConvertError> {
    let slice = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| unreadable_document_error("truncated OLE2/CFB u32 field".to_owned()))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}
