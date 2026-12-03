use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use ardia_state::sync::SyncDoc;
use ardia_state::sync_engine::scope::ScopeState;
use ardia_state::sync_engine::{Clock, apply_batches, restore_journal};
use serde_json::{Value, json};

use super::codec::{FrameBody, FrameHeader, SnapshotBody, SnapshotHeader, StoredScope, doc_of};
use super::model::Scopes;
use super::model::{Entry, Head, HeadId, Listed, SetupId, Sgen};

pub struct Folding {
    pub generation: u64,
    pub n: u64,
    pub setup: Option<SetupId>,
    pub device: Option<String>,
    pub doc: SyncDoc,
    pub scopes: Scopes,
    pub sgens: BTreeMap<String, Sgen>,
    pub clock: Clock,
    pub effects: Vec<Listed>,
    pub locked: bool,
    pub foreign: u64,
    assembly: apply_batches::Assembly,
}

impl Folding {
    pub fn from_snapshot(header: &SnapshotHeader, body: Option<SnapshotBody>) -> Folding {
        let locked = body.is_none() && header.setup.is_some();
        let body = body.unwrap_or_default();
        let device = header.device.clone().unwrap_or_default();
        let mut clock = Clock::new(&device, body.clock.as_deref());
        let mut scopes = Scopes::new();
        let mut sgens = BTreeMap::new();
        let mut foreign = 0;
        for (name, StoredScope { sgen, state }) in body.scopes {
            match ScopeState::from_value(&state) {
                Some(state) => {
                    for record in state.records.values() {
                        clock.observe(&record.h);
                    }
                    scopes.insert(name.clone(), state);
                    sgens.insert(name, sgen);
                }
                None => foreign += 1,
            }
        }
        Folding {
            generation: header.generation,
            n: 0,
            setup: header.setup.clone(),
            device: header.device.clone(),
            doc: doc_of(&header.doc),
            scopes,
            sgens,
            clock,
            effects: header.effects.clone(),
            locked,
            foreign,
            assembly: apply_batches::Assembly::default(),
        }
    }

    pub fn from_generation(
        header: &SnapshotHeader,
        scopes: Scopes,
        sgens: BTreeMap<String, Sgen>,
        clock: Option<&str>,
    ) -> Folding {
        let device = header.device.clone().unwrap_or_default();
        let mut clock = Clock::new(&device, clock);
        let mut kept_scopes = Scopes::new();
        let mut kept_sgens = BTreeMap::new();
        for (name, state) in scopes {
            let Some(sgen) = sgens.get(&name).cloned() else {
                continue;
            };
            for record in state.records.values() {
                clock.observe(&record.h);
            }
            kept_scopes.insert(name.clone(), state);
            kept_sgens.insert(name, sgen);
        }
        Folding {
            generation: header.generation,
            n: 0,
            setup: header.setup.clone(),
            device: header.device.clone(),
            doc: doc_of(&header.doc),
            scopes: kept_scopes,
            sgens: kept_sgens,
            clock,
            effects: header.effects.clone(),
            locked: false,
            foreign: 0,
            assembly: apply_batches::Assembly::default(),
        }
    }

    pub fn from_head(head: Head) -> Folding {
        let device = head.device.clone().unwrap_or_default();
        Folding {
            generation: head.id.generation,
            n: head.id.n,
            setup: head.setup,
            device: head.device,
            doc: Arc::unwrap_or_clone(head.doc),
            scopes: Arc::unwrap_or_clone(head.scopes),
            sgens: Arc::unwrap_or_clone(head.sgens),
            clock: Clock::new(&device, head.clock.as_deref()),
            effects: Arc::unwrap_or_clone(head.effects),
            locked: head.locked,
            foreign: 0,
            assembly: apply_batches::Assembly::default(),
        }
    }

    pub fn next_frame(&mut self) {
        self.assembly = apply_batches::Assembly::default();
    }

    pub fn apply_header(&mut self, header: &FrameHeader) {
        self.n = header.n;
        if let Some(doc) = &header.doc {
            self.doc = doc_of(doc);
        }
        if !header.acks.is_empty() {
            let acked: HashSet<&str> = header.acks.iter().map(String::as_str).collect();
            self.effects
                .retain(|listed| !acked.contains(listed.id.as_str()));
        }
        self.effects.extend(header.effects.iter().cloned());
    }

    pub fn apply_body(&mut self, body: &FrameBody) {
        if let Some(clock) = &body.clock {
            self.clock.observe(clock);
        }
        for entry in &body.entries {
            self.apply_entry(entry);
        }
    }

    fn owns(&self, scope: &str, sgen: &str) -> bool {
        self.sgens.get(scope).map(String::as_str) == Some(sgen) && self.scopes.contains_key(scope)
    }

