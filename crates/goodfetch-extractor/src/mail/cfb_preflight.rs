//! Strict `O(N)` Compound File Binary (MS-CFB) preflight validator protecting
//! `.msg` parsing against FAT/DIFAT/MiniFAT lasso cycles, out-of-bounds sector
//! references, and cyclic or oversized directory trees before `cfb::CompoundFile`
//! opens the buffer (spec #4755, #4858).

use crate::bounded_io::{limit_exceeded_error, unreadable_document_error};
use crate::convert_error::ConvertError;

const CFB_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
const CFB_HEADER_LEN: usize = 512;
const CFB_DIR_ENTRY_LEN: usize = 128;
const CFB_BYTE_ORDER_LE: u16 = 0xFFFE;
const CFB_MINI_SECTOR_SHIFT: u16 = 6;
const CFB_HEADER_DIFAT_COUNT: usize = 109;

const MAX_REGULAR_SECTOR: u32 = 0xFFFF_FFFA;
const DIFAT_SECTOR: u32 = 0xFFFF_FFFC;
const FAT_SECTOR: u32 = 0xFFFF_FFFD;
const END_OF_CHAIN: u32 = 0xFFFF_FFFE;
const FREE_SECTOR: u32 = 0xFFFF_FFFF;
const NO_STREAM: u32 = 0xFFFF_FFFF;

/// Maximum FAT / `MiniFAT` table entries scanned in one preflight pass (4M entries
/// corresponds to >= 2 GiB of v3 sectors and bounds adversarial header claims).
const MAX_TABLE_ENTRIES: usize = 4 * 1024 * 1024;

struct CfbHeaderInfo {
    sector_size: usize,
    total_sectors: usize,
    first_dir_sector: u32,
    first_minifat_sector: u32,
    num_minifat_sectors: u32,
    first_difat_sector: u32,
    num_difat_sectors: u32,
}

/// Validates CFB header geometry, DIFAT/FAT/MiniFAT acyclicity (including
/// rho/lasso cycles `A -> B -> C -> B` that `cfb 0.17.0` does not catch), and
/// directory-tree bounds before handing `bytes` to `cfb::CompoundFile`.
pub(super) fn preflight_cfb(bytes: &[u8], max_entries: usize) -> Result<(), ConvertError> {
    let header = parse_cfb_header(bytes)?;
    let fat_sectors = collect_fat_sectors(bytes, &header)?;
    let fat = read_fat_table(bytes, &header, &fat_sectors)?;
    verify_acyclic_table(&fat, header.total_sectors, "FAT")?;

    let dir_sectors = walk_validated_chain(header.first_dir_sector, &fat, header.total_sectors)?;
    verify_directory_tree(bytes, &header, &dir_sectors, max_entries)?;

    if header.first_minifat_sector != END_OF_CHAIN {
        let minifat_sectors =
            walk_validated_chain(header.first_minifat_sector, &fat, header.total_sectors)?;
        let minifat = read_fat_table(bytes, &header, &minifat_sectors)?;
        verify_acyclic_table(&minifat, minifat.len(), "MiniFAT")?;
        if header.num_minifat_sectors == 0 {
            return Err(unreadable_document_error(
                "CFB header declares 0 MiniFAT sectors but has a non-empty MiniFAT chain"
                    .to_owned(),
            ));
        }
    }

    Ok(())
}

fn parse_cfb_header(bytes: &[u8]) -> Result<CfbHeaderInfo, ConvertError> {
    if bytes.len() < CFB_HEADER_LEN {
        return Err(unreadable_document_error(
            "CFB file is smaller than the 512-byte header".to_owned(),
        ));
    }
    if bytes[..8] != CFB_MAGIC {
        return Err(unreadable_document_error(
            "input does not begin with Compound File Binary magic bytes".to_owned(),
        ));
    }
    let major_version = read_u16_le(bytes, 26);
    let bom = read_u16_le(bytes, 28);
    if bom != CFB_BYTE_ORDER_LE {
        return Err(unreadable_document_error(format!(
            "invalid CFB byte-order mark `0x{bom:04X}`"
        )));
    }
    let sector_shift = read_u16_le(bytes, 30);
    let mini_shift = read_u16_le(bytes, 32);
    if mini_shift != CFB_MINI_SECTOR_SHIFT {
        return Err(unreadable_document_error(format!(
            "unsupported CFB mini-sector shift `{mini_shift}`"
        )));
    }
    let sector_size = match (major_version, sector_shift) {
        (3, 9) => 512usize,
        (4, 12) => 4096usize,
        _ => {
            return Err(unreadable_document_error(format!(
                "unsupported CFB version {major_version} / sector shift {sector_shift}"
            )));
        }
    };
    if bytes.len() < sector_size {
        return Err(unreadable_document_error(
            "CFB file is truncated inside its header sector".to_owned(),
        ));
    }
    let total_sectors = (bytes.len() - sector_size) / sector_size;
    Ok(CfbHeaderInfo {
        sector_size,
        total_sectors,
        first_dir_sector: read_u32_le(bytes, 48),
        first_minifat_sector: read_u32_le(bytes, 60),
        num_minifat_sectors: read_u32_le(bytes, 64),
        first_difat_sector: read_u32_le(bytes, 68),
        num_difat_sectors: read_u32_le(bytes, 72),
    })
}

