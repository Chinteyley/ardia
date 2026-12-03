use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ardia_state::sync::SyncDoc;
use ardia_state::sync_engine::sync_core::SyncKeys;
use ardia_telemetry::Consent;
use ardia_telemetry::counts;

use super::codec::{
    self, Body, CURRENT, Decoded, FORMAT, FrameBody, FrameHeader, LOCK, MAX_CURRENT_BYTES,
    SNAPSHOT, SnapshotBody, SnapshotBodyRef, SnapshotHeader, decode, encode, encoded_len,
    frame_name, gen_dir, hash_hex, open_body,
};
use super::durable::{
    Barrier, Durable, MAX_LOADED_STATE, MAX_WRITE, WriteFailure, flush_dir_barrier, too_large,
    write_visible,
};
use super::effects::{Outside, run_listed, survives_new_setup};
use super::fold::{Folding, chunk_counts};
use super::invariants;
use super::migrate;
use super::model::Scopes;
use super::model::{
    CommitError, Effect, EffectId, Entry, Generation, Head, HeadId, Listed, OpenError, Owed,
    SetupId, Sgen, Txn,
};

pub const FRAMES_LIMIT: u64 = 400;
pub const BYTES_LIMIT: u64 = 1_000_000;
pub const MAX_COMPACT_BYTES_LIMIT: u64 = 16_000_000;
pub const COMPACT_EVERY_MS: i64 = 60 * 60_000;
pub const STORE_DIR: &str = "sync";

pub const COMMIT_FAILURES: &str = "sync_store_commit_failures";
pub const LAUNCH_RECOVERIES: &str = "sync_store_launch_recoveries";
pub const FOREIGN_ENTRIES: &str = "sync_store_foreign_entries";
pub const UBIQUITOUS_DIR: &str = "sync_store_ubiquitous_dir";
pub const DAMAGED: &str = "sync_store_damaged";
pub const OVERSIZED_WRITES: &str = "sync_store_oversized_writes";
pub const OVERSIZED_OPENS: &str = "sync_store_oversized_opens";
pub const COMPACTED_TO_FIT: &str = "sync_store_compacted_to_fit";

#[derive(Default)]
struct Dirty {
    records: HashMap<String, u64>,
    base: HashMap<String, u64>,
}

struct ReadFrame {
    header: FrameHeader,
    header_text: String,
    sealed: Option<String>,
    hash: String,
    len: u64,
}

struct ReadSnapshot {
    header: SnapshotHeader,
    header_text: String,
    sealed: Option<String>,
    hash: String,
    len: u64,
}

pub struct SyncStore {
    root: PathBuf,
    fs: Arc<dyn Durable>,
    _lock: Option<Box<dyn Send + Sync>>,
    keys: Option<Arc<SyncKeys>>,
    head: Head,
    initialized: bool,
    last_hash: String,
    snapshot_bytes: u64,
    bytes: u64,
    compacted_at: i64,
    dirty: HashMap<String, Dirty>,
    owe_seq: u64,
    acks_queued: Vec<EffectId>,
    closed: bool,
    pending_read: Option<(ReadSnapshot, Vec<ReadFrame>)>,
    recovered: bool,
    unsynced: Vec<PathBuf>,
    stale_marks: HashSet<EffectId>,
    owed_on_confirm: Vec<Owed>,
    clear_dirty_on_confirm: Option<u64>,
    remove_on_confirm: Vec<PathBuf>,
    closed_flag: Arc<std::sync::atomic::AtomicBool>,
}

fn now_ms() -> i64 {
    ardia_state::store::now_ms()
}

fn io(problem: std::io::Error) -> CommitError {
    CommitError::Io(problem.to_string())
}

pub fn store_root(data_dir: &Path) -> PathBuf {
    data_dir.join(STORE_DIR)
}

pub fn one_link_per_sync_id(doc: &SyncDoc) -> Result<(), String> {
    let mut seen = HashSet::new();
    for (profile, link) in &doc.profiles {
        if !seen.insert(link.sync_id.as_str()) {
            return Err(format!("a second link ({profile}) to {}", link.sync_id));
        }
    }
    Ok(())
}

pub fn loaded_state_cap(fs: &dyn Durable) -> u64 {
    fs.read_cap().min(MAX_WRITE).min(MAX_LOADED_STATE)
}

fn oversized_or_io(problem: std::io::Error) -> OpenError {
    if !too_large(&problem) {
        return OpenError::Io(problem.to_string());
    }
    OpenError::Oversized(problem.to_string())
}

fn chain_too_large(cap: u64) -> OpenError {
    OpenError::Oversized(format!(
        "its snapshot and saved steps go past the {cap} bytes Ardia loads"
    ))
}

pub fn current_bytes(fs: &dyn Durable, root: &Path) -> std::io::Result<Option<Vec<u8>>> {
    fs.read_up_to(&root.join(CURRENT), MAX_CURRENT_BYTES)
}

fn read_snapshot(
    fs: &dyn Durable,
    root: &Path,
    generation: u64,
) -> Result<ReadSnapshot, OpenError> {
    let path = root.join(gen_dir(generation)).join(SNAPSHOT);
    let bytes = fs
        .read_up_to(&path, loaded_state_cap(fs))
        .map_err(oversized_or_io)?
        .ok_or_else(|| OpenError::Damaged(format!("{} is missing", gen_dir(generation))))?;
    let Decoded {
        header,
        header_text,
        sealed,
    } = decode::<SnapshotHeader>(&bytes)
        .ok_or_else(|| OpenError::Damaged("the snapshot doesn't parse".into()))?;
    if header.v > FORMAT {
        return Err(OpenError::Damaged(
            "a newer Ardia saved this sync state".into(),
        ));
    }
    if header.generation != generation || header.kind != "snapshot" {
        return Err(OpenError::Damaged(
            "the snapshot names another generation".into(),
        ));
    }
    Ok(ReadSnapshot {
        header,
        header_text,
        sealed,
        hash: hash_hex(&bytes),
        len: bytes.len() as u64,
    })
}

