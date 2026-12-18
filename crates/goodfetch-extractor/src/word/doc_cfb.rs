//! Bounded CFB FAT/MiniFAT cycle preflight, `PlcfBtePapx`/`PapxFkp` paragraph
//! property lookup, and `\x05SummaryInformation` metadata decoding for `.doc`.

use encoding_rs::WINDOWS_1252;

use crate::bounded_io::{ExpansionBudget, checked_capacity, unreadable_document_error};
use crate::convert_error::ConvertError;

use super::render::WordDocumentBuilder;

const CFB_MAGIC: &[u8] = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1";
const CFB_MAX_REGULAR_SECTOR: u32 = 0xFFFF_FFFA;
const CFB_END_OF_CHAIN: u32 = 0xFFFF_FFFE;
const CFB_FREE_SECTOR: u32 = 0xFFFF_FFFF;

const MAX_PAPX_FKP_PAGES: usize = 16_384;
const FKP_PAGE_SIZE: usize = 512;

/// Strictly `O(N)` preflight checking CFB header bounds, DIFAT chain
/// acyclicity, FAT chain acyclicity (including rho-shaped cycles that
/// `cfb 0.17.0`'s `Chain::new` does not reject), and `MiniFAT` acyclicity.
pub(super) fn preflight_cfb_chains(
    bytes: &[u8],
    budget: &ExpansionBudget,
) -> Result<(), ConvertError> {
    if bytes.len() < 512 || !bytes.starts_with(CFB_MAGIC) {
        return Err(unreadable_document_error(
            "input does not begin with a valid CFB/OLE2 signature".to_owned(),
        ));
    }

    let major_version = le_u16(bytes, 26)?;
    let byte_order = le_u16(bytes, 28)?;
    let sector_shift = le_u16(bytes, 30)?;
    if byte_order != 0xFFFE {
        return Err(unreadable_document_error(
            "CFB header has invalid byte-order mark".to_owned(),
        ));
    }
    let sector_len: usize = match (major_version, sector_shift) {
        (3, 9) => 512,
        (4, 12) => 4096,
        _ => {
            return Err(unreadable_document_error(format!(
                "CFB header declares unsupported version {major_version} / sector shift {sector_shift}"
            )));
        }
    };
    if bytes.len() < sector_len {
        return Err(unreadable_document_error(
            "CFB file is shorter than a single sector".to_owned(),
        ));
    }

    let num_sectors = (bytes.len() - sector_len).div_ceil(sector_len);
    let max_prealloc = budget.limits().max_prealloc_bytes;
    let difat = collect_cfb_difat(bytes, sector_len, num_sectors, max_prealloc)?;
    let fat = collect_cfb_fat(bytes, &difat, sector_len, num_sectors, max_prealloc)?;
    verify_acyclic_table(&fat, "CFB FAT")?;
    verify_minifat_acyclic(bytes, &fat, sector_len, num_sectors)?;
    Ok(())
}

fn collect_cfb_difat(
    bytes: &[u8],
    sector_len: usize,
    num_sectors: usize,
    max_prealloc: usize,
) -> Result<Vec<u32>, ConvertError> {
    let entries_per_sector = sector_len / 4;
    let mut difat = Vec::with_capacity(checked_capacity(109, max_prealloc / 4));
    for idx in 0..109 {
        difat.push(le_u32(bytes, 76 + idx * 4)?);
    }

    let mut visited_difat = vec![false; num_sectors];
    let mut cur_difat = le_u32(bytes, 68)?;
    while cur_difat != CFB_END_OF_CHAIN && cur_difat != CFB_FREE_SECTOR {
        let sector_idx = usize::try_from(cur_difat).unwrap_or(usize::MAX);
        if cur_difat > CFB_MAX_REGULAR_SECTOR || sector_idx >= num_sectors {
            return Err(unreadable_document_error(format!(
                "CFB DIFAT chain references invalid sector {cur_difat}"
            )));
        }
        if visited_difat[sector_idx] {
            return Err(unreadable_document_error(format!(
                "CFB DIFAT chain contains a cycle at sector {cur_difat}"
            )));
        }
        visited_difat[sector_idx] = true;

        let sector_bytes = cfb_sector_slice(bytes, sector_len, sector_idx)?;
        for entry_idx in 0..(entries_per_sector - 1) {
            difat.push(le_u32(sector_bytes, entry_idx * 4)?);
        }
        cur_difat = le_u32(sector_bytes, (entries_per_sector - 1) * 4)?;
    }

    while difat.last() == Some(&CFB_FREE_SECTOR) {
        difat.pop();
    }
    Ok(difat)
}

