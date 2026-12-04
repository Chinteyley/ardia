use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ardia_state::sync::{ProfileLink, SyncDoc};
use ardia_state::sync_engine::scope::{LogFile, Op as LogOp, ScopeState, SyncRecord};
use ardia_state::sync_engine::sync_core::SyncKeys;
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::codec::{CURRENT, frame_name, gen_dir};
use super::durable::{Durable, RealFs, read_capped, read_regular_capped, write_atomic};
use super::effects::{EffectOutcome, Outside};
use super::harness::recording::{Recorder, RecordingFs};
use super::model::{CommitError, Effect, Entry, Generation, Owed, Scopes, Txn};
use super::writer::{OVERSIZED_WRITES, SyncStore, read_head_doc, store_root};

fn data() -> PathBuf {
    PathBuf::from("/data")
}

fn keys() -> Arc<SyncKeys> {
    Arc::new(SyncKeys::new(&[9u8; 32]))
}

fn fs() -> Arc<RecordingFs> {
    Arc::new(RecordingFs::new(&data(), Recorder::default()))
}

fn on_doc() -> SyncDoc {
    SyncDoc {
        enabled: true,
        device_id: Some("DEV1".into()),
        folder: Some("/chain".into()),
        ..SyncDoc::default()
    }
}

fn with_link(mut doc: SyncDoc, profile: &str, sync_id: &str, sgen: &str) -> SyncDoc {
    let mut link = ProfileLink {
        sync_id: sync_id.into(),
        enabled: true,
        extra: Default::default(),
    };
    link.extra
        .insert("scopeGen".into(), Value::String(sgen.into()));
    doc.profiles.insert(profile.into(), link);
    doc
}

fn record(value: &str) -> SyncRecord {
    SyncRecord {
        h: "0001790000000000-0000-DEV1".into(),
        v: json!(value),
        o: ("DEV1".into(), 1),
    }
}

fn set_up(fs: &Arc<RecordingFs>) -> SyncStore {
    let mut store = SyncStore::open(&data(), fs.clone()).unwrap();
    store
        .install(Generation {
            setup: None,
            device: None,
            doc: SyncDoc::default(),
            scopes: Scopes::new(),
            sgens: BTreeMap::new(),
            clock: None,
            effects: Vec::new(),
            carry_effects: false,
            keys: None,
        })
        .unwrap();
    let base = store.head().id;
    store
        .begin_setup(base, "su-1".into(), "DEV1".into(), on_doc(), keys())
        .unwrap();
    store
}

fn pins_scope() -> ScopeState {
    let mut state = ScopeState::default();
    state.records.insert("pin:a".into(), record("A"));
    state.base.insert("pin:a".into(), "\"A\"".into());
    state
}

fn reopened(fs: &Arc<RecordingFs>) -> SyncStore {
    let mut store = SyncStore::open(&data(), fs.clone()).unwrap();
    store.unlock(keys()).unwrap();
    store
}

#[test]
fn every_kind_of_entry_reads_back_the_same_after_a_relaunch() {
    let fs = fs();
    let mut store = set_up(&fs);
    let doc = with_link(on_doc(), "p1", "S1", "sg-1");
    let base = store.head().id;
    store
        .commit(
            base,
            Txn {
                setup: Some("su-1".into()),
                doc: Some(doc),
                entries: vec![Entry::reset("p:S1", "sg-1", &pins_scope())],
                ..Txn::default()
            },
        )
        .unwrap();
    let mut working = (*store.head().scopes)["p:S1"].clone();
    working.records.insert("pin:b".into(), record("B"));
    working.base.insert("pin:b".into(), "\"B\"".into());
    working.records.shift_remove("pin:a");
    working.base.shift_remove("pin:a");
    store.owe(
        "p:S1",
        ["pin:a".to_owned(), "pin:b".to_owned()],
        ["pin:a".to_owned(), "pin:b".to_owned()],
    );
    let owed = store.owed("p:S1");
    let outgoing = LogFile {
        v: 1,
        kind: "log".into(),
        device: "DEV1".into(),
        seq: 1,
        at: 1,
        ops: vec![LogOp {
            k: "pin:c".into(),
            h: "0001790000000001-0000-DEV1".into(),
            v: json!("C"),
        }],
    };
    let base = store.head().id;
    store
        .commit(
            base,
            Txn {
                setup: Some("su-1".into()),
                entries: vec![
                    Entry::delta("p:S1", "sg-1", &working, &owed),
                    Entry::Outgoing {
                        scope: "p:S1".into(),
                        sgen: "sg-1".into(),
                        files: vec![outgoing],
                    },
                ],
                owed: vec![owed],
                clock: Some("0001790000000005-0000-DEV1".into()),
                ..Txn::default()
            },
        )
        .unwrap();
    assert!(store.owed("p:S1").records.is_empty());
    let live = store.head().clone();
    let scope = &live.scopes["p:S1"];
    assert!(scope.records.contains_key("pin:b") && scope.records.contains_key("pin:c"));
    assert!(!scope.records.contains_key("pin:a"));
    assert_eq!(scope.seq, 1);
    drop(store);
    let again = reopened(&fs);
    assert!(again.head().same_contents(&live));
    assert_eq!(again.head().id, live.id);
    assert_eq!(again.head().clock, live.clock);
}

#[test]
fn a_commit_on_a_stale_head_or_another_setup_is_refused_and_changes_nothing() {
    let fs = fs();
    let mut store = set_up(&fs);
    let old = store.head().id;
    store
        .commit(
            old,
            Txn {
                doc: Some(on_doc()),
                ..Txn::default()
            },
        )
        .unwrap();
    let before = store.head().clone();
    assert_eq!(
        store.commit(
            old,
            Txn {
                doc: Some(SyncDoc::default()),
                ..Txn::default()
            }
        ),
        Err(CommitError::Stale)
    );
    let base = store.head().id;
    let wrong = Txn {
        setup: Some("su-other".into()),
        entries: vec![Entry::reset("app", "sg-a", &ScopeState::default())],
        ..Txn::default()
    };
    assert_eq!(store.commit(base, wrong), Err(CommitError::WrongSetup));
    let foreign = Txn {
        setup: Some("su-1".into()),
        entries: vec![
            Entry::Drop { scope: "x".into() },
            Entry::delta("app", "sg-z", &ScopeState::default(), &Owed::default()),
        ],
        ..Txn::default()
    };
    assert!(matches!(
        store.commit(base, foreign),
        Err(CommitError::Invalid(_))
    ));
    let twice = with_link(with_link(on_doc(), "p1", "S1", "a"), "p2", "S1", "b");
    assert!(matches!(
        store.commit(
            base,
            Txn {
                doc: Some(twice),
                ..Txn::default()
            }
        ),
        Err(CommitError::Invalid(_))
    ));
    assert!(store.head().same_contents(&before));
    assert_eq!(store.head().id, before.id);
}

#[test]
fn a_write_that_fails_leaves_memory_on_the_last_saved_head_and_keeps_its_keys_owed() {
    let fs = fs();
    let mut store = set_up(&fs);
    let base = store.head().id;
    store
        .commit(
            base,
            Txn {
                setup: Some("su-1".into()),
                entries: vec![Entry::reset("app", "sg-a", &pins_scope())],
                ..Txn::default()
            },
        )
        .unwrap();
    let before = store.head().clone();
    store.owe("app", ["pin:a".to_owned()], []);
    let token = store.owed("app");
    fs.recorder.fail_at(fs.recorder.boundaries() + 2);
    let base = store.head().id;
    let failed = store.commit(
        base,
        Txn {
            setup: Some("su-1".into()),
            entries: vec![Entry::delta("app", "sg-a", &ScopeState::default(), &token)],
            owed: vec![token.clone()],
            ..Txn::default()
        },
    );
    assert!(matches!(failed, Err(CommitError::Io(_))));
    assert!(store.head().same_contents(&before));
    assert_eq!(store.owed("app"), token);
    store.owe("app", ["pin:later".to_owned()], []);
    let base = store.head().id;
    store
        .commit(
            base,
            Txn {
                setup: Some("su-1".into()),
                entries: vec![Entry::delta("app", "sg-a", &pins_scope(), &token)],
                owed: vec![token],
                ..Txn::default()
            },
        )
        .unwrap();
    assert_eq!(
        store.owed("app").records.into_iter().collect::<Vec<_>>(),
        vec!["pin:later".to_owned()]
    );
    assert!(reopened(&fs).head().same_contents(store.head()));
}