    fn apply_entry(&mut self, entry: &Entry) {
        match entry {
            Entry::Reset { scope, sgen, state } => match ScopeState::from_value(state) {
                Some(state) => {
                    for record in state.records.values() {
                        self.clock.observe(&record.h);
                    }
                    self.scopes.insert(scope.clone(), state);
                    self.sgens.insert(scope.clone(), sgen.clone());
                }
                None => self.foreign += 1,
            },
            Entry::Drop { scope } => {
                self.scopes.shift_remove(scope);
                self.sgens.remove(scope);
            }
            Entry::Delta {
                scope,
                sgen,
                records,
                base,
                files,
                rest,
            } => {
                if !self.owns(scope, sgen) {
                    self.foreign += 1;
                    return;
                }
                let Some(before) = self.scopes.get_mut(scope) else {
                    return;
                };
                let mut kept_records = std::mem::take(&mut before.records);
                let mut kept_base = std::mem::take(&mut before.base);
                let kept_files = files.as_ref().map(|file_delta| {
                    let mut kept = std::mem::take(&mut before.files);
                    for (key, meta) in file_delta {
                        match meta {
                            Some(meta) => {
                                kept.insert(key.clone(), meta.clone());
                            }
                            None => {
                                kept.shift_remove(key);
                            }
                        }
                    }
                    kept
                });
                for (key, record) in records {
                    match record {
                        Some(record) => {
                            self.clock.observe(&record.h);
                            kept_records.insert(key.clone(), record.clone());
                        }
                        None => {
                            kept_records.shift_remove(key);
                        }
                    }
                }
                for (key, json) in base {
                    match json {
                        Some(json) => {
                            kept_base.insert(key.clone(), json.clone());
                        }
                        None => {
                            kept_base.shift_remove(key);
                        }
                    }
                }
                let mut rest = rest.as_object().cloned().unwrap_or_default();
                let applying = apply_batches::batches_from_rest(&rest, before.applying.as_ref());
                rest.shift_remove("applying");
                rest.shift_remove("applyingIds");
                rest.shift_remove("applyingTrimmed");
                rest.insert("records".into(), json!({}));
                rest.insert("base".into(), json!({}));
                if kept_files.is_some() {
                    rest.insert("files".into(), json!({}));
                }
                let mut next = ScopeState::from_value(&Value::Object(rest)).unwrap_or_default();
                next.records = kept_records;
                next.base = kept_base;
                if let Some(kept_files) = kept_files {
                    next.files = kept_files;
                }
                next.applying = applying;
                *before = next;
            }
            Entry::Applying { scope, sgen, chunk } => {
                if !self.owns(scope, sgen) {
                    self.foreign += 1;
                    return;
                }
                let live: HashSet<String> = std::iter::once(scope.clone()).collect();
                let mut by_scope = serde_json::Map::new();
                by_scope.insert(scope.clone(), Value::Array(vec![chunk.clone()]));
                apply_batches::replay_applying(
                    &mut self.scopes,
                    &Value::Object(by_scope),
                    &live,
                    &mut self.assembly,
                );
            }
            Entry::Outgoing { scope, sgen, files } => {
                if !self.owns(scope, sgen) {
                    self.foreign += 1;
                    return;
                }
                let Some(state) = self.scopes.get_mut(scope) else {
                    return;
                };
                let written = state.written_seq();
                restore_journal(state, files, &mut self.clock, written);
            }
        }
    }

    pub fn head(self) -> Head {
        let clock = self.clock.last();
        Head {
            id: HeadId {
                generation: self.generation,
                n: self.n,
            },
            setup: self.setup,
            device: self.device,
            doc: Arc::new(self.doc),
            scopes: Arc::new(self.scopes),
            sgens: Arc::new(self.sgens),
            clock: (!clock.is_empty()).then_some(clock),
            effects: Arc::new(self.effects),
            locked: self.locked,
        }
    }
}

pub fn chunk_counts(entries: &[Entry]) -> Result<(), String> {
    let mut parts: HashMap<(String, i64), (u64, std::collections::BTreeSet<u64>)> = HashMap::new();
    for entry in entries {
        let Entry::Applying { scope, chunk, .. } = entry else {
            continue;
        };
        let Some(batch) = apply_batches::batch_of(chunk) else {
            return Err(format!("a write-ahead part in {scope} isn't a batch"));
        };
        let n_raw = chunk.get("n");
        let i_raw = chunk.get("i");
        let n = match n_raw {
            None => 1,
            Some(n) => n
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or("a part count isn't valid")?,
        };
        let i = match (i_raw, n_raw) {
            (None, None) => 0,
            _ => i_raw
                .and_then(Value::as_u64)
                .filter(|i| *i < n)
                .ok_or("a part index isn't valid")?,
        };
        let slot = parts
            .entry((scope.clone(), batch.id))
            .or_insert_with(|| (n, Default::default()));
        if slot.0 != n {
            return Err(format!(
                "batch {} in {scope} names two part counts",
                batch.id
            ));
        }
        if !slot.1.insert(i) {
            return Err(format!("batch {} in {scope} repeats part {i}", batch.id));
        }
    }
    match parts
        .into_iter()
        .find(|(_, (n, got))| got.len() as u64 != *n)
    {
        Some(((scope, id), (n, got))) => Err(format!(
            "batch {id} in {scope} has {} of its {n} parts in this step",
            got.len()
        )),
        None => Ok(()),
    }
}
#[cfg(test)]
thread_local! {
    pub static SNAPSHOT_BODIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub fn snapshot_body(
    head_scopes: &Scopes,
    sgens: &BTreeMap<String, Sgen>,
    clock: Option<&str>,
) -> SnapshotBody {
    SNAPSHOT_BODIES.with(|built| built.set(built.get() + 1));
    let scopes: ardia_state::sync_engine::IndexMap<String, StoredScope> = head_scopes
        .iter()
        .filter_map(|(name, state)| {
            Some((
                name.clone(),
                StoredScope {
                    sgen: sgens.get(name)?.clone(),
                    state: state.to_value(),
                },
            ))
        })
        .collect();
    SnapshotBody {
        clock: clock.map(str::to_owned),
        scopes,
    }
}
