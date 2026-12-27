//! Shared Compound File Binary (MS-CFB / OLE2) signature and `O(N)` preflight
//! validator guarding `cfb 0.17.0` against FAT, `MiniFAT`, DIFAT, and
//! directory-tree cycles (including rho/lasso cycles) and out-of-bounds sector
//! references before opening `.msg`, `.xls`, `.doc`, or OLE-wrapped `.docx`
//! containers (spec #4755, #4854, #4855, #4858).

use crate::bounded_io::{limit_exceeded_error, unreadable_document_error};
use crate::convert_error::ConvertError;

/// Also identifies password-encrypted OOXML wrapped in an OLE2 container.
pub(crate) const CFB_MAGIC: &[u8; 8] = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1";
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

/// Maximum FAT / `MiniFAT` table entries scanned in one preflight pass (4M
/// entries corresponds to >= 2 GiB of v3 sectors and bounds adversarial header
/// claims).
const MAX_TABLE_ENTRIES: usize = 4 * 1024 * 1024;

/// Maximum raw directory-table slots allocated during preflight before
/// reachable-entry DFS.
const MAX_RAW_DIR_SLOTS: usize = 65_536;

/// Validation strictness applied during [`preflight_cfb`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CfbValidationMode {
    /// Strict validation used by Outlook `.msg`: enforces declared header
    /// DIFAT/MiniFAT counts, permits `END_OF_CHAIN` padding in DIFAT slots,
    /// and rejects invalid special sector markers or out-of-range pointers in
    /// FAT and `MiniFAT` tables on the first offending sector.
    Strict,
    /// Mirrors `cfb 0.17.0` Permissive header/DIFAT parsing (stopping header
    /// DIFAT at `FREE_SECTOR`, rejecting special sector IDs in DIFAT, and
    /// trimming trailing `0`s past `num_fat_sectors`) while still rejecting
    /// DIFAT, FAT, `MiniFAT`, and directory-tree cycles for `.xls` and `.doc`.
    CfbPermissive,
}

/// Explicit per-format policy passed to [`preflight_cfb`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CfbPreflightPolicy {
    /// Maximum reachable directory entries permitted during directory-tree DFS.
    pub(crate) max_dir_entries: usize,
    /// Header/DIFAT/table validation mode.
    pub(crate) mode: CfbValidationMode,
}

impl CfbPreflightPolicy {
    /// Strict MS-CFB preflight policy (used by Outlook `.msg`).
    pub(crate) const fn strict(max_dir_entries: usize) -> Self {
        Self {
            max_dir_entries,
            mode: CfbValidationMode::Strict,
        }
    }

    /// `cfb 0.17.0`-aligned permissive preflight policy (used by `.xls`/`.doc`).
    pub(crate) const fn cfb_permissive(max_dir_entries: usize) -> Self {
        Self {
            max_dir_entries,
            mode: CfbValidationMode::CfbPermissive,
        }
    }
}

struct CfbHeaderInfo {
    sector_size: usize,
    total_sectors: usize,
    num_fat_sectors: usize,
    first_dir_sector: u32,
    first_minifat_sector: u32,
    num_minifat_sectors: usize,
    first_difat_sector: u32,
    num_difat_sectors: usize,
}

