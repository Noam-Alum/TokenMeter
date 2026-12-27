//! Reads the `groups/` tree from disk into unvalidated [`Group`] values.

use std::ffi::OsStr;
use std::fs;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::{Group, Member, PolicyError};
use crate::{NonEmptyString, Percent};

pub(super) const GROUP_CONFIG: &str = "config.yaml";
const YAML_EXTENSION: &str = "yaml";

/// `groups/<group>/config.yaml`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupFile {
    priority: u32,
    promised_tps: Percent,
    #[serde(default)]
    speed_level: Percent,
}

/// `groups/<group>/<label>.yaml`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MemberFile {
    name: NonEmptyString,
    priority: u32,
    #[serde(default)]
    speed_level: Percent,
    assured_requests: Option<NonZeroU32>,
}

/// Loads every group under `root`, ordered by directory name.
pub(super) fn load_groups(root: &Path) -> Result<Vec<Group>, PolicyError> {
    let mut groups = Vec::new();
    for dir in sorted_entries(root)? {
        let config = dir.join(GROUP_CONFIG);
        // Stray entries are ignored by product decision: only directories
        // holding config.yaml are groups.
        if dir.is_dir() && config.is_file() {
            groups.push(load_group(dir, &config)?);
        }
    }
    Ok(groups)
}

fn load_group(dir: PathBuf, config: &Path) -> Result<Group, PolicyError> {
    let name = utf8_name(&dir, dir.file_name())?;
    let GroupFile {
        priority,
        promised_tps,
        speed_level,
    } = parse(config)?;

    let mut members = Vec::new();
    for path in sorted_entries(&dir)? {
        let is_member = path.extension() == Some(OsStr::new(YAML_EXTENSION))
            && path.file_name() != Some(OsStr::new(GROUP_CONFIG))
            && path.is_file();
        if is_member {
            members.push(load_member(path)?);
        }
    }

    Ok(Group {
        name,
        dir,
        priority,
        promised_tps,
        speed_level,
        members,
    })
}

fn load_member(path: PathBuf) -> Result<Member, PolicyError> {
    let label = utf8_name(&path, path.file_stem())?;
    let MemberFile {
        name,
        priority,
        speed_level,
        assured_requests,
    } = parse(&path)?;
    Ok(Member {
        label,
        path,
        name: name.as_str().to_owned(),
        priority,
        speed_level,
        assured_requests,
    })
}

fn parse<T: DeserializeOwned>(path: &Path) -> Result<T, PolicyError> {
    let text = fs::read_to_string(path).map_err(|source| PolicyError::Io {
        path: path.to_owned(),
        source,
    })?;
    serde_yaml_ng::from_str(&text).map_err(|source| PolicyError::Parse {
        path: path.to_owned(),
        source,
    })
}

/// Entries of `dir`, sorted by path so loading and errors are deterministic.
fn sorted_entries(dir: &Path) -> Result<Vec<PathBuf>, PolicyError> {
    let io_error = |source| PolicyError::Io {
        path: dir.to_owned(),
        source,
    };
    let mut paths = fs::read_dir(dir)
        .map_err(io_error)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(io_error)?;
    paths.sort();
    Ok(paths)
}

fn utf8_name(path: &Path, name: Option<&OsStr>) -> Result<String, PolicyError> {
    name.and_then(OsStr::to_str)
        .map(str::to_owned)
        .ok_or_else(|| PolicyError::NonUtf8Name {
            path: path.to_owned(),
        })
}