#[test]
fn without_the_key_the_doc_and_effects_are_readable_and_entries_wait() {
    let fs = fs();
    let mut store = set_up(&fs);
    let base = store.head().id;
    store
        .commit(
            base,
            Txn {
                setup: Some("su-1".into()),
                doc: Some(with_link(on_doc(), "p1", "S1", "sg-1")),
                entries: vec![Entry::reset("p:S1", "sg-1", &pins_scope())],
                effects: vec![Effect::ForgetRetired {
                    profiles: vec!["gone".into()],
                }],
                ..Txn::default()
            },
        )
        .unwrap();
    let full = store.head().clone();
    drop(store);
    let mut locked = SyncStore::open(&data(), fs.clone()).unwrap();
    assert!(locked.head().locked);
    assert!(locked.head().scopes.is_empty());
    assert_eq!(*locked.head().doc, *full.doc);
    assert_eq!(locked.head().effects.len(), 1);
    assert_eq!(
        read_head_doc(fs.as_ref(), &data()).unwrap().as_ref(),
        Some(&*full.doc)
    );
    let base = locked.head().id;
    assert_eq!(
        locked.commit(
            base,
            Txn {
                setup: Some("su-1".into()),
                entries: vec![Entry::Drop {
                    scope: "p:S1".into()
                }],
                ..Txn::default()
            }
        ),
        Err(CommitError::Locked)
    );
    assert_eq!(locked.compact(base), Err(CommitError::Locked));
    locked
        .commit(
            base,
            Txn {
                doc: Some(on_doc()),
                ..Txn::default()
            },
        )
        .unwrap();
    locked.unlock(keys()).unwrap();
    assert!(!locked.head().locked);
    assert_eq!(scope_json(&locked, "p:S1"), scope_json_of(&full, "p:S1"));
    assert_eq!(*locked.head().doc, on_doc());
}

fn scope_json(store: &SyncStore, scope: &str) -> Value {
    scope_json_of(store.head(), scope)
}

fn scope_json_of(head: &super::model::Head, scope: &str) -> Value {
    head.scopes
        .get(scope)
        .map(ScopeState::to_value)
        .unwrap_or(Value::Null)
}

fn three_frames(fs: &Arc<RecordingFs>) -> (super::model::Head, PathBuf) {
    let mut store = set_up(fs);
    for (sync_id, sgen) in [("S1", "a"), ("S2", "b"), ("S3", "c")] {
        let base = store.head().id;
        store
            .commit(
                base,
                Txn {
                    doc: Some(with_link(on_doc(), "p1", sync_id, sgen)),
                    ..Txn::default()
                },
            )
            .unwrap();
    }
    let head = store.head().clone();
    drop(store);
    let dir = store_root(&data()).join(gen_dir(head.id.generation));
    (head, dir)
}

fn tear(fs: &Arc<RecordingFs>, dir: &Path, n: u64) {
    let whole = fs.live_file(&dir.join(frame_name(n))).unwrap();
    write_atomic(fs.as_ref(), dir, &frame_name(n), &whole[..whole.len() / 2]).unwrap();
}

#[test]
fn a_torn_last_step_is_never_read_and_the_next_commit_takes_its_place() {
    let fs = fs();
    let (head, dir) = three_frames(&fs);
    tear(&fs, &dir, head.id.n);
    let mut store = reopened(&fs);
    assert_eq!(store.head().id.n, head.id.n - 1);
    let base = store.head().id;
    store
        .commit(
            base,
            Txn {
                doc: Some(with_link(on_doc(), "p1", "S4", "d")),
                ..Txn::default()
            },
        )
        .unwrap();
    let after = store.head().clone();
    drop(store);
    let again = reopened(&fs);
    assert_eq!(again.head().id, after.id);
    assert!(again.head().same_contents(&after));
}

#[test]
fn a_torn_step_with_later_steps_after_it_pauses_instead_of_dropping_them() {
    let fs = fs();
    let (head, dir) = three_frames(&fs);
    tear(&fs, &dir, head.id.n - 1);
    assert!(matches!(
        SyncStore::open(&data(), fs.clone()),
        Err(super::model::OpenError::Damaged(_))
    ));
    assert!(fs.exists(&dir.join(frame_name(head.id.n))));
}

#[test]
fn a_read_that_fails_at_launch_pauses_and_deletes_nothing() {
    let fs = fs();
    let (head, dir) = three_frames(&fs);
    fs.recorder.fail_reads_of(&dir.join(frame_name(2)));
    assert!(matches!(
        SyncStore::open(&data(), fs.clone()),
        Err(super::model::OpenError::Io(_))
    ));
    let again = reopened(&fs);
    assert_eq!(again.head().id, head.id);
}

#[test]
fn a_launch_that_cant_confirm_current_is_durable_sweeps_nothing_and_confirms_before_effects() {
    let fs = fs();
    let mut store = set_up(&fs);
    let old = store.head().id.generation;
    let base = store.head().id;
    store.stop(base, SyncDoc::default(), None).unwrap();
    drop(store);
    let old_dir = store_root(&data()).join(gen_dir(old));
    write_atomic(fs.as_ref(), &old_dir, "snapshot.nns", b"kept").unwrap();
    fs.recorder.fail_at(fs.recorder.boundaries());
    let mut store = SyncStore::open(&data(), fs.clone()).unwrap();
    assert!(fs.exists(&old_dir));
    let log = Log::default();
    assert_eq!(store.run_effects(&log, true), 1);
    assert_eq!(log.ran.lock().len(), 1);
}

#[test]
fn a_closed_store_runs_no_effects() {
    let fs = fs();
    let mut store = set_up(&fs);
    let base = store.head().id;
    store
        .stop(base, SyncDoc::default(), Some("/chain".into()))
        .unwrap();
    store.close();
    let log = Log::default();
    assert_eq!(store.run_effects(&log, false), 0);
    assert!(log.ran.lock().is_empty());
}

#[derive(Default)]
struct Log {
    ran: Mutex<Vec<(Effect, bool)>>,
    later: Mutex<Vec<String>>,
}

impl Outside for Log {
    fn quitting(&self) -> bool {
        false
    }

    fn run(&self, effect: &Effect, at_launch: bool) -> EffectOutcome {
        self.ran.lock().push((effect.clone(), at_launch));
        let blocked = matches!(effect, Effect::DeleteChain { folder, .. } if self.later.lock().contains(folder));
        if blocked {
            EffectOutcome::Later
        } else {
            EffectOutcome::Done
        }
    }
}

#[test]
fn effects_run_after_their_frame_once_and_a_launch_reruns_only_what_is_unacked() {
    let fs = fs();
    let mut store = set_up(&fs);
    let base = store.head().id;
    store
        .commit(
            base,
            Txn {
                doc: Some(on_doc()),
                effects: vec![
                    Effect::StoreMark { mark: "m1".into() },
                    Effect::ForgetRetired {
                        profiles: vec!["p9".into()],
                    },
                ],
                ..Txn::default()
            },
        )
        .unwrap();
    drop(store);
    let log = Log::default();
    let mut store = reopened(&fs);
    assert_eq!(store.run_effects(&log, true), 2);
    assert_eq!(
        *log.ran.lock(),
        vec![(
            Effect::ForgetRetired {
                profiles: vec!["p9".into()]
            },
            true
        )]
    );
    store.flush_acks().unwrap();
    assert!(store.head().effects.is_empty());
    drop(store);
    let log = Log::default();
    let mut store = reopened(&fs);
    assert_eq!(store.run_effects(&log, true), 0);
    assert!(log.ran.lock().is_empty());
    let base = store.head().id;
    store
        .commit(
            base,
            Txn {
                doc: Some(on_doc()),
                effects: vec![Effect::StoreMark { mark: "m2".into() }],
                ..Txn::default()
            },
        )
        .unwrap();
    assert_eq!(store.run_effects(&log, false), 1);
    assert_eq!(store.run_effects(&log, false), 0);
    assert_eq!(log.ran.lock().len(), 1);
}

#[test]
fn a_stop_deletes_the_chain_before_the_key_and_keeps_the_key_while_the_chain_waits() {
    let fs = fs();
    let mut store = set_up(&fs);
    let base = store.head().id;
    store
        .commit(
            base,
            Txn {
                setup: Some("su-1".into()),
                entries: vec![Entry::reset("app", "sg-a", &pins_scope())],
                ..Txn::default()
            },
        )
        .unwrap();
    let base = store.head().id;
    let off = SyncDoc {
        folder: Some("/chain".into()),
        ..SyncDoc::default()
    };
    assert!(matches!(
        store.stop(base, on_doc(), None),
        Err(CommitError::Invalid(_))
    ));
    store
        .stop(base, off.clone(), Some("/chain".into()))
        .unwrap();
    assert!(store.head().scopes.is_empty());
    assert_eq!(store.head().setup, None);
    let log = Log::default();
    log.later.lock().push("/chain".into());
    store.run_effects(&log, false);
    assert_eq!(log.ran.lock().len(), 1);
    store.flush_acks().unwrap();
    drop(store);
    let log = Log::default();
    let mut store = SyncStore::open(&data(), fs).unwrap();
    assert!(!store.head().locked);
    assert_eq!(*store.head().doc, off);
    store.run_effects(&log, true);
    let ran: Vec<Effect> = log.ran.lock().iter().map(|(e, _)| e.clone()).collect();
    assert_eq!(
        ran,
        vec![
            Effect::DeleteChain {
                folder: "/chain".into(),
                device: "DEV1".into()
            },
            Effect::ForgetKey {
                device: "DEV1".into()
            },
        ]
    );
    let base = store.head().id;
    let stale = Txn {
        setup: Some("su-1".into()),
        entries: vec![Entry::Drop {
            scope: "app".into(),
        }],
        ..Txn::default()
    };
    assert_eq!(store.commit(base, stale), Err(CommitError::WrongSetup));
}