/// Validates MS-CFB header geometry, DIFAT/FAT/`MiniFAT` acyclicity (including
/// rho/lasso cycles `A -> B -> C -> B` that `cfb 0.17.0` does not catch), and
/// directory-tree bounds/acyclicity before opening `bytes` with `cfb`.
pub(crate) fn preflight_cfb(bytes: &[u8], policy: CfbPreflightPolicy) -> Result<(), ConvertError> {
    let header = parse_cfb_header(bytes, policy.mode)?;
    let fat_sectors = collect_fat_sectors(bytes, &header, policy.mode)?;
    let fat = read_fat_table(bytes, &header, &fat_sectors)?;
    verify_acyclic_table(&fat, header.total_sectors, "FAT", policy.mode)?;

    let dir_sectors = walk_sector_chain(
        header.first_dir_sector,
        &fat,
        header.total_sectors,
        "directory",
        policy.mode,
    )?;
    verify_directory_tree(bytes, &header, &dir_sectors, policy.max_dir_entries)?;

    let has_minifat = match policy.mode {
        CfbValidationMode::Strict => header.first_minifat_sector != END_OF_CHAIN,
        CfbValidationMode::CfbPermissive => {
            header.first_minifat_sector != END_OF_CHAIN
                && header.first_minifat_sector != FREE_SECTOR
        }
    };
    if has_minifat {
        let minifat_sectors = walk_sector_chain(
            header.first_minifat_sector,
            &fat,
            header.total_sectors,
            "MiniFAT",
            policy.mode,
        )?;
        let minifat = read_fat_table(bytes, &header, &minifat_sectors)?;
        verify_acyclic_table(&minifat, minifat.len(), "MiniFAT", policy.mode)?;
        if policy.mode == CfbValidationMode::Strict && header.num_minifat_sectors == 0 {
            return Err(unreadable_document_error(
                "CFB header declares 0 MiniFAT sectors but has a non-empty MiniFAT chain"
                    .to_owned(),
            ));
        }
    }

    Ok(())
}

