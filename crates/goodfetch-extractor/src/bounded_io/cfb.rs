//! Shared Compound File Binary (OLE2) signature and allocation-table traversal.
//! Readers keep their own header, directory and stream validation rules.

/// Also identifies password-encrypted OOXML wrapped in an OLE2 container.
pub(crate) const CFB_MAGIC: &[u8; 8] = b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1";
pub(crate) const MAX_REGULAR_SECTOR: u32 = 0xFFFF_FFFA;
pub(crate) const END_OF_CHAIN: u32 = 0xFFFF_FFFE;
pub(crate) const FREE_SECTOR: u32 = 0xFFFF_FFFF;
pub(crate) const NO_STREAM: u32 = 0xFFFF_FFFF;

/// First repeated sector in a FAT or `MiniFAT` chain, including a cycle
/// reached through a non-cyclic prefix. The office readers check only
/// cycles here. Reserved and out-of-table links terminate the walk.
/// The mail reader rejects invalid targets during its stricter walk.
pub(crate) fn sector_cycle(table: &[u32]) -> Option<usize> {
    // Each sector moves from unvisited to active to verified exactly once.
    let mut state = vec![0_u8; table.len()];
    let mut path = Vec::new();
    for start in 0..table.len() {
        if state[start] != 0 {
            continue;
        }
        let mut current = start;
        loop {
            match state[current] {
                1 => return Some(current),
                2 => break,
                _ => {
                    state[current] = 1;
                    path.push(current);
                }
            }
            let next = table[current];
            if next > MAX_REGULAR_SECTOR {
                break;
            }
            let index = usize::try_from(next).unwrap_or(usize::MAX);
            if index >= table.len() {
                break;
            }
            current = index;
        }
        for index in path.drain(..) {
            state[index] = 2;
        }
    }
    None
}
