//! Native child of the Linux RSS probe. Only the leaf replies to hello, so
//! the probe sees the complete tree before taking its first exchange sample.

use std::io::{self, BufRead as _, Write as _};
use std::process::Command;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut sizes = std::env::args().skip(1);
    let bytes = sizes
        .next()
        .ok_or("missing allocation size")?
        .parse::<usize>()?;
    let resident = vec![1_u8; bytes];
    if let Some(child_bytes) = sizes.next() {
        // The child inherits the probe's pipes. The parent's allocation must
        // remain live through the child's last sample.
        let status = Command::new(std::env::current_exe()?)
            .arg(child_bytes)
            .status()?;
        if !status.success() {
            return Err(format!("allocation child exited with {status}").into());
        }
    } else {
        let mut input = io::stdin().lock();
        if input.read_line(&mut String::new())? == 0 {
            return Err("missing hello".into());
        }
        let mut output = io::stdout().lock();
        output.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{}}\n")?;
        output.flush()?;
        // The probe closes stdin after sampling the idle phase.
        io::copy(&mut input, &mut io::sink())?;
    }
    std::hint::black_box(resident);
    Ok(())
}