#[test]
fn compaction_keeps_contents_and_unacked_effects_and_leaves_one_generation() {
    let fs = fs();
    let mut store = set_up(&fs);
    for n in 0..5 {
        let base = store.head().id;
        let mut state = pins_scope();
        state.records.insert(format!("pin:{n}"), record("x"));
        store
            .commit(
                base,
                Txn {
                    setup: Some("su-1".into()),
                    entries: vec![if n == 0 {
                        Entry::reset("app", "sg-a", &state)
                    } else {
                        Entry::delta(
                            "app",
                            "sg-a",
                            &state,
                            &Owed {
                                scope: "app".into(),
                                records: [format!("pin:{n}")].into(),
                                base: Default::default(),
                                at: 0,
                            },
                        )
                    }],
                    effects: (n == 2)
                        .then(|| Effect::ForgetRetired {
                            profiles: vec!["x".into()],
                        })
                        .into_iter()
                        .collect(),
                    ..Txn::default()
                },
            )
            .unwrap();
    }
    let before = store.head().clone();
    let old = before.id.generation;
    let base = before.id;
    store.compact(base).unwrap();
    assert!(store.head().same_contents(&before));
    assert_eq!(store.head().id.n, 0);
    assert!(!fs.exists(&store_root(&data()).join(gen_dir(old))));
    drop(store);
    let again = reopened(&fs);
    assert!(again.head().same_contents(&before));
    assert_eq!(again.head().effects.len(), 1);
}

#[test]
fn a_leftover_half_written_generation_is_removed_and_current_stays_authoritative() {
    let fs = fs();
    let store = set_up(&fs);
    let head = store.head().clone();
    drop(store);
    let next = store_root(&data()).join(gen_dir(head.id.generation + 1));
    write_atomic(fs.as_ref(), &next, "snapshot.nns", b"{half").unwrap();
    let store = reopened(&fs);
    assert!(store.head().same_contents(&head));
    assert!(!fs.exists(&next));
    assert!(!Path::new("/nowhere").exists());
}

#[test]
fn a_damaged_current_pauses_instead_of_starting_fresh() {
    let fs = fs();
    drop(set_up(&fs));
    write_atomic(fs.as_ref(), &store_root(&data()), "CURRENT", b"{\"v\":1,").unwrap();
    assert!(matches!(
        SyncStore::open(&data(), fs),
        Err(super::model::OpenError::Damaged(_))
    ));
}

fn batch(id: i64) -> ardia_state::sync_engine::apply_batches::ApplyBatch {
    let mut k = ardia_state::sync_engine::IndexMap::new();
    k.insert("pin:x".to_owned(), (None, Some("\"X\"".to_owned())));
    ardia_state::sync_engine::apply_batches::ApplyBatch {
        id,
        p: "pin:".into(),
        l: "other".into(),
        at: 1,
        done: None,
        r: None,
        f: None,
        ok: None,
        cut: None,
        k,
        settled: std::collections::HashSet::new(),
        superseded: std::collections::HashSet::new(),
    }
}

#[test]
fn a_replacement_and_its_write_ahead_batch_fold_in_order_and_an_older_incarnations_batch_never_lands()
 {
    let fs = fs();
    let mut store = set_up(&fs);
    let base = store.head().id;
    store
        .commit(
            base,
            Txn {
                setup: Some("su-1".into()),
                doc: Some(with_link(on_doc(), "p1", "S1", "sg-old")),
                entries: vec![Entry::reset("p:S1", "sg-old", &pins_scope())],
                ..Txn::default()
            },
        )
        .unwrap();
    let base = store.head().id;
    let chunks = ardia_state::sync_engine::apply_batches::chunks_of(&batch(7));
    let mut entries = vec![Entry::reset("p:S1", "sg-new", &ScopeState::default())];
    entries.extend(chunks.iter().map(|chunk| Entry::Applying {
        scope: "p:S1".into(),
        sgen: "sg-new".into(),
        chunk: chunk.clone(),
    }));
    store
        .commit(
            base,
            Txn {
                setup: Some("su-1".into()),
                doc: Some(with_link(on_doc(), "p1", "S1", "sg-new")),
                entries,
                ..Txn::default()
            },
        )
        .unwrap();
    let held = store.head().scopes["p:S1"].clone();
    assert!(held.records.is_empty());
    assert_eq!(held.applying.as_ref().map(|b| b[0].id), Some(7));
    let base = store.head().id;
    let late = Txn {
        setup: Some("su-1".into()),
        entries: ardia_state::sync_engine::apply_batches::chunks_of(&batch(8))
            .into_iter()
            .map(|chunk| Entry::Applying {
                scope: "p:S1".into(),
                sgen: "sg-old".into(),
                chunk,
            })
            .collect(),
        ..Txn::default()
    };
    assert!(matches!(
        store.commit(base, late),
        Err(CommitError::Invalid(_))
    ));
    let split = Txn {
        setup: Some("su-1".into()),
        entries: vec![Entry::Applying {
            scope: "p:S1".into(),
            sgen: "sg-new".into(),
            chunk: json!({"id": 9, "p": "pin:", "l": "o", "at": 1, "n": 2, "i": 0, "k": {}}),
        }],
        ..Txn::default()
    };
    assert!(matches!(
        store.commit(base, split),
        Err(CommitError::Invalid(_))
    ));
    let live = store.head().clone();
    drop(store);
    let again = reopened(&fs);
    assert!(again.head().same_contents(&live));
    assert_eq!(again.head().sgens["p:S1"], "sg-new");
    assert_eq!(
        again.head().scopes["p:S1"]
            .applying
            .as_ref()
            .map(|b| b.len()),
        Some(1)
    );
}

#[test]
fn compaction_removes_the_legacy_copies_older_than_its_generation() {
    let fs = fs();
    let mut store = set_up(&fs);
    let root = store_root(&data());
    let generation = store.head().id.generation;
    write_atomic(
        fs.as_ref(),
        &root.join(format!("legacy-g{generation}")),
        "sync.json",
        b"{}",
    )
    .unwrap();
    write_atomic(fs.as_ref(), &root.join("legacy-g99"), "sync.json", b"{}").unwrap();
    let base = store.head().id;
    store.compact(base).unwrap();
    assert!(!fs.exists(&root.join(format!("legacy-g{generation}"))));
    assert!(fs.exists(&root.join("legacy-g99")));
}

#[test]
fn compaction_keeps_a_legacy_copy_that_holds_journal_parts_past_a_gap() {
    let fs = fs();
    let mut store = set_up(&fs);
    let root = store_root(&data());
    let generation = store.head().id.generation;
    let gapped = root.join(format!("legacy-g{generation}"));
    for name in [
        "sync.json",
        "sync-journal-1.nns",
        "sync-journal-2.nns",
        "sync-journal-4.nns",
    ] {
        write_atomic(fs.as_ref(), &gapped, name, b"sealed").unwrap();
    }
    let base = store.head().id;
    store.compact(base).unwrap();
    assert!(fs.exists(&gapped.join("sync-journal-4.nns")));
    assert!(fs.exists(&gapped.join("sync-journal-1.nns")));
}

#[test]
fn a_write_ahead_batch_must_bring_each_of_its_parts_exactly_once_in_one_step() {
    let fs = fs();
    let mut store = set_up(&fs);
    let base = store.head().id;
    store
        .commit(
            base,
            Txn {
                setup: Some("su-1".into()),
                doc: Some(with_link(on_doc(), "p1", "S1", "sg-1")),
                entries: vec![Entry::reset("p:S1", "sg-1", &ScopeState::default())],
                ..Txn::default()
            },
        )
        .unwrap();
    let part = |i: u64| Entry::Applying {
        scope: "p:S1".into(),
        sgen: "sg-1".into(),
        chunk: json!({"id": 5, "p": "pin:", "l": "o", "at": 1, "n": 2, "i": i, "k": {"pin:x": [null, "\"X\""]}}),
    };
    let base = store.head().id;
    for entries in [
        vec![part(0), part(0)],
        vec![part(0), part(2)],
        vec![part(1)],
    ] {
        let refused = store.commit(
            base,
            Txn {
                setup: Some("su-1".into()),
                entries,
                ..Txn::default()
            },
        );
        assert!(
            matches!(refused, Err(CommitError::Invalid(_))),
            "{refused:?}"
        );
    }
    store
        .commit(
            base,
            Txn {
                setup: Some("su-1".into()),
                entries: vec![part(1), part(0)],
                ..Txn::default()
            },
        )
        .unwrap();
    let live = store.head().clone();
    assert_eq!(live.scopes["p:S1"].applying.as_ref().map(Vec::len), Some(1));
    drop(store);
    assert!(reopened(&fs).head().same_contents(&live));
}

fn power_lost(fs: &Arc<RecordingFs>) -> Arc<RecordingFs> {
    let image = fs.image(super::harness::recording::Variant::Durable);
    Arc::new(RecordingFs::from_image(
        &data(),
        &image,
        Recorder::default(),
    ))
}

#[test]
fn a_reopen_after_the_first_parent_flush_failed_still_flushes_it_before_a_durable_commit() {
    let fs = fs();
    fs.recorder.fail_at(1);
    let _ = SyncStore::open(&data(), fs.clone());
    let mut store = SyncStore::open(&data(), fs.clone()).unwrap();
    let installed = store.install(Generation {
        setup: None,
        device: None,
        doc: SyncDoc::default(),
        scopes: Scopes::new(),
        sgens: BTreeMap::new(),
        clock: None,
        effects: Vec::new(),
        carry_effects: false,
        keys: None,
    });
    assert!(installed.is_ok(), "{installed:?}");
    let after = power_lost(&fs);
    assert!(SyncStore::open(&data(), after).unwrap().initialized());
}