fn parse_cfb_header(bytes: &[u8], mode: CfbValidationMode) -> Result<CfbHeaderInfo, ConvertError> {
    if bytes.len() < CFB_HEADER_LEN {
        return Err(unreadable_document_error(
            "CFB file is smaller than the 512-byte header".to_owned(),
        ));
    }
    if !bytes.starts_with(CFB_MAGIC) {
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
    let num_fat_sectors = usize::try_from(read_u32_le(bytes, 44)).unwrap_or(usize::MAX);
    let num_minifat_sectors = usize::try_from(read_u32_le(bytes, 64)).unwrap_or(usize::MAX);
    let num_difat_sectors = usize::try_from(read_u32_le(bytes, 72)).unwrap_or(usize::MAX);

    if mode == CfbValidationMode::CfbPermissive {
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
    }

    Ok(CfbHeaderInfo {
        sector_size,
        total_sectors,
        num_fat_sectors,
        first_dir_sector: read_u32_le(bytes, 48),
        first_minifat_sector: read_u32_le(bytes, 60),
        num_minifat_sectors,
        first_difat_sector: read_u32_le(bytes, 68),
        num_difat_sectors,
    })
}

fn collect_fat_sectors(
    bytes: &[u8],
    header: &CfbHeaderInfo,
    mode: CfbValidationMode,
) -> Result<Vec<usize>, ConvertError> {
    match mode {
        CfbValidationMode::Strict => collect_fat_sectors_strict(bytes, header),
        CfbValidationMode::CfbPermissive => collect_fat_sectors_permissive(bytes, header),
    }
}

fn collect_fat_sectors_strict(
    bytes: &[u8],
    header: &CfbHeaderInfo,
) -> Result<Vec<usize>, ConvertError> {
    let mut fat_sectors = Vec::new();
    let mut seen_fat = vec![false; header.total_sectors];
    for i in 0..CFB_HEADER_DIFAT_COUNT {
        let sector = read_u32_le(bytes, 76 + i * 4);
        if sector == FREE_SECTOR || sector == END_OF_CHAIN {
            continue;
        }
        push_unique_sector(
            sector,
            header.total_sectors,
            &mut seen_fat,
            &mut fat_sectors,
            "header DIFAT",
        )?;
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
        if steps > header.num_difat_sectors {
            return Err(unreadable_document_error(
                "CFB DIFAT chain exceeds declared DIFAT sector count".to_owned(),
            ));
        }

        let slice = sector_slice(bytes, header.sector_size, idx)?;
        for slot in 0..entries_per_difat {
            let fat_sec = read_u32_le(slice, slot * 4);
            if fat_sec != FREE_SECTOR && fat_sec != END_OF_CHAIN {
                push_unique_sector(
                    fat_sec,
                    header.total_sectors,
                    &mut seen_fat,
                    &mut fat_sectors,
                    "DIFAT entry",
                )?;
            }
        }
        current = read_u32_le(slice, entries_per_difat * 4);
    }

    Ok(fat_sectors)
}

fn collect_fat_sectors_permissive(
    bytes: &[u8],
    header: &CfbHeaderInfo,
) -> Result<Vec<usize>, ConvertError> {
    // Mirror `cfb 0.17.0` header parsing: stop at the first `FREE_SECTOR` and
    // reject any special sector ID (> `MAX_REGULAR_SECTOR`) in the initial
    // 109-entry array.
    let mut difat = vec![FREE_SECTOR; CFB_HEADER_DIFAT_COUNT];
    for (i, slot) in difat.iter_mut().enumerate() {
        let sid = read_u32_le(bytes, 76 + i * 4);
        if sid == FREE_SECTOR {
            break;
        }
        if sid > MAX_REGULAR_SECTOR {
            return Err(unreadable_document_error(format!(
                "OLE2/CFB header DIFAT has invalid sector id 0x{sid:08X}"
            )));
        }
        *slot = sid;
    }

    let entries_per_difat = (header.sector_size / 4).saturating_sub(1);
    let mut seen_difat = vec![false; header.total_sectors];
    let mut cur = header.first_difat_sector;
    let mut visited_difat = 0usize;

    while cur != END_OF_CHAIN && cur != FREE_SECTOR {
        visited_difat += 1;
        if visited_difat > header.total_sectors {
            return Err(unreadable_document_error(
                "OLE2/CFB DIFAT chain exceeded container sector count".to_owned(),
            ));
        }
        let idx = validate_sector_id(cur, header.total_sectors, "DIFAT")?;
        if seen_difat[idx] {
            return Err(unreadable_document_error(format!(
                "OLE2/CFB DIFAT chain contains a cycle at sector {cur}"
            )));
        }
        seen_difat[idx] = true;

        let sector = sector_slice(bytes, header.sector_size, idx)?;
        for i in 0..entries_per_difat {
            let sid = read_u32_le(sector, i * 4);
            if sid != FREE_SECTOR && sid > MAX_REGULAR_SECTOR {
                return Err(unreadable_document_error(format!(
                    "OLE2/CFB DIFAT sector has invalid sector id 0x{sid:08X}"
                )));
            }
            difat.push(sid);
        }
        cur = read_u32_le(sector, entries_per_difat * 4);
    }

    // Mirror `cfb 0.17.0` Permissive trimming: strip trailing 0s only from
    // DIFAT sectors beyond `num_fat_sectors`, then strip trailing `FREE_SECTOR`.
    while difat.len() > CFB_HEADER_DIFAT_COUNT
        && difat.len() > header.num_fat_sectors
        && difat.last() == Some(&0)
    {
        difat.pop();
    }
    while difat.last() == Some(&FREE_SECTOR) {
        difat.pop();
    }

    let mut fat_sectors = Vec::with_capacity(difat.len().min(header.total_sectors));
    let mut seen_fat = vec![false; header.total_sectors];
    for sid in difat {
        push_unique_sector(
            sid,
            header.total_sectors,
            &mut seen_fat,
            &mut fat_sectors,
            "FAT",
        )?;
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
    header: &CfbHeaderInfo,
    table_sectors: &[usize],
) -> Result<Vec<u32>, ConvertError> {
    let per_sector = header.sector_size / 4;
    let total_entries = table_sectors.len().checked_mul(per_sector).ok_or_else(|| {
        unreadable_document_error("CFB allocation table size overflow".to_owned())
    })?;
    if total_entries > MAX_TABLE_ENTRIES {
        return Err(limit_exceeded_error(format!(
            "CFB allocation table entries ({total_entries}) exceeded safety cap ({MAX_TABLE_ENTRIES})"
        )));
    }

    let mut table = Vec::with_capacity(total_entries);
    for &idx in table_sectors {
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
/// Under [`CfbValidationMode::Strict`], also refuses invalid special markers
/// and out-of-range sector pointers on the first offending sector.
fn verify_acyclic_table(
    table: &[u32],
    max_target_exclusive: usize,
    label: &str,
    mode: CfbValidationMode,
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
            match state[current] {
                1 => {
                    return Err(unreadable_document_error(format!(
                        "CFB {label} contains a sector cycle at index {current}"
                    )));
                }
                2 => break,
                _ => {
                    state[current] = 1;
                    path.push(current);
                }
            }

            let next = table[current];
            match mode {
                CfbValidationMode::Strict => {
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
                        return Err(unreadable_document_error(format!(
                            "CFB {label} entry {current} points out of bounds to sector {next}"
                        )));
                    }
                    current = next_idx;
                }
                CfbValidationMode::CfbPermissive => {
                    if next > MAX_REGULAR_SECTOR {
                        break;
                    }
                    let next_idx = usize::try_from(next).unwrap_or(usize::MAX);
                    if next_idx >= table.len() {
                        break;
                    }
                    current = next_idx;
                }
            }
        }
        for &node in &path {
            state[node] = 2;
        }
    }
    Ok(())
}

fn walk_sector_chain(
    start: u32,
    fat: &[u32],
    total_sectors: usize,
    label: &str,
    mode: CfbValidationMode,
) -> Result<Vec<usize>, ConvertError> {
    let mut chain = Vec::new();
    let mut current = start;
    while current != END_OF_CHAIN && (mode == CfbValidationMode::Strict || current != FREE_SECTOR) {
        let idx = validate_sector_id(current, total_sectors, label)?;
        if mode == CfbValidationMode::Strict && idx >= fat.len() {
            return Err(unreadable_document_error(format!(
                "CFB {label} sector {current} exceeds FAT table length ({})",
                fat.len()
            )));
        }
        chain.push(idx);
        if chain.len() > total_sectors {
            return Err(unreadable_document_error(format!(
                "CFB {label} chain exceeded total sector count"
            )));
        }
        current = fat.get(idx).copied().unwrap_or(END_OF_CHAIN);
    }
    Ok(chain)
}

fn verify_directory_tree(
    bytes: &[u8],
    header: &CfbHeaderInfo,
    dir_sectors: &[usize],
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
    let raw_slot_cap = max_entries.max(MAX_RAW_DIR_SLOTS);
    if total_dir_entries > raw_slot_cap {
        return Err(limit_exceeded_error(format!(
            "CFB directory entry count ({total_dir_entries}) exceeded limit ({raw_slot_cap})"
        )));
    }

    let mut nodes = Vec::with_capacity(total_dir_entries);
    for &idx in dir_sectors {
        let slice = sector_slice(bytes, header.sector_size, idx)?;
        for entry in slice.as_chunks::<CFB_DIR_ENTRY_LEN>().0 {
            let left = read_u32_le(entry, 68);
            let right = read_u32_le(entry, 72);
            let child = read_u32_le(entry, 76);
            nodes.push((left, right, child));
        }
    }

    // Walk reachable tree from Root Entry (ID 0), rejecting cycles and
    // enforcing `max_entries`.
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

fn push_unique_sector(
    sector: u32,
    total_sectors: usize,
    seen: &mut [bool],
    out: &mut Vec<usize>,
    context: &str,
) -> Result<(), ConvertError> {
    let idx = validate_sector_id(sector, total_sectors, context)?;
    if seen[idx] {
        return Err(unreadable_document_error(format!(
            "CFB {context} lists duplicate sector {sector}"
        )));
    }
    seen[idx] = true;
    out.push(idx);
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