fn collect_fat_sectors(bytes: &[u8], header: &CfbHeaderInfo) -> Result<Vec<u32>, ConvertError> {
    let mut fat_sectors = Vec::new();
    let mut seen_fat = vec![false; header.total_sectors];
    for i in 0..CFB_HEADER_DIFAT_COUNT {
        let sector = read_u32_le(bytes, 76 + i * 4);
        if sector == FREE_SECTOR || sector == END_OF_CHAIN {
            continue;
        }
        let idx = validate_sector_id(sector, header.total_sectors, "header DIFAT")?;
        if seen_fat[idx] {
            return Err(unreadable_document_error(format!(
                "CFB header DIFAT lists duplicate FAT sector {sector}"
            )));
        }
        seen_fat[idx] = true;
        fat_sectors.push(sector);
    }

    if header.first_difat_sector == END_OF_CHAIN || header.first_difat_sector == FREE_SECTOR {
        return Ok(fat_sectors);
    }

    let entries_per_difat = (header.sector_size / 4).saturating_sub(1);
    let mut visited = vec![false; header.total_sectors];
    let mut current = header.first_difat_sector;
    let mut steps = 0usize;

    while current != END_OF_CHAIN && current != FREE_SECTOR {
        let idx = validate_sector_id(current, header.total_sectors, "DIFAT chain")?;
        if visited[idx] {
            return Err(unreadable_document_error(format!(
                "CFB DIFAT chain contains a cycle at sector {current}"
            )));
        }
        visited[idx] = true;
        steps += 1;
        if steps > usize::try_from(header.num_difat_sectors).unwrap_or(usize::MAX) {
            return Err(unreadable_document_error(
                "CFB DIFAT chain exceeds declared DIFAT sector count".to_owned(),
            ));
        }

        let slice = sector_slice(bytes, header.sector_size, idx)?;
        for slot in 0..entries_per_difat {
            let fat_sec = read_u32_le(slice, slot * 4);
            if fat_sec != FREE_SECTOR && fat_sec != END_OF_CHAIN {
                let fat_idx = validate_sector_id(fat_sec, header.total_sectors, "DIFAT entry")?;
                if seen_fat[fat_idx] {
                    return Err(unreadable_document_error(format!(
                        "CFB DIFAT lists duplicate FAT sector {fat_sec}"
                    )));
                }
                seen_fat[fat_idx] = true;
                fat_sectors.push(fat_sec);
            }
        }
        current = read_u32_le(slice, entries_per_difat * 4);
    }

    Ok(fat_sectors)
}

fn read_fat_table(
    bytes: &[u8],
    header: &CfbHeaderInfo,
    table_sectors: &[u32],
) -> Result<Vec<u32>, ConvertError> {
    let per_sector = header.sector_size / 4;
    let total_entries = table_sectors
        .len()
        .checked_mul(per_sector)
        .ok_or_else(|| unreadable_document_error("CFB FAT table size overflow".to_owned()))?;
    if total_entries > MAX_TABLE_ENTRIES {
        return Err(limit_exceeded_error(format!(
            "CFB allocation table entries ({total_entries}) exceeded safety cap ({MAX_TABLE_ENTRIES})"
        )));
    }

    let mut table = Vec::with_capacity(total_entries);
    for &sector in table_sectors {
        let idx = validate_sector_id(sector, header.total_sectors, "FAT sector")?;
        let slice = sector_slice(bytes, header.sector_size, idx)?;
        for chunk in slice.as_chunks::<4>().0 {
            table.push(u32::from_le_bytes(*chunk));
        }
    }
    Ok(table)
}

/// Strictly `O(N)` 3-color cycle check over a functional allocation table
/// (`state`: `0 = unvisited`, `1 = on active path`, `2 = verified acyclic`).
/// Catches self-loops, pure cycles, and rho/lasso cycles `A -> B -> C -> B`.
fn verify_acyclic_table(
    table: &[u32],
    max_target_exclusive: usize,
    label: &str,
) -> Result<(), ConvertError> {
    let mut state = vec![0u8; table.len()];
    let mut path = Vec::new();

    for start in 0..table.len() {
        if state[start] != 0 {
            continue;
        }
        path.clear();
        let mut current = start;
        loop {
            if state[current] == 1 {
                return Err(unreadable_document_error(format!(
                    "CFB {label} contains a sector cycle at index {current}"
                )));
            }
            if state[current] == 2 {
                break;
            }
            state[current] = 1;
            path.push(current);

            let next = table[current];
            if matches!(next, END_OF_CHAIN | FREE_SECTOR | FAT_SECTOR | DIFAT_SECTOR) {
                break;
            }
            if next > MAX_REGULAR_SECTOR {
                return Err(unreadable_document_error(format!(
                    "CFB {label} contains invalid special sector marker `0x{next:08X}`"
                )));
            }
            let next_idx = usize::try_from(next).unwrap_or(usize::MAX);
            if next_idx >= max_target_exclusive || next_idx >= table.len() {
                // Out-of-bounds FAT pointer on a non-terminal entry.
                return Err(unreadable_document_error(format!(
                    "CFB {label} entry {current} points out of bounds to sector {next}"
                )));
            }
            current = next_idx;
        }
        for &node in &path {
            state[node] = 2;
        }
    }
    Ok(())
}