#[test]
fn a_marker_listed_before_the_launch_is_never_posted_even_when_the_launch_flush_failed() {
    let fs = fs();
    let mut store = set_up(&fs);
    let base = store.head().id;
    store
        .commit(
            base,
            Txn {
                doc: Some(on_doc()),
                effects: vec![Effect::StoreMark { mark: "m1".into() }],
                ..Txn::default()
            },
        )
        .unwrap();
    drop(store);
    let at = fs.recorder.boundaries();
    fs.recorder.fail_at(at);
    fs.recorder.fail_at(at + 1);
    let mut store = SyncStore::open(&data(), fs).unwrap();
    let log = Log::default();
    store.run_effects(&log, true);
    store.run_effects(&log, false);
    assert!(log.ran.lock().is_empty(), "{:?}", log.ran.lock());
}

#[test]
fn a_filesystem_that_cant_flush_directories_never_authorizes_deleting_the_key() {
    let fs = fs();
    let mut store = set_up(&fs);
    let old = store.head().id;
    fs.recorder.dir_sync_unsupported();
    let stopped = store.stop(old, SyncDoc::default(), Some("/chain".into()));
    assert!(matches!(stopped, Err(CommitError::Io(_))), "{stopped:?}");
    assert_eq!(store.head().id, old);
    let log = Log::default();
    store.run_effects(&log, false);
    assert!(log.ran.lock().is_empty(), "{:?}", log.ran.lock());
    assert!(fs.exists(&store_root(&data()).join(gen_dir(old.generation))));
}

#[test]
fn a_full_flush_falls_back_only_when_the_disk_says_it_is_unsupported() {
    use super::durable::full_flush_may_fall_back;
    assert!(full_flush_may_fall_back(libc::ENOTSUP));
    assert!(full_flush_may_fall_back(libc::EINVAL));
    assert!(!full_flush_may_fall_back(libc::EIO));
    assert!(!full_flush_may_fall_back(libc::ENOSPC));
}

#[test]
fn a_failed_retry_of_an_earlier_flush_writes_nothing_and_says_so() {
    let fs = fs();
    let mut store = set_up(&fs);
    let before_stop = store.head().clone();
    let at = fs.recorder.boundaries();
    fs.recorder.fail_at(at + 3);
    fs.recorder.fail_at(at + 4);
    let base = store.head().id;
    let first = store.commit(
        base,
        Txn {
            doc: Some(with_link(on_doc(), "p1", "S1", "a")),
            ..Txn::default()
        },
    );
    assert!(matches!(first, Err(CommitError::Unsynced(_))), "{first:?}");
    let moved = store.head().clone();
    assert_ne!(moved.id, before_stop.id);
    let base = store.head().id;
    let stopped = store.stop(base, SyncDoc::default(), None);
    assert!(matches!(stopped, Err(CommitError::Io(_))), "{stopped:?}");
    assert_eq!(store.head().id, moved.id);
    assert!(store.head().enabled());
}

#[test]
fn a_reader_that_saw_the_old_current_returns_the_new_generations_doc() {
    struct OldCurrentOnce {
        inner: Arc<RecordingFs>,
        stale: Mutex<Option<Vec<u8>>>,
    }
    impl Durable for OldCurrentOnce {
        fn read(&self, path: &Path) -> std::io::Result<Option<Vec<u8>>> {
            if path.ends_with("CURRENT")
                && let Some(old) = self.stale.lock().take()
            {
                return Ok(Some(old));
            }
            self.inner.read(path)
        }
        fn list(&self, dir: &Path) -> std::io::Result<Vec<String>> {
            self.inner.list(dir)
        }
        fn exists(&self, path: &Path) -> bool {
            self.inner.exists(path)
        }
        fn create_dir(&self, path: &Path) -> std::io::Result<()> {
            self.inner.create_dir(path)
        }
        fn write_tmp(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
            self.inner.write_tmp(path, bytes)
        }
        fn fsync(&self, path: &Path) -> std::io::Result<()> {
            self.inner.fsync(path)
        }
        fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            self.inner.rename(from, to)
        }
        fn fsync_dir(&self, dir: &Path) -> std::io::Result<()> {
            self.inner.fsync_dir(dir)
        }
        fn remove(&self, path: &Path) -> std::io::Result<()> {
            self.inner.remove(path)
        }
        fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
            self.inner.remove_dir_all(path)
        }
        fn lock(&self, path: &Path) -> std::io::Result<Box<dyn Send + Sync>> {
            self.inner.lock(path)
        }
        fn ubiquitous(&self, dir: &Path) -> bool {
            self.inner.ubiquitous(dir)
        }
    }
    let fs = fs();
    let mut store = set_up(&fs);
    let old_current = fs.live_file(&store_root(&data()).join("CURRENT")).unwrap();
    let base = store.head().id;
    store.stop(base, SyncDoc::default(), None).unwrap();
    let reader = OldCurrentOnce {
        inner: fs,
        stale: Mutex::new(Some(old_current)),
    };
    let doc = read_head_doc(&reader, &data()).unwrap().unwrap();
    assert!(!doc.enabled);
}

#[test]
fn owed_keys_stay_owed_until_the_flush_that_holds_them_is_confirmed() {
    let fs = fs();
    let mut store = set_up(&fs);
    let base = store.head().id;
    store
        .commit(
            base,
            Txn {
                setup: Some("su-1".into()),
                entries: vec![Entry::reset("app", "sg-a", &pins_scope())],
                ..Txn::default()
            },
        )
        .unwrap();
    store.owe("app", ["pin:a".to_owned()], []);
    let token = store.owed("app");
    fs.recorder.fail_at(fs.recorder.boundaries() + 3);
    let base = store.head().id;
    let unconfirmed = store.commit(
        base,
        Txn {
            setup: Some("su-1".into()),
            entries: vec![Entry::delta("app", "sg-a", &pins_scope(), &token)],
            owed: vec![token.clone()],
            ..Txn::default()
        },
    );
    assert!(
        matches!(unconfirmed, Err(CommitError::Unsynced(_))),
        "{unconfirmed:?}"
    );
    assert_eq!(store.owed("app"), token);
    let base = store.head().id;
    store
        .commit(
            base,
            Txn {
                doc: Some(on_doc()),
                ..Txn::default()
            },
        )
        .unwrap();
    assert!(store.owed("app").records.is_empty());
}

struct WeakDirs<F, G> {
    inner: Arc<RecordingFs>,
    on_read: F,
    weak: G,
}

impl<F, G> Durable for WeakDirs<F, G>
where
    F: Fn(&Path) + Send + Sync,
    G: Fn(&Path) -> bool + Send + Sync,
{
    fn read(&self, path: &Path) -> std::io::Result<Option<Vec<u8>>> {
        (self.on_read)(path);
        self.inner.read(path)
    }
    fn list(&self, dir: &Path) -> std::io::Result<Vec<String>> {
        self.inner.list(dir)
    }
    fn exists(&self, path: &Path) -> bool {
        self.inner.exists(path)
    }
    fn create_dir(&self, path: &Path) -> std::io::Result<()> {
        self.inner.create_dir(path)
    }
    fn write_tmp(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        self.inner.write_tmp(path, bytes)
    }
    fn fsync(&self, path: &Path) -> std::io::Result<()> {
        self.inner.fsync(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.inner.rename(from, to)
    }
    fn fsync_dir(&self, dir: &Path) -> std::io::Result<()> {
        if (self.weak)(dir) {
            return Err(std::io::ErrorKind::Unsupported.into());
        }
        self.inner.fsync_dir(dir)
    }
    fn remove(&self, path: &Path) -> std::io::Result<()> {
        self.inner.remove(path)
    }
    fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.inner.remove_dir_all(path)
    }
    fn lock(&self, path: &Path) -> std::io::Result<Box<dyn Send + Sync>> {
        self.inner.lock(path)
    }
    fn ubiquitous(&self, dir: &Path) -> bool {
        self.inner.ubiquitous(dir)
    }
}

fn no_reads(_: &Path) {}

fn switch(
    on: bool,
) -> (
    Arc<std::sync::atomic::AtomicBool>,
    Arc<std::sync::atomic::AtomicBool>,
) {
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(on));
    (flag.clone(), flag)
}

#[test]
fn a_new_generation_is_published_only_after_its_snapshot_is_flushed() {
    let fs = fs();
    let store = set_up(&fs);
    let old = store.head().clone();
    let old_dir = store_root(&data()).join(gen_dir(old.id.generation));
    let new_dir = store_root(&data()).join(gen_dir(old.id.generation + 1));
    drop(store);
    let wrapped = Arc::new(WeakDirs {
        inner: fs.clone(),
        on_read: no_reads,
        weak: move |dir: &Path| dir == new_dir,
    });
    let mut store = SyncStore::open(&data(), wrapped).unwrap();
    let stopped = store.stop(old.id, SyncDoc::default(), Some("/chain".into()));
    assert!(matches!(stopped, Err(CommitError::Io(_))), "{stopped:?}");
    assert_eq!(store.head().id, old.id);
    let log = Log::default();
    store.run_effects(&log, false);
    assert!(log.ran.lock().is_empty());
    assert!(fs.exists(&old_dir));
    let after = SyncStore::open(&data(), power_lost(&fs)).unwrap();
    assert!(after.head().enabled());
}

