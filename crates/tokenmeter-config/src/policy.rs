//! Group policy loaded from the `groups/` directory (spec section 2).

mod error;
mod loader;
mod validation;

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

pub use error::PolicyError;

use crate::Percent;

/// The validated group policy, ready to be held in memory.
///
/// Construct it with [`Policy::load`]. A `Policy` is immutable and can be
/// shared between threads; replacing the active policy means loading a new
/// one.
#[derive(Debug, Clone)]
pub struct Policy {
    groups: Vec<Group>,
    /// Member name to (group index, member index).
    by_name: HashMap<String, (usize, usize)>,
}

/// One group: a subdirectory of `groups/` containing `config.yaml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    name: String,
    dir: PathBuf,
    priority: u32,
    promised_tps: Percent,
    speed_level: Percent,
    members: Vec<Member>,
}

/// One member: a `*.yaml` file other than `config.yaml` in a group directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    label: String,
    path: PathBuf,
    name: String,
    priority: u32,
    speed_level: Percent,
    /// `None` when the file does not set it.
    assured_requests: Option<NonZeroU32>,
}

impl Policy {
    /// Loads and validates every group under `root`.
    ///
    /// Each subdirectory of `root` that contains `config.yaml` is a group.
    /// Other entries (plain files, directories without `config.yaml`, and
    /// non-`.yaml` files inside a group) are ignored.
    ///
    /// # Errors
    ///
    /// Returns a [`PolicyError`] naming the offending file or directory when
    /// a file cannot be read or parsed, a group has no members, a member
    /// name appears in more than one file, group promises total more than
    /// 100%, or a speed level is set in a group without a promise. No partial
    /// policy is ever returned.
    pub fn load(root: impl AsRef<Path>) -> Result<Self, PolicyError> {
        let groups = loader::load_groups(root.as_ref())?;
        validation::validate(groups)
    }

    /// All groups, ordered by group name.
    pub fn groups(&self) -> &[Group] {
        &self.groups
    }

    /// Finds the member with this identity and the group containing it.
    ///
    /// `name` is compared exactly with each member's `name` field.
    pub fn lookup(&self, name: &str) -> Option<(&Group, &Member)> {
        let &(group, member) = self.by_name.get(name)?;
        let group = &self.groups[group];
        Some((group, &group.members[member]))
    }
}

impl Group {
    /// Group name: the directory name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The group's directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Relative weight among groups; 0 is allowed.
    pub fn priority(&self) -> u32 {
        self.priority
    }

    /// Promised share of total endpoint throughput.
    pub fn promised_tps(&self) -> Percent {
        self.promised_tps
    }

    /// Whether the group has no promise and only borrows leftovers
    /// (spec section 3.3).
    pub fn is_out_of_band(&self) -> bool {
        self.promised_tps.is_zero()
    }

    /// The speed level every member starts from: the percentage of the
    /// model's top speed promised to each assured request. 0 is no promise.
    pub fn speed_level(&self) -> Percent {
        self.speed_level
    }

    /// The speed level that applies to `member` of this group: the higher of
    /// the group's level and the member's own. A member with priority 0 has
    /// none, because such work is paused before anything else.
    pub fn speed_level_of(&self, member: &Member) -> Percent {
        if member.priority == 0 {
            return Percent::default();
        }
        self.speed_level.max(member.speed_level)
    }

    /// Members, ordered by file name. Never empty.
    pub fn members(&self) -> &[Member] {
        &self.members
    }
}

impl Member {
    /// Label taken from the file name without `.yaml`; not an identity.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// The member's YAML file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// User identity matched against the Domain Controller lookup.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Relative weight within the group; 0 is allowed.
    pub fn priority(&self) -> u32 {
        self.priority
    }

    /// The level set in the member's own file, 0 if none. The level that
    /// applies is [`Group::speed_level_of`].
    pub fn speed_level(&self) -> Percent {
        self.speed_level
    }

    /// How many of this user's concurrent requests carry the speed promise
    /// while their speed level is above 0; 1 unless the file sets it.
    pub fn assured_requests(&self) -> NonZeroU32 {
        self.assured_requests.unwrap_or(NonZeroU32::MIN)
    }

    /// Whether the member's file sets `assured_requests`.
    pub fn sets_assured_requests(&self) -> bool {
        self.assured_requests.is_some()
    }
}