fn walk_validated_chain(
    start: u32,
    fat: &[u32],
    total_sectors: usize,
) -> Result<Vec<u32>, ConvertError> {
    let mut chain = Vec::new();
    let mut current = start;
    while current != END_OF_CHAIN {
        let idx = validate_sector_id(current, total_sectors, "sector chain")?;
        if idx >= fat.len() {
            return Err(unreadable_document_error(format!(
                "CFB sector {current} exceeds FAT table length ({})",
                fat.len()
            )));
        }
        chain.push(current);
        if chain.len() > total_sectors {
            return Err(unreadable_document_error(
                "CFB sector chain exceeded total sector count".to_owned(),
            ));
        }
        current = fat[idx];
    }
    Ok(chain)
}

fn verify_directory_tree(
    bytes: &[u8],
    header: &CfbHeaderInfo,
    dir_sectors: &[u32],
    max_entries: usize,
) -> Result<(), ConvertError> {
    let entries_per_sector = header.sector_size / CFB_DIR_ENTRY_LEN;
    let total_dir_entries = dir_sectors
        .len()
        .checked_mul(entries_per_sector)
        .ok_or_else(|| {
            unreadable_document_error("CFB directory entry count overflow".to_owned())
        })?;
    if total_dir_entries == 0 {
        return Err(unreadable_document_error(
            "CFB archive contains no directory entries".to_owned(),
        ));
    }

    // Collect (left, right, child) pointers for every directory entry.
    let mut nodes = Vec::with_capacity(total_dir_entries.min(max_entries.saturating_add(16)));
    for &sector in dir_sectors {
        let idx = validate_sector_id(sector, header.total_sectors, "directory sector")?;
        let slice = sector_slice(bytes, header.sector_size, idx)?;
        for entry in slice.as_chunks::<CFB_DIR_ENTRY_LEN>().0 {
            let left = read_u32_le(entry, 68);
            let right = read_u32_le(entry, 72);
            let child = read_u32_le(entry, 76);
            nodes.push((left, right, child));
        }
    }

    // Walk reachable tree from Root Entry (ID 0), rejecting cycles and enforcing `max_entries`.
    let mut visited = vec![false; nodes.len()];
    let mut stack = vec![0usize];
    let mut reachable = 0usize;

    while let Some(id) = stack.pop() {
        if id >= nodes.len() {
            return Err(unreadable_document_error(format!(
                "CFB directory entry pointer {id} is out of bounds (len={})",
                nodes.len()
            )));
        }
        if visited[id] {
            return Err(unreadable_document_error(format!(
                "CFB directory tree contains a cycle or shared node at entry {id}"
            )));
        }
        visited[id] = true;
        reachable += 1;
        if reachable > max_entries {
            return Err(limit_exceeded_error(format!(
                "CFB directory entry count ({reachable}) exceeded limit ({max_entries})"
            )));
        }

        let (left, right, child) = nodes[id];
        for next in [left, right, child] {
            if next != NO_STREAM {
                let next_idx = usize::try_from(next).unwrap_or(usize::MAX);
                if next_idx >= nodes.len() {
                    return Err(unreadable_document_error(format!(
                        "CFB directory pointer {next} exceeds directory table size ({})",
                        nodes.len()
                    )));
                }
                stack.push(next_idx);
            }
        }
    }

    Ok(())
}

fn validate_sector_id(
    sector: u32,
    total_sectors: usize,
    context: &str,
) -> Result<usize, ConvertError> {
    if sector > MAX_REGULAR_SECTOR {
        return Err(unreadable_document_error(format!(
            "CFB {context} references reserved sector `0x{sector:08X}`"
        )));
    }
    let idx = usize::try_from(sector).unwrap_or(usize::MAX);
    if idx >= total_sectors {
        return Err(unreadable_document_error(format!(
            "CFB {context} sector {sector} is out of bounds (total sectors: {total_sectors})"
        )));
    }
    Ok(idx)
}

fn sector_slice(
    bytes: &[u8],
    sector_size: usize,
    sector_idx: usize,
) -> Result<&[u8], ConvertError> {
    let start = sector_idx
        .checked_add(1)
        .and_then(|s| s.checked_mul(sector_size))
        .ok_or_else(|| unreadable_document_error("CFB sector offset overflow".to_owned()))?;
    let end = start
        .checked_add(sector_size)
        .ok_or_else(|| unreadable_document_error("CFB sector end overflow".to_owned()))?;
    bytes
        .get(start..end)
        .ok_or_else(|| unreadable_document_error("CFB sector extends past end of file".to_owned()))
}

fn read_u16_le(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}
