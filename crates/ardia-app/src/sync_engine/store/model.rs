use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use ardia_state::sync::SyncDoc;
use ardia_state::sync_engine::scope::{FileMeta, LogFile, ScopeState, SyncRecord};
use ardia_state::sync_engine::sync_core::SyncKeys;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub type Scopes = ardia_state::sync_engine::IndexMap<String, ScopeState>;
pub type SetupId = String;
pub type Sgen = String;
pub type EffectId = String;

pub fn new_setup() -> SetupId {
    format!("su-{}", uuid::Uuid::new_v4().simple())
}

pub fn new_sgen() -> Sgen {
    format!("sg-{}", uuid::Uuid::new_v4().simple())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, PartialOrd, Ord, Hash)]
pub struct HeadId {
    pub generation: u64,
    pub n: u64,
}

#[derive(Clone)]
pub struct Head {
    pub id: HeadId,
    pub setup: Option<SetupId>,
    pub device: Option<String>,
    pub doc: Arc<SyncDoc>,
    pub scopes: Arc<Scopes>,
    pub sgens: Arc<BTreeMap<String, Sgen>>,
    pub clock: Option<String>,
    pub effects: Arc<Vec<Listed>>,
    pub locked: bool,
}

impl Default for Head {
    fn default() -> Self {
        Head {
            id: HeadId::default(),
            setup: None,
            device: None,
            doc: Arc::new(SyncDoc::default()),
            scopes: Arc::new(Scopes::new()),
            sgens: Arc::new(BTreeMap::new()),
            clock: None,
            effects: Arc::new(Vec::new()),
            locked: false,
        }
    }
}

impl Head {
    pub fn enabled(&self) -> bool {
        self.setup.is_some() && self.doc.enabled
    }

    pub fn same_contents(&self, other: &Head) -> bool {
        self.setup == other.setup
            && self.device == other.device
            && *self.doc == *other.doc
            && *self.sgens == *other.sgens
            && scopes_value(&self.scopes) == scopes_value(&other.scopes)
            && *self.effects == *other.effects
    }
}