fn collect_cfb_fat(
    bytes: &[u8],
    difat: &[u32],
    sector_len: usize,
    num_sectors: usize,
    max_prealloc: usize,
) -> Result<Vec<u32>, ConvertError> {
    let entries_per_sector = sector_len / 4;
    let mut seen_fat = vec![false; num_sectors];
    let mut fat = Vec::with_capacity(checked_capacity(num_sectors, max_prealloc / 4));
    for &fat_sector in difat {
        if fat_sector == CFB_FREE_SECTOR {
            continue;
        }
        let sector_idx = usize::try_from(fat_sector).unwrap_or(usize::MAX);
        if fat_sector > CFB_MAX_REGULAR_SECTOR || sector_idx >= num_sectors {
            return Err(unreadable_document_error(format!(
                "CFB DIFAT references out-of-range FAT sector {fat_sector}"
            )));
        }
        if seen_fat[sector_idx] {
            if fat_sector == 0 {
                continue;
            }
            return Err(unreadable_document_error(format!(
                "CFB DIFAT lists FAT sector {fat_sector} more than once"
            )));
        }
        seen_fat[sector_idx] = true;
        let sector_bytes = cfb_sector_slice(bytes, sector_len, sector_idx)?;
        for entry_idx in 0..entries_per_sector {
            fat.push(le_u32(sector_bytes, entry_idx * 4)?);
        }
    }
    if fat.len() > num_sectors {
        fat.truncate(num_sectors);
    }
    Ok(fat)
}

fn verify_minifat_acyclic(
    bytes: &[u8],
    fat: &[u32],
    sector_len: usize,
    num_sectors: usize,
) -> Result<(), ConvertError> {
    let entries_per_sector = sector_len / 4;
    let first_minifat = le_u32(bytes, 60)?;
    if first_minifat == CFB_END_OF_CHAIN || first_minifat == CFB_FREE_SECTOR {
        return Ok(());
    }
    let mut minifat = Vec::new();
    let mut cur = first_minifat;
    let mut steps = 0usize;
    while cur != CFB_END_OF_CHAIN && cur != CFB_FREE_SECTOR {
        steps += 1;
        if steps > num_sectors {
            return Err(unreadable_document_error(
                "CFB MiniFAT sector chain exceeded file sector count".to_owned(),
            ));
        }
        let sector_idx = usize::try_from(cur).unwrap_or(usize::MAX);
        if cur > CFB_MAX_REGULAR_SECTOR || sector_idx >= num_sectors {
            return Err(unreadable_document_error(format!(
                "CFB MiniFAT references out-of-range sector {cur}"
            )));
        }
        let sector_bytes = cfb_sector_slice(bytes, sector_len, sector_idx)?;
        for entry_idx in 0..entries_per_sector {
            minifat.push(le_u32(sector_bytes, entry_idx * 4)?);
        }
        cur = fat.get(sector_idx).copied().unwrap_or(CFB_END_OF_CHAIN);
    }
    verify_acyclic_table(&minifat, "CFB MiniFAT")
}

fn cfb_sector_slice(
    bytes: &[u8],
    sector_len: usize,
    sector_idx: usize,
) -> Result<&[u8], ConvertError> {
    let start = sector_idx
        .checked_add(1)
        .and_then(|s| s.checked_mul(sector_len))
        .ok_or_else(|| unreadable_document_error("CFB sector offset overflow".to_owned()))?;
    let end = start
        .checked_add(sector_len)
        .ok_or_else(|| unreadable_document_error("CFB sector end overflow".to_owned()))?;
    bytes.get(start..end).ok_or_else(|| {
        unreadable_document_error(format!("CFB sector {sector_idx} extends past end of file"))
    })
}