fn read_frames(
    fs: &dyn Durable,
    root: &Path,
    snapshot: &ReadSnapshot,
) -> Result<Vec<ReadFrame>, OpenError> {
    let generation = snapshot.header.generation;
    let dir = root.join(gen_dir(generation));
    let mut frames = Vec::new();
    let mut prev = snapshot.hash.clone();
    let mut n = 1;
    let cap = loaded_state_cap(fs);
    let mut loaded = snapshot.len;
    loop {
        let left = cap.saturating_sub(loaded);
        let bytes = match fs.read_up_to(&dir.join(frame_name(n)), left) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => break,
            Err(problem) if too_large(&problem) => {
                return Err(chain_too_large(cap));
            }
            Err(problem) => return Err(oversized_or_io(problem)),
        };
        loaded += bytes.len() as u64;
        let decoded = decode::<FrameHeader>(&bytes);
        if let Some(read) = &decoded
            && read.header.v > FORMAT
        {
            return Err(OpenError::Damaged(
                "a newer Ardia saved this sync state".into(),
            ));
        }
        let fits = decoded.as_ref().is_some_and(|read| {
            read.header.generation == generation
                && read.header.n == n
                && read.header.prev == prev
                && read.header.kind == "frame"
        });
        if !fits {
            match fs.present(&dir.join(frame_name(n + 1))) {
                Ok(false) => break,
                Ok(true) => {
                    return Err(OpenError::Damaged(format!(
                        "saved step {n} is unreadable but later steps exist"
                    )));
                }
                Err(problem) => return Err(OpenError::Io(problem.to_string())),
            }
        }
        let Some(Decoded {
            header,
            header_text,
            sealed,
        }) = decoded
        else {
            break;
        };
        prev = hash_hex(&bytes);
        frames.push(ReadFrame {
            header,
            header_text,
            sealed,
            hash: prev.clone(),
            len: bytes.len() as u64,
        });
        n += 1;
    }
    Ok(frames)
}

struct Read {
    folding: Folding,
    last_hash: String,
    bytes: u64,
}

fn fold_read(
    snapshot: &ReadSnapshot,
    frames: &[ReadFrame],
    keys: Option<&SyncKeys>,
) -> Option<Read> {
    let snapshot_body = match (keys, snapshot.header.setup.is_some()) {
        (Some(keys), true) => match open_body::<SnapshotBody>(
            keys,
            snapshot.header.generation,
            0,
            &snapshot.header_text,
            snapshot.sealed.as_deref(),
        ) {
            Body::Open(body) => Some(body),
            Body::Absent => Some(SnapshotBody::default()),
            Body::Unreadable => return None,
        },
        (None, true) => None,
        (_, false) => Some(SnapshotBody::default()),
    };
    let mut folding = Folding::from_snapshot(&snapshot.header, snapshot_body);
    let mut last_hash = snapshot.hash.clone();
    let mut bytes = 0;
    for frame in frames {
        folding.apply_header(&frame.header);
        if let (Some(keys), false) = (keys, folding.locked) {
            match open_body::<FrameBody>(
                keys,
                frame.header.generation,
                frame.header.n,
                &frame.header_text,
                frame.sealed.as_deref(),
            ) {
                Body::Open(body) => {
                    folding.next_frame();
                    folding.apply_body(&body);
                }
                Body::Absent => {}
                Body::Unreadable => return None,
            }
        }
        last_hash = frame.hash.clone();
        bytes += frame.len;
    }
    Some(Read {
        folding,
        last_hash,
        bytes,
    })
}

fn read_current(fs: &dyn Durable, root: &Path) -> Result<Option<u64>, OpenError> {
    match current_bytes(fs, root) {
        Ok(None) => Ok(None),
        Ok(Some(bytes)) => codec::decode_current(&bytes)
            .map(Some)
            .ok_or_else(|| OpenError::Damaged("CURRENT doesn't parse".into())),
        Err(problem) => Err(oversized_or_io(problem)),
    }
}

fn read_doc_once(fs: &dyn Durable, root: &Path, generation: u64) -> Result<SyncDoc, OpenError> {
    let snapshot = read_snapshot(fs, root, generation)?;
    let mut doc = snapshot.header.doc.clone();
    for frame in read_frames(fs, root, &snapshot)? {
        if let Some(next) = frame.header.doc {
            doc = next;
        }
    }
    Ok(codec::doc_of(&doc))
}

const READ_ATTEMPTS: usize = 4;

pub fn read_head_doc(fs: &dyn Durable, data_dir: &Path) -> Result<Option<SyncDoc>, OpenError> {
    let root = store_root(data_dir);
    for _ in 0..READ_ATTEMPTS {
        let Some(generation) = read_current(fs, &root)? else {
            return Ok(None);
        };
        let read = read_doc_once(fs, &root, generation);
        if read_current(fs, &root)? == Some(generation) {
            return read.map(Some);
        }
    }
    Err(OpenError::Io(
        "sync's state kept changing while it was read, so try again".into(),
    ))
}

