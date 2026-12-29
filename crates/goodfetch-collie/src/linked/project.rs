//! The project file a connection reads (ADR 0083): delegates discovery and
//! validation to [`crate::discovery`].

use std::path::PathBuf;

use goodfetch_collie_client::Error;

pub(crate) use crate::discovery::ProjectFile as Project;
use crate::discovery::{read_project_from_dir, read_project_named};

/// Which project file a connection reads (ADR 0083).
#[derive(Clone, Debug, Default)]
pub(super) enum ProjectChoice {
    /// `goodfetch.toml` in the working directory or the nearest folder
    /// above it, if there is one.
    #[default]
    Found,
    /// This file, which must be there.
    Named(PathBuf),
    /// None.
    Skipped,
}

impl ProjectChoice {
    /// The project file chosen, read, `None` when none is: none is
    /// found, or none is to be read. A named file is read, carried and
    /// reported by its absolute path, so that the engine, or a later read
    /// of the Run it starts, finds the same file. Blocking, as the
    /// machine's settings' read the opening makes is.
    ///
    /// # Errors
    ///
    /// `setting_invalid` at `project_configuration` when the working
    /// directory cannot be read, for a named file that is not there, and
    /// for a file that does not read as a project file, and
    /// `format_version_unsupported` for one of a format version this
    /// engine cannot read.
    pub(super) fn read(self) -> Result<Option<Project>, Error> {
        match self {
            Self::Found => read_project_from_dir(std::env::current_dir()),
            Self::Named(file) => read_project_named(&file).map(Some),
            Self::Skipped => Ok(None),
        }
    }
}