/// Iterative `O(N)` 3-color cycle detector on a functional graph (`table[i] = next`).
/// Rejects self-loops, pure cycles, and rho-shaped cycles (`A -> B -> C -> B`).
fn verify_acyclic_table(table: &[u32], label: &str) -> Result<(), ConvertError> {
    let mut state = vec![0u8; table.len()];
    let mut trail = Vec::new();
    for start in 0..table.len() {
        if state[start] != 0 {
            continue;
        }
        trail.clear();
        let mut cur = start;
        loop {
            state[cur] = 1;
            trail.push(cur);
            let next = table[cur];
            if next > CFB_MAX_REGULAR_SECTOR {
                break;
            }
            let next_idx = usize::try_from(next).unwrap_or(usize::MAX);
            if next_idx >= table.len() {
                break;
            }
            match state[next_idx] {
                0 => cur = next_idx,
                1 => {
                    return Err(unreadable_document_error(format!(
                        "{label} contains a sector cycle at index {next_idx}"
                    )));
                }
                _ => break,
            }
        }
        for &node in &trail {
            state[node] = 2;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) struct PapxRun {
    pub(super) fc_start: u32,
    pub(super) fc_end: u32,
    pub(super) istd: u16,
    pub(super) is_ttp: bool,
}

/// Parses optional `PlcfBtePapx` + 512-byte `PapxFkp` pages to recover
/// paragraph heading styles (`istd` 1..=9) and table row terminator flags
/// (`sprmPFTtp`, 0x2417). Returns runs sorted by `fc_start` for `O(log N)` lookup.
pub(super) fn parse_papx_runs(
    word_doc: &[u8],
    table_stream: &[u8],
    fc_papx: usize,
    lcb_papx: usize,
) -> Vec<PapxRun> {
    if lcb_papx < 12 || !(lcb_papx - 4).is_multiple_of(8) {
        return Vec::new();
    }
    let Some(end) = fc_papx.checked_add(lcb_papx) else {
        return Vec::new();
    };
    let Some(plcf) = table_stream.get(fc_papx..end) else {
        return Vec::new();
    };
    let total_entries = (lcb_papx - 4) / 8;
    let entry_count = total_entries.min(MAX_PAPX_FKP_PAGES);
    let page_num_base = (total_entries + 1) * 4;
    let mut runs = Vec::new();

    for idx in 0..entry_count {
        let Ok(page_num) = le_u32(plcf, page_num_base + idx * 4) else {
            continue;
        };
        let Some(page_start) = usize::try_from(page_num)
            .ok()
            .and_then(|p| p.checked_mul(FKP_PAGE_SIZE))
        else {
            continue;
        };
        let Some(page) = word_doc.get(page_start..page_start + FKP_PAGE_SIZE) else {
            continue;
        };
        parse_papx_fkp_page(page, &mut runs);
    }

    runs.sort_by_key(|r| (r.fc_start, r.fc_end));
    runs
}

fn parse_papx_fkp_page(page: &[u8], out: &mut Vec<PapxRun>) {
    let crun = usize::from(page[511]);
    if crun == 0 || 4 * (crun + 1) + 13 * crun > 511 {
        return;
    }
    let rgbx_base = 4 * (crun + 1);
    for idx in 0..crun {
        let Ok(fc_start) = le_u32(page, idx * 4) else {
            continue;
        };
        let Ok(fc_end) = le_u32(page, (idx + 1) * 4) else {
            continue;
        };
        if fc_end <= fc_start {
            continue;
        }
        let b_offset = usize::from(page[rgbx_base + idx * 13]);
        if b_offset == 0 {
            continue;
        }
        let papx_off = b_offset * 2;
        if papx_off >= 511 {
            continue;
        }
        let cb = usize::from(page[papx_off]);
        let (grpprl_start, grpprl_len) = if cb == 0 {
            if papx_off + 2 > 511 {
                continue;
            }
            let cb2 = usize::from(page[papx_off + 1]);
            (papx_off + 2, cb2 * 2)
        } else {
            (papx_off + 1, cb * 2 - 1)
        };
        if grpprl_len < 2 || grpprl_start + grpprl_len > 511 {
            continue;
        }
        let grpprl = &page[grpprl_start..grpprl_start + grpprl_len];
        let Ok(istd) = le_u16(grpprl, 0) else {
            continue;
        };
        let is_ttp = grpprl_has_sprm_pf_ttp(&grpprl[2..]);
        out.push(PapxRun {
            fc_start,
            fc_end,
            istd,
            is_ttp,
        });
    }
}

/// Scans a `grpprl` SPRM sequence with guaranteed cursor progress to check for
/// `sprmPFTtp` (`0x2417`, 1-byte boolean operand == `1`).
fn grpprl_has_sprm_pf_ttp(sprms: &[u8]) -> bool {
    let mut pos = 0usize;
    while pos + 2 <= sprms.len() {
        let opcode = u16::from_le_bytes([sprms[pos], sprms[pos + 1]]);
        let operand_class = (opcode >> 13) & 0x07;
        let operand_len = match operand_class {
            0 | 1 => 1usize,
            2 | 4 | 5 => 2,
            3 => 4,
            7 => 3,
            6 => {
                let Some(&len_byte) = sprms.get(pos + 2) else {
                    break;
                };
                if opcode == 0xC615 {
                    if let (Some(&lo), Some(&hi)) = (sprms.get(pos + 2), sprms.get(pos + 3)) {
                        2 + usize::from(u16::from_le_bytes([lo, hi]))
                    } else {
                        break;
                    }
                } else {
                    1 + usize::from(len_byte)
                }
            }
            _ => break,
        };
        let Some(next) = pos.checked_add(2).and_then(|p| p.checked_add(operand_len)) else {
            break;
        };
        if next > sprms.len() {
            break;
        }
        if opcode == 0x2417 && sprms[pos + 2] != 0 {
            return true;
        }
        pos = next;
    }
    false
}

pub(super) fn lookup_papx(runs: &[PapxRun], fc: u32) -> Option<PapxRun> {
    if runs.is_empty() {
        return None;
    }
    let idx = runs.partition_point(|r| r.fc_start <= fc);
    if idx == 0 {
        return None;
    }
    let candidate = runs[idx - 1];
    (fc >= candidate.fc_start && fc < candidate.fc_end).then_some(candidate)
}

/// Best-effort bounded OLE `\x05SummaryInformation` property set reader for
/// title, subject, and author metadata.
pub(super) fn parse_summary_information(bytes: &[u8], builder: &mut WordDocumentBuilder) {
    if bytes.len() < 48 || bytes[0] != 0xFE || bytes[1] != 0xFF {
        return;
    }
    let Ok(section_count) = le_u32(bytes, 24) else {
        return;
    };
    if section_count == 0 {
        return;
    }
    let Ok(section_off_u32) = le_u32(bytes, 44) else {
        return;
    };
    let Ok(section_off) = usize::try_from(section_off_u32) else {
        return;
    };
    let Some(section) = bytes.get(section_off..) else {
        return;
    };
    if section.len() < 8 {
        return;
    }
    let Ok(prop_count_u32) = le_u32(section, 4) else {
        return;
    };
    let prop_count = usize::try_from(prop_count_u32).unwrap_or(0).min(128);
    for idx in 0..prop_count {
        let entry_off = 8 + idx * 8;
        let (Ok(prop_id), Ok(val_off_u32)) =
            (le_u32(section, entry_off), le_u32(section, entry_off + 4))
        else {
            break;
        };
        let Ok(val_off) = usize::try_from(val_off_u32) else {
            continue;
        };
        let (Ok(vt_type), Ok(byte_len_u32)) =
            (le_u32(section, val_off), le_u32(section, val_off + 4))
        else {
            continue;
        };
        if vt_type != 30 {
            continue;
        }
        let Ok(byte_len) = usize::try_from(byte_len_u32) else {
            continue;
        };
        let Some(raw_str) =
            section.get(val_off + 8..val_off.saturating_add(8).saturating_add(byte_len))
        else {
            continue;
        };
        let trimmed = raw_str
            .iter()
            .position(|&b| b == 0)
            .map_or(raw_str, |nul| &raw_str[..nul]);
        let (decoded, _) = WINDOWS_1252.decode_without_bom_handling(trimmed);
        match prop_id {
            2 => builder.set_title(&decoded),
            3 => builder.insert_meta("subject", &decoded),
            4 => builder.insert_meta("author", &decoded),
            _ => {}
        }
    }
}

pub(super) fn le_u16(bytes: &[u8], offset: usize) -> Result<u16, ConvertError> {
    let slice = bytes.get(offset..offset.saturating_add(2)).ok_or_else(|| {
        unreadable_document_error("DOC binary stream ended unexpectedly".to_owned())
    })?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

pub(super) fn le_u32(bytes: &[u8], offset: usize) -> Result<u32, ConvertError> {
    let slice = bytes.get(offset..offset.saturating_add(4)).ok_or_else(|| {
        unreadable_document_error("DOC binary stream ended unexpectedly".to_owned())
    })?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}