fn step_header(
    txn: &Txn,
    generation: u64,
    n: u64,
    prev: String,
    acks: Vec<EffectId>,
) -> FrameHeader {
    FrameHeader {
        v: FORMAT,
        kind: "frame".into(),
        generation,
        n,
        prev,
        doc: txn.doc.as_ref().map(codec::doc_value),
        effects: txn
            .effects
            .iter()
            .enumerate()
            .map(|(i, effect)| Listed {
                id: format!("g{generation}.f{n}.{i}"),
                effect: effect.clone(),
            })
            .collect(),
        acks,
    }
}

fn refused_open(consent: Option<&Consent>, problem: OpenError) -> OpenError {
    match &problem {
        OpenError::Damaged(_) => counts::add_for(consent, DAMAGED, 1),
        OpenError::Oversized(why) => {
            counts::add_for(consent, OVERSIZED_OPENS, 1);
            log::error!("[sync] refused to load an oversized saved state: {why}");
        }
        _ => {}
    }
    problem
}

impl SyncStore {
    pub fn open(data_dir: &Path, fs: Arc<dyn Durable>) -> Result<SyncStore, OpenError> {
        let consent = counts::consent_in_scope();
        if fs.ubiquitous(data_dir) {
            counts::add_for(consent.as_ref(), UBIQUITOUS_DIR, 1);
            return Err(OpenError::Ubiquitous);
        }
        let root = store_root(data_dir);
        fs.create_dir(&root)
            .map_err(|e| OpenError::Io(e.to_string()))?;
        let lock = match fs.lock(&root.join(LOCK)) {
            Ok(lock) => lock,
            Err(problem) if problem.kind() == std::io::ErrorKind::WouldBlock => {
                return Err(OpenError::Busy);
            }
            Err(problem) => return Err(OpenError::Io(problem.to_string())),
        };
        let mut store = SyncStore {
            root: root.clone(),
            fs: fs.clone(),
            _lock: Some(lock),
            keys: None,
            head: Head::default(),
            initialized: false,
            last_hash: String::new(),
            snapshot_bytes: 0,
            bytes: 0,
            compacted_at: now_ms(),
            dirty: HashMap::new(),
            owe_seq: 0,
            acks_queued: Vec::new(),
            closed: false,
            pending_read: None,
            recovered: false,
            unsynced: Vec::new(),
            stale_marks: HashSet::new(),
            owed_on_confirm: Vec::new(),
            clear_dirty_on_confirm: None,
            remove_on_confirm: Vec::new(),
            closed_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let current = match read_current(fs.as_ref(), &root) {
            Ok(current) => current,
            Err(problem) => return Err(refused_open(consent.as_ref(), problem)),
        };
        let Some(generation) = current else {
            store.unsynced = vec![data_dir.to_path_buf()];
            if store.confirm_synced() == Ok(true) {
                store.sweep(None);
            }
            return Ok(store);
        };
        let read = read_snapshot(fs.as_ref(), &root, generation).and_then(|snapshot| {
            let frames = read_frames(fs.as_ref(), &root, &snapshot)?;
            Ok((snapshot, frames))
        });
        let (snapshot, frames) = match read {
            Ok(read) => read,
            Err(problem) => return Err(refused_open(consent.as_ref(), problem)),
        };
        store.initialized = true;
        store.pending_read = Some((snapshot, frames));
        store.refold(consent.as_ref());
        store.stale_marks = store
            .head
            .effects
            .iter()
            .filter(|listed| !listed.effect.runs_again_at_launch())
            .map(|listed| listed.id.clone())
            .collect();
        store.unsynced = vec![
            data_dir.to_path_buf(),
            root.clone(),
            root.join(gen_dir(generation)),
        ];
        if store.confirm_synced() == Ok(true) {
            store.sweep(Some(generation));
        }
        if store.recovered {
            counts::add_for(consent.as_ref(), LAUNCH_RECOVERIES, 1);
        }
        Ok(store)
    }

    fn sweep(&mut self, keep: Option<u64>) {
        let Ok(names) = self.fs.list(&self.root) else {
            return;
        };
        for name in names {
            if name.ends_with(".tmp") {
                let _ = self.fs.remove(&self.root.join(&name));
                continue;
            }
            if let Some(generation) = codec::parse_gen_dir(&name)
                && Some(generation) != keep
            {
                self.recovered = true;
                let _ = self.fs.remove_dir_all(&self.root.join(&name));
            }
        }
        let Some(generation) = keep else {
            return;
        };
        let dir = self.root.join(gen_dir(generation));
        let last = self.head.id.n;
        for name in self.fs.list(&dir).unwrap_or_default() {
            let stale_frame = name
                .strip_prefix('f')
                .and_then(|rest| rest.strip_suffix(".nns"))
                .and_then(|n| n.parse::<u64>().ok())
                .is_some_and(|n| n > last);
            if stale_frame || name.ends_with(".tmp") {
                if stale_frame {
                    self.recovered = true;
                }
                let _ = self.fs.remove(&dir.join(&name));
            }
        }
    }

    fn refold(&mut self, consent: Option<&Consent>) {
        let Some((snapshot, frames)) = &self.pending_read else {
            return;
        };
        let read = match fold_read(snapshot, frames, self.keys.as_deref()) {
            Some(read) => read,
            None => {
                let mut headers = fold_read(snapshot, frames, None).expect("headers fold");
                headers.folding.locked = true;
                headers
            }
        };
        if read.folding.foreign > 0 {
            counts::add_for(consent, FOREIGN_ENTRIES, read.folding.foreign);
        }
        self.head = read.folding.head();
        self.last_hash = read.last_hash;
        self.snapshot_bytes = snapshot.len;
        self.bytes = read.bytes;
    }

    pub fn initialized(&self) -> bool {
        self.initialized
    }

    pub fn closed(&self) -> bool {
        self.closed
    }

    pub fn close(&mut self) {
        self.closed = true;
        self.closed_flag
            .store(true, std::sync::atomic::Ordering::Release);
        self._lock = None;
    }

    pub fn closed_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.closed_flag.clone()
    }