#[test]
fn a_frame_flushed_only_weakly_runs_no_effects_until_a_strong_flush_confirms_it() {
    let fs = fs();
    let store = set_up(&fs);
    let before = store.head().id;
    drop(store);
    let (weak, control) = switch(false);
    let wrapped = Arc::new(WeakDirs {
        inner: fs.clone(),
        on_read: no_reads,
        weak: move |_: &Path| control.load(std::sync::atomic::Ordering::Relaxed),
    });
    let mut store = SyncStore::open(&data(), wrapped).unwrap();
    weak.store(true, std::sync::atomic::Ordering::Relaxed);
    let landed = store.commit(
        before,
        Txn {
            doc: Some(on_doc()),
            effects: vec![Effect::StoreMark {
                mark: "after".into(),
            }],
            ..Txn::default()
        },
    );
    assert!(
        matches!(landed, Err(CommitError::Unsynced(_))),
        "{landed:?}"
    );
    assert!(!store.synced());
    let log = Log::default();
    assert_eq!(store.run_effects(&log, false), 0);
    assert!(log.ran.lock().is_empty());
    weak.store(false, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(store.run_effects(&log, false), 1);
    assert!(store.synced());
    let moved = store.head().id;
    let recovered = SyncStore::open(&data(), power_lost(&fs)).unwrap();
    assert_eq!(recovered.head().id, moved);
}

#[test]
fn an_io_error_then_an_unsupported_retry_is_still_unconfirmed() {
    let fs = fs();
    let store = set_up(&fs);
    let before = store.head().id;
    drop(store);
    let (weak, control) = switch(false);
    let wrapped = Arc::new(WeakDirs {
        inner: fs.clone(),
        on_read: no_reads,
        weak: move |_: &Path| control.load(std::sync::atomic::Ordering::Relaxed),
    });
    let mut store = SyncStore::open(&data(), wrapped).unwrap();
    store.owe("app", ["pin:a".to_owned()], []);
    let token = store.owed("app");
    fs.recorder.fail_at(fs.recorder.boundaries() + 3);
    let landed = store.commit(
        before,
        Txn {
            effects: vec![Effect::StoreMark { mark: "new".into() }],
            owed: vec![token.clone()],
            ..Txn::default()
        },
    );
    assert!(
        matches!(landed, Err(CommitError::Unsynced(_))),
        "{landed:?}"
    );
    weak.store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(store.run_effects(&Log::default(), false), 0);
    assert!(!store.synced());
    assert_eq!(store.owed("app").records, token.records);
    weak.store(false, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(store.run_effects(&Log::default(), false), 1);
    assert!(store.synced());
    assert!(store.owed("app").records.is_empty());
    let moved = store.head().id;
    assert_eq!(
        SyncStore::open(&data(), power_lost(&fs)).unwrap().head().id,
        moved
    );
}

#[test]
fn a_key_owed_again_after_an_unconfirmed_step_stays_owed_once_that_step_is_confirmed() {
    let fs = fs();
    let mut store = set_up(&fs);
    let base = store.head().id;
    store
        .commit(
            base,
            Txn {
                setup: Some("su-1".into()),
                entries: vec![Entry::reset("app", "sg-a", &pins_scope())],
                ..Txn::default()
            },
        )
        .unwrap();
    store.owe("app", ["pin:a".to_owned()], []);
    let token = store.owed("app");
    fs.recorder.fail_at(fs.recorder.boundaries() + 3);
    let base = store.head().id;
    let landed = store.commit(
        base,
        Txn {
            setup: Some("su-1".into()),
            entries: vec![Entry::delta("app", "sg-a", &pins_scope(), &token)],
            owed: vec![token],
            ..Txn::default()
        },
    );
    assert!(
        matches!(landed, Err(CommitError::Unsynced(_))),
        "{landed:?}"
    );
    store.owe("app", ["pin:a".to_owned()], []);
    store.run_effects(&Log::default(), false);
    assert!(store.synced());
    assert!(store.owed("app").records.contains("pin:a"));
}

fn current_flush_step(fs: &Arc<RecordingFs>, step: impl FnOnce(&mut SyncStore)) -> usize {
    use super::harness::recording::Op;
    let counter = Recorder::default();
    let copy = Arc::new(RecordingFs::from_image(
        &data(),
        &fs.image(super::harness::recording::Variant::Flushed),
        counter.clone(),
    ));
    let mut store = SyncStore::open(&data(), copy).unwrap();
    store.unlock(keys()).unwrap();
    let from = counter.boundaries();
    step(&mut store);
    let boundaries: Vec<Op> = counter.log().into_iter().filter(Op::boundary).collect();
    let current = store_root(&data()).join("CURRENT");
    let renamed = boundaries
        .iter()
        .position(|op| matches!(op, Op::Rename(_, to) if *to == current))
        .expect("CURRENT renamed");
    renamed + 1 - from
}

#[test]
fn a_key_owed_in_a_new_setup_survives_the_old_setups_deferred_clear() {
    let fs = fs();
    let mut store = set_up(&fs);
    store.owe("app", ["pin:old".to_owned()], []);
    let at = current_flush_step(&fs, |copy| {
        let base = copy.head().id;
        let _ = copy.begin_setup(base, "su-2".into(), "DEV2".into(), on_doc(), keys());
    });
    fs.recorder.fail_at(fs.recorder.boundaries() + at);
    let base = store.head().id;
    let switched = store.begin_setup(base, "su-2".into(), "DEV2".into(), on_doc(), keys());
    assert!(
        matches!(switched, Err(CommitError::Unsynced(_))),
        "{switched:?}"
    );
    store.owe("app", ["pin:new".to_owned()], []);
    store.run_effects(&Log::default(), false);
    assert!(store.synced());
    let owed = store.owed("app").records;
    assert!(owed.contains("pin:new"), "{owed:?}");
    assert!(!owed.contains("pin:old"), "{owed:?}");
}

#[test]
fn a_reader_that_never_sees_a_settled_generation_reports_a_retryable_error() {
    let fs = fs();
    let mut store = set_up(&fs);
    let base = store.head().id;
    store
        .commit(
            base,
            Txn {
                doc: Some(on_doc()),
                ..Txn::default()
            },
        )
        .unwrap();
    let store = Mutex::new(store);
    let wrapped = WeakDirs {
        inner: fs,
        on_read: |path: &Path| {
            if path.ends_with(frame_name(1)) {
                let mut writer = store.lock();
                let at = writer.head().id;
                writer.compact(at).unwrap();
                let at = writer.head().id;
                writer
                    .commit(
                        at,
                        Txn {
                            doc: Some(on_doc()),
                            ..Txn::default()
                        },
                    )
                    .unwrap();
            }
        },
        weak: |_: &Path| false,
    };
    let read = read_head_doc(&wrapped, &data());
    assert!(
        matches!(read, Err(super::model::OpenError::Io(_))),
        "{read:?}"
    );
}

#[test]
fn a_lookup_that_fails_never_stands_in_for_a_flush_before_the_key_is_deleted() {
    let fs = fs();
    let mut store = set_up(&fs);
    let at = current_flush_step(&fs, |copy| {
        let base = copy.head().id;
        let _ = copy.stop(base, SyncDoc::default(), Some("/chain".into()));
    });
    let current_flush = fs.recorder.boundaries() + at;
    fs.recorder.fail_at(current_flush);
    let base = store.head().id;
    let stopped = store.stop(base, SyncDoc::default(), Some("/chain".into()));
    assert!(
        matches!(stopped, Err(CommitError::Unsynced(_))),
        "{stopped:?}"
    );
    fs.recorder.lookups_fail_from(0);
    fs.recorder.fail_at(fs.recorder.boundaries());
    let log = Log::default();
    assert_eq!(store.run_effects(&log, false), 0);
    assert!(log.ran.lock().is_empty(), "{:?}", log.ran.lock());
    assert!(!store.synced());
}

#[test]
fn a_commit_says_ok_only_when_every_flush_it_depends_on_is_confirmed() {
    let fs = fs();
    let mut store = set_up(&fs);
    let at = current_flush_step(&fs, |copy| {
        let base = copy.head().id;
        let _ = copy.begin_setup(base, "su-2".into(), "DEV2".into(), on_doc(), keys());
    });
    let current_flush = fs.recorder.boundaries() + at;
    fs.recorder.unsupported_at(current_flush);
    fs.recorder.unsupported_at(current_flush + 1);
    let base = store.head().id;
    let switched = store.begin_setup(base, "su-2".into(), "DEV2".into(), on_doc(), keys());
    assert!(
        matches!(switched, Err(CommitError::Unsynced(_))),
        "{switched:?}"
    );
    let base = store.head().id;
    let ahead = store.commit(
        base,
        Txn {
            setup: Some("su-2".into()),
            doc: Some(with_link(on_doc(), "p1", "S1", "sg-1")),
            entries: vec![Entry::reset("p:S1", "sg-1", &ScopeState::default())],
            ..Txn::default()
        },
    );
    assert!(!store.synced());
    assert!(matches!(ahead, Err(CommitError::Unsynced(_))), "{ahead:?}");
    let base = store.head().id;
    let later = store.commit(
        base,
        Txn {
            doc: Some(with_link(on_doc(), "p1", "S1", "sg-1")),
            ..Txn::default()
        },
    );
    assert!(later.is_ok(), "{later:?}");
    assert!(store.synced());
}

#[test]
fn a_directory_waiting_for_its_flush_is_listed_once_however_many_steps_wait_on_it() {
    let fs = fs();
    let mut store = set_up(&fs);
    fs.recorder.dir_sync_unsupported();
    let before = fs.recorder.flush_attempts();
    for n in 0..20 {
        let base = store.head().id;
        let landed = store.commit(
            base,
            Txn {
                doc: Some(with_link(on_doc(), "p1", &format!("S{n}"), "a")),
                ..Txn::default()
            },
        );
        assert!(
            matches!(landed, Err(CommitError::Unsynced(_))),
            "{landed:?}"
        );
    }
    let attempts = fs.recorder.flush_attempts() - before;
    assert!(attempts <= 3 * 20, "{attempts} flush attempts for 20 steps");
}

struct SmallReads {
    cap: std::sync::atomic::AtomicU64,
}

impl SmallReads {
    fn new(cap: u64) -> SmallReads {
        SmallReads {
            cap: std::sync::atomic::AtomicU64::new(cap),
        }
    }
    fn lower_to(&self, cap: u64) {
        self.cap.store(cap, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Durable for SmallReads {
    fn read(&self, path: &Path) -> std::io::Result<Option<Vec<u8>>> {
        read_capped(path, self.read_cap())
    }
    fn read_regular(&self, path: &Path) -> std::io::Result<Option<Vec<u8>>> {
        read_regular_capped(path, self.read_cap())
    }
    fn read_cap(&self) -> u64 {
        self.cap.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn list(&self, dir: &Path) -> std::io::Result<Vec<String>> {
        RealFs.list(dir)
    }
    fn exists(&self, path: &Path) -> bool {
        RealFs.exists(path)
    }
    fn create_dir(&self, path: &Path) -> std::io::Result<()> {
        RealFs.create_dir(path)
    }
    fn write_tmp(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        RealFs.write_tmp(path, bytes)
    }
    fn fsync(&self, path: &Path) -> std::io::Result<()> {
        RealFs.fsync(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        RealFs.rename(from, to)
    }
    fn fsync_dir(&self, dir: &Path) -> std::io::Result<()> {
        RealFs.fsync_dir(dir)
    }
    fn remove(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove(path)
    }
    fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove_dir_all(path)
    }
    fn lock(&self, path: &Path) -> std::io::Result<Box<dyn Send + Sync>> {
        RealFs.lock(path)
    }
    fn ubiquitous(&self, _: &Path) -> bool {
        false
    }
}

const SMALL_CAP: u64 = 16_384;

fn bulky_scope(tag: &str, records: usize) -> ScopeState {
    let mut state = ScopeState::default();
    for n in 0..records {
        let key = format!("pin:{tag}{n}");
        let value: String = (0..512)
            .map(|i| char::from(b'a' + ((i * 7 + n * 13) % 26) as u8))
            .collect();
        state.records.insert(key.clone(), record(&value));
        state.base.insert(key, format!("\"{value}\""));
    }
    state
}

fn small_reads_at(dir: &Path) -> (Arc<SmallReads>, SyncStore) {
    small_reads_with(dir, SMALL_CAP)
}

const ROOMY_CAP: u64 = SMALL_CAP * 4;

fn small_reads_with(dir: &Path, cap: u64) -> (Arc<SmallReads>, SyncStore) {
    let fs = Arc::new(SmallReads::new(cap));
    let mut store = SyncStore::open(dir, fs.clone()).unwrap();
    store
        .install(Generation {
            setup: None,
            device: None,
            doc: SyncDoc::default(),
            scopes: Scopes::new(),
            sgens: BTreeMap::new(),
            clock: None,
            effects: Vec::new(),
            carry_effects: false,
            keys: None,
        })
        .unwrap();
    let base = store.head().id;
    store
        .begin_setup(base, "su-1".into(), "DEV1".into(), on_doc(), keys())
        .unwrap();
    (fs, store)
}

fn commit_scope(store: &mut SyncStore, scope: &str, state: &ScopeState) -> Result<(), CommitError> {
    let base = store.head().id;
    store
        .commit(
            base,
            Txn {
                setup: Some("su-1".into()),
                entries: vec![Entry::reset(scope, "sg-a", state)],
                ..Txn::default()
            },
        )
        .map(|_| ())
}

fn encodes() -> usize {
    super::codec::ENCODES.with(std::cell::Cell::get)
}

fn oversized_writes_counted() -> u64 {
    ardia_telemetry::counts::take(ardia_telemetry::consent_now().as_ref())
        .get(OVERSIZED_WRITES)
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

#[test]
fn a_snapshot_over_the_read_cap_is_never_published_and_the_last_generation_stays_readable() {
    let _started = crate::telemetry::test_client::start(true);
    oversized_writes_counted();
    let at = tempfile::tempdir().unwrap();
    let (fs, mut store) = small_reads_with(at.path(), ROOMY_CAP);
    for scope in ["a", "b", "c"] {
        commit_scope(&mut store, scope, &bulky_scope(scope, 5)).unwrap();
    }
    fs.lower_to(SMALL_CAP);
    let root = store_root(at.path());
    let current = std::fs::read(root.join(CURRENT)).unwrap();
    let before = store.head().clone();
    let generation = before.id.generation;
    let built = encodes();
    let refused = store.compact(before.id);
    assert!(matches!(refused, Err(CommitError::Io(_))), "{refused:?}");
    assert_eq!(encodes(), built, "refused before any buffer was built");
    assert_eq!(oversized_writes_counted(), 1);
    assert!(store.head().same_contents(&before));
    assert_eq!(store.head().id, before.id);
    assert_eq!(std::fs::read(root.join(CURRENT)).unwrap(), current);
    assert!(root.join(gen_dir(generation)).join(frame_name(3)).exists());
    assert!(!root.join(gen_dir(generation + 1)).exists());
    fs.lower_to(ROOMY_CAP);
    commit_scope(&mut store, "d", &bulky_scope("d", 1)).unwrap();
    let landed = store.head().clone();
    drop(store);
    let mut again = SyncStore::open(at.path(), fs).unwrap();
    again.unlock(keys()).unwrap();
    assert!(again.head().same_contents(&landed));
    assert_eq!(again.head().id.generation, generation);
    assert_eq!(std::fs::read(root.join(CURRENT)).unwrap(), current);
}

#[test]
fn an_oversized_compaction_is_refused_before_any_snapshot_is_built() {
    let _started = crate::telemetry::test_client::start(true);
    oversized_writes_counted();
    let at = tempfile::tempdir().unwrap();
    let (fs, mut store) = small_reads_with(at.path(), ROOMY_CAP);
    for scope in ["a", "b", "c"] {
        commit_scope(&mut store, scope, &bulky_scope(scope, 5)).unwrap();
    }
    fs.lower_to(SMALL_CAP);
    let before = store.head().clone();
    let bodies = || super::fold::SNAPSHOT_BODIES.with(std::cell::Cell::get);
    let built = bodies();
    let refused = store.compact(before.id);
    assert!(matches!(refused, Err(CommitError::Io(_))), "{refused:?}");
    assert_eq!(
        bodies(),
        built,
        "measured from the head before any copy was made"
    );
    assert_eq!(oversized_writes_counted(), 1);
    assert!(store.head().same_contents(&before));
}

#[test]
fn a_compaction_that_fits_writes_the_length_it_measured() {
    let _quiet = crate::telemetry::test_client::quiet_unless_counting();
    let at = tempfile::tempdir().unwrap();
    let (fs, mut store) = small_reads_at(at.path());
    commit_scope(&mut store, "a", &bulky_scope("a", 1)).unwrap();
    commit_scope(&mut store, "b", &bulky_scope("b", 1)).unwrap();
    let before = store.head().clone();
    let compacted = store.compact(before.id).unwrap();
    assert_eq!(compacted.generation, before.id.generation + 1);
    assert!(store.head().same_contents(&before));
    drop(store);
    let mut again = SyncStore::open(at.path(), fs).unwrap();
    again.unlock(keys()).unwrap();
    assert!(again.head().same_contents(&before));
}

#[test]
fn a_step_over_the_read_cap_is_never_written_and_the_store_still_opens() {
    let _started = crate::telemetry::test_client::start(true);
    oversized_writes_counted();
    let at = tempfile::tempdir().unwrap();
    let (fs, mut store) = small_reads_at(at.path());
    commit_scope(&mut store, "a", &bulky_scope("a", 2)).unwrap();
    let before = store.head().clone();
    let built = encodes();
    let refused = commit_scope(&mut store, "b", &bulky_scope("b", 20));
    assert!(matches!(refused, Err(CommitError::Io(_))), "{refused:?}");
    assert_eq!(encodes(), built, "refused before any buffer was built");
    assert_eq!(oversized_writes_counted(), 1);
    assert!(store.head().same_contents(&before));
    assert_eq!(store.head().id, before.id);
    let dir = store_root(at.path()).join(gen_dir(before.id.generation));
    assert!(!dir.join(frame_name(before.id.n + 1)).exists());
    assert!(
        RealFs
            .list(&dir)
            .unwrap()
            .iter()
            .all(|name| !name.ends_with(".tmp"))
    );
    commit_scope(&mut store, "c", &bulky_scope("c", 1)).unwrap();
    let landed = store.head().clone();
    assert_eq!(landed.id.n, before.id.n + 1);
    drop(store);
    let mut again = SyncStore::open(at.path(), fs).unwrap();
    again.unlock(keys()).unwrap();
    assert!(again.head().same_contents(&landed));
}

fn real_store_at(dir: &Path) -> SyncStore {
    let mut store = SyncStore::open(dir, Arc::new(RealFs)).unwrap();
    store
        .install(Generation {
            setup: None,
            device: None,
            doc: SyncDoc::default(),
            scopes: Scopes::new(),
            sgens: BTreeMap::new(),
            clock: None,
            effects: Vec::new(),
            carry_effects: false,
            keys: None,
        })
        .unwrap();
    let base = store.head().id;
    store
        .begin_setup(base, "su-1".into(), "DEV1".into(), on_doc(), keys())
        .unwrap();
    store
}

fn oversized_opens_counted() -> u64 {
    ardia_telemetry::counts::take(ardia_telemetry::consent_now().as_ref())
        .get(super::writer::OVERSIZED_OPENS)
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

#[derive(Default)]
struct Metered {
    uncapped: Mutex<Vec<PathBuf>>,
    capped: Mutex<Vec<(PathBuf, u64)>>,
    returned: std::sync::atomic::AtomicU64,
}

impl Metered {
    fn uncapped(&self) -> Vec<PathBuf> {
        self.uncapped.lock().clone()
    }
    fn capped_reads_of(&self, path: &Path) -> Vec<u64> {
        self.capped
            .lock()
            .iter()
            .filter(|(read, _)| read == path)
            .map(|(_, cap)| *cap)
            .collect()
    }
    fn returned(&self) -> u64 {
        self.returned.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn refuse_uncapped(&self, path: &Path) -> std::io::Result<Option<Vec<u8>>> {
        self.uncapped.lock().push(path.to_path_buf());
        Err(std::io::Error::other(format!(
            "{} was read without a cap",
            path.display()
        )))
    }
}

impl Durable for Metered {
    fn read(&self, path: &Path) -> std::io::Result<Option<Vec<u8>>> {
        self.refuse_uncapped(path)
    }
    fn read_regular(&self, path: &Path) -> std::io::Result<Option<Vec<u8>>> {
        self.refuse_uncapped(path)
    }
    fn read_up_to(&self, path: &Path, cap: u64) -> std::io::Result<Option<Vec<u8>>> {
        self.capped.lock().push((path.to_path_buf(), cap));
        let read = RealFs.read_up_to(path, cap)?;
        if let Some(bytes) = &read {
            self.returned
                .fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(read)
    }
    fn present(&self, path: &Path) -> std::io::Result<bool> {
        RealFs.present(path)
    }
    fn list(&self, dir: &Path) -> std::io::Result<Vec<String>> {
        RealFs.list(dir)
    }
    fn exists(&self, path: &Path) -> bool {
        RealFs.exists(path)
    }
    fn create_dir(&self, path: &Path) -> std::io::Result<()> {
        RealFs.create_dir(path)
    }
    fn write_tmp(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        RealFs.write_tmp(path, bytes)
    }
    fn fsync(&self, path: &Path) -> std::io::Result<()> {
        RealFs.fsync(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        RealFs.rename(from, to)
    }
    fn fsync_dir(&self, dir: &Path) -> std::io::Result<()> {
        RealFs.fsync_dir(dir)
    }
    fn remove(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove(path)
    }
    fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove_dir_all(path)
    }
    fn lock(&self, path: &Path) -> std::io::Result<Box<dyn Send + Sync>> {
        RealFs.lock(path)
    }
    fn ubiquitous(&self, _: &Path) -> bool {
        false
    }
}

const BLOATED: u64 = 1_073_741_000;

fn bloat(path: &Path) {
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .unwrap()
        .set_len(BLOATED)
        .unwrap();
}

fn store_with_steps(dir: &Path, steps: usize) -> u64 {
    let mut store = real_store_at(dir);
    for step in 0..steps {
        let scope = format!("s{step}");
        commit_scope(&mut store, &scope, &bulky_scope(&scope, 1)).unwrap();
    }
    store.head().id.generation
}

#[test]
fn an_already_oversized_snapshot_on_disk_pauses_sync_without_being_read_or_deleted() {
    let _started = crate::telemetry::test_client::start_isolated(true);
    oversized_opens_counted();
    let at = tempfile::tempdir().unwrap();
    let generation = store_with_steps(at.path(), 1);
    let snapshot = store_root(at.path())
        .join(gen_dir(generation))
        .join(super::codec::SNAPSHOT);
    bloat(&snapshot);
    let fs = Arc::new(Metered::default());
    let opened = SyncStore::open(at.path(), fs.clone());
    let Err(problem @ super::model::OpenError::Oversized(_)) = opened else {
        panic!("an oversized snapshot pauses sync instead of loading");
    };
    assert!(
        problem.to_string().contains("left on disk unread"),
        "{problem}"
    );
    assert_eq!(fs.uncapped(), Vec::<PathBuf>::new());
    assert_eq!(
        fs.capped_reads_of(&snapshot),
        vec![super::durable::MAX_LOADED_STATE]
    );
    assert!(
        fs.returned() < 4096,
        "only CURRENT was read, {} bytes",
        fs.returned()
    );
    assert_eq!(oversized_opens_counted(), 1);
    assert_eq!(std::fs::metadata(&snapshot).unwrap().len(), BLOATED);
}

#[test]
fn a_legacy_check_of_an_oversized_head_after_open_counts_nothing_more() {
    let _started = crate::telemetry::test_client::start_isolated(true);
    oversized_opens_counted();
    let at = tempfile::tempdir().unwrap();
    let generation = store_with_steps(at.path(), 1);
    bloat(
        &store_root(at.path())
            .join(gen_dir(generation))
            .join(super::codec::SNAPSHOT),
    );
    let fs = Arc::new(Metered::default());
    assert!(matches!(
        SyncStore::open(at.path(), fs.clone()),
        Err(super::model::OpenError::Oversized(_))
    ));
    assert!(matches!(
        read_head_doc(fs.as_ref(), at.path()),
        Err(super::model::OpenError::Oversized(_))
    ));
    assert_eq!(oversized_opens_counted(), 1);
}

#[test]
fn an_oversized_step_after_an_unreadable_one_is_probed_by_size_not_read() {
    let _started = crate::telemetry::test_client::start_isolated(true);
    let at = tempfile::tempdir().unwrap();
    let generation = store_with_steps(at.path(), 3);
    let dir = store_root(at.path()).join(gen_dir(generation));
    let torn = dir.join(frame_name(2));
    let len = std::fs::metadata(&torn).unwrap().len() as usize;
    std::fs::write(&torn, vec![b'x'; len]).unwrap();
    let successor = dir.join(frame_name(3));
    bloat(&successor);
    let fs = Arc::new(Metered::default());
    let opened = SyncStore::open(at.path(), fs.clone());
    let Err(super::model::OpenError::Damaged(problem)) = opened else {
        panic!("a torn step with later steps pauses sync");
    };
    assert!(problem.contains("later steps exist"), "{problem}");
    assert_eq!(fs.uncapped(), Vec::<PathBuf>::new());
    assert!(fs.capped_reads_of(&successor).is_empty());
    assert!(fs.returned() < 65_536, "{} bytes read", fs.returned());
    assert_eq!(std::fs::metadata(&successor).unwrap().len(), BLOATED);
}

#[test]
fn an_oversized_current_is_refused_from_its_size() {
    let _started = crate::telemetry::test_client::start_isolated(true);
    oversized_opens_counted();
    let at = tempfile::tempdir().unwrap();
    store_with_steps(at.path(), 1);
    let current = store_root(at.path()).join(CURRENT);
    bloat(&current);
    let fs = Arc::new(Metered::default());
    let opened = SyncStore::open(at.path(), fs.clone());
    assert!(
        matches!(opened, Err(super::model::OpenError::Oversized(_))),
        "{:?}",
        opened.err()
    );
    assert_eq!(fs.uncapped(), Vec::<PathBuf>::new());
    assert_eq!(
        fs.capped_reads_of(&current),
        vec![super::codec::MAX_CURRENT_BYTES]
    );
    assert_eq!(fs.returned(), 0);
    assert_eq!(oversized_opens_counted(), 1);
    assert!(matches!(
        read_head_doc(fs.as_ref(), at.path()),
        Err(super::model::OpenError::Oversized(_))
    ));
    assert_eq!(fs.uncapped(), Vec::<PathBuf>::new());
    assert_eq!(oversized_opens_counted(), 0);
}

fn head_generation_bytes(data: &Path, generation: u64) -> u64 {
    let dir = store_root(data).join(gen_dir(generation));
    RealFs
        .list(&dir)
        .unwrap()
        .iter()
        .map(|name| std::fs::metadata(dir.join(name)).unwrap().len())
        .sum()
}

#[test]
fn steps_stop_once_the_saved_state_itself_would_pass_what_a_launch_loads() {
    let _started = crate::telemetry::test_client::start_isolated(true);
    oversized_writes_counted();
    let at = tempfile::tempdir().unwrap();
    let (fs, mut store) = small_reads_at(at.path());
    let mut landed = store.head().clone();
    let mut refused = None;
    for step in 0..256 {
        let scope = format!("s{step}");
        match commit_scope(&mut store, &scope, &bulky_scope(&scope, 1)) {
            Ok(()) => landed = store.head().clone(),
            Err(problem) => {
                refused = Some(problem);
                break;
            }
        }
    }
    assert!(
        matches!(refused, Some(CommitError::Io(_))),
        "steps kept landing past the cap: {refused:?}"
    );
    assert!(oversized_writes_counted() >= 1);
    assert_eq!(store.head().id, landed.id);
    let generation = landed.id.generation;
    let on_disk = head_generation_bytes(at.path(), generation);
    assert!(on_disk <= SMALL_CAP, "{on_disk} bytes saved");
    drop(store);
    for _ in 0..3 {
        let mut again = SyncStore::open(at.path(), fs.clone()).unwrap();
        again.unlock(keys()).unwrap();
        assert!(again.head().same_contents(&landed));
        assert!(commit_scope(&mut again, "late", &bulky_scope("late", 1)).is_err());
    }
}

#[test]
fn a_chain_near_the_cap_compacts_and_the_step_lands() {
    let _started = crate::telemetry::test_client::start_isolated(true);
    oversized_writes_counted();
    let at = tempfile::tempdir().unwrap();
    let (fs, mut store) = small_reads_at(at.path());
    let first = store.head().id.generation;
    for step in 0..8 {
        commit_scope(&mut store, "a", &bulky_scope(&format!("a{step}"), 1)).unwrap();
    }
    drop(store);
    let mut store = SyncStore::open(at.path(), fs.clone()).unwrap();
    store.unlock(keys()).unwrap();
    for step in 8..48 {
        commit_scope(&mut store, "a", &bulky_scope(&format!("a{step}"), 1))
            .unwrap_or_else(|problem| panic!("step {step} was refused: {problem:?}"));
        let generation = store.head().id.generation;
        let on_disk = head_generation_bytes(at.path(), generation);
        assert!(on_disk <= SMALL_CAP, "step {step}: {on_disk} bytes saved");
    }
    let landed = store.head().clone();
    assert!(landed.id.generation > first);
    let counted = ardia_telemetry::counts::take(ardia_telemetry::consent_now().as_ref());
    let count = |name: &str| counted.get(name).and_then(Value::as_u64).unwrap_or(0);
    assert!(count(super::writer::COMPACTED_TO_FIT) >= 1, "{counted:?}");
    assert_eq!(count(OVERSIZED_WRITES), 0, "{counted:?}");
    drop(store);
    let mut again = SyncStore::open(at.path(), fs).unwrap();
    again.unlock(keys()).unwrap();
    assert!(again.head().same_contents(&landed));
}

fn acked_chain_at(dir: &Path) -> (Arc<SmallReads>, SyncStore) {
    let (fs, mut store) = small_reads_with(dir, ROOMY_CAP);
    for step in 0..4 {
        commit_scope(&mut store, "a", &bulky_scope(&format!("a{step}"), 1)).unwrap();
    }
    let base = store.head().id;
    store
        .commit(
            base,
            Txn {
                setup: Some("su-1".into()),
                effects: (0..200)
                    .map(|i| Effect::StoreMark {
                        mark: format!("m{i}"),
                    })
                    .collect(),
                ..Txn::default()
            },
        )
        .unwrap();
    assert_eq!(store.run_effects(&Log::default(), false), 200);
    (fs, store)
}

#[test]
fn a_step_that_fits_only_once_its_queued_acks_fold_into_the_snapshot_compacts_and_lands() {
    let _started = crate::telemetry::test_client::start_isolated(true);
    let probe = tempfile::tempdir().unwrap();
    let (_probe_fs, mut probed) = acked_chain_at(probe.path());
    let base = probed.head().id;
    let compacted = probed.compact(base).unwrap();
    commit_scope(&mut probed, "b", &bulky_scope("b", 1)).unwrap();
    let exact = head_generation_bytes(probe.path(), compacted.generation);
    let at = tempfile::tempdir().unwrap();
    let (fs, mut store) = acked_chain_at(at.path());
    let before = store.head().id;
    let chain = head_generation_bytes(at.path(), before.generation);
    assert!(
        chain > exact,
        "{chain} saved against {exact} after compaction"
    );
    fs.lower_to(exact);
    commit_scope(&mut store, "b", &bulky_scope("b", 1))
        .unwrap_or_else(|problem| panic!("refused at the exact fit {exact}: {problem:?}"));
    let landed = store.head().clone();
    assert_eq!(landed.id.generation, before.generation + 1);
    assert_eq!(landed.id.n, 1);
    assert_eq!(
        head_generation_bytes(at.path(), landed.id.generation),
        exact
    );
    let tight = tempfile::tempdir().unwrap();
    let (tight_fs, mut refused) = acked_chain_at(tight.path());
    let kept = refused.head().id;
    tight_fs.lower_to(exact - 1);
    assert!(commit_scope(&mut refused, "b", &bulky_scope("b", 1)).is_err());
    assert_eq!(
        refused.head().id,
        kept,
        "nothing was rewritten for a step that can't fit"
    );
    assert!(
        !store_root(tight.path())
            .join(gen_dir(kept.generation + 1))
            .exists()
    );
    drop(store);
    let mut again = SyncStore::open(at.path(), fs).unwrap();
    again.unlock(keys()).unwrap();
    assert!(again.head().same_contents(&landed));
}

#[test]
fn an_ack_only_flush_that_fits_as_a_snapshot_alone_compacts_and_writes_no_step() {
    let _started = crate::telemetry::test_client::start_isolated(true);
    let probe = tempfile::tempdir().unwrap();
    let (_probe_fs, mut probed) = acked_chain_at(probe.path());
    let base = probed.head().id;
    let compacted = probed.compact(base).unwrap();
    let exact = head_generation_bytes(probe.path(), compacted.generation);
    let at = tempfile::tempdir().unwrap();
    let (fs, mut store) = acked_chain_at(at.path());
    let before = store.head().clone();
    assert!(head_generation_bytes(at.path(), before.id.generation) > exact);
    fs.lower_to(exact);
    let flushed = store
        .flush_acks()
        .unwrap_or_else(|problem| panic!("refused at the exact fit {exact}: {problem:?}"))
        .expect("the acks were flushed");
    assert_eq!(flushed.generation, before.id.generation + 1);
    assert_eq!(flushed.n, 0, "no step was written after the acks folded in");
    assert!(store.acks_queued().is_empty());
    assert_eq!(head_generation_bytes(at.path(), flushed.generation), exact);
    assert!(store.head().effects.len() < before.effects.len());
    let landed = store.head().clone();
    let tight = tempfile::tempdir().unwrap();
    let (tight_fs, mut refused) = acked_chain_at(tight.path());
    let kept = refused.head().id;
    tight_fs.lower_to(exact - 1);
    assert!(refused.flush_acks().is_err());
    assert_eq!(refused.head().id, kept, "nothing was rewritten");
    assert!(
        !store_root(tight.path())
            .join(gen_dir(kept.generation + 1))
            .exists()
    );
    drop(store);
    let mut again = SyncStore::open(at.path(), fs).unwrap();
    again.unlock(keys()).unwrap();
    assert!(again.head().same_contents(&landed));
}

#[test]
fn a_snapshot_the_store_would_refuse_to_load_is_never_written() {
    use super::durable::MAX_LOADED_STATE;
    assert_eq!(super::writer::loaded_state_cap(&RealFs), MAX_LOADED_STATE);
    assert_eq!(
        super::writer::loaded_state_cap(&SmallReads::new(SMALL_CAP)),
        SMALL_CAP
    );
}

#[test]
fn bytes_limit_scales_with_snapshot_size_after_compaction_and_reopen() {
    use super::writer::{BYTES_LIMIT, MAX_COMPACT_BYTES_LIMIT};
    let at = tempfile::tempdir().unwrap();
    let fs: Arc<dyn Durable> = Arc::new(RealFs);
    let mut store = SyncStore::open(at.path(), fs.clone()).unwrap();
    store
        .install(Generation {
            setup: Some("su-1".into()),
            device: Some("DEV1".into()),
            doc: on_doc(),
            scopes: Scopes::new(),
            sgens: BTreeMap::new(),
            clock: None,
            effects: Vec::new(),
            carry_effects: false,
            keys: Some(keys()),
        })
        .unwrap();
    assert_eq!(store.bytes_limit(), BYTES_LIMIT);
    let big = bulky_scope("a", 1000);
    commit_scope(&mut store, "a", &big).unwrap();
    let base = store.head().id;
    store.compact(base).unwrap();
    let scaled = store.bytes_limit();
    assert!(
        scaled > BYTES_LIMIT,
        "expected > {BYTES_LIMIT}, got {scaled}"
    );
    assert!(scaled <= MAX_COMPACT_BYTES_LIMIT);
    drop(store);
    let mut reopened = SyncStore::open(at.path(), fs).unwrap();
    reopened.unlock(keys()).unwrap();
    assert_eq!(reopened.bytes_limit(), scaled);
}
