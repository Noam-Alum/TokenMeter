use std::io;
use std::path::PathBuf;

use crate::percent::format_hundredths;

/// Why a `groups/` tree was rejected.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PolicyError {
    /// A file or directory could not be read.
    #[error("cannot read {}: {source}", path.display())]
    Io {
        /// The file or directory.
        path: PathBuf,
        /// The underlying I/O error.
        source: io::Error,
    },

    /// A YAML file is malformed, has a missing, unknown or mistyped field,
    /// or a value out of range.
    #[error("invalid {}: {source}", path.display())]
    Parse {
        /// The YAML file.
        path: PathBuf,
        /// The parse error, including the field and position.
        source: serde_yaml_ng::Error,
    },

    /// A group or member file name is not valid UTF-8.
    #[error("{}: name is not valid UTF-8", path.display())]
    NonUtf8Name {
        /// The directory or file.
        path: PathBuf,
    },

    /// A group directory has `config.yaml` but no member files.
    #[error("group {} has no member files", dir.display())]
    EmptyGroup {
        /// The group directory.
        dir: PathBuf,
    },

    /// The same member name appears in two member files.
    #[error(
        "member name {name:?} appears in both {} and {}",
        first.display(),
        second.display()
    )]
    DuplicateMember {
        /// The repeated member name.
        name: String,
        /// The first file declaring it, in load order.
        first: PathBuf,
        /// The second file declaring it.
        second: PathBuf,
    },

    /// Slot quotas add up to more than 100%.
    #[error(
        "slot quotas total {}, more than 100% (groups: {})",
        format_hundredths(*total_hundredths),
        groups.join(", ")
    )]
    QuotasExceed {
        /// Sum of every group's `slot_quota`, in hundredths of a percent.
        total_hundredths: u32,
        /// Names of groups with a positive quota.
        groups: Vec<String>,
    },
}
