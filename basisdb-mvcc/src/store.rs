//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! A multi-version store of values, read at snapshots (`spec/01-mvcc.md`).

use std::collections::BTreeMap;
use std::ops::RangeBounds;

use thiserror::Error;

use crate::value::{PathError, PathSeg, Value};

/// On one Raft range this is the committing log index; TrueTime timestamps
/// come later.
pub type Version = u64;

/// Every version of every key. `None` is a tombstone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Store {
    keys: BTreeMap<Vec<u8>, BTreeMap<Version, Option<Value>>>,
    // gc can drop the key that held the newest version, so the bound on the
    // next version is kept apart from the keys.
    last_version: Version,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mutation {
    Put {
        key: Vec<u8>,
        value: Value,
    },
    Delete {
        key: Vec<u8>,
    },
    /// Set `path` in the key's latest map.
    Patch {
        key: Vec<u8>,
        path: Vec<PathSeg>,
        value: Value,
    },
    /// Remove `path` from the key's latest map.
    Unset {
        key: Vec<u8>,
        path: Vec<PathSeg>,
    },
}

/// A precondition on a key's latest state: the KV and etag conditions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Condition {
    Absent { key: Vec<u8> },
    VersionIs { key: Vec<u8>, version: Version },
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Conflict {
    #[error("Version {version} does not exceed the store's last version {last}.")]
    VersionNotIncreasing { version: Version, last: Version },
    #[error("Key {} exists at version {version}, but the condition requires it absent.", .key.escape_ascii())]
    Exists { key: Vec<u8>, version: Version },
    #[error("Key {} is at version {actual:?}, but the condition requires version {expected}.", .key.escape_ascii())]
    VersionMismatch { key: Vec<u8>, expected: Version, actual: Option<Version> },
    #[error("The latest value of key {} is not a map, so a path cannot edit it.", .key.escape_ascii())]
    NotADocument { key: Vec<u8> },
    #[error("A path into key {} is invalid: {source}", .key.escape_ascii())]
    Path { key: Vec<u8>, source: PathError },
}

impl Store {
    pub fn new() -> Self {
        Store::default()
    }

    /// Check `conditions` against the latest state, then write `mutations` in
    /// order at `version`. Either every mutation lands or none does.
    pub fn apply(
        &mut self,
        version: Version,
        conditions: &[Condition],
        mutations: Vec<Mutation>,
    ) -> Result<(), Conflict> {
        if version <= self.last_version {
            return Err(Conflict::VersionNotIncreasing { version, last: self.last_version });
        }
        for condition in conditions {
            self.check(condition)?;
        }
        // Later mutations of a key in the batch see the earlier ones.
        let mut staged: BTreeMap<Vec<u8>, Option<Value>> = BTreeMap::new();
        for mutation in mutations {
            let (key, value) = match mutation {
                Mutation::Put { key, value } => (key, Some(value)),
                Mutation::Delete { key } => (key, None),
                Mutation::Patch { key, path, value } => {
                    let mut document = self.document(&staged, &key)?;
                    match document.set(&path, value) {
                        Ok(()) => (key, Some(document)),
                        Err(source) => return Err(Conflict::Path { key, source }),
                    }
                }
                Mutation::Unset { key, path } => {
                    let mut document = self.document(&staged, &key)?;
                    match document.unset(&path) {
                        Ok(_) => (key, Some(document)),
                        Err(source) => return Err(Conflict::Path { key, source }),
                    }
                }
            };
            staged.insert(key, value);
        }
        for (key, value) in staged {
            self.keys.entry(key).or_default().insert(version, value);
        }
        self.last_version = version;
        Ok(())
    }

    fn check(&self, condition: &Condition) -> Result<(), Conflict> {
        match condition {
            Condition::Absent { key } => match self.latest_version(key) {
                None => Ok(()),
                Some(version) => Err(Conflict::Exists { key: key.clone(), version }),
            },
            Condition::VersionIs { key, version } => {
                let actual = self.latest_version(key);
                if actual == Some(*version) {
                    return Ok(());
                }
                Err(Conflict::VersionMismatch { key: key.clone(), expected: *version, actual })
            }
        }
    }

    /// A copy of the key's latest map, counting writes staged earlier in the
    /// batch.
    fn document(
        &self,
        staged: &BTreeMap<Vec<u8>, Option<Value>>,
        key: &[u8],
    ) -> Result<Value, Conflict> {
        let latest = match staged.get(key) {
            Some(value) => value.as_ref(),
            None => self.latest(key),
        };
        match latest {
            Some(document @ Value::Map(_)) => Ok(document.clone()),
            _ => Err(Conflict::NotADocument { key: key.to_vec() }),
        }
    }

    fn latest(&self, key: &[u8]) -> Option<&Value> {
        self.keys.get(key)?.values().next_back()?.as_ref()
    }

    /// The newest value of `key` at or before version `at`.
    pub fn get(&self, key: &[u8], at: Version) -> Option<&Value> {
        visible(self.keys.get(key)?, at)
    }

    /// Every key in `range` with a value at version `at`, in key order.
    pub fn scan(
        &self,
        range: impl RangeBounds<Vec<u8>>,
        at: Version,
    ) -> impl Iterator<Item = (&[u8], &Value)> {
        self.keys
            .range(range)
            .filter_map(move |(key, versions)| Some((key.as_slice(), visible(versions, at)?)))
    }

    /// The version of the key's latest value, or `None` when it is absent or
    /// deleted.
    pub fn latest_version(&self, key: &[u8]) -> Option<Version> {
        let (version, value) = self.keys.get(key)?.iter().next_back()?;
        value.as_ref().map(|_| *version)
    }

    /// Drop versions no read at or above `watermark` can see. Each key keeps
    /// its newest version at or below the watermark, its anchor, so such a
    /// read neither loses the value nor sees an older one come back. A key
    /// goes only when its anchor is a tombstone with nothing above it.
    pub fn gc(&mut self, watermark: Version) {
        self.keys.retain(|_, versions| {
            let Some(&anchor) =
                versions.range(..=watermark).next_back().map(|(version, _)| version)
            else {
                return true;
            };
            *versions = versions.split_off(&anchor);
            versions.len() > 1 || versions.values().any(Option::is_some)
        });
    }
}

fn visible(versions: &BTreeMap<Version, Option<Value>>, at: Version) -> Option<&Value> {
    versions.range(..=at).next_back()?.1.as_ref()
}
