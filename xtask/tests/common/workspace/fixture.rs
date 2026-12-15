//! Assemble the same isolated inputs for tests and fixture regeneration.

use std::path::{Path, PathBuf};
use std::{fs, io};

pub(crate) fn folder(root: &Path) -> PathBuf {
    root.join("xtask/tests/fixtures")
}

pub(crate) fn assemble(root: &Path, name: &str, destination: &Path) -> io::Result<()> {
    copy_tree(&folder(root).join(name), destination)?;
    if name == "codegen" {
        // The small sample protocol uses the real catalog. Bring whole modules
        // so each declaration, including a test module, has its source.
        let protocol = Path::new("crates/goodfetch-protocol/src");
        let source = root.join(protocol);
        let target = destination.join(protocol);
        for module in ["catalog", "secret_reference", "wire_name"] {
            let file = format!("{module}.rs");
            fs::write(target.join(&file), fs::read(source.join(file))?)?;
            let children = source.join(module);
            if children.try_exists()? {
                copy_tree(&children, &target.join(module))?;
            }
        }
    }
    Ok(())
}

/// Write each file anew rather than cloning it (as macOS does with
/// `fs::copy`), so Cargo rebuilds when another fixture used the target slot.
pub(crate) fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::write(&target, fs::read(entry.path())?)?;
        }
    }
    Ok(())
}

/// `codegen.source.toml` builds this module as a standalone program.
#[cfg(not(test))]
fn main() -> io::Result<()> {
    let destination = std::env::args_os()
        .nth(1)
        .ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir(&destination)?;
    assemble(Path::new("."), "codegen", Path::new(&destination))
}