pub fn scopes_value(scopes: &Scopes) -> Value {
    Value::Object(
        scopes
            .iter()
            .map(|(name, state)| (name.clone(), state.to_value()))
            .collect(),
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t")]
pub enum Entry {
    Reset {
        scope: String,
        sgen: Sgen,
        state: Value,
    },
    Delta {
        scope: String,
        sgen: Sgen,
        records: BTreeMap<String, Option<SyncRecord>>,
        base: BTreeMap<String, Option<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        files: Option<BTreeMap<String, Option<FileMeta>>>,
        rest: Value,
    },
    Applying {
        scope: String,
        sgen: Sgen,
        chunk: Value,
    },
    Outgoing {
        scope: String,
        sgen: Sgen,
        files: Vec<LogFile>,
    },
    Drop {
        scope: String,
    },
}

impl Entry {
    pub fn reset(scope: &str, sgen: &str, state: &ScopeState) -> Entry {
        Entry::Reset {
            scope: scope.to_owned(),
            sgen: sgen.to_owned(),
            state: state.to_value(),
        }
    }

    pub fn delta(scope: &str, sgen: &str, state: &ScopeState, owed: &Owed) -> Entry {
        Self::delta_from(scope, sgen, state, None, owed)
    }

    pub fn delta_from(
        scope: &str,
        sgen: &str,
        state: &ScopeState,
        before: Option<&ScopeState>,
        owed: &Owed,
    ) -> Entry {
        let (files, rest) = match before {
            Some(before) => {
                let mut diff = BTreeMap::new();
                for (key, meta) in &state.files {
                    if before.files.get(key) != Some(meta) {
                        diff.insert(key.clone(), Some(meta.clone()));
                    }
                }
                for key in before.files.keys() {
                    if !state.files.contains_key(key) {
                        diff.insert(key.clone(), None);
                    }
                }
                (Some(diff), state.rest_value_without_files())
            }
            None => (None, state.rest_value()),
        };
        Entry::Delta {
            scope: scope.to_owned(),
            sgen: sgen.to_owned(),
            records: owed
                .records
                .iter()
                .map(|key| (key.clone(), state.records.get(key).cloned()))
                .collect(),
            base: owed
                .base
                .iter()
                .map(|key| (key.clone(), state.base.get(key).cloned()))
                .collect(),
            files,
            rest,
        }
    }

    pub fn scope(&self) -> &str {
        match self {
            Entry::Reset { scope, .. }
            | Entry::Delta { scope, .. }
            | Entry::Applying { scope, .. }
            | Entry::Outgoing { scope, .. }
            | Entry::Drop { scope } => scope,
        }
    }

    pub fn sgen(&self) -> Option<&str> {
        match self {
            Entry::Reset { sgen, .. }
            | Entry::Delta { sgen, .. }
            | Entry::Applying { sgen, .. }
            | Entry::Outgoing { sgen, .. } => Some(sgen),
            Entry::Drop { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t")]
pub enum Effect {
    StoreMark {
        mark: String,
    },
    ForgetRetired {
        profiles: Vec<String>,
    },
    CreateProfile {
        profile: String,
        sync_id: String,
        details: Value,
    },
    DeleteChain {
        folder: String,
        device: String,
    },
    ForgetDrive {
        account: String,
    },
    ForgetKey {
        device: String,
    },
}

impl Effect {
    pub fn runs_again_at_launch(&self) -> bool {
        !matches!(self, Effect::StoreMark { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Listed {
    pub id: EffectId,
    pub effect: Effect,
}

#[derive(Default)]
pub struct Txn {
    pub setup: Option<SetupId>,
    pub doc: Option<SyncDoc>,
    pub entries: Vec<Entry>,
    pub effects: Vec<Effect>,
    pub owed: Vec<Owed>,
    pub clock: Option<String>,
}

impl Txn {
    pub fn is_empty(&self) -> bool {
        self.doc.is_none()
            && self.entries.is_empty()
            && self.effects.is_empty()
            && self.clock.is_none()
    }
}

#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct Owed {
    pub scope: String,
    pub records: BTreeSet<String>,
    pub base: BTreeSet<String>,
    pub at: u64,
}

pub struct Generation {
    pub setup: Option<SetupId>,
    pub device: Option<String>,
    pub doc: SyncDoc,
    pub scopes: Scopes,
    pub sgens: BTreeMap<String, Sgen>,
    pub clock: Option<String>,
    pub effects: Vec<Effect>,
    pub carry_effects: bool,
    pub keys: Option<Arc<SyncKeys>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommitError {
    Stale,
    WrongSetup,
    Io(String),
    Locked,
    Closed,
    Invalid(String),
    Unsynced(String),
}

impl std::fmt::Display for CommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CommitError::Stale => write!(f, "sync's saved state changed since this step began"),
            CommitError::WrongSetup => write!(f, "sync was set up again since this step began"),
            CommitError::Io(problem) => write!(f, "sync's state couldn't be saved: {problem}"),
            CommitError::Locked => write!(f, "sync is locked on this Mac"),
            CommitError::Closed => write!(f, "sync's state is closed for quitting"),
            CommitError::Invalid(problem) => write!(f, "sync refused an invalid change: {problem}"),
            CommitError::Unsynced(problem) => {
                write!(
                    f,
                    "sync saved its state but the disk didn't confirm it: {problem}"
                )
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenError {
    Damaged(String),
    Oversized(String),
    Busy,
    Ubiquitous,
    Io(String),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::Damaged(problem) => {
                write!(
                    f,
                    "sync's saved state is damaged, so sync is paused: {problem}"
                )
            }
            OpenError::Oversized(problem) => write!(
                f,
                "sync's saved state has grown past what Ardia loads, so sync is paused and the state was left on disk unread: {problem}"
            ),
            OpenError::Busy => write!(f, "another copy of Ardia is using this sync state"),
            OpenError::Ubiquitous => write!(
                f,
                "Ardia's data folder is in iCloud Drive, where sync can't save its state safely"
            ),
            OpenError::Io(problem) => write!(f, "sync's state couldn't be read: {problem}"),
        }
    }
}
