//! Native child of the non-Linux (macOS and Windows) RSS probe.
//!
//! Fills the requested allocation with incompressible `SplitMix64` bytes so
//! macOS's VM compressor cannot shrink `ri_phys_footprint` below the allocated
//! size and Windows avoids PowerShell's ~280 MiB .NET CLR baseline, and holds
//! the buffer live across several 5 ms sampler ticks before exiting.

use std::hint::black_box;
use std::thread;
use std::time::Duration;

fn fill_incompressible(buf: &mut [u8]) {
    let mut state: u64 = 0x243f_6a88_85a3_08d3;
    let mut chunks = buf.chunks_exact_mut(8);
    for chunk in &mut chunks {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        chunk.copy_from_slice(&z.to_ne_bytes());
    }
    let tail = chunks.into_remainder();
    for (idx, byte) in tail.iter_mut().enumerate() {
        *byte = ((state >> ((idx % 8) * 8)) as u8) | 1;
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let bytes = std::env::args()
        .nth(1)
        .ok_or("missing allocation size")?
        .parse::<usize>()?;
    let mut resident = vec![0_u8; bytes];
    fill_incompressible(&mut resident);
    black_box(resident.as_ptr());
    thread::sleep(Duration::from_millis(100));
    black_box(resident);
    Ok(())
}