    pub fn head(&self) -> &Head {
        &self.head
    }

    pub fn keys(&self) -> Option<&Arc<SyncKeys>> {
        self.keys.as_ref()
    }

    pub fn unlock(&mut self, keys: Arc<SyncKeys>) -> Result<(), CommitError> {
        let consent = counts::consent_in_scope();
        if self.closed {
            return Err(CommitError::Closed);
        }
        self.keys = Some(keys);
        if self.pending_read.is_some() {
            self.refold(consent.as_ref());
            if self.head.locked {
                return Err(CommitError::Locked);
            }
            self.pending_read = None;
        }
        Ok(())
    }

    pub fn owe(
        &mut self,
        scope: &str,
        records: impl IntoIterator<Item = String>,
        base: impl IntoIterator<Item = String>,
    ) {
        self.owe_seq += 1;
        let at = self.owe_seq;
        let owed = self.dirty.entry(scope.to_owned()).or_default();
        owed.records
            .extend(records.into_iter().map(|key| (key, at)));
        owed.base.extend(base.into_iter().map(|key| (key, at)));
    }

    pub fn owed(&self, scope: &str) -> Owed {
        let dirty = self.dirty.get(scope);
        Owed {
            scope: scope.to_owned(),
            records: dirty
                .map(|d| d.records.keys().cloned().collect())
                .unwrap_or_default(),
            base: dirty
                .map(|d| d.base.keys().cloned().collect())
                .unwrap_or_default(),
            at: self.owe_seq,
        }
    }

    fn settle_owed(&mut self, tokens: &[Owed]) {
        for token in tokens {
            let Some(owed) = self.dirty.get_mut(&token.scope) else {
                continue;
            };
            owed.records
                .retain(|key, at| !(token.records.contains(key) && *at <= token.at));
            owed.base
                .retain(|key, at| !(token.base.contains(key) && *at <= token.at));
            if owed.records.is_empty() && owed.base.is_empty() {
                self.dirty.remove(&token.scope);
            }
        }
    }

    fn clear_owed_up_to(&mut self, at: u64) {
        for owed in self.dirty.values_mut() {
            owed.records.retain(|_, owed_at| *owed_at > at);
            owed.base.retain(|_, owed_at| *owed_at > at);
        }
        self.dirty
            .retain(|_, owed| !owed.records.is_empty() || !owed.base.is_empty());
    }

    fn writable(&mut self, base: HeadId) -> Result<(), CommitError> {
        if self.closed {
            return Err(CommitError::Closed);
        }
        if !self.initialized {
            return Err(CommitError::Invalid(
                "the sync store isn't set up yet".into(),
            ));
        }
        if base != self.head.id {
            return Err(CommitError::Stale);
        }
        self.confirm_synced().map(|_| ())
    }

    fn confirm_synced(&mut self) -> Result<bool, CommitError> {
        let pending = std::mem::take(&mut self.unsynced);
        let mut still = Vec::new();
        let mut failed = None;
        for dir in pending {
            if failed.is_some() {
                still.push(dir);
                continue;
            }
            match flush_dir_barrier(self.fs.as_ref(), &dir) {
                Ok(Barrier::Strong) => {}
                Ok(Barrier::Weak) => still.push(dir),
                Err(problem) => {
                    still.push(dir);
                    failed = Some(problem);
                }
            }
        }
        self.unsynced = still;
        if let Some(problem) = failed {
            return Err(CommitError::Io(problem.to_string()));
        }
        if !self.unsynced.is_empty() {
            return Ok(false);
        }
        self.confirmed();
        Ok(true)
    }

    pub fn durable(&mut self) -> bool {
        matches!(self.confirm_synced(), Ok(true))
    }

    fn pend(&mut self, dir: PathBuf) {
        if !self.unsynced.contains(&dir) {
            self.unsynced.push(dir);
        }
    }

    fn finish(&mut self, unconfirmed: Option<CommitError>) -> Result<HeadId, CommitError> {
        if !self.unsynced.is_empty() {
            return Err(unconfirmed.unwrap_or_else(|| {
                CommitError::Unsynced(
                    "this step is visible but an earlier step it depends on isn't confirmed yet"
                        .into(),
                )
            }));
        }
        self.confirmed();
        Ok(self.head.id)
    }

    fn confirmed(&mut self) {
        let owed = std::mem::take(&mut self.owed_on_confirm);
        self.settle_owed(&owed);
        if let Some(at) = self.clear_dirty_on_confirm.take() {
            self.clear_owed_up_to(at);
        }
        for dir in std::mem::take(&mut self.remove_on_confirm) {
            let _ = self.fs.remove_dir_all(&dir);
        }
    }

    pub fn synced(&self) -> bool {
        self.unsynced.is_empty()
    }

    fn readable_back(
        &self,
        consent: Option<&Consent>,
        what: &str,
        len: Option<u64>,
    ) -> Result<(), CommitError> {
        let cap = loaded_state_cap(self.fs.as_ref());
        let Some(len) = len else {
            return Err(CommitError::Io(format!("{what} couldn't be measured")));
        };
        if len <= cap {
            return Ok(());
        }
        counts::add_for(consent, OVERSIZED_WRITES, 1);
        let problem = format!(
            "{what} would be {len} bytes, over the {cap} a sync file may be read back at, so nothing was saved and the last saved state stays"
        );
        log::error!("[sync] {problem}");
        Err(CommitError::Io(problem))
    }

    fn check_entries(&self, txn: &Txn) -> Result<(), CommitError> {
        if txn.entries.is_empty() {
            return Ok(());
        }
        if self.head.setup.is_none() || txn.setup != self.head.setup {
            return Err(CommitError::WrongSetup);
        }
        if self.head.locked || self.keys.is_none() {
            return Err(CommitError::Locked);
        }
        chunk_counts(&txn.entries).map_err(CommitError::Invalid)?;
        let mut sgens: BTreeMap<&str, Option<&str>> = BTreeMap::new();
        for entry in &txn.entries {
            let scope = entry.scope();
            let known = match sgens.get(scope) {
                Some(known) => *known,
                None => self.head.sgens.get(scope).map(String::as_str),
            };
            match entry {
                Entry::Reset { sgen, .. } => {
                    sgens.insert(scope, Some(sgen));
                }
                Entry::Drop { .. } => {
                    sgens.insert(scope, None);
                }
                _ => {
                    if entry.sgen() != known {
                        return Err(CommitError::Invalid(format!(
                            "{scope} changed incarnation before this step was saved"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn commit(&mut self, base: HeadId, mut txn: Txn) -> Result<HeadId, CommitError> {
        let consent = counts::consent_in_scope();
        self.writable(base)?;
        if txn.is_empty() && self.acks_queued.is_empty() {
            self.owed_on_confirm.extend(txn.owed);
            return self.finish(None);
        }
        let acks_only = txn.is_empty();
        self.check_entries(&txn)?;
        if let Some(doc) = &txn.doc {
            one_link_per_sync_id(doc).map_err(CommitError::Invalid)?;
        }
        let n = self.head.id.n + 1;
        let generation = self.head.id.generation;
        let header = step_header(
            &txn,
            generation,
            n,
            self.last_hash.clone(),
            self.acks_queued.clone(),
        );
        let clock = if self.head.locked {
            None
        } else {
            txn.clock.clone()
        };
        let body = (!txn.entries.is_empty() || clock.is_some()).then(|| FrameBody {
            clock,
            entries: std::mem::take(&mut txn.entries),
        });
        if body.is_some() && self.keys.is_none() {
            return Err(CommitError::Locked);
        }
        let measured = encoded_len(&header, body.as_ref());
        let loaded = measured.map(|len| self.snapshot_bytes + self.bytes + len);
        let cap = loaded_state_cap(self.fs.as_ref());
        let over = loaded.is_some_and(|len| len > cap);
        let fits_after_compaction = || {
            let (_, compacted) = self.measured_compaction();
            let step = if acks_only {
                Some(0)
            } else {
                let next = step_header(&txn, generation + 1, 1, hash_hex(b""), Vec::new());
                encoded_len(&next, body.as_ref())
            };
            compacted
                .zip(step)
                .is_some_and(|(snapshot, step)| snapshot.saturating_add(step) <= cap)
        };
        if over && self.head.id.n > 0 && fits_after_compaction() {
            let compacted = match self.compact(base) {
                Ok(id) => Some(id),
                Err(CommitError::Unsynced(_)) => Some(self.head.id),
                Err(CommitError::Io(problem)) => return Err(CommitError::Io(problem)),
                Err(_) => None,
            };
            if let Some(id) = compacted {
                counts::add_for(consent.as_ref(), COMPACTED_TO_FIT, 1);
                if let Some(body) = body {
                    txn.entries = body.entries;
                }
                return self.commit(id, txn);
            }
        }
        self.readable_back(consent.as_ref(), "the saved state with this step", loaded)?;
        let sealing = body.as_ref().zip(self.keys.as_deref());
        let encoded = encode(&header, generation, n, sealing)
            .ok_or_else(|| CommitError::Io("the step couldn't be sealed".into()))?;
        debug_assert_eq!(Some(encoded.bytes.len() as u64), measured);
        let dir = self.root.join(gen_dir(generation));
        let mut unconfirmed = None;
        match write_visible(self.fs.as_ref(), &dir, &frame_name(n), &encoded.bytes) {
            Ok(Barrier::Strong) => self.unsynced.retain(|pending| *pending != dir),
            Ok(Barrier::Weak) => {
                self.pend(dir.clone());
                unconfirmed = Some(CommitError::Unsynced(
                    "the disk can't confirm this step was saved".into(),
                ));
            }
            Err(WriteFailure {
                visible: false,
                problem,
            }) => {
                counts::add_for(consent.as_ref(), COMMIT_FAILURES, 1);
                return Err(io(problem));
            }
            Err(WriteFailure { problem, .. }) => {
                counts::add_for(consent.as_ref(), COMMIT_FAILURES, 1);
                self.pend(dir.clone());
                unconfirmed = Some(CommitError::Unsynced(problem.to_string()));
            }
        }
        let mut folding = Folding::from_head(std::mem::take(&mut self.head));
        folding.apply_header(&header);
        if let Some(body) = &body {
            folding.apply_body(body);
        }
        if folding.foreign > 0 {
            counts::add_for(consent.as_ref(), FOREIGN_ENTRIES, folding.foreign);
        }
        self.head = folding.head();
        self.last_hash = hash_hex(&encoded.bytes);
        self.bytes += encoded.bytes.len() as u64;
        if let Some((_, frames)) = &mut self.pending_read
            && let Some(read) = decode::<FrameHeader>(&encoded.bytes)
        {
            frames.push(ReadFrame {
                header: read.header,
                header_text: read.header_text,
                sealed: read.sealed,
                hash: self.last_hash.clone(),
                len: encoded.bytes.len() as u64,
            });
        }
        self.acks_queued.clear();
        self.owed_on_confirm.extend(txn.owed);
        debug_assert!(
            invariants::after_commit(&self.head).is_ok(),
            "{:?}",
            invariants::after_commit(&self.head)
        );
        self.finish(unconfirmed)
    }

    fn write_generation(
        &mut self,
        generation: u64,
        next: Generation,
        carried: Vec<Listed>,
    ) -> Result<HeadId, CommitError> {
        if next.setup.is_some() && next.keys.is_none() {
            return Err(CommitError::Locked);
        }
        one_link_per_sync_id(&next.doc).map_err(CommitError::Invalid)?;
        let mut effects = carried;
        effects.extend(next.effects.iter().enumerate().map(|(i, effect)| Listed {
            id: format!("g{generation}.f0.{i}"),
            effect: effect.clone(),
        }));
        let header = snapshot_header(
            generation,
            next.setup.as_ref(),
            next.device.as_ref(),
            &next.doc,
            effects,
        );
        let measured = snapshot_len(
            &header,
            next.setup.is_some(),
            &next.scopes,
            &next.sgens,
            next.clock.as_deref(),
        );
        self.write_measured_generation(generation, next, header, measured)
    }

    fn publish_snapshot_bytes(
        &mut self,
        generation: u64,
        bytes: &[u8],
        consent: Option<&Consent>,
    ) -> Result<Option<CommitError>, CommitError> {
        if !self.confirm_synced()? {
            return Err(CommitError::Io(
                "the disk hasn't confirmed sync's earlier steps, so a new state can't be published"
                    .into(),
            ));
        }
        let dir = self.root.join(gen_dir(generation));
        let strong = |barrier: Barrier| match barrier {
            Barrier::Strong => Ok(()),
            Barrier::Weak => Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "the disk can't confirm the new state was saved",
            )),
        };
        let prepared = self
            .fs
            .remove_dir_all(&dir)
            .and_then(
                |_| match write_visible(self.fs.as_ref(), &dir, SNAPSHOT, bytes) {
                    Ok(barrier) => strong(barrier),
                    Err(failure) => Err(failure.problem),
                },
            )
            .and_then(|_| flush_dir_barrier(self.fs.as_ref(), &self.root).and_then(strong));
        if let Err(problem) = prepared {
            counts::add_for(consent, COMMIT_FAILURES, 1);
            return Err(io(problem));
        }
        let mut unconfirmed = None;
        match write_visible(
            self.fs.as_ref(),
            &self.root,
            CURRENT,
            &codec::encode_current(generation),
        ) {
            Ok(Barrier::Strong) => {}
            Ok(Barrier::Weak) => {
                self.pend(self.root.clone());
                unconfirmed = Some(CommitError::Unsynced(
                    "the disk can't confirm the new state was published".into(),
                ));
            }
            Err(WriteFailure {
                visible: false,
                problem,
            }) => {
                counts::add_for(consent, COMMIT_FAILURES, 1);
                return Err(io(problem));
            }
            Err(WriteFailure { problem, .. }) => {
                counts::add_for(consent, COMMIT_FAILURES, 1);
                self.pend(self.root.clone());
                unconfirmed = Some(CommitError::Unsynced(problem.to_string()));
            }
        }
        Ok(unconfirmed)
    }

    fn write_measured_generation(
        &mut self,
        generation: u64,
        next: Generation,
        header: SnapshotHeader,
        measured: Option<u64>,
    ) -> Result<HeadId, CommitError> {
        let consent = counts::consent_in_scope();
        self.readable_back(consent.as_ref(), "the new state", measured)?;
        let body = next.setup.is_some().then_some(SnapshotBodyRef {
            clock: next.clock.as_deref(),
            scopes: &next.scopes,
            sgens: &next.sgens,
        });
        let sealing = match (&body, &next.keys) {
            (Some(body), Some(keys)) => Some((body, keys.as_ref())),
            _ => None,
        };
        let encoded = encode(&header, generation, 0, sealing)
            .ok_or_else(|| CommitError::Io("the generation couldn't be sealed".into()))?;
        debug_assert_eq!(Some(encoded.bytes.len() as u64), measured);
        let unconfirmed =
            self.publish_snapshot_bytes(generation, &encoded.bytes, consent.as_ref())?;
        let old = self.initialized.then_some(self.head.id.generation);
        let setup_changed = next.setup != self.head.setup;
        let keys = next.keys;
        let folding = if next.setup.is_some() {
            Folding::from_generation(&header, next.scopes, next.sgens, next.clock.as_deref())
        } else {
            Folding::from_generation(&header, Scopes::new(), BTreeMap::new(), None)
        };
        self.head = folding.head();
        self.keys = keys;
        self.initialized = true;
        self.last_hash = hash_hex(&encoded.bytes);
        self.snapshot_bytes = encoded.bytes.len() as u64;
        self.bytes = 0;
        self.compacted_at = now_ms();
        self.acks_queued.clear();
        self.pending_read = None;
        if setup_changed {
            self.clear_dirty_on_confirm = Some(self.owe_seq);
        }
        if let Some(old) = old.filter(|old| *old != generation) {
            let old_dir = self.root.join(gen_dir(old));
            self.unsynced
                .retain(|pending| !pending.starts_with(&old_dir));
            self.remove_on_confirm.push(old_dir);
        }
        debug_assert!(
            invariants::after_commit(&self.head).is_ok(),
            "{:?}",
            invariants::after_commit(&self.head)
        );
        self.finish(unconfirmed)
    }

    fn carried(&self, all: bool) -> Vec<Listed> {
        let done: HashSet<&str> = self.acks_queued.iter().map(String::as_str).collect();
        self.head
            .effects
            .iter()
            .filter(|listed| !done.contains(listed.id.as_str()))
            .filter(|listed| all || survives_new_setup(&listed.effect))
            .cloned()
            .collect()
    }

    pub fn install(&mut self, first: Generation) -> Result<HeadId, CommitError> {
        if self.closed {
            return Err(CommitError::Closed);
        }
        if self.initialized {
            return Err(CommitError::Stale);
        }
        let generation = self
            .fs
            .list(&self.root)
            .unwrap_or_default()
            .iter()
            .filter_map(|name| codec::parse_gen_dir(name))
            .max()
            .unwrap_or(0)
            + 1;
        self.write_generation(generation, first, Vec::new())
    }

    pub fn regenerate(&mut self, base: HeadId, next: Generation) -> Result<HeadId, CommitError> {
        self.writable(base)?;
        let carried = if next.setup == self.head.setup {
            self.carried(next.carry_effects)
        } else {
            self.carried(false)
        };
        self.write_generation(self.head.id.generation + 1, next, carried)
    }

    pub fn begin_setup(
        &mut self,
        base: HeadId,
        setup: SetupId,
        device: String,
        doc: SyncDoc,
        keys: Arc<SyncKeys>,
    ) -> Result<HeadId, CommitError> {
        self.regenerate(
            base,
            Generation {
                setup: Some(setup),
                device: Some(device),
                doc,
                scopes: Scopes::new(),
                sgens: BTreeMap::new(),
                clock: None,
                effects: Vec::new(),
                carry_effects: false,
                keys: Some(keys),
            },
        )
    }

    pub fn stop(
        &mut self,
        base: HeadId,
        doc: SyncDoc,
        delete_chain: Option<String>,
    ) -> Result<HeadId, CommitError> {
        if doc.enabled {
            return Err(CommitError::Invalid(
                "a stopped sync doc must be off".into(),
            ));
        }
        let consent = counts::consent_in_scope();
        let mut effects = Vec::new();
        let mut held = false;
        if let Some(device) = self.head.device.clone() {
            if let Some(folder) = delete_chain {
                effects.push(Effect::DeleteChain {
                    folder,
                    device: device.clone(),
                });
            }
            if let Some(account) = self
                .head
                .doc
                .folder
                .as_deref()
                .and_then(ardia_ui::sync_api::google_drive_account)
            {
                effects.push(Effect::ForgetDrive {
                    account: account.to_owned(),
                });
            }
            let data_dir = self.root.parent().unwrap_or(&self.root).to_path_buf();
            if migrate::sealed_legacy_left(self.fs.as_ref(), &data_dir) {
                self.writable(base)?;
                migrate::hold_key(self.fs.as_ref(), &data_dir, &device).map_err(io)?;
                held = true;
            } else {
                effects.push(Effect::ForgetKey { device });
            }
        }
        let stopped = self.regenerate(
            base,
            Generation {
                setup: None,
                device: None,
                doc,
                scopes: Scopes::new(),
                sgens: BTreeMap::new(),
                clock: None,
                effects,
                carry_effects: false,
                keys: None,
            },
        )?;
        if held {
            counts::add_for(consent.as_ref(), migrate::LEGACY_KEYS_HELD, 1);
            log::warn!(
                "[sync] sync was turned off, and its key is kept because old sync files it sealed are still here"
            );
        }
        Ok(stopped)
    }

    pub fn bytes_limit(&self) -> u64 {
        self.snapshot_bytes
            .clamp(BYTES_LIMIT, MAX_COMPACT_BYTES_LIMIT)
    }

    pub fn compaction_due(&self, now: i64) -> bool {
        self.head.id.n >= FRAMES_LIMIT
            || self.bytes >= self.bytes_limit()
            || (self.head.id.n > 0 && now - self.compacted_at >= COMPACT_EVERY_MS)
    }

    fn measured_compaction(&self) -> (SnapshotHeader, Option<u64>) {
        let head = &self.head;
        let header = snapshot_header(
            head.id.generation + 1,
            head.setup.as_ref(),
            head.device.as_ref(),
            &head.doc,
            self.carried(true),
        );
        let measured = snapshot_len(
            &header,
            head.setup.is_some(),
            &head.scopes,
            &head.sgens,
            head.clock.as_deref(),
        );
        (header, measured)
    }

    pub fn compact(&mut self, base: HeadId) -> Result<HeadId, CommitError> {
        self.writable(base)?;
        if self.head.locked {
            return Err(CommitError::Locked);
        }
        if self.head.setup.is_some() && self.keys.is_none() {
            return Err(CommitError::Locked);
        }
        let head = self.head.clone();
        let generation = head.id.generation + 1;
        let (header, measured) = self.measured_compaction();
        let consent = counts::consent_in_scope();
        self.readable_back(consent.as_ref(), "the new state", measured)?;
        one_link_per_sync_id(&head.doc).map_err(CommitError::Invalid)?;
        let body = head.setup.is_some().then_some(SnapshotBodyRef {
            clock: head.clock.as_deref(),
            scopes: &head.scopes,
            sgens: &head.sgens,
        });
        let sealing = match (&body, &self.keys) {
            (Some(body), Some(keys)) => Some((body, keys.as_ref())),
            _ => None,
        };
        let encoded = encode(&header, generation, 0, sealing)
            .ok_or_else(|| CommitError::Io("the generation couldn't be sealed".into()))?;
        debug_assert_eq!(Some(encoded.bytes.len() as u64), measured);
        let unconfirmed =
            self.publish_snapshot_bytes(generation, &encoded.bytes, consent.as_ref())?;
        let old = self.initialized.then_some(head.id.generation);
        self.head = Head {
            id: HeadId { generation, n: 0 },
            setup: head.setup,
            device: head.device,
            doc: head.doc,
            scopes: head.scopes,
            sgens: head.sgens,
            clock: head.clock,
            effects: Arc::new(header.effects),
            locked: false,
        };
        self.initialized = true;
        self.last_hash = hash_hex(&encoded.bytes);
        self.bytes = 0;
        self.snapshot_bytes = encoded.bytes.len() as u64;
        self.compacted_at = now_ms();
        self.acks_queued.clear();
        self.pending_read = None;
        if let Some(old) = old.filter(|old| *old != generation) {
            let old_dir = self.root.join(gen_dir(old));
            self.unsynced
                .retain(|pending| !pending.starts_with(&old_dir));
            self.remove_on_confirm.push(old_dir);
        }
        debug_assert!(
            invariants::after_commit(&self.head).is_ok(),
            "{:?}",
            invariants::after_commit(&self.head)
        );
        let compacted = self.finish(unconfirmed)?;
        self.sweep_legacy(compacted.generation);
        Ok(compacted)
    }

    fn sweep_legacy(&mut self, below: u64) {
        for name in self.fs.list(&self.root).unwrap_or_default() {
            let older = name
                .strip_prefix("legacy-g")
                .and_then(|n| n.parse::<u64>().ok())
                .is_some_and(|n| n < below);
            if older && !migrate::holds_unread_parts(self.fs.as_ref(), &self.root.join(&name)) {
                let _ = self.fs.remove_dir_all(&self.root.join(&name));
            }
        }
    }

    pub fn pending_drive_cleanup(&self) -> Option<&str> {
        self.head
            .effects
            .iter()
            .find_map(|item| match &item.effect {
                Effect::ForgetDrive { account } if !self.acks_queued.contains(&item.id) => {
                    Some(account.as_str())
                }
                _ => None,
            })
    }

    pub fn run_effects(&mut self, outside: &dyn Outside, at_launch: bool) -> usize {
        let consent: Option<Consent> = counts::consent_in_scope();
        if self.closed || self.confirm_synced() != Ok(true) {
            return 0;
        }
        let queued: HashSet<String> = self.acks_queued.iter().cloned().collect();
        let listed = self.head.effects.clone();
        let stale = self.stale_marks.clone();
        let data_dir = self.root.parent().map(Path::to_path_buf);
        let fs = self.fs.clone();
        let holds = std::cell::OnceCell::new();
        let held = |device: &str| {
            let Some(data_dir) = &data_dir else {
                return false;
            };
            let (keys, sealed) = holds.get_or_init(|| {
                (
                    migrate::read_held_keys(fs.as_ref(), data_dir),
                    migrate::sealed_legacy_left(fs.as_ref(), data_dir),
                )
            });
            *sealed
                || keys
                    .as_ref()
                    .map_or(true, |keys| keys.iter().any(|key| key == device))
        };
        let ran = run_listed(
            &listed,
            &|id| queued.contains(id),
            &|item| stale.contains(&item.id),
            &held,
            outside,
            at_launch,
        );
        if at_launch && !ran.done.is_empty() {
            counts::add_for(consent.as_ref(), LAUNCH_RECOVERIES, 1);
        }
        let done = ran.done.len();
        self.acks_queued.extend(ran.done);
        done
    }

    pub fn flush_acks(&mut self) -> Result<Option<HeadId>, CommitError> {
        if self.acks_queued.is_empty() {
            return Ok(None);
        }
        let base = self.head.id;
        self.commit(base, Txn::default()).map(Some)
    }

    pub fn acks_queued(&self) -> &[EffectId] {
        &self.acks_queued
    }
}

fn snapshot_header(
    generation: u64,
    setup: Option<&SetupId>,
    device: Option<&String>,
    doc: &SyncDoc,
    effects: Vec<Listed>,
) -> SnapshotHeader {
    SnapshotHeader {
        v: FORMAT,
        kind: "snapshot".into(),
        generation,
        setup: setup.cloned(),
        device: device.cloned(),
        doc: codec::doc_value(doc),
        effects,
    }
}

fn snapshot_len(
    header: &SnapshotHeader,
    sealed: bool,
    scopes: &Scopes,
    sgens: &BTreeMap<String, Sgen>,
    clock: Option<&str>,
) -> Option<u64> {
    let body = sealed.then_some(codec::SnapshotBodyRef {
        clock,
        scopes,
        sgens,
    });
    encoded_len(header, body.as_ref())
}
