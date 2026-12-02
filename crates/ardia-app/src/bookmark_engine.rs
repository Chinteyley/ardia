use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use ardia_engine::Services;
use ardia_state::bookmarks::{BookmarkNode, BookmarkTree, bookmark_uuid_for, is_bookmark_uuid};
use ardia_state::ids::BookmarkId;
use ardia_state::store::ReplaceBookmarksOutcome;
use ardia_state::sync_engine::IndexMap;
use ardia_state::{BrowserState, ProfileId};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};

use crate::coordinator::AppCoordinator;

const MAX_APPLY_RETRIES: u8 = 2;

#[derive(Clone, Debug, PartialEq)]
pub struct FlatNode {
    pub folder: bool,
    pub parent: Option<String>,
    pub title: String,
    pub url: Option<String>,
    pub added_at: i64,
    pub key: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Flat {
    pub nodes: IndexMap<String, FlatNode>,
    pub children: HashMap<String, Vec<String>>,
}

pub fn roots_for(engine: &str) -> (String, String) {
    let name = if engine.is_empty() { "default" } else { engine };
    (format!("bar@{name}"), format!("other@{name}"))
}

pub fn flat_from_tree(tree: &BookmarkTree) -> Flat {
    let mut flat = Flat {
        nodes: IndexMap::with_capacity(tree.len()),
        children: HashMap::new(),
    };
    let (bar, other) = roots_for(&tree.engine_profile);
    for root in [bar, other] {
        if tree.get(&root).is_none() || flat.nodes.contains_key(&root) {
            continue;
        }
        let mut stack: Vec<(String, Option<String>)> = vec![(root, None)];
        while let Some((id, parent)) = stack.pop() {
            if flat.nodes.contains_key(&id) {
                continue;
            }
            let Some(node) = tree.get(&id) else { continue };
            if let Some(parent) = &parent {
                flat.children
                    .entry(parent.clone())
                    .or_default()
                    .push(id.clone());
            }
            let (folder, url, added_at, key) = match node {
                BookmarkNode::Url {
                    url,
                    added_at,
                    sync_key,
                    ..
                } => (false, Some(url.clone()), *added_at, sync_key.clone()),
                BookmarkNode::Folder {
                    added_at, sync_key, ..
                } => (true, None, *added_at, sync_key.clone()),
            };
            flat.nodes.insert(
                id.clone(),
                FlatNode {
                    folder,
                    parent,
                    title: node.title().to_owned(),
                    url,
                    added_at,
                    key: key.filter(|key| !key.is_empty()),
                },
            );
            if folder {
                let kids = tree.children(&id);
                flat.children
                    .entry(id.clone())
                    .or_insert_with(|| Vec::with_capacity(kids.len()));
                for child in kids.iter().rev() {
                    if !flat.nodes.contains_key(child.as_str()) {
                        stack.push((child.as_str().to_owned(), Some(id.clone())));
                    }
                }
            }
        }
    }
    flat
}

fn engine_node(value: &Value, id: &str, parent: Option<&str>, flat: &mut Flat, depth: usize) {
    if depth > ardia_state::bookmarks::MAX_BOOKMARK_DEPTH + 1 || flat.nodes.contains_key(id) {
        return;
    }
    let folder = value.get("k").and_then(Value::as_str) != Some("u");
    flat.nodes.insert(
        id.to_owned(),
        FlatNode {
            folder,
            parent: parent.map(str::to_owned),
            title: value
                .get("t")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            url: (!folder).then(|| {
                value
                    .get("u")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            }),
            added_at: value
                .get("a")
                .and_then(Value::as_f64)
                .filter(|a| a.is_finite())
                .map_or(0, |a| a as i64),
            key: value
                .get("key")
                .and_then(Value::as_str)
                .filter(|k| !k.is_empty())
                .map(str::to_owned),
        },
    );
    if !folder {
        return;
    }
    let mut kids = Vec::new();
    if depth <= ardia_state::bookmarks::MAX_BOOKMARK_DEPTH {
        for child in value
            .get("c")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(child_id) = child.get("id").and_then(Value::as_str) else {
                continue;
            };
            if flat.nodes.contains_key(child_id) {
                continue;
            }
            kids.push(child_id.to_owned());
            engine_node(child, child_id, Some(id), flat, depth + 1);
        }
    }
    flat.children.insert(id.to_owned(), kids);
}

pub fn flat_from_engine(tree: &Value, engine: &str) -> Option<Flat> {
    let (bar, other) = roots_for(engine);
    let bar_node = tree.get("bar")?;
    let other_node = tree.get("other")?;
    let mut flat = Flat::default();
    engine_node(bar_node, &bar, None, &mut flat, 0);
    engine_node(other_node, &other, None, &mut flat, 0);
    Some(flat)
}

fn op_parent(engine: &str, id: &str) -> String {
    let (bar, other) = roots_for(engine);
    if id == bar {
        "bar".into()
    } else if id == other {
        "other".into()
    } else {
        id.to_owned()
    }
}

fn flat_parent(engine: &str, id: &str) -> String {
    let (bar, other) = roots_for(engine);
    match id {
        "bar" => bar,
        "other" => other,
        _ => id.to_owned(),
    }
}

fn longest_rising(values: &[i64]) -> Vec<bool> {
    let mut kept = vec![false; values.len()];
    let mut before = vec![usize::MAX; values.len()];
    let mut tails: Vec<usize> = Vec::new();
    for (i, value) in values.iter().enumerate() {
        if *value < 0 {
            continue;
        }
        let (mut low, mut high) = (0, tails.len());
        while low < high {
            let middle = (low + high) >> 1;
            if values[tails[middle]] < *value {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        if low > 0 {
            before[i] = tails[low - 1];
        }
        if low == tails.len() {
            tails.push(i);
        } else {
            tails[low] = i;
        }
    }
    let mut at = tails.last().copied().unwrap_or(usize::MAX);
    while at != usize::MAX {
        kept[at] = true;
        at = before[at];
    }
    kept
}

struct SlotCounts {
    sums: Vec<i64>,
}

impl SlotCounts {
    fn new(filled: &[bool]) -> Self {
        let mut sums = vec![0i64; filled.len() + 1];
        for i in 1..=filled.len() {
            sums[i] += i64::from(filled[i - 1]);
            let up = i + i.isolate_lowest_one();
            if up <= filled.len() {
                sums[up] += sums[i];
            }
        }
        SlotCounts { sums }
    }

    fn add(&mut self, slot: usize, by: i64) {
        let mut i = slot + 1;
        while i < self.sums.len() {
            self.sums[i] += by;
            i += i.isolate_lowest_one();
        }
    }

    fn before(&self, slot: usize) -> i64 {
        let mut count = 0;
        let mut i = slot;
        while i > 0 {
            count += self.sums[i];
            i -= i.isolate_lowest_one();
        }
        count
    }
}

struct Places {
    places: HashMap<String, usize>,
    have_at: HashMap<String, usize>,
    old_slot: Vec<usize>,
    new_slot: Vec<usize>,
    counts: SlotCounts,
}

impl Places {
    fn new(have: &[String], want: &[String]) -> Option<Places> {
        if have == want {
            return None;
        }
        let have_at: HashMap<String, usize> = have
            .iter()
            .enumerate()
            .map(|(i, id)| (id.clone(), i))
            .collect();
        let positions: Vec<i64> = want
            .iter()
            .map(|id| have_at.get(id).map_or(-1, |i| *i as i64))
            .collect();
        let kept = longest_rising(&positions);
        let kept_at: HashMap<&String, usize> = want
            .iter()
            .enumerate()
            .filter(|(i, _)| kept[*i])
            .map(|(i, id)| (id, i))
            .collect();
        let mut new_slot = vec![0usize; want.len()];
        let mut old_slot = vec![0usize; have.len()];
        let mut slots = 0usize;
        let run = |from: usize, slots: &mut usize, new_slot: &mut Vec<usize>| {
            let mut i = from;
            while i < want.len() && !kept[i] {
                new_slot[i] = *slots;
                *slots += 1;
                i += 1;
            }
        };
        run(0, &mut slots, &mut new_slot);
        for (i, id) in have.iter().enumerate() {
            old_slot[i] = slots;
            slots += 1;
            if let Some(at) = kept_at.get(id) {
                run(at + 1, &mut slots, &mut new_slot);
            }
        }
        let mut filled = vec![false; slots];
        for slot in &old_slot {
            filled[*slot] = true;
        }
        let places = want
            .iter()
            .enumerate()
            .filter(|(i, _)| !kept[*i])
            .map(|(i, id)| (id.clone(), i))
            .collect();
        Some(Places {
            places,
            have_at,
            old_slot,
            new_slot,
            counts: SlotCounts::new(&filled),
        })
    }

    fn take(&mut self, id: &str) -> Option<usize> {
        let i = *self.places.get(id)?;
        if let Some(was) = self.have_at.get(id) {
            self.counts.add(self.old_slot[*was], -1);
        }
        let index = self.counts.before(self.new_slot[i]);
        self.counts.add(self.new_slot[i], 1);
        Some(index.max(0) as usize)
    }
}

fn rebase_ops_for_target(
    from: &Flat,
    to: &Flat,
    target: &Flat,
    engine: &str,
    recovering_attempt: bool,
) -> Vec<Value> {
    let mut ops = bookmark_ops(from, to, engine);
    let mut reused = HashSet::new();
    ops.retain(|op| {
        if op.get("op").and_then(Value::as_str) != Some("remove") {
            return true;
        }
        let Some(id) = op.get("id").and_then(Value::as_str) else {
            return true;
        };
        let Some(to_node) = to.nodes.get(id) else {
            return true;
        };
        let kind_swap = from
            .nodes
            .get(id)
            .is_some_and(|from_node| from_node.folder != to_node.folder);
        if !kind_swap {
            return true;
        }
        let reuse = target
            .nodes
            .get(id)
            .is_some_and(|target_node| target_node.folder == to_node.folder);
        if reuse {
            reused.insert(id.to_owned());
        }
        !reuse
    });
    let replaces_target_kind = |id: &str| {
        target
            .nodes
            .get(id)
            .zip(to.nodes.get(id))
            .is_some_and(|(existing, desired)| {
                existing.folder != desired.folder
                    && from
                        .nodes
                        .get(id)
                        .is_some_and(|base| base.folder != desired.folder)
            })
    };
    let removed: HashSet<_> = ops
        .iter()
        .filter_map(|op| {
            let id = op["id"].as_str()?;
            match op["op"].as_str()? {
                "remove" => Some(id),
                "add" if replaces_target_kind(id) => Some(id),
                _ => None,
            }
        })
        .collect();
    let mut rebased = Vec::with_capacity(ops.len() + reused.len());
    let (bar, _) = roots_for(engine);
    for id in ops
        .iter()
        .filter(|op| op["op"] == "add")
        .filter_map(|op| op["id"].as_str())
        .filter(|id| reused.contains(*id))
    {
        let parent = |id: &str| target.nodes.get(id).and_then(|node| node.parent.as_deref());
        if std::iter::successors(parent(id), |id| parent(id))
            .take(ardia_state::bookmarks::MAX_BOOKMARK_DEPTH + 2)
            .any(|ancestor| removed.contains(ancestor))
        {
            rebased.push(json!({ "op": "move", "id": id, "parent": op_parent(engine, &bar) }));
        }
    }
    for mut op in ops {
        if matches!(op["op"].as_str(), Some("add" | "update"))
            && let Some((id, existing, desired)) = op["id"]
                .as_str()
                .and_then(|id| Some((id, target.nodes.get(id)?, to.nodes.get(id)?)))
        {
            let base = from
                .nodes
                .get(id)
                .filter(|base| base.folder == desired.folder);
            let preserve_key = base.is_some_and(|base| {
                base.key == desired.key
                    || (recovering_attempt
                        && existing.key != base.key
                        && existing.key != desired.key)
            });
            if op["op"] == "update" {
                if (existing.folder != desired.folder || preserve_key)
                    && let Some(update) = op.as_object_mut()
                {
                    update.remove("key");
                }
                if op.get("key").is_some() || op.get("t").is_some() || op.get("u").is_some() {
                    rebased.push(op);
                }
                continue;
            }
            if reused.contains(id) {
                rebased.push(json!({
                    "op": "move", "id": id, "parent": op["parent"], "index": op["index"]
                }));
                rebased.extend(bookmark_update(id, existing, desired, true));
                continue;
            }
            if existing.folder != desired.folder {
                if replaces_target_kind(id) {
                    rebased.push(json!({ "op": "remove", "id": id }));
                } else if let Some(add) = op.as_object_mut() {
                    add.remove("key");
                }
            } else if preserve_key {
                op["key"] = json!(existing.key);
            }
        }
        rebased.push(op);
    }
    rebased
}

fn bookmark_update(id: &str, was: &FlatNode, node: &FlatNode, allow_url: bool) -> Option<Value> {
    let title_changed = was.title != node.title;
    let url_changed = allow_url && !node.folder && node.url.is_some() && was.url != node.url;
    let key = node.key.as_deref().filter(|key| !key.is_empty());
    let key_changed = was.key.as_deref().filter(|key| !key.is_empty()) != key;
    if !(title_changed || url_changed || key_changed) {
        return None;
    }
    let mut op = Map::new();
    op.insert("op".into(), "update".into());
    op.insert("id".into(), id.into());
    if title_changed {
        op.insert("t".into(), node.title.clone().into());
    }
    if url_changed && let Some(url) = &node.url {
        op.insert("u".into(), url.clone().into());
    }
    if key_changed {
        op.insert("key".into(), json!(key));
    }
    Some(Value::Object(op))
}

pub fn bookmark_ops(from: &Flat, to: &Flat, engine: &str) -> Vec<Value> {
    let (bar, other) = roots_for(engine);
    let mut parent_of: HashMap<String, Option<String>> = from
        .nodes
        .iter()
        .map(|(id, n)| (id.clone(), n.parent.clone()))
        .collect();
    let mut ops = Vec::new();
    let mut queue = vec![bar, other];
    let mut next = 0;
    while next < queue.len() {
        let folder = queue[next].clone();
        next += 1;
        let want: &[String] = to.children.get(&folder).map_or(&[], Vec::as_slice);
        let mut recreate = Vec::new();
        for id in want {
            let Some(node) = to.nodes.get(id) else {
                continue;
            };
            if parent_of.contains_key(id)
                && let Some(was) = from.nodes.get(id)
                && was.parent.is_some()
                && was.folder != node.folder
            {
                recreate.push(id.clone());
            }
        }
        for id in recreate {
            if !parent_of.contains_key(&id) {
                continue;
            }
            ops.push(json!({ "op": "remove", "id": id }));
            let mut dropping = vec![id];
            while let Some(gone) = dropping.pop() {
                parent_of.remove(&gone);
                if let Some(kids) = from.children.get(&gone) {
                    for kid in kids {
                        if parent_of.get(kid).and_then(|p| p.as_deref()) == Some(gone.as_str()) {
                            dropping.push(kid.clone());
                        }
                    }
                }
            }
        }
        let from_kids: &[String] = from.children.get(&folder).map_or(&[], Vec::as_slice);
        let same_order = from_kids == want
            && from_kids
                .iter()
                .all(|id| parent_of.get(id).and_then(|p| p.as_deref()) == Some(folder.as_str()));
        let mut places = if same_order {
            None
        } else {
            let have: Vec<String> = from_kids
                .iter()
                .filter(|id| parent_of.get(*id).and_then(|p| p.as_deref()) == Some(folder.as_str()))
                .cloned()
                .collect();
            Places::new(&have, want)
        };
        for id in want {
            let Some(node) = to.nodes.get(id) else {
                continue;
            };
            let was = from.nodes.get(id);
            let place = places.as_mut().and_then(|p| p.take(id));
            if !parent_of.contains_key(id) {
                let mut op = Map::new();
                op.insert("op".into(), "add".into());
                op.insert("id".into(), id.clone().into());
                op.insert("k".into(), if node.folder { "f" } else { "u" }.into());
                op.insert("t".into(), node.title.clone().into());
                if let Some(url) = &node.url {
                    op.insert("u".into(), url.clone().into());
                }
                op.insert("a".into(), node.added_at.into());
                if node.key.is_some() || was.is_some() {
                    op.insert(
                        "key".into(),
                        json!(node.key.as_deref().filter(|key| !key.is_empty())),
                    );
                }
                op.insert("parent".into(), op_parent(engine, &folder).into());
                op.insert("index".into(), place.unwrap_or(0).into());
                ops.push(Value::Object(op));
                parent_of.insert(id.clone(), Some(folder.clone()));
            } else {
                if let Some(index) = place {
                    ops.push(json!({ "op": "move", "id": id, "parent": op_parent(engine, &folder), "index": index }));
                    parent_of.insert(id.clone(), Some(folder.clone()));
                }
                if let Some(op) = was.and_then(|was| bookmark_update(id, was, node, true)) {
                    ops.push(op);
                }
            }
            if node.folder {
                queue.push(id.clone());
            }
        }
    }
    for (id, node) in &from.nodes {
        if to.nodes.contains_key(id) || node.parent.is_none() || !parent_of.contains_key(id) {
            continue;
        }
        let mut under = false;
        let mut at = parent_of.get(id).cloned().flatten();
        let mut hops = 0;
        while let Some(parent) = at.filter(|_| !under && hops < 256) {
            under = !to.nodes.contains_key(&parent);
            at = parent_of.get(&parent).cloned().flatten();
            hops += 1;
        }
        if !under {
            ops.push(json!({ "op": "remove", "id": id }));
        }
    }
    ops
}

fn insert_batch_children(list: &mut Vec<String>, batch: Vec<(String, Option<usize>)>) {
    let base_len = list.len();
    let mut clamped = Vec::with_capacity(batch.len());
    let mut all_append = true;
    for (j, (_, index)) in batch.iter().enumerate() {
        let cur_len = base_len + j;
        let at = index.unwrap_or(cur_len).min(cur_len);
        if at != cur_len {
            all_append = false;
        }
        clamped.push(at);
    }
    if all_append {
        list.reserve(batch.len());
        list.extend(batch.into_iter().map(|(id, _)| id));
        return;
    }
    let strictly_increasing = clamped.windows(2).all(|w| w[0] < w[1]);
    if strictly_increasing {
        let existing = std::mem::take(list);
        let mut next = Vec::with_capacity(existing.len() + batch.len());
        let mut src = 0usize;
        for ((id, _), at) in batch.into_iter().zip(clamped) {
            let take = at.saturating_sub(next.len());
            let end = (src + take).min(existing.len());
            next.extend_from_slice(&existing[src..end]);
            src = end;
            next.push(id);
        }
        next.extend_from_slice(&existing[src..]);
        *list = next;
        return;
    }
    if clamped.iter().all(|&at| at == 0) {
        let existing = std::mem::take(list);
        let mut next = Vec::with_capacity(existing.len() + batch.len());
        for (id, _) in batch.into_iter().rev() {
            next.push(id);
        }
        next.extend(existing);
        *list = next;
        return;
    }
    for ((id, _), at) in batch.into_iter().zip(clamped) {
        list.insert(at, id);
    }
}

pub fn apply_ops(tree: &Flat, ops: &[Value], engine: &str) -> Flat {
    let mut flat = tree.clone();
    let text = |op: &Value, key: &str| op.get(key).and_then(Value::as_str).map(str::to_owned);
    let detach = |flat: &mut Flat, id: &str| {
        if let Some(parent) = flat.nodes.get(id).and_then(|n| n.parent.clone())
            && let Some(list) = flat.children.get_mut(&parent)
        {
            list.retain(|c| c != id);
        }
    };
    let attach = |flat: &mut Flat, id: &str, parent: &str, index: Option<usize>| {
        if let Some(list) = flat.children.get_mut(parent) {
            let at = index.unwrap_or(list.len()).min(list.len());
            list.insert(at, id.to_owned());
        }
        if let Some(node) = flat.nodes.get_mut(id) {
            node.parent = Some(parent.to_owned());
        }
    };
    let inside = |flat: &Flat, id: &str, of: &str| {
        let mut at = Some(of.to_owned());
        let mut hops = 0;
        while let Some(current) = at {
            if current == id || hops > 256 {
                return true;
            }
            at = flat.nodes.get(&current).and_then(|n| n.parent.clone());
            hops += 1;
        }
        false
    };
    let mut op_idx = 0usize;
    while op_idx < ops.len() {
        let op = &ops[op_idx];
        op_idx += 1;
        let Some(id) = text(op, "id") else {
            continue;
        };
        let kind = text(op, "op").unwrap_or_default();
        let node = flat.nodes.get(&id).cloned();
        match kind.as_str() {
            "remove" => {
                if node.as_ref().is_none_or(|n| n.parent.is_none()) {
                    continue;
                }
                detach(&mut flat, &id);
                let mut dropping = vec![id.clone()];
                while let Some(gone) = dropping.pop() {
                    if let Some(children) = flat.children.remove(&gone) {
                        dropping.extend(children);
                    }
                    flat.nodes.shift_remove(&gone);
                }
            }
            "update" => {
                let Some(mut node) = node.filter(|n| n.parent.is_some()) else {
                    continue;
                };
                match op.get("key") {
                    None => {}
                    Some(Value::Null) => node.key = None,
                    Some(Value::String(key)) => node.key = (!key.is_empty()).then(|| key.clone()),
                    Some(_) => continue,
                }
                if let Some(t) = text(op, "t") {
                    node.title = t;
                }
                if let Some(u) = text(op, "u").filter(|_| !node.folder) {
                    node.url = Some(u);
                }
                flat.nodes.insert(id, node);
            }
            _ => {
                let parent = flat_parent(engine, &text(op, "parent").unwrap_or_default());
                if !flat.nodes.get(&parent).is_some_and(|n| n.folder) {
                    continue;
                }
                let index = op.get("index").and_then(Value::as_u64).map(|i| i as usize);
                if kind == "add" && node.is_some() && op.get("ifAbsent") == Some(&Value::Bool(true))
                {
                    continue;
                }
                if kind == "move" || node.is_some() {
                    let Some(node) = node.filter(|n| n.parent.is_some()) else {
                        continue;
                    };
                    if inside(&flat, &id, &parent) {
                        continue;
                    }
                    detach(&mut flat, &id);
                    attach(&mut flat, &id, &parent, index);
                    if kind == "add"
                        && let Some(current) = flat.nodes.get_mut(&id)
                    {
                        current.title = text(op, "t").unwrap_or_default();
                        if let Some(u) = text(op, "u").filter(|_| !node.folder) {
                            current.url = Some(u);
                        }
                        if let Some(key) =
                            op.get("key").filter(|key| key.is_null() || key.is_string())
                        {
                            current.key = key
                                .as_str()
                                .filter(|key| !key.is_empty())
                                .map(str::to_owned);
                        }
                    }
                    continue;
                }
                let folder = text(op, "k").as_deref() != Some("u");
                let url = text(op, "u").unwrap_or_default();
                flat.nodes.insert(
                    id.clone(),
                    FlatNode {
                        folder,
                        parent: Some(parent.clone()),
                        title: text(op, "t").unwrap_or_default(),
                        url: (!folder).then_some(url),
                        added_at: op.get("a").and_then(Value::as_f64).map_or(0, |a| a as i64),
                        key: text(op, "key"),
                    },
                );
                if folder {
                    flat.children.insert(id.clone(), Vec::new());
                }
                if kind == "add"
                    && let Some(next_op) = ops.get(op_idx)
                    && next_op.get("op").and_then(Value::as_str) == Some("add")
                    && next_op
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|next_id| !flat.nodes.contains_key(next_id))
                    && flat_parent(
                        engine,
                        next_op
                            .get("parent")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    ) == parent
                {
                    let mut batch = vec![(id, index)];
                    while let Some(cand) = ops.get(op_idx) {
                        if cand.get("op").and_then(Value::as_str) != Some("add") {
                            break;
                        }
                        let Some(cand_id) = text(cand, "id") else {
                            break;
                        };
                        if flat.nodes.contains_key(&cand_id) {
                            break;
                        }
                        let cand_parent =
                            flat_parent(engine, &text(cand, "parent").unwrap_or_default());
                        if cand_parent != parent {
                            break;
                        }
                        op_idx += 1;
                        let cand_index = cand
                            .get("index")
                            .and_then(Value::as_u64)
                            .map(|i| i as usize);
                        let cand_folder = text(cand, "k").as_deref() != Some("u");
                        let cand_url = text(cand, "u").unwrap_or_default();
                        flat.nodes.insert(
                            cand_id.clone(),
                            FlatNode {
                                folder: cand_folder,
                                parent: Some(parent.clone()),
                                title: text(cand, "t").unwrap_or_default(),
                                url: (!cand_folder).then_some(cand_url),
                                added_at: cand
                                    .get("a")
                                    .and_then(Value::as_f64)
                                    .map_or(0, |a| a as i64),
                                key: text(cand, "key"),
                            },
                        );
                        if cand_folder {
                            flat.children.insert(cand_id.clone(), Vec::new());
                        }
                        batch.push((cand_id, cand_index));
                    }
                    if let Some(list) = flat.children.get_mut(&parent) {
                        insert_batch_children(list, batch);
                    }
                } else {
                    attach(&mut flat, &id, &parent, index);
                }
            }
        }
    }
    flat
}

pub fn tree_from_flat(
    flat: &Flat,
    engine: &str,
    previous: Option<&BookmarkTree>,
    now: i64,
) -> BookmarkTree {
    tree_from_flat_with_pending(flat, engine, previous, HashSet::new(), now)
}

fn tree_from_flat_with_pending(
    flat: &Flat,
    engine: &str,
    previous: Option<&BookmarkTree>,
    pending_engine: HashSet<BookmarkId>,
    now: i64,
) -> BookmarkTree {
    let (bar, other) = roots_for(engine);
    let mut nodes = Vec::with_capacity(flat.nodes.len());
    for (id, node) in &flat.nodes {
        let bookmark = BookmarkId::new(id.as_str());
        let title = if *id == bar {
            "Bookmarks Bar".to_owned()
        } else if *id == other {
            "Other Bookmarks".to_owned()
        } else {
            node.title.clone()
        };
        if node.folder {
            nodes.push(BookmarkNode::Folder {
                id: bookmark,
                parent_id: node.parent.as_deref().map(BookmarkId::new),
                title,
                children: flat
                    .children
                    .get(id)
                    .into_iter()
                    .flatten()
                    .map(|c| BookmarkId::new(c.as_str()))
                    .collect(),
                added_at: node.added_at,
                sync_key: node.key.clone(),
            });
        } else {
            let favicon = match previous.and_then(|t| t.get(id)) {
                Some(BookmarkNode::Url { favicon, .. }) => favicon.clone(),
                _ => None,
            };
            nodes.push(BookmarkNode::Url {
                id: bookmark,
                parent_id: BookmarkId::new(node.parent.as_deref().unwrap_or(&other)),
                title,
                url: node.url.clone().unwrap_or_default(),
                favicon,
                added_at: node.added_at,
                sync_key: node.key.clone(),
            });
        }
    }
    BookmarkTree::from_nodes_with_pending(engine, nodes, pending_engine, now)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingUrlUpdate {
    old_url: String,
    confirmed_old_url: Option<String>,
    unverified_old_urls: Vec<String>,
    attempted_url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RejectedUrl {
    desired: String,
    chromium_baseline: Option<String>,
}

#[derive(Clone)]
struct UnconfirmedKey {
    folder: bool,
    baseline: Option<String>,
    desired: Option<String>,
    retry_after_add: bool,
}

#[derive(Default)]
struct EngineState {
    shadow: Option<Arc<Flat>>,
    pending_attempt: Option<Arc<Flat>>,
    shown_tree: Option<Arc<BookmarkTree>>,
    synced_tree: Option<Arc<BookmarkTree>>,
    paused_tree: Option<Arc<BookmarkTree>>,
    recovery_tree: Option<Arc<BookmarkTree>>,
    last_failed_tree: Option<Arc<BookmarkTree>>,
    installing_tree: Option<Arc<BookmarkTree>>,
    rejected_urls: HashMap<String, RejectedUrl>,
    verify_url_updates: HashMap<String, PendingUrlUpdate>,
    unconfirmed_keys: HashMap<String, UnconfirmedKey>,
    unverified_urls: HashMap<String, Option<String>>,
    skip_canonical_read: bool,
    apply_failures: u8,
    busy: bool,
    need_read: bool,
    recovery_read: bool,
    need_push: bool,
    started: bool,
}

impl EngineState {
    fn record_failure(&mut self, attempted_tree: Option<&Arc<BookmarkTree>>) -> u8 {
        let same_tree = match (&self.last_failed_tree, attempted_tree) {
            (Some(prev), Some(curr)) => Arc::ptr_eq(prev, curr),
            (None, None) => true,
            _ => false,
        };
        if !same_tree {
            self.apply_failures = 0;
            self.last_failed_tree = attempted_tree.cloned();
        }
        self.apply_failures = self.apply_failures.saturating_add(1);
        self.apply_failures
    }

    fn clear_failures(&mut self) {
        self.apply_failures = 0;
        self.last_failed_tree = None;
    }
}

#[derive(Default)]
pub struct BookmarkSync {
    engines: HashMap<String, EngineState>,
    #[cfg(test)]
    prep_threads: Vec<std::thread::ThreadId>,
    #[cfg(test)]
    prep_count: usize,
    #[cfg(test)]
    before_read_install: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    before_push_install: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    fail_next_offload: bool,
}

impl BookmarkSync {
    pub(crate) fn forget_engine(&mut self, key: &str) {
        if let Some(entry) = self.engines.get_mut(key) {
            entry.started = false;
            entry.clear_failures();
            entry.paused_tree = None;
            entry.recovery_tree = None;
            entry.recovery_read = false;
            entry.skip_canonical_read = false;
        }
    }
}

static READ: Mutex<Option<HashSet<String>>> = Mutex::new(None);

pub fn engine_read(engine: &str) -> bool {
    READ.lock()
        .as_ref()
        .is_some_and(|read| read.contains(engine))
}

fn mark_read(engine: &str) {
    READ.lock()
        .get_or_insert_with(HashSet::new)
        .insert(engine.to_owned());
}

fn opt_arc_ptr_eq<T>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => Arc::ptr_eq(x, y),
        (None, None) => true,
        _ => false,
    }
}

fn node_sync_key(node: &BookmarkNode) -> Option<&str> {
    match node {
        BookmarkNode::Url { sync_key, .. } | BookmarkNode::Folder { sync_key, .. } => {
            sync_key.as_deref().filter(|key| !key.is_empty())
        }
    }
}

struct NormalizedTree {
    tree: BookmarkTree,
    newly_allocated: HashSet<String>,
}

fn normalize_non_uuid_ids(
    tree: &BookmarkTree,
    known: Option<&Flat>,
    fetched: Option<&Flat>,
    now: i64,
) -> Option<NormalizedTree> {
    let (bar, other) = roots_for(&tree.engine_profile);
    let is_preserved = |id: &str| {
        id == bar
            || id == other
            || is_bookmark_uuid(id)
            || known.is_some_and(|f| f.nodes.contains_key(id))
            || fetched.is_some_and(|f| f.nodes.contains_key(id))
    };
    let mut needs = false;
    for node in tree.nodes() {
        if !is_preserved(node.id().as_str()) {
            needs = true;
            break;
        }
    }
    if !needs {
        return None;
    }
    let mut existing_by_key: HashMap<&str, &str> = HashMap::new();
    if let Some(flat) = known {
        for (nid, node) in &flat.nodes {
            if let Some(k) = node.key.as_deref().filter(|k| !k.is_empty()) {
                existing_by_key.entry(k).or_insert(nid.as_str());
            }
        }
    }
    if let Some(flat) = fetched {
        for (nid, node) in &flat.nodes {
            if let Some(k) = node.key.as_deref().filter(|k| !k.is_empty()) {
                existing_by_key.insert(k, nid.as_str());
            }
        }
    }
    let mut used: HashSet<String> = tree
        .nodes()
        .filter(|n| is_preserved(n.id().as_str()))
        .map(|n| n.id().as_str().to_owned())
        .collect();
    let tree_preserved = used.clone();
    if let Some(flat) = known {
        used.extend(flat.nodes.keys().cloned());
    }
    if let Some(flat) = fetched {
        used.extend(flat.nodes.keys().cloned());
    }
    let mut remap: HashMap<String, String> = HashMap::new();
    let mut matched_existing: HashSet<String> = HashSet::new();
    let mut newly_allocated: HashSet<String> = HashSet::new();
    for node in tree.nodes() {
        let id = node.id().as_str();
        if is_preserved(id) {
            continue;
        }
        let lookup_key = node_sync_key(node).filter(|k| !k.is_empty()).unwrap_or(id);
        if let Some(&chrome_id) = existing_by_key.get(lookup_key)
            && !tree_preserved.contains(chrome_id)
            && matched_existing.insert(chrome_id.to_owned())
        {
            remap.insert(id.to_owned(), chrome_id.to_owned());
            continue;
        }
        let mut candidate = bookmark_uuid_for(id);
        let mut salt = 1u64;
        while !used.insert(candidate.clone()) {
            candidate = bookmark_uuid_for(&format!("{id}#{salt}"));
            salt += 1;
        }
        newly_allocated.insert(candidate.clone());
        remap.insert(id.to_owned(), candidate);
    }
    let map_id = |id: &BookmarkId| -> BookmarkId {
        remap
            .get(id.as_str())
            .map_or_else(|| id.clone(), |mapped| BookmarkId::new(mapped.as_str()))
    };
    let mut nodes = Vec::with_capacity(tree.len());
    for node in tree.nodes() {
        let old = node.id().as_str();
        let renamed = remap.contains_key(old);
        match node {
            BookmarkNode::Url {
                id,
                parent_id,
                title,
                url,
                favicon,
                added_at,
                sync_key,
            } => {
                nodes.push(BookmarkNode::Url {
                    id: map_id(id),
                    parent_id: map_id(parent_id),
                    title: title.clone(),
                    url: url.clone(),
                    favicon: favicon.clone(),
                    added_at: *added_at,
                    sync_key: sync_key.clone().or_else(|| renamed.then(|| old.to_owned())),
                });
            }
            BookmarkNode::Folder {
                id,
                parent_id,
                title,
                children,
                added_at,
                sync_key,
            } => {
                nodes.push(BookmarkNode::Folder {
                    id: map_id(id),
                    parent_id: parent_id.as_ref().map(&map_id),
                    title: title.clone(),
                    children: children.iter().map(&map_id).collect(),
                    added_at: *added_at,
                    sync_key: sync_key.clone().or_else(|| renamed.then(|| old.to_owned())),
                });
            }
        }
    }
    let mut pending_engine: HashSet<BookmarkId> = tree
        .pending_engine()
        .iter()
        .map(&map_id)
        .filter(|id| !matched_existing.contains(id.as_str()))
        .collect();
    for new_id in &newly_allocated {
        pending_engine.insert(BookmarkId::new(new_id.as_str()));
    }
    Some(NormalizedTree {
        tree: BookmarkTree::from_nodes_with_pending(
            &tree.engine_profile,
            nodes,
            pending_engine,
            now,
        )
        .with_pending_engine_keys(tree.pending_engine_keys().iter().map(&map_id)),
        newly_allocated,
    })
}

fn flat_without_rejected(
    flat: &Flat,
    chrome_base: Option<&Flat>,
    rejected_urls: &HashMap<String, RejectedUrl>,
) -> Flat {
    if rejected_urls.is_empty() {
        return flat.clone();
    }
    let mut dropped: HashSet<&str> = HashSet::new();
    for (id, node) in &flat.nodes {
        if node.folder {
            continue;
        }
        let Some(rejected) = rejected_urls.get(id) else {
            continue;
        };
        if node.url.as_deref() == Some(rejected.desired.as_str())
            && chrome_base.is_none_or(|b| !b.nodes.contains_key(id))
        {
            dropped.insert(id.as_str());
        }
    }
    let mut out = Flat {
        nodes: IndexMap::with_capacity(flat.nodes.len().saturating_sub(dropped.len())),
        children: HashMap::with_capacity(flat.children.len()),
    };
    for (id, node) in &flat.nodes {
        if dropped.contains(id.as_str()) {
            continue;
        }
        let mut copy = node.clone();
        if !copy.folder
            && let Some(rejected) = rejected_urls.get(id)
            && copy.url.as_deref() == Some(rejected.desired.as_str())
            && let Some(base_url) = chrome_base
                .and_then(|b| b.nodes.get(id))
                .and_then(|n| n.url.clone())
        {
            copy.url = Some(base_url);
        }
        out.nodes.insert(id.clone(), copy);
    }
    for (folder, kids) in &flat.children {
        if dropped.contains(folder.as_str()) {
            continue;
        }
        let kept: Vec<String> = kids
            .iter()
            .filter(|kid| !dropped.contains(kid.as_str()))
            .cloned()
            .collect();
        out.children.insert(folder.clone(), kept);
    }
    out
}

fn fetched_matches_tree_node(fetched_node: &FlatNode, tree_node: &BookmarkNode) -> bool {
    if fetched_node.key.as_deref().filter(|key| !key.is_empty()) != node_sync_key(tree_node) {
        return false;
    }
    match tree_node {
        BookmarkNode::Folder { title, .. } => fetched_node.folder && fetched_node.title == *title,
        BookmarkNode::Url { title, url, .. } => {
            !fetched_node.folder
                && fetched_node.title == *title
                && fetched_node.url.as_deref() == Some(url.as_str())
        }
    }
}

fn flat_node_content_eq(a: &FlatNode, b: &FlatNode) -> bool {
    a.folder == b.folder && a.title == b.title && a.url == b.url
}

fn collect_url_updates(base: &Flat, ops: &[Value]) -> HashMap<String, PendingUrlUpdate> {
    let mut out = HashMap::new();
    for op in ops {
        if op.get("op").and_then(Value::as_str) != Some("update") {
            continue;
        }
        let Some(id) = op.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(attempted_url) = op.get("u").and_then(Value::as_str) else {
            continue;
        };
        let old_url = base
            .nodes
            .get(id)
            .and_then(|n| n.url.as_deref())
            .unwrap_or_default()
            .to_owned();
        out.insert(
            id.to_owned(),
            PendingUrlUpdate {
                old_url,
                confirmed_old_url: None,
                unverified_old_urls: Vec::new(),
                attempted_url: attempted_url.to_owned(),
            },
        );
    }
    out
}

fn collect_added_url_ids(ops: &[Value]) -> Vec<String> {
    ops.iter()
        .filter(|op| {
            op.get("op").and_then(Value::as_str) == Some("add")
                && op.get("k").and_then(Value::as_str) == Some("u")
        })
        .filter_map(|op| op.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

fn collect_pending_recreation_descendants<'a>(
    fetched: &'a Flat,
    target: &'a Flat,
    bar: &str,
    other: &str,
) -> HashSet<&'a str> {
    let mut roots: Vec<&'a str> = Vec::new();
    for (id, target_node) in &target.nodes {
        if id.as_str() == bar || id.as_str() == other {
            continue;
        }
        if let Some(fetched_node) = fetched.nodes.get(id)
            && fetched_node.folder != target_node.folder
        {
            roots.push(id.as_str());
        }
    }
    if roots.is_empty() {
        return HashSet::new();
    }
    let mut out: HashSet<&'a str> = HashSet::new();
    let mut stack = roots.clone();
    while let Some(cur) = stack.pop() {
        if !out.insert(cur) {
            continue;
        }
        if let Some(kids) = target.children.get(cur) {
            stack.extend(kids.iter().map(String::as_str));
        }
    }
    let mut fetched_stack = roots;
    let mut seen_fetched: HashSet<&'a str> = HashSet::new();
    while let Some(cur) = fetched_stack.pop() {
        if !seen_fetched.insert(cur) {
            continue;
        }
        if let Some((target_id, _)) = target.nodes.get_key_value(cur) {
            out.insert(target_id.as_str());
        }
        if let Some(kids) = fetched.children.get(cur) {
            fetched_stack.extend(kids.iter().map(String::as_str));
        }
    }
    out
}

fn tree_pending_recreation_descendants<'a>(
    shadow: &Flat,
    tree: &'a BookmarkTree,
) -> HashSet<&'a str> {
    if tree.pending_engine().is_empty() {
        return HashSet::new();
    }
    let (bar, other) = roots_for(&tree.engine_profile);
    if shadow.nodes.len() <= 2
        && shadow
            .nodes
            .keys()
            .all(|k| k.as_str() == bar || k.as_str() == other)
    {
        return HashSet::new();
    }
    let is_kind_swap = |id: &str| {
        if id == bar || id == other {
            return false;
        }
        let Some(shadow_node) = shadow.nodes.get(id) else {
            return false;
        };
        let Some(tree_node) = tree.get(id) else {
            return false;
        };
        shadow_node.folder != matches!(tree_node, BookmarkNode::Folder { .. })
    };
    let mut tree_memo: HashMap<&'a str, bool> = HashMap::new();
    let mut shadow_memo: HashMap<&str, bool> = HashMap::new();
    let mut tree_path: Vec<&'a str> = Vec::new();
    let mut tree_seen: HashSet<&'a str> = HashSet::new();
    let mut shadow_path: Vec<&str> = Vec::new();
    let mut shadow_seen: HashSet<&str> = HashSet::new();
    let mut out: HashSet<&'a str> = HashSet::new();
    for id in tree.pending_engine() {
        let mut blocked = false;
        tree_path.clear();
        tree_seen.clear();
        let mut cur = Some(id.as_str());
        while let Some(node_id) = cur {
            if let Some(&cached) = tree_memo.get(node_id) {
                blocked = cached;
                break;
            }
            if !tree_seen.insert(node_id) {
                break;
            }
            tree_path.push(node_id);
            if is_kind_swap(node_id) {
                blocked = true;
                break;
            }
            cur = match tree.get(node_id) {
                Some(BookmarkNode::Url { parent_id, .. }) => Some(parent_id.as_str()),
                Some(BookmarkNode::Folder { parent_id, .. }) => {
                    parent_id.as_ref().map(BookmarkId::as_str)
                }
                None => None,
            };
        }
        for &node_id in &tree_path {
            tree_memo.insert(node_id, blocked);
        }
        if !blocked {
            shadow_path.clear();
            shadow_seen.clear();
            let mut cur = Some(id.as_str());
            while let Some(node_id) = cur {
                if let Some(&cached) = shadow_memo.get(node_id) {
                    blocked = cached;
                    break;
                }
                if !shadow_seen.insert(node_id) {
                    break;
                }
                shadow_path.push(node_id);
                if is_kind_swap(node_id) {
                    blocked = true;
                    break;
                }
                cur = shadow.nodes.get(node_id).and_then(|n| n.parent.as_deref());
            }
            for &node_id in &shadow_path {
                shadow_memo.insert(node_id, blocked);
            }
        }
        if blocked {
            out.insert(id.as_str());
        }
    }
    out
}

fn collect_recreated_subtree_ids<'a>(
    base: &'a Flat,
    attempt: &'a Flat,
    fetched: &Flat,
) -> HashSet<&'a str> {
    let mut roots: Vec<&'a str> = Vec::new();
    for (id, attempt_node) in &attempt.nodes {
        if let Some(base_node) = base.nodes.get(id)
            && base_node.parent.is_some()
            && base_node.folder != attempt_node.folder
        {
            let recreation_ran = match fetched.nodes.get(id) {
                None => true,
                Some(fetched_node) => fetched_node.folder == attempt_node.folder,
            };
            if recreation_ran {
                roots.push(id.as_str());
            }
        }
    }
    if roots.is_empty() {
        return HashSet::new();
    }
    let mut ids: HashSet<&'a str> = HashSet::new();
    let mut stack = roots.clone();
    while let Some(cur) = stack.pop() {
        if !ids.insert(cur) {
            continue;
        }
        if let Some(kids) = attempt.children.get(cur) {
            stack.extend(kids.iter().map(String::as_str));
        }
    }
    let mut base_stack = roots;
    let mut base_seen: HashSet<&'a str> = HashSet::new();
    while let Some(cur) = base_stack.pop() {
        if !base_seen.insert(cur) {
            continue;
        }
        if attempt.nodes.contains_key(cur) {
            ids.insert(cur);
        }
        if let Some(kids) = base.children.get(cur) {
            base_stack.extend(kids.iter().map(String::as_str));
        }
    }
    ids
}

fn merge_siblings_linear(
    existing: &[String],
    desired_kids: &[String],
    insert_set: &HashSet<&str>,
) -> (Vec<String>, Vec<(String, usize)>) {
    if insert_set.is_empty() {
        return (existing.to_vec(), Vec::new());
    }
    if existing.is_empty() {
        let mut merged = Vec::with_capacity(insert_set.len());
        let mut placements = Vec::with_capacity(insert_set.len());
        for id in desired_kids {
            if insert_set.contains(id.as_str()) {
                let idx = merged.len();
                merged.push(id.clone());
                placements.push((id.clone(), idx));
            }
        }
        return (merged, placements);
    }
    let existing_pos: HashMap<&str, usize> = existing
        .iter()
        .enumerate()
        .map(|(i, id)| (id.as_str(), i))
        .collect();
    let mut before_first: Option<(usize, Vec<&str>)> = None;
    let mut leading: Vec<&str> = Vec::new();
    let mut after: Vec<Vec<&str>> = vec![Vec::new(); existing.len()];
    let mut trailing: Vec<&str> = Vec::new();
    let mut last_anchor: Option<usize> = None;
    for id in desired_kids {
        let s = id.as_str();
        if let Some(&pos) = existing_pos.get(s) {
            if last_anchor.is_none() && !leading.is_empty() {
                before_first = Some((pos, std::mem::take(&mut leading)));
            }
            last_anchor = Some(pos);
        } else if insert_set.contains(s) {
            if let Some(anchor) = last_anchor {
                after[anchor].push(s);
            } else {
                leading.push(s);
            }
        }
    }
    if !leading.is_empty() {
        trailing = leading;
    }
    let mut merged = Vec::with_capacity(existing.len() + insert_set.len());
    let mut placements = Vec::with_capacity(insert_set.len());
    for (i, id) in existing.iter().enumerate() {
        if let Some((first_pos, ref items)) = before_first
            && first_pos == i
        {
            for &item in items {
                let idx = merged.len();
                merged.push(item.to_owned());
                placements.push((item.to_owned(), idx));
            }
        }
        merged.push(id.clone());
        for &item in &after[i] {
            let idx = merged.len();
            merged.push(item.to_owned());
            placements.push((item.to_owned(), idx));
        }
    }
    for item in trailing {
        let idx = merged.len();
        merged.push(item.to_owned());
        placements.push((item.to_owned(), idx));
    }
    (merged, placements)
}

fn rescue_pending_ops(
    desired: &Flat,
    rescue_ids: &HashSet<&str>,
    target: &Flat,
    rejected_urls: &HashMap<String, RejectedUrl>,
    engine: &str,
) -> Vec<Value> {
    if rescue_ids.is_empty() {
        return Vec::new();
    }
    let (bar, other) = roots_for(engine);
    let mut known_folders: HashSet<String> = target
        .nodes
        .iter()
        .filter(|(_, node)| node.folder)
        .map(|(id, _)| id.clone())
        .collect();
    let mut working_children = target.children.clone();
    let mut removed_from_target: HashSet<String> = HashSet::new();
    let mut replaced_folders: HashSet<String> = HashSet::new();
    let mut ops = Vec::new();
    let mut queue = vec![bar, other.clone()];
    let mut next = 0;
    while next < queue.len() {
        let folder = queue[next].clone();
        next += 1;
        let kids: &[String] = desired.children.get(&folder).map_or(&[], Vec::as_slice);
        let mut removed_in_folder = false;
        let mut add_into_folder: HashSet<&str> = HashSet::new();
        let mut fallback_adds: Vec<&str> = Vec::new();
        for id in kids {
            let Some(node) = desired.nodes.get(id) else {
                continue;
            };
            let in_target = target.nodes.contains_key(id) && !removed_from_target.contains(id);
            if in_target {
                if rescue_ids.contains(id.as_str())
                    && let Some(existing) = target.nodes.get(id)
                {
                    if existing.folder != node.folder {
                        let rejected_add = !node.folder
                            && rejected_urls
                                .get(id)
                                .is_some_and(|r| Some(r.desired.as_str()) == node.url.as_deref());
                        if !rejected_add {
                            ops.push(json!({ "op": "remove", "id": id }));
                            if existing.parent.as_deref() == Some(folder.as_str()) {
                                removed_in_folder = true;
                            } else if let Some(prev_parent) = &existing.parent
                                && let Some(prev_kids) = working_children.get_mut(prev_parent)
                            {
                                prev_kids.retain(|c| c != id);
                            }
                            let mut dropping = vec![id.clone()];
                            while let Some(gone) = dropping.pop() {
                                if !removed_from_target.insert(gone.clone()) {
                                    continue;
                                }
                                known_folders.remove(&gone);
                                if let Some(sub) = working_children.remove(&gone) {
                                    dropping.extend(sub);
                                }
                            }
                            let parent = node
                                .parent
                                .as_deref()
                                .filter(|p| known_folders.contains(*p))
                                .unwrap_or(other.as_str());
                            if parent == folder {
                                add_into_folder.insert(id.as_str());
                            } else {
                                fallback_adds.push(id.as_str());
                            }
                            if node.folder {
                                replaced_folders.insert(id.clone());
                            }
                        }
                    } else {
                        let rejected_url = !node.folder
                            && rejected_urls
                                .get(id)
                                .is_some_and(|r| Some(r.desired.as_str()) == node.url.as_deref());
                        if let Some(op) = bookmark_update(id, existing, node, !rejected_url) {
                            ops.push(op);
                        }
                    }
                }
            } else {
                let eligible = rescue_ids.contains(id.as_str())
                    || removed_from_target.contains(id)
                    || replaced_folders.contains(&folder);
                if eligible {
                    let rejected_add = !node.folder
                        && rejected_urls
                            .get(id)
                            .is_some_and(|r| Some(r.desired.as_str()) == node.url.as_deref());
                    if !rejected_add {
                        let parent = node
                            .parent
                            .as_deref()
                            .filter(|p| known_folders.contains(*p))
                            .unwrap_or(other.as_str());
                        if parent == folder {
                            add_into_folder.insert(id.as_str());
                        } else {
                            fallback_adds.push(id.as_str());
                        }
                        if node.folder && replaced_folders.contains(&folder) {
                            replaced_folders.insert(id.clone());
                        }
                    }
                }
            }
        }
        if removed_in_folder && let Some(existing_kids) = working_children.get_mut(&folder) {
            existing_kids.retain(|c| !removed_from_target.contains(c));
        }
        if !add_into_folder.is_empty() {
            let existing_kids = working_children.get(&folder).map_or(&[][..], Vec::as_slice);
            let (merged, placements) = merge_siblings_linear(existing_kids, kids, &add_into_folder);
            working_children.insert(folder.clone(), merged);
            for (id, index) in placements {
                let Some(node) = desired.nodes.get(&id) else {
                    continue;
                };
                let mut op = Map::new();
                op.insert("op".into(), "add".into());
                op.insert("id".into(), id.clone().into());
                op.insert("k".into(), if node.folder { "f" } else { "u" }.into());
                op.insert("t".into(), node.title.clone().into());
                if let Some(url) = &node.url {
                    op.insert("u".into(), url.clone().into());
                }
                op.insert("a".into(), node.added_at.into());
                if let Some(key) = &node.key {
                    op.insert("key".into(), key.clone().into());
                }
                op.insert("parent".into(), op_parent(engine, &folder).into());
                op.insert("index".into(), index.into());
                ops.push(Value::Object(op));
                if node.folder {
                    known_folders.insert(id.clone());
                    working_children.entry(id).or_default();
                }
            }
        }
        for id in fallback_adds {
            let Some(node) = desired.nodes.get(id) else {
                continue;
            };
            let out_kids = working_children.entry(other.clone()).or_default();
            let index = out_kids.len();
            out_kids.push(id.to_owned());
            let mut op = Map::new();
            op.insert("op".into(), "add".into());
            op.insert("id".into(), id.into());
            op.insert("k".into(), if node.folder { "f" } else { "u" }.into());
            op.insert("t".into(), node.title.clone().into());
            if let Some(url) = &node.url {
                op.insert("u".into(), url.clone().into());
            }
            op.insert("a".into(), node.added_at.into());
            if let Some(key) = &node.key {
                op.insert("key".into(), key.clone().into());
            }
            op.insert("parent".into(), op_parent(engine, &other).into());
            op.insert("index".into(), index.into());
            ops.push(Value::Object(op));
            if node.folder {
                known_folders.insert(id.to_owned());
                working_children.entry(id.to_owned()).or_default();
            }
        }
        for id in kids {
            if desired.nodes.get(id).is_some_and(|n| n.folder) {
                queue.push(id.clone());
            }
        }
    }
    ops
}

fn overlay_rejected_nodes(
    chrome_merged: &Flat,
    local: &Flat,
    rejected_urls: &HashMap<String, RejectedUrl>,
    engine: &str,
) -> Flat {
    let mut out = chrome_merged.clone();
    let (bar, other) = roots_for(engine);
    let mut queue = vec![bar, other.clone()];
    let mut next = 0;
    while next < queue.len() {
        let folder = queue[next].clone();
        next += 1;
        let kids: &[String] = local.children.get(&folder).map_or(&[], Vec::as_slice);
        let mut insert_into_folder: HashSet<&str> = HashSet::new();
        let mut fallback_adds: Vec<String> = Vec::new();
        for id in kids {
            let Some(node) = local.nodes.get(id) else {
                continue;
            };
            if node.folder {
                queue.push(id.clone());
                continue;
            }
            let Some(rejected) = rejected_urls.get(id) else {
                continue;
            };
            if node.url.as_deref() != Some(rejected.desired.as_str()) {
                continue;
            }
            if let Some(existing) = out.nodes.get_mut(id) {
                if !existing.folder
                    && rejected
                        .chromium_baseline
                        .as_deref()
                        .is_some_and(|base| existing.url.as_deref() == Some(base))
                {
                    existing.url = Some(rejected.desired.clone());
                }
            } else if rejected.chromium_baseline.is_none() {
                let target_parent = node
                    .parent
                    .as_deref()
                    .filter(|p| out.nodes.get(*p).is_some_and(|n| n.folder))
                    .unwrap_or(other.as_str())
                    .to_owned();
                out.nodes.insert(
                    id.clone(),
                    FlatNode {
                        folder: false,
                        parent: Some(target_parent.clone()),
                        title: node.title.clone(),
                        url: Some(rejected.desired.clone()),
                        added_at: node.added_at,
                        key: node.key.clone(),
                    },
                );
                if target_parent == folder {
                    insert_into_folder.insert(id.as_str());
                } else {
                    fallback_adds.push(id.clone());
                }
            }
        }
        if !insert_into_folder.is_empty() {
            let existing_kids = out.children.get(&folder).map_or(&[][..], Vec::as_slice);
            let (merged, _) = merge_siblings_linear(existing_kids, kids, &insert_into_folder);
            out.children.insert(folder.clone(), merged);
        }
        if !fallback_adds.is_empty() {
            out.children
                .entry(other.clone())
                .or_default()
                .extend(fallback_adds);
        }
    }
    out
}

fn filter_rejected_ops(
    ops: Vec<Value>,
    desired: &Flat,
    rejected_urls: &HashMap<String, RejectedUrl>,
) -> Vec<Value> {
    if rejected_urls.is_empty() {
        return ops;
    }
    let mut out = Vec::with_capacity(ops.len());
    for mut op in ops {
        let kind = op.get("op").and_then(Value::as_str).unwrap_or_default();
        let id = op.get("id").and_then(Value::as_str).unwrap_or_default();
        let Some(rejected) = rejected_urls.get(id) else {
            out.push(op);
            continue;
        };
        let op_url = op
            .get("u")
            .and_then(Value::as_str)
            .or_else(|| desired.nodes.get(id).and_then(|n| n.url.as_deref()));
        if op_url != Some(rejected.desired.as_str()) {
            out.push(op);
            continue;
        }
        if kind == "add" {
            continue;
        }
        if kind == "update"
            && let Some(obj) = op.as_object_mut()
        {
            obj.remove("u");
            if obj.contains_key("t") || obj.contains_key("key") {
                out.push(op);
            }
            continue;
        }
        out.push(op);
    }
    out
}

fn prune_rejected_urls(rejected_urls: &mut HashMap<String, RejectedUrl>, tree: &BookmarkTree) {
    if rejected_urls.is_empty() {
        return;
    }
    rejected_urls.retain(|id, rejected| {
        matches!(
            tree.get(id),
            Some(BookmarkNode::Url { url, .. }) if url == &rejected.desired
        )
    });
}

async fn run_off_main<T: Send + 'static>(
    coordinator: &AppCoordinator,
    job: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    #[cfg(test)]
    {
        let mut bridge = coordinator.bridge.lock();
        if std::mem::take(&mut bridge.bookmark_sync.fail_next_offload) {
            return None;
        }
    }
    if !coordinator.has_spawner() {
        return Some(job());
    }
    let (tx, rx) = futures::channel::oneshot::channel();
    let wake = coordinator.weak();
    let slot = Arc::new(Mutex::new(Some(job)));
    let worker_slot = Arc::clone(&slot);
    let started =
        crate::counted::thread_under("ardia-bookmarks", crate::counted::token(), move || {
            if let Some(work) = worker_slot.lock().take() {
                let out = work();
                let _ = tx.send(out);
                if let Some(coordinator) = wake.upgrade() {
                    coordinator.wake();
                }
            }
        });
    if started.is_err() {
        return slot.lock().take().map(|work| work());
    }
    match rx.await {
        Ok(out) => Some(out),
        Err(_) => {
            if let Some(work) = slot.lock().take() {
                return Some(work());
            }
            log::warn!("[bookmarks] off-main-thread bookmark worker ended without a result");
            None
        }
    }
}

enum SettledBookmarkWrite {
    RejectedUrl(String),
    UnconfirmedKey(String),
}

enum ReadWork {
    Unchanged,
    Apply {
        fetched: Arc<Flat>,
        applied_shadow: Arc<Flat>,
        next_tree: Arc<BookmarkTree>,
        tree_changed: bool,
        to_send: Vec<Value>,
        url_updates: HashMap<String, PendingUrlUpdate>,
        added_url_ids: Vec<String>,
        verified_rejected: HashMap<String, RejectedUrl>,
        settled_writes: Vec<SettledBookmarkWrite>,
    },
}

struct ReadInputs {
    engine: String,
    answer: Value,
    shadow: Option<Arc<Flat>>,
    pending_attempt: Option<Arc<Flat>>,
    shown_tree: Option<Arc<BookmarkTree>>,
    synced_tree: Option<Arc<BookmarkTree>>,
    current_tree: Option<Arc<BookmarkTree>>,
    rejected_urls: HashMap<String, RejectedUrl>,
    verify_url_updates: HashMap<String, PendingUrlUpdate>,
    unconfirmed_keys: HashMap<String, UnconfirmedKey>,
    now: i64,
}

fn prepare_read_work(inputs: ReadInputs) -> Option<ReadWork> {
    let ReadInputs {
        engine,
        answer,
        shadow,
        pending_attempt,
        shown_tree,
        synced_tree,
        current_tree,
        mut rejected_urls,
        verify_url_updates,
        mut unconfirmed_keys,
        now,
    } = inputs;
    let mut fetched = flat_from_engine(&answer, &engine)?;
    let had_unconfirmed_keys = !unconfirmed_keys.is_empty();
    let mut settled_writes = Vec::new();
    let mut retry_keys = Vec::new();
    unconfirmed_keys.retain(|id, key| {
        if key.retry_after_add
            && fetched
                .nodes
                .get(id)
                .is_some_and(|node| node.folder == key.folder && node.key != key.desired)
            && current_tree
                .as_ref()
                .and_then(|tree| tree.get(id))
                .is_some_and(|node| {
                    matches!(node, BookmarkNode::Folder { .. }) == key.folder
                        && node_sync_key(node) == key.desired.as_deref()
                })
        {
            retry_keys.push((id.clone(), key.desired.clone()));
        }
        if let Some(node) = fetched.nodes.get_mut(id).filter(|node| {
            !key.retry_after_add
                && node.folder == key.folder
                && node.key == key.baseline
                && node.key != key.desired
        }) {
            node.key.clone_from(&key.desired);
            true
        } else {
            settled_writes.push(SettledBookmarkWrite::UnconfirmedKey(id.clone()));
            false
        }
    });
    let fetched = Arc::new(fetched);
    let mut superseded_rejected: HashMap<String, String> = HashMap::new();
    rejected_urls.retain(|id, rejected| {
        let keep = match &rejected.chromium_baseline {
            Some(baseline) => fetched
                .nodes
                .get(id)
                .is_some_and(|n| !n.folder && n.url.as_deref() == Some(baseline.as_str())),
            None => !fetched.nodes.contains_key(id),
        };
        if !keep {
            settled_writes.push(SettledBookmarkWrite::RejectedUrl(id.clone()));
            if rejected.chromium_baseline.is_some() {
                superseded_rejected.insert(id.clone(), rejected.desired.clone());
            }
        }
        keep
    });
    let mut verified_rejected: HashMap<String, RejectedUrl> = HashMap::new();
    let mut accepted_url_updates: HashMap<String, String> = HashMap::new();
    for (id, pending) in &verify_url_updates {
        let fetched_url = fetched
            .nodes
            .get(id)
            .filter(|n| !n.folder)
            .and_then(|n| n.url.as_deref());
        let chrome_unchanged = fetched_url.is_some_and(|u| {
            if u == pending.attempted_url.as_str() {
                return false;
            }
            if u == pending.old_url.as_str() || pending.confirmed_old_url.as_deref() == Some(u) {
                return true;
            }
            !pending.unverified_old_urls.is_empty()
                && pending.unverified_old_urls.iter().any(|old| {
                    url::Url::parse(old)
                        .ok()
                        .is_some_and(|parsed| parsed.as_str() == u)
                })
                && !url::Url::parse(&pending.attempted_url)
                    .ok()
                    .is_some_and(|parsed| parsed.as_str() == u)
        });
        if chrome_unchanged {
            let still_attempted = current_tree.as_deref().is_some_and(|t| {
                matches!(
                    t.get(id),
                    Some(BookmarkNode::Url { url, .. }) if url == &pending.attempted_url
                )
            });
            if still_attempted {
                let baseline = fetched_url
                    .map(str::to_owned)
                    .unwrap_or_else(|| pending.old_url.clone());
                let rejected = RejectedUrl {
                    desired: pending.attempted_url.clone(),
                    chromium_baseline: Some(baseline),
                };
                verified_rejected.insert(id.clone(), rejected.clone());
                rejected_urls.insert(id.clone(), rejected);
            }
        } else {
            accepted_url_updates.insert(id.clone(), pending.attempted_url.clone());
            settled_writes.push(SettledBookmarkWrite::RejectedUrl(id.clone()));
            rejected_urls.remove(id);
        }
    }
    let unchanged_local = if pending_attempt.is_some() {
        false
    } else if shadow.is_some() {
        opt_arc_ptr_eq(&current_tree, &synced_tree)
    } else {
        opt_arc_ptr_eq(&current_tree, &shown_tree)
    };
    let has_fetched_pending = current_tree.as_deref().is_some_and(|t| {
        let blocked = tree_pending_recreation_descendants(&fetched, t);
        t.pending_engine().iter().any(|id| {
            !blocked.contains(id.as_str())
                && fetched
                    .nodes
                    .get(id.as_str())
                    .zip(t.get(id.as_str()))
                    .is_some_and(|(f, n)| fetched_matches_tree_node(f, n))
        })
    });
    if unchanged_local
        && pending_attempt.is_none()
        && !had_unconfirmed_keys
        && verify_url_updates.is_empty()
        && settled_writes.is_empty()
        && !has_fetched_pending
        && shadow.as_deref() == Some(fetched.as_ref())
        && opt_arc_ptr_eq(&current_tree, &synced_tree)
        && current_tree.is_some()
    {
        return Some(ReadWork::Unchanged);
    }

    let normalized = if !unchanged_local || shadow.is_none() {
        current_tree
            .as_deref()
            .and_then(|t| normalize_non_uuid_ids(t, shadow.as_deref(), Some(fetched.as_ref()), now))
    } else {
        None
    };

    let effective_tree = normalized
        .as_ref()
        .map(|n| &n.tree)
        .or(current_tree.as_deref());

    let rescue_ids: HashSet<&str> = if shadow.is_none() {
        let mut ids: HashSet<&str> = HashSet::new();
        if let Some(norm) = &normalized {
            ids.extend(norm.newly_allocated.iter().map(String::as_str));
        }
        if let Some(tree) = effective_tree {
            for id in tree.pending_engine() {
                let matched = fetched
                    .nodes
                    .get(id.as_str())
                    .zip(tree.get(id.as_str()))
                    .is_some_and(|(f, n)| fetched_matches_tree_node(f, n));
                if !matched {
                    ids.insert(id.as_str());
                }
            }
        }
        ids
    } else {
        HashSet::new()
    };

    let cold_key_intent = |tree: &BookmarkTree, id: &str, local: &BookmarkNode| {
        tree.pending_engine_keys().contains(id)
            || shown_tree
                .as_ref()
                .and_then(|shown| shown.get(id))
                .is_some_and(|shown| {
                    matches!(shown, BookmarkNode::Folder { .. })
                        == matches!(local, BookmarkNode::Folder { .. })
                        && node_sync_key(shown) != node_sync_key(local)
                })
    };
    let desired = if !unchanged_local
        || normalized.is_some()
        || !rescue_ids.is_empty()
        || !rejected_urls.is_empty()
    {
        effective_tree.map(|tree| {
            let mut desired = flat_from_tree(tree);
            if shadow.is_none() {
                for (id, node) in &mut desired.nodes {
                    if let Some(prior) = fetched
                        .nodes
                        .get(id)
                        .filter(|prior| prior.folder == node.folder)
                        && let Some(local) = tree.get(id)
                        && !cold_key_intent(tree, id, local)
                    {
                        node.key.clone_from(&prior.key);
                    }
                }
            }
            desired
        })
    } else {
        None
    };

    let mut chrome_flat = if unchanged_local {
        (*fetched).clone()
    } else {
        let shown_flat = if shadow.is_some() {
            None
        } else {
            Some(shown_tree.as_deref().map_or_else(
                || flat_from_tree(&BookmarkTree::new(&engine, 0)),
                |shown| {
                    let normalized_shown =
                        normalize_non_uuid_ids(shown, None, Some(fetched.as_ref()), 0);
                    flat_from_tree(normalized_shown.as_ref().map_or(shown, |n| &n.tree))
                },
            ))
        };
        let adjusted_shadow = if (!accepted_url_updates.is_empty()
            || !superseded_rejected.is_empty())
            && let Some(shadow_flat) = shadow.as_deref()
        {
            let mut copy = shadow_flat.clone();
            for (id, rejected_desired) in &superseded_rejected {
                if let Some(node) = copy.nodes.get_mut(id)
                    && !node.folder
                {
                    node.url = Some(rejected_desired.clone());
                }
            }
            for (id, attempted_url) in &accepted_url_updates {
                if let Some(node) = copy.nodes.get_mut(id)
                    && !node.folder
                {
                    node.url = Some(attempted_url.clone());
                }
            }
            Some(copy)
        } else {
            None
        };
        let base = adjusted_shadow
            .as_ref()
            .or(shadow.as_deref())
            .or(shown_flat.as_ref());
        match (base, desired.as_ref()) {
            (Some(base), Some(desired_flat)) => {
                let desired_clean = flat_without_rejected(desired_flat, Some(base), &rejected_urls);
                if let Some(attempt) = pending_attempt.as_deref() {
                    let mut attempt_clean =
                        flat_without_rejected(attempt, Some(base), &rejected_urls);
                    if !superseded_rejected.is_empty() {
                        for (id, rejected_desired) in &superseded_rejected {
                            if let Some(node) = attempt_clean.nodes.get_mut(id)
                                && !node.folder
                            {
                                node.url = Some(rejected_desired.clone());
                            }
                        }
                    }
                    let recreated_missing: HashSet<&str> =
                        collect_recreated_subtree_ids(base, &attempt_clean, &fetched)
                            .into_iter()
                            .filter(|id| !fetched.nodes.contains_key(*id))
                            .collect();
                    let mut rebased_fetched = (*fetched).clone();
                    if !recreated_missing.is_empty() {
                        let restore_ops = rescue_pending_ops(
                            &attempt_clean,
                            &recreated_missing,
                            &rebased_fetched,
                            &rejected_urls,
                            &engine,
                        );
                        if !restore_ops.is_empty() {
                            rebased_fetched = apply_ops(&rebased_fetched, &restore_ops, &engine);
                        }
                    }
                    let pre_edits = rebase_ops_for_target(
                        base,
                        &attempt_clean,
                        &rebased_fetched,
                        &engine,
                        true,
                    );
                    let after_pre = if pre_edits.is_empty() {
                        rebased_fetched
                    } else {
                        apply_ops(&rebased_fetched, &pre_edits, &engine)
                    };
                    let post_edits = rebase_ops_for_target(
                        &attempt_clean,
                        &desired_clean,
                        &after_pre,
                        &engine,
                        false,
                    );
                    if post_edits.is_empty() {
                        after_pre
                    } else {
                        apply_ops(&after_pre, &post_edits, &engine)
                    }
                } else {
                    let edits =
                        rebase_ops_for_target(base, &desired_clean, &fetched, &engine, false);
                    if edits.is_empty() {
                        (*fetched).clone()
                    } else {
                        apply_ops(&fetched, &edits, &engine)
                    }
                }
            }
            _ => (*fetched).clone(),
        }
    };

    if shadow.is_none()
        && !rescue_ids.is_empty()
        && let Some(desired_flat) = desired.as_ref()
    {
        let rescue_ops = rescue_pending_ops(
            desired_flat,
            &rescue_ids,
            &chrome_flat,
            &rejected_urls,
            &engine,
        );
        if !rescue_ops.is_empty() {
            chrome_flat = apply_ops(&chrome_flat, &rescue_ops, &engine);
        }
    }

    if shadow.is_none()
        && let Some(tree) = effective_tree
    {
        for (id, node) in &mut chrome_flat.nodes {
            if node.parent.is_some()
                && fetched
                    .nodes
                    .get(id)
                    .is_some_and(|prior| prior.folder == node.folder)
                && let Some(local) = tree.get(id)
                && matches!(local, BookmarkNode::Folder { .. }) == node.folder
                && cold_key_intent(tree, id, local)
            {
                node.key = node_sync_key(local).map(str::to_owned);
            }
        }
    }
    for (id, key) in retry_keys {
        if let Some(node) = chrome_flat.nodes.get_mut(&id) {
            node.key = key;
        }
    }
    let chrome_merged = Arc::new(chrome_flat);
    let to_send = if chrome_merged.as_ref() == fetched.as_ref() {
        Vec::new()
    } else {
        filter_rejected_ops(
            bookmark_ops(&fetched, &chrome_merged, &engine),
            &chrome_merged,
            &rejected_urls,
        )
    };
    let url_updates = collect_url_updates(&fetched, &to_send);
    let added_url_ids = collect_added_url_ids(&to_send);
    let applied_shadow = if to_send.is_empty() {
        Arc::clone(&fetched)
    } else {
        Arc::new(apply_ops(&fetched, &to_send, &engine))
    };

    let store_flat = if !rejected_urls.is_empty()
        && let Some(desired_flat) = desired.as_ref()
    {
        Some(overlay_rejected_nodes(
            &chrome_merged,
            desired_flat,
            &rejected_urls,
            &engine,
        ))
    } else {
        None
    };
    let final_flat = store_flat.as_ref().unwrap_or(chrome_merged.as_ref());
    let (bar, other) = roots_for(&engine);
    let recreating_ids = collect_pending_recreation_descendants(&fetched, final_flat, &bar, &other);
    let pending_engine: HashSet<BookmarkId> = final_flat
        .nodes
        .iter()
        .filter(|(id, node)| {
            id.as_str() != bar
                && id.as_str() != other
                && (recreating_ids.contains(id.as_str())
                    || !fetched
                        .nodes
                        .get(id.as_str())
                        .is_some_and(|f| flat_node_content_eq(f, node)))
        })
        .map(|(id, _)| BookmarkId::new(id.as_str()))
        .collect();
    let pending_keys = unconfirmed_keys
        .iter()
        .filter(|(id, key)| {
            final_flat
                .nodes
                .get(id.as_str())
                .is_some_and(|node| node.folder == key.folder && node.key == key.desired)
        })
        .map(|(id, _)| BookmarkId::new(id));
    let next_tree = Arc::new(
        tree_from_flat_with_pending(
            final_flat,
            &engine,
            current_tree.as_deref(),
            pending_engine,
            now,
        )
        .with_pending_engine_keys(
            pending_keys.chain(
                written_key_ids(&to_send)
                    .into_iter()
                    .map(|(id, _)| BookmarkId::new(id)),
            ),
        ),
    );
    let tree_changed = current_tree.as_deref() != Some(next_tree.as_ref())
        || current_tree.as_deref().is_some_and(|t| {
            t.pending_engine() != next_tree.pending_engine()
                || t.pending_engine_keys() != next_tree.pending_engine_keys()
        });
    Some(ReadWork::Apply {
        fetched,
        applied_shadow,
        next_tree,
        tree_changed,
        to_send,
        url_updates,
        added_url_ids,
        verified_rejected,
        settled_writes,
    })
}

struct PushWork {
    normalized: Option<Arc<BookmarkTree>>,
    applied_shadow: Arc<Flat>,
    ops: Vec<Value>,
    url_updates: HashMap<String, PendingUrlUpdate>,
    added_url_ids: Vec<String>,
    diff_ms: u64,
}

fn prepare_push_work(
    shadow: &Flat,
    desired_tree: &BookmarkTree,
    engine: &str,
    rejected_urls: &HashMap<String, RejectedUrl>,
    verify_url_updates: &HashMap<String, PendingUrlUpdate>,
    unverified_urls: &HashMap<String, Option<String>>,
    now: i64,
) -> PushWork {
    let normalized =
        normalize_non_uuid_ids(desired_tree, Some(shadow), None, now).map(|n| Arc::new(n.tree));
    let effective = normalized.as_deref().unwrap_or(desired_tree);
    let desired_flat = flat_from_tree(effective);
    let advanced_shadow = if verify_url_updates.is_empty() {
        None
    } else {
        let mut copy = shadow.clone();
        for (id, pending) in verify_url_updates {
            if let Some(node) = copy.nodes.get_mut(id)
                && !node.folder
            {
                node.url = Some(pending.attempted_url.clone());
            }
        }
        Some(copy)
    };
    let diff_base = advanced_shadow.as_ref().unwrap_or(shadow);
    let chrome_desired = flat_without_rejected(&desired_flat, Some(diff_base), rejected_urls);
    let diff_started = std::time::Instant::now();
    let ops = bookmark_ops(diff_base, &chrome_desired, engine);
    let diff_ms = diff_started.elapsed().as_millis() as u64;
    let mut url_updates = collect_url_updates(diff_base, &ops);
    for (id, pending) in &mut url_updates {
        if let Some(prev) = verify_url_updates.get(id) {
            pending.confirmed_old_url = Some(
                prev.confirmed_old_url
                    .clone()
                    .unwrap_or_else(|| prev.old_url.clone()),
            );
        } else if let Some(Some(confirmed)) = unverified_urls.get(id) {
            pending.confirmed_old_url = Some(confirmed.clone());
        }
    }
    let added_url_ids = collect_added_url_ids(&ops);
    let applied_shadow = if ops.is_empty() {
        Arc::new(shadow.clone())
    } else {
        Arc::new(apply_ops(diff_base, &ops, engine))
    };
    PushWork {
        normalized,
        applied_shadow,
        ops,
        url_updates,
        added_url_ids,
        diff_ms,
    }
}

struct ApplyContext {
    applied_shadow: Arc<Flat>,
    attempted_tree: Arc<BookmarkTree>,
    url_updates: HashMap<String, PendingUrlUpdate>,
    added_url_ids: Vec<String>,
    key_updates: Vec<(String, bool)>,
}

fn written_key_ids(ops: &[Value]) -> Vec<(String, bool)> {
    ops.iter()
        .filter(|op| matches!(op["op"].as_str(), Some("add" | "update")) && op.get("key").is_some())
        .filter_map(|op| Some((op["id"].as_str()?.to_owned(), op["op"] == "add")))
        .collect()
}

struct BookmarkWorkToken {
    profile: ProfileId,
    expected_folder: String,
    expected_gen: u64,
}

struct BusyGuard {
    coordinator: std::sync::Weak<AppCoordinator>,
    engine: String,
    active: bool,
}

impl BusyGuard {
    fn new(coordinator: std::sync::Weak<AppCoordinator>, engine: String) -> Self {
        Self {
            coordinator,
            engine,
            active: true,
        }
    }

    fn finish(mut self) {
        self.active = false;
        if let Some(me) = self.coordinator.upgrade() {
            me.finish_bookmark_work(&self.engine);
        }
    }

    fn release_without_reschedule(mut self) {
        self.active = false;
        if let Some(me) = self.coordinator.upgrade()
            && let Some(entry) = me.bridge.lock().bookmark_sync.engines.get_mut(&self.engine)
        {
            entry.busy = false;
            entry.need_read = false;
            entry.need_push = false;
        }
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some(me) = self.coordinator.upgrade() {
            let reschedule = {
                let mut bridge = me.bridge.lock();
                if let Some(entry) = bridge.bookmark_sync.engines.get_mut(&self.engine) {
                    entry.busy = false;
                    !me.is_shutting_down() && (entry.need_read || entry.need_push)
                } else {
                    false
                }
            };
            if reschedule {
                let weak = self.coordinator.clone();
                let engine = self.engine.clone();
                me.post(move |_| {
                    if let Some(me) = weak.upgrade() {
                        me.work_engine_bookmarks(&engine);
                    }
                });
            }
        }
    }
}

impl AppCoordinator {
    fn has_bookmark_profile(state: &BrowserState, engine: &str) -> bool {
        state
            .profile_order
            .iter()
            .any(|p| !p.is_incognito() && state.engine_profile(p) == engine)
    }

    fn loaded_bookmark_profile(&self, state: &BrowserState, engine: &str) -> Option<ProfileId> {
        let canonical = crate::reconcile::chromium_profile_folder(engine);
        state
            .profile_order
            .iter()
            .find(|p| {
                !p.is_incognito()
                    && crate::reconcile::canonical_profile_folder(state, p) == canonical
                    && self.engine_profile(p).is_some()
            })
            .cloned()
    }

    fn bookmark_work_token(&self, state: &BrowserState, profile: &ProfileId) -> BookmarkWorkToken {
        BookmarkWorkToken {
            profile: profile.clone(),
            expected_folder: crate::reconcile::canonical_profile_folder(state, profile),
            expected_gen: self.bridge.lock().profile_generation(profile),
        }
    }

    fn bookmark_token_valid(&self, token: &BookmarkWorkToken) -> bool {
        if self.is_shutting_down() {
            return false;
        }
        let state = self.store.snapshot();
        state.profiles.contains_key(&token.profile)
            && crate::reconcile::canonical_profile_folder(&state, &token.profile)
                == token.expected_folder
            && self.bridge.lock().profile_generation(&token.profile) == token.expected_gen
    }

    fn abort_stale_bookmark_work(
        &self,
        engine: &str,
        aborted_attempt: Option<Arc<Flat>>,
        guard: BusyGuard,
    ) {
        let state = self.store.snapshot();
        if !Self::has_bookmark_profile(&state, engine) {
            self.bridge.lock().bookmark_sync.engines.remove(engine);
            guard.release_without_reschedule();
        } else if self.is_shutting_down() {
            guard.release_without_reschedule();
        } else {
            let has_loaded = self.loaded_bookmark_profile(&state, engine).is_some();
            if let Some(entry) = self.bridge.lock().bookmark_sync.engines.get_mut(engine) {
                if let Some(attempt) = aborted_attempt {
                    entry.pending_attempt = Some(attempt);
                }
                if has_loaded {
                    entry.need_read = true;
                } else {
                    entry.started = false;
                }
            }
            guard.finish();
        }
    }

    fn handle_failed_read(
        &self,
        engine: &str,
        is_recovery: bool,
        recovery_tree: Option<Arc<BookmarkTree>>,
        had_push: bool,
        guard: BusyGuard,
    ) {
        let latest_tree = self.store.snapshot().bookmarks.get(engine).cloned();
        if let Some(entry) = self.bridge.lock().bookmark_sync.engines.get_mut(engine) {
            if is_recovery {
                let edited_during_recovery =
                    recovery_tree.is_some() && !opt_arc_ptr_eq(&latest_tree, &recovery_tree);
                if edited_during_recovery {
                    entry.clear_failures();
                    entry.paused_tree = None;
                    entry.need_read = true;
                    entry.recovery_read = true;
                    entry.recovery_tree = latest_tree;
                } else {
                    let target_tree = recovery_tree.or(latest_tree.clone());
                    let failures = entry.record_failure(target_tree.as_ref());
                    if failures <= MAX_APPLY_RETRIES {
                        entry.need_read = true;
                        entry.recovery_read = true;
                        entry.recovery_tree = target_tree;
                    } else {
                        log::warn!(
                            "[bookmarks] stopping bookmark recovery reads for {engine} after {} failures",
                            failures
                        );
                        let canonical_fallback = entry.pending_attempt.is_none()
                            && entry.shadow.is_some()
                            && (!entry.verify_url_updates.is_empty()
                                || !entry.unverified_urls.is_empty())
                            && latest_tree
                                .as_ref()
                                .is_some_and(|t| Self::tree_needs_push(entry, t));
                        entry.recovery_read = false;
                        entry.recovery_tree = None;
                        if canonical_fallback {
                            for (id, pending) in &entry.verify_url_updates {
                                let confirmed = pending
                                    .confirmed_old_url
                                    .clone()
                                    .unwrap_or_else(|| pending.old_url.clone());
                                entry
                                    .unverified_urls
                                    .entry(id.clone())
                                    .or_insert(Some(confirmed));
                            }
                            entry.clear_failures();
                            entry.need_push = true;
                            entry.skip_canonical_read = true;
                        } else {
                            entry.paused_tree = latest_tree;
                        }
                    }
                }
            } else if (!entry.verify_url_updates.is_empty() || !entry.unconfirmed_keys.is_empty())
                && entry.shadow.is_some()
            {
                let verify_tree = entry.synced_tree.clone().or_else(|| latest_tree.clone());
                let failures = entry.record_failure(verify_tree.as_ref());
                if failures <= MAX_APPLY_RETRIES {
                    entry.need_read = true;
                    if had_push {
                        entry.need_push = true;
                    }
                } else {
                    for (id, pending) in &entry.verify_url_updates {
                        let confirmed = pending
                            .confirmed_old_url
                            .clone()
                            .unwrap_or_else(|| pending.old_url.clone());
                        entry
                            .unverified_urls
                            .entry(id.clone())
                            .or_insert(Some(confirmed));
                    }
                    if had_push {
                        entry.need_push = true;
                    }
                }
            } else if had_push && entry.shadow.is_some() {
                if entry.pending_attempt.is_some() {
                    entry.need_read = true;
                    entry.recovery_read = true;
                    entry.recovery_tree = latest_tree;
                } else {
                    entry.need_push = true;
                }
            }
        }
        guard.finish();
    }

    fn tree_needs_push(entry: &EngineState, tree: &Arc<BookmarkTree>) -> bool {
        entry.shadow.is_some()
            && !entry
                .synced_tree
                .as_ref()
                .is_some_and(|synced| Arc::ptr_eq(synced, tree))
            && !entry
                .paused_tree
                .as_ref()
                .is_some_and(|paused| Arc::ptr_eq(paused, tree))
            && !entry
                .installing_tree
                .as_ref()
                .is_some_and(|installing| Arc::ptr_eq(installing, tree))
    }

    pub(crate) fn bookmarks_need_push(&self, state: &BrowserState) -> bool {
        let bridge = self.bridge.lock();
        bridge.bookmark_sync.engines.iter().any(|(engine, entry)| {
            state
                .bookmarks
                .get(engine)
                .is_some_and(|tree| Self::tree_needs_push(entry, tree))
        })
    }

    pub(crate) fn engine_bookmarks_read(&self, engine: &str) -> bool {
        self.bridge
            .lock()
            .bookmark_sync
            .engines
            .get(engine)
            .is_some_and(|e| e.shadow.is_some())
    }

    pub(crate) fn load_engine_bookmarks(&self) {
        if self.is_shutting_down() {
            return;
        }
        let state = self.store.snapshot();
        for profile in state.profile_order.iter() {
            if profile.is_incognito() || self.engine_profile(profile).is_none() {
                continue;
            }
            let engine = state.engine_profile(profile);
            let start = {
                let mut bridge = self.bridge.lock();
                let entry = bridge
                    .bookmark_sync
                    .engines
                    .entry(engine.clone())
                    .or_default();
                let first = !std::mem::replace(&mut entry.started, true);
                if first && entry.shadow.is_none() {
                    entry.shown_tree = state.bookmarks.get(&engine).cloned();
                }
                first
            };
            if start {
                self.read_engine_bookmarks(&engine);
            }
        }
    }

    pub(crate) fn engine_bookmarks_changed(&self, event: &ardia_engine::ServiceEvent) {
        if self.is_shutting_down() {
            return;
        }
        let canonical = crate::reconcile::chromium_profile_folder(
            crate::history_sync::event_profile_folder(event),
        );
        let engines: Vec<String> = {
            let mut bridge = self.bridge.lock();
            bridge
                .bookmark_sync
                .engines
                .iter_mut()
                .filter(|(key, entry)| {
                    (entry.shadow.is_some() || entry.started || entry.busy)
                        && crate::reconcile::chromium_profile_folder(key) == canonical
                })
                .map(|(key, entry)| {
                    entry.clear_failures();
                    entry.paused_tree = None;
                    entry.recovery_tree = None;
                    key.clone()
                })
                .collect()
        };
        for engine in engines {
            self.read_engine_bookmarks(&engine);
        }
    }

    pub(crate) fn push_engine_bookmarks(&self) {
        if self.is_shutting_down() {
            return;
        }
        let state = self.store.snapshot();
        let engines: Vec<String> = {
            let mut bridge = self.bridge.lock();
            bridge
                .bookmark_sync
                .engines
                .iter_mut()
                .filter(|(engine, entry)| {
                    state
                        .bookmarks
                        .get(engine.as_str())
                        .is_some_and(|tree| Self::tree_needs_push(entry, tree))
                })
                .map(|(engine, entry)| {
                    let current_tree = state.bookmarks.get(engine.as_str()).cloned();
                    let switching_recovery = entry.pending_attempt.is_some()
                        && entry.recovery_tree.is_some()
                        && !opt_arc_ptr_eq(&entry.recovery_tree, &current_tree);
                    let switching_failed_tree = entry.last_failed_tree.is_some()
                        && !opt_arc_ptr_eq(&entry.last_failed_tree, &current_tree);
                    if (!entry.busy && !entry.need_read)
                        || entry.paused_tree.is_some()
                        || switching_recovery
                        || switching_failed_tree
                    {
                        entry.clear_failures();
                        entry.paused_tree = None;
                    }
                    entry.skip_canonical_read = false;
                    if entry.pending_attempt.is_some() {
                        entry.need_read = true;
                        entry.recovery_read = true;
                        entry.recovery_tree = current_tree;
                        entry.need_push = false;
                    } else {
                        entry.need_push = true;
                    }
                    engine.clone()
                })
                .collect()
        };
        for engine in engines {
            self.work_engine_bookmarks(&engine);
        }
    }

    fn read_engine_bookmarks(&self, engine: &str) {
        self.bridge
            .lock()
            .bookmark_sync
            .engines
            .entry(engine.to_owned())
            .or_default()
            .need_read = true;
        self.work_engine_bookmarks(engine);
    }

    fn install_bookmarks_tree(
        &self,
        engine: &str,
        expected: Option<&Arc<BookmarkTree>>,
        next_tree: &Arc<BookmarkTree>,
    ) -> ReplaceBookmarksOutcome {
        {
            let mut bridge = self.bridge.lock();
            if let Some(entry) = bridge.bookmark_sync.engines.get_mut(engine) {
                entry.installing_tree = Some(Arc::clone(next_tree));
            }
        }
        let outcome =
            self.store
                .replace_bookmarks_if_current(engine, expected, Arc::clone(next_tree));
        if let Some(entry) = self.bridge.lock().bookmark_sync.engines.get_mut(engine) {
            entry.installing_tree = None;
        }
        outcome
    }

    fn handle_apply_reply(
        &self,
        engine: &str,
        reply: Result<Value, ardia_engine::EngineError>,
        ctx: ApplyContext,
        guard: BusyGuard,
    ) {
        let ApplyContext {
            applied_shadow,
            attempted_tree,
            url_updates,
            added_url_ids,
            key_updates,
        } = ctx;
        let mut latest_tree = self.store.snapshot().bookmarks.get(engine).cloned();
        let mut bridge = self.bridge.lock();
        let Some(entry) = bridge.bookmark_sync.engines.get_mut(engine) else {
            drop(bridge);
            guard.release_without_reschedule();
            return;
        };
        match reply {
            Ok(value) => {
                let skipped = value.get("skipped").and_then(Value::as_u64).unwrap_or(0);
                let invalid: Vec<String> = value
                    .get("invalid")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                if !invalid.is_empty() {
                    for id in &invalid {
                        if let Some(BookmarkNode::Url { url, .. }) = attempted_tree.get(id) {
                            entry.rejected_urls.insert(
                                id.clone(),
                                RejectedUrl {
                                    desired: url.clone(),
                                    chromium_baseline: None,
                                },
                            );
                        } else if let Some(url) = applied_shadow
                            .nodes
                            .get(id)
                            .and_then(|node| node.url.clone())
                        {
                            entry.rejected_urls.insert(
                                id.clone(),
                                RejectedUrl {
                                    desired: url,
                                    chromium_baseline: None,
                                },
                            );
                        }
                    }
                    log::warn!(
                        "[bookmarks] Chrome rejected {} invalid bookmark URL(s) in {engine}",
                        invalid.len()
                    );
                }
                if skipped == 0 && invalid.is_empty() {
                    for (id, retry_after_add) in &key_updates {
                        if let Some(node) = applied_shadow.nodes.get(id) {
                            let baseline = entry.unconfirmed_keys.get(id).map_or_else(
                                || {
                                    entry
                                        .shadow
                                        .as_ref()
                                        .and_then(|shadow| shadow.nodes.get(id))
                                        .and_then(|node| node.key.clone())
                                },
                                |key| key.baseline.clone(),
                            );
                            entry.unconfirmed_keys.insert(
                                id.clone(),
                                UnconfirmedKey {
                                    folder: node.folder,
                                    baseline,
                                    desired: node.key.clone(),
                                    retry_after_add: *retry_after_add,
                                },
                            );
                        }
                    }
                    let mut effective_verify = entry.verify_url_updates.clone();
                    effective_verify.extend(url_updates.clone());
                    let shadow_to_store = if effective_verify.is_empty() {
                        Arc::clone(&applied_shadow)
                    } else {
                        let mut copy = (*applied_shadow).clone();
                        for (id, pending) in &effective_verify {
                            if let Some(node) = copy.nodes.get_mut(id)
                                && !node.folder
                            {
                                node.url = Some(
                                    pending
                                        .confirmed_old_url
                                        .clone()
                                        .unwrap_or_else(|| pending.old_url.clone()),
                                );
                            }
                        }
                        Arc::new(copy)
                    };
                    let blocked_clear =
                        tree_pending_recreation_descendants(&shadow_to_store, &attempted_tree);
                    let needs_clear = attempted_tree.pending_engine().iter().any(|id| {
                        !blocked_clear.contains(id.as_str())
                            && shadow_to_store
                                .nodes
                                .get(id.as_str())
                                .zip(attempted_tree.get(id.as_str()))
                                .is_some_and(|(s, n)| fetched_matches_tree_node(s, n))
                    });
                    let mut final_tree = Arc::clone(&attempted_tree);
                    if needs_clear || !key_updates.is_empty() {
                        let cleaned = Arc::new(
                            attempted_tree
                                .without_pending_engine(|id| {
                                    !blocked_clear.contains(id.as_str())
                                        && shadow_to_store
                                            .nodes
                                            .get(id.as_str())
                                            .zip(attempted_tree.get(id.as_str()))
                                            .is_some_and(|(s, n)| fetched_matches_tree_node(s, n))
                                })
                                .with_pending_engine_keys(
                                    attempted_tree.pending_engine_keys().iter().cloned().chain(
                                        key_updates.iter().map(|(id, _)| BookmarkId::new(id)),
                                    ),
                                ),
                        );
                        drop(bridge);
                        match self.install_bookmarks_tree(engine, Some(&attempted_tree), &cleaned) {
                            ReplaceBookmarksOutcome::Applied => {
                                final_tree = cleaned;
                                latest_tree = Some(Arc::clone(&final_tree));
                            }
                            ReplaceBookmarksOutcome::Stale => {
                                latest_tree = self.store.snapshot().bookmarks.get(engine).cloned();
                            }
                            ReplaceBookmarksOutcome::MissingProfile => {
                                self.bridge.lock().bookmark_sync.engines.remove(engine);
                                guard.release_without_reschedule();
                                return;
                            }
                            ReplaceBookmarksOutcome::Shutdown => {
                                guard.release_without_reschedule();
                                return;
                            }
                        }
                        bridge = self.bridge.lock();
                    }
                    if let Some(entry) = bridge.bookmark_sync.engines.get_mut(engine) {
                        for id in added_url_ids {
                            entry.unverified_urls.entry(id).or_insert(None);
                        }
                        entry
                            .unverified_urls
                            .retain(|id, _| shadow_to_store.nodes.contains_key(id));
                        entry.skip_canonical_read = false;
                        entry.shadow = Some(shadow_to_store);
                        entry.pending_attempt = None;
                        entry.synced_tree = Some(Arc::clone(&final_tree));
                        entry.paused_tree = None;
                        entry.clear_failures();
                        entry.recovery_read = false;
                        entry.recovery_tree = None;
                        if !url_updates.is_empty() {
                            entry.verify_url_updates.extend(url_updates);
                            entry.need_read = true;
                        }
                        entry.need_read |= !key_updates.is_empty();
                        if !opt_arc_ptr_eq(&latest_tree, &Some(final_tree)) {
                            entry.need_push = true;
                        }
                    }
                } else {
                    entry.pending_attempt = Some(applied_shadow);
                    if opt_arc_ptr_eq(&entry.synced_tree, &Some(Arc::clone(&attempted_tree))) {
                        entry.synced_tree = None;
                    }
                    let failures = entry.record_failure(Some(&attempted_tree));
                    if failures <= MAX_APPLY_RETRIES {
                        entry.need_read = true;
                        entry.recovery_read = true;
                        entry.recovery_tree = Some(attempted_tree);
                    } else if opt_arc_ptr_eq(&latest_tree, &Some(attempted_tree)) {
                        log::warn!(
                            "[bookmarks] stopping bookmark sync retries for {engine} after {} failed apply attempts (skipped={skipped}, invalid={})",
                            failures,
                            invalid.len()
                        );
                        entry.paused_tree = latest_tree;
                        entry.recovery_read = false;
                        entry.recovery_tree = None;
                    } else {
                        entry.paused_tree = None;
                        entry.clear_failures();
                        entry.recovery_read = true;
                        entry.recovery_tree = latest_tree;
                        entry.need_read = true;
                    }
                }
            }
            Err(problem) => {
                log::warn!("[bookmarks] couldn't save {engine}'s bookmarks to Chrome: {problem}");
                entry.pending_attempt = Some(applied_shadow);
                if opt_arc_ptr_eq(&entry.synced_tree, &Some(Arc::clone(&attempted_tree))) {
                    entry.synced_tree = None;
                }
                let failures = entry.record_failure(Some(&attempted_tree));
                if failures <= MAX_APPLY_RETRIES {
                    entry.need_read = true;
                    entry.recovery_read = true;
                    entry.recovery_tree = Some(attempted_tree);
                } else if opt_arc_ptr_eq(&latest_tree, &Some(attempted_tree)) {
                    log::warn!(
                        "[bookmarks] stopping bookmark sync retries for {engine} after {} errors",
                        failures
                    );
                    entry.paused_tree = latest_tree;
                    entry.recovery_read = false;
                    entry.recovery_tree = None;
                } else {
                    entry.paused_tree = None;
                    entry.clear_failures();
                    entry.recovery_read = true;
                    entry.recovery_tree = latest_tree;
                    entry.need_read = true;
                }
            }
        }
        drop(bridge);
        guard.finish();
    }

    fn work_engine_bookmarks(&self, engine: &str) {
        if self.is_shutting_down() {
            return;
        }
        let take = {
            let mut bridge = self.bridge.lock();
            let state = bridge
                .bookmark_sync
                .engines
                .entry(engine.to_owned())
                .or_default();
            if state.busy || !(state.need_read || state.need_push) {
                None
            } else {
                state.busy = true;
                let read = state.need_read;
                let had_push = state.need_push;
                let (is_recovery, recovery_tree) = if read {
                    state.need_read = false;
                    state.need_push = false;
                    (
                        std::mem::replace(&mut state.recovery_read, false),
                        state.recovery_tree.take(),
                    )
                } else {
                    state.need_push = false;
                    (false, None)
                };
                Some((read, had_push, is_recovery, recovery_tree))
            }
        };
        let Some((read, had_push, is_recovery, recovery_tree)) = take else {
            return;
        };
        let guard = BusyGuard::new(self.weak(), engine.to_owned());
        let state_snapshot = self.store.snapshot();
        let Some(profile) = self.loaded_bookmark_profile(&state_snapshot, engine) else {
            if !Self::has_bookmark_profile(&state_snapshot, engine) {
                self.bridge.lock().bookmark_sync.engines.remove(engine);
                guard.release_without_reschedule();
                return;
            }
            if read && let Some(entry) = self.bridge.lock().bookmark_sync.engines.get_mut(engine) {
                entry.started = false;
            }
            guard.finish();
            return;
        };
        let (Some(core), Some(dir)) = (self.engine(), self.service_profile_dir(&profile)) else {
            if read && let Some(entry) = self.bridge.lock().bookmark_sync.engines.get_mut(engine) {
                entry.started = false;
            }
            guard.finish();
            return;
        };
        let token = self.bookmark_work_token(&state_snapshot, &profile);
        let me = self.weak();
        let engine = engine.to_owned();
        if read {
            let watch = Services::new(core.as_ref(), &dir).bookmarks().watch();
            let tree = Services::new(core.as_ref(), &dir).bookmarks().tree();
            let apply_core = core.clone();
            self.spawn(async move {
                let guard = guard;
                let _ = watch.await;
                let answer = tree.await;
                let Some(me) = me.upgrade() else { return };
                if !me.bookmark_token_valid(&token) {
                    me.abort_stale_bookmark_work(&engine, None, guard);
                    return;
                }
                let Ok(answer) = answer else {
                    log::warn!("[bookmarks] couldn't read {engine}'s bookmarks from Chrome");
                    me.handle_failed_read(&engine, is_recovery, recovery_tree, had_push, guard);
                    return;
                };
                let current_tree = me.store.snapshot().bookmarks.get(&engine).cloned();
                let (
                    shadow,
                    pending_attempt,
                    shown_tree,
                    synced_tree,
                    rejected_urls,
                    verify_url_updates,
                    unconfirmed_keys,
                ) = {
                    let mut bridge = me.bridge.lock();
                    let Some(entry) = bridge.bookmark_sync.engines.get_mut(&engine) else {
                        drop(bridge);
                        guard.release_without_reschedule();
                        return;
                    };
                    if let Some(tree) = current_tree.as_deref() {
                        prune_rejected_urls(&mut entry.rejected_urls, tree);
                    }
                    (
                        entry.shadow.clone(),
                        entry.pending_attempt.clone(),
                        entry.shown_tree.clone(),
                        entry.synced_tree.clone(),
                        entry.rejected_urls.clone(),
                        entry.verify_url_updates.clone(),
                        entry.unconfirmed_keys.clone(),
                    )
                };
                let checked_verify_updates = verify_url_updates.clone();
                let work_engine = engine.clone();
                let work_current = current_tree.clone();
                let now = ardia_state::store::now_ms();
                #[cfg(test)]
                let test_me = me.weak();
                let prepared = run_off_main(&me, move || {
                    #[cfg(test)]
                    if let Some(coord) = test_me.upgrade() {
                        let mut bridge = coord.bridge.lock();
                        bridge
                            .bookmark_sync
                            .prep_threads
                            .push(std::thread::current().id());
                        bridge.bookmark_sync.prep_count += 1;
                    }
                    prepare_read_work(ReadInputs {
                        engine: work_engine,
                        answer,
                        shadow,
                        pending_attempt,
                        shown_tree,
                        synced_tree,
                        current_tree: work_current,
                        rejected_urls,
                        verify_url_updates,
                        unconfirmed_keys,
                        now,
                    })
                })
                .await;
                if !me.bookmark_token_valid(&token) {
                    me.abort_stale_bookmark_work(&engine, None, guard);
                    return;
                }
                let Some(Some(prepared)) = prepared else {
                    log::warn!("[bookmarks] couldn't parse {engine}'s bookmarks from Chrome");
                    me.handle_failed_read(&engine, is_recovery, recovery_tree, had_push, guard);
                    return;
                };
                #[cfg(test)]
                {
                    let hook = me.bridge.lock().bookmark_sync.before_read_install.take();
                    if let Some(hook) = hook {
                        hook();
                    }
                }
                match prepared {
                    ReadWork::Unchanged => {
                        let latest_tree = me.store.snapshot().bookmarks.get(&engine).cloned();
                        if let Some(entry) = me.bridge.lock().bookmark_sync.engines.get_mut(&engine)
                        {
                            entry.pending_attempt = None;
                            entry.unverified_urls.clear();
                            entry.skip_canonical_read = false;
                            entry.clear_failures();
                            entry.paused_tree = None;
                            entry.recovery_read = false;
                            entry.recovery_tree = None;
                            if !opt_arc_ptr_eq(&latest_tree, &current_tree) {
                                entry.need_push = true;
                            }
                        }
                        mark_read(&engine);
                        guard.finish();
                    }
                    ReadWork::Apply {
                        fetched,
                        applied_shadow,
                        next_tree,
                        tree_changed,
                        to_send,
                        url_updates,
                        added_url_ids,
                        verified_rejected,
                        settled_writes,
                    } => {
                        let adopted_tree = if tree_changed {
                            match me.install_bookmarks_tree(
                                &engine,
                                current_tree.as_ref(),
                                &next_tree,
                            ) {
                                ReplaceBookmarksOutcome::Applied => Arc::clone(&next_tree),
                                ReplaceBookmarksOutcome::Stale => {
                                    if let Some(entry) =
                                        me.bridge.lock().bookmark_sync.engines.get_mut(&engine)
                                    {
                                        entry.need_read = true;
                                        if is_recovery {
                                            entry.recovery_read = true;
                                            entry.recovery_tree = recovery_tree;
                                        }
                                    }
                                    guard.finish();
                                    return;
                                }
                                ReplaceBookmarksOutcome::MissingProfile => {
                                    me.bridge.lock().bookmark_sync.engines.remove(&engine);
                                    guard.release_without_reschedule();
                                    return;
                                }
                                ReplaceBookmarksOutcome::Shutdown => {
                                    guard.release_without_reschedule();
                                    return;
                                }
                            }
                        } else {
                            let latest_tree = me.store.snapshot().bookmarks.get(&engine).cloned();
                            if !me.bookmark_token_valid(&token) {
                                me.abort_stale_bookmark_work(&engine, None, guard);
                                return;
                            }
                            if !opt_arc_ptr_eq(&latest_tree, &current_tree) {
                                if let Some(entry) =
                                    me.bridge.lock().bookmark_sync.engines.get_mut(&engine)
                                {
                                    entry.need_read = true;
                                    if is_recovery {
                                        entry.recovery_read = true;
                                        entry.recovery_tree = recovery_tree;
                                    }
                                }
                                guard.finish();
                                return;
                            }
                            current_tree
                                .clone()
                                .unwrap_or_else(|| Arc::clone(&next_tree))
                        };
                        if let Some(entry) = me.bridge.lock().bookmark_sync.engines.get_mut(&engine)
                        {
                            entry.shadow = Some(Arc::clone(&fetched));
                            entry.shown_tree = None;
                            entry.pending_attempt = None;
                            entry.unverified_urls.clear();
                            entry.skip_canonical_read = false;
                            for (id, pending) in &checked_verify_updates {
                                if entry.verify_url_updates.get(id) == Some(pending) {
                                    entry.verify_url_updates.remove(id);
                                }
                            }
                            for settled in settled_writes {
                                match settled {
                                    SettledBookmarkWrite::RejectedUrl(id) => {
                                        entry.rejected_urls.remove(&id);
                                    }
                                    SettledBookmarkWrite::UnconfirmedKey(id) => {
                                        entry.unconfirmed_keys.remove(&id);
                                    }
                                }
                            }
                            entry.rejected_urls.extend(verified_rejected);
                            if to_send.is_empty() {
                                entry.synced_tree = Some(Arc::clone(&adopted_tree));
                                entry.paused_tree = None;
                                entry.clear_failures();
                                entry.recovery_read = false;
                                entry.recovery_tree = None;
                            }
                        }
                        mark_read(&engine);
                        if to_send.is_empty() {
                            guard.finish();
                            return;
                        }
                        let key_updates = written_key_ids(&to_send);
                        let reply = Services::new(apply_core.as_ref(), &dir)
                            .bookmarks()
                            .apply(Value::Array(to_send))
                            .await;
                        if !me.bookmark_token_valid(&token) {
                            me.abort_stale_bookmark_work(&engine, Some(applied_shadow), guard);
                            return;
                        }
                        me.handle_apply_reply(
                            &engine,
                            reply,
                            ApplyContext {
                                applied_shadow,
                                attempted_tree: adopted_tree,
                                url_updates,
                                added_url_ids,
                                key_updates,
                            },
                            guard,
                        );
                    }
                }
            });
            return;
        }
        let current_tree = state_snapshot.bookmarks.get(&engine).cloned();
        let Some(desired_tree) = current_tree else {
            guard.finish();
            return;
        };
        let (shadow, rejected_urls, verify_url_updates, unverified_urls, skip_canonical_read) = {
            let mut bridge = self.bridge.lock();
            let Some(entry) = bridge.bookmark_sync.engines.get_mut(&engine) else {
                drop(bridge);
                guard.release_without_reschedule();
                return;
            };
            if entry.pending_attempt.is_some() {
                entry.need_read = true;
                entry.recovery_read = true;
                entry.recovery_tree = Some(Arc::clone(&desired_tree));
                drop(bridge);
                guard.finish();
                return;
            }
            if !Self::tree_needs_push(entry, &desired_tree) {
                drop(bridge);
                guard.finish();
                return;
            }
            let Some(shadow) = entry.shadow.clone() else {
                drop(bridge);
                guard.finish();
                return;
            };
            prune_rejected_urls(&mut entry.rejected_urls, &desired_tree);
            (
                shadow,
                entry.rejected_urls.clone(),
                entry.verify_url_updates.clone(),
                entry.unverified_urls.clone(),
                std::mem::take(&mut entry.skip_canonical_read),
            )
        };
        self.spawn(async move {
            let guard = guard;
            let Some(me) = me.upgrade() else { return };
            let work_engine = engine.clone();
            let work_tree = Arc::clone(&desired_tree);
            let check_shadow = Arc::clone(&shadow);
            let now = ardia_state::store::now_ms();
            #[cfg(test)]
            let test_me = me.weak();
            let Some(mut work) = run_off_main(&me, move || {
                #[cfg(test)]
                if let Some(coord) = test_me.upgrade() {
                    let mut bridge = coord.bridge.lock();
                    bridge
                        .bookmark_sync
                        .prep_threads
                        .push(std::thread::current().id());
                    bridge.bookmark_sync.prep_count += 1;
                }
                prepare_push_work(
                    &shadow,
                    &work_tree,
                    &work_engine,
                    &rejected_urls,
                    &verify_url_updates,
                    &unverified_urls,
                    now,
                )
            })
            .await
            else {
                if let Some(entry) = me.bridge.lock().bookmark_sync.engines.get_mut(&engine) {
                    let failures = entry.record_failure(Some(&desired_tree));
                    if failures <= MAX_APPLY_RETRIES {
                        entry.need_push = true;
                    } else {
                        entry.paused_tree = Some(desired_tree);
                    }
                }
                guard.finish();
                return;
            };
            if !me.bookmark_token_valid(&token) {
                me.abort_stale_bookmark_work(&engine, None, guard);
                return;
            }
            #[cfg(test)]
            {
                let hook = me.bridge.lock().bookmark_sync.before_push_install.take();
                if let Some(hook) = hook {
                    hook();
                }
            }
            ardia_telemetry::counts::raise("bookmark_sync_diff_ms_max", work.diff_ms);
            let needs_canonical_baseline = !skip_canonical_read && {
                let bridge = me.bridge.lock();
                bridge.bookmark_sync.engines.get(&engine).is_some_and(|e| {
                    work.url_updates.keys().any(|id| {
                        e.verify_url_updates.contains_key(id) || e.unverified_urls.contains_key(id)
                    })
                })
            };
            if needs_canonical_baseline {
                if let Some(entry) = me.bridge.lock().bookmark_sync.engines.get_mut(&engine) {
                    entry.need_read = true;
                    entry.recovery_read = true;
                    entry.recovery_tree = Some(desired_tree);
                }
                guard.finish();
                return;
            }
            if skip_canonical_read && !work.url_updates.is_empty() {
                let bridge = me.bridge.lock();
                if let Some(e) = bridge.bookmark_sync.engines.get(&engine) {
                    for (id, pending) in &mut work.url_updates {
                        let prev = e.verify_url_updates.get(id);
                        if prev.is_some() || e.unverified_urls.contains_key(id) {
                            if let Some(prev) = prev {
                                for old in &prev.unverified_old_urls {
                                    if !pending.unverified_old_urls.contains(old) {
                                        pending.unverified_old_urls.push(old.clone());
                                    }
                                }
                            }
                            if !pending.old_url.is_empty()
                                && !pending.unverified_old_urls.contains(&pending.old_url)
                            {
                                pending.unverified_old_urls.push(pending.old_url.clone());
                            }
                        }
                    }
                }
            }
            let mut target_tree = if let Some(normalized) = work.normalized {
                match me.install_bookmarks_tree(&engine, Some(&desired_tree), &normalized) {
                    ReplaceBookmarksOutcome::Applied => normalized,
                    ReplaceBookmarksOutcome::Stale => {
                        if let Some(entry) = me.bridge.lock().bookmark_sync.engines.get_mut(&engine)
                        {
                            entry.need_push = true;
                        }
                        guard.finish();
                        return;
                    }
                    ReplaceBookmarksOutcome::MissingProfile => {
                        me.bridge.lock().bookmark_sync.engines.remove(&engine);
                        guard.release_without_reschedule();
                        return;
                    }
                    ReplaceBookmarksOutcome::Shutdown => {
                        guard.release_without_reschedule();
                        return;
                    }
                }
            } else {
                let latest_tree = me.store.snapshot().bookmarks.get(&engine).cloned();
                if !opt_arc_ptr_eq(&latest_tree, &Some(Arc::clone(&desired_tree))) {
                    if let Some(entry) = me.bridge.lock().bookmark_sync.engines.get_mut(&engine) {
                        entry.need_push = true;
                    }
                    guard.finish();
                    return;
                }
                Arc::clone(&desired_tree)
            };
            if work.ops.is_empty() {
                let blocked_clear =
                    tree_pending_recreation_descendants(&check_shadow, &target_tree);
                let needs_clear = target_tree.pending_engine().iter().any(|id| {
                    !blocked_clear.contains(id.as_str())
                        && check_shadow
                            .nodes
                            .get(id.as_str())
                            .zip(target_tree.get(id.as_str()))
                            .is_some_and(|(s, n)| fetched_matches_tree_node(s, n))
                });
                if needs_clear {
                    let cleaned = Arc::new(target_tree.without_pending_engine(|id| {
                        !blocked_clear.contains(id.as_str())
                            && check_shadow
                                .nodes
                                .get(id.as_str())
                                .zip(target_tree.get(id.as_str()))
                                .is_some_and(|(s, n)| fetched_matches_tree_node(s, n))
                    }));
                    match me.install_bookmarks_tree(&engine, Some(&target_tree), &cleaned) {
                        ReplaceBookmarksOutcome::Applied => {
                            target_tree = cleaned;
                        }
                        ReplaceBookmarksOutcome::Stale => {
                            if let Some(entry) =
                                me.bridge.lock().bookmark_sync.engines.get_mut(&engine)
                            {
                                entry.need_push = true;
                            }
                            guard.finish();
                            return;
                        }
                        ReplaceBookmarksOutcome::MissingProfile => {
                            me.bridge.lock().bookmark_sync.engines.remove(&engine);
                            guard.release_without_reschedule();
                            return;
                        }
                        ReplaceBookmarksOutcome::Shutdown => {
                            guard.release_without_reschedule();
                            return;
                        }
                    }
                }
                let latest_tree = me.store.snapshot().bookmarks.get(&engine).cloned();
                if let Some(entry) = me.bridge.lock().bookmark_sync.engines.get_mut(&engine) {
                    entry.synced_tree = Some(Arc::clone(&target_tree));
                    entry.paused_tree = None;
                    entry.clear_failures();
                    if !opt_arc_ptr_eq(&latest_tree, &Some(target_tree)) {
                        entry.need_push = true;
                    }
                }
                guard.finish();
                return;
            }
            let key_updates = written_key_ids(&work.ops);
            let reply = Services::new(core.as_ref(), &dir)
                .bookmarks()
                .apply(Value::Array(work.ops))
                .await;
            if !me.bookmark_token_valid(&token) {
                me.abort_stale_bookmark_work(&engine, Some(work.applied_shadow), guard);
                return;
            }
            me.handle_apply_reply(
                &engine,
                reply,
                ApplyContext {
                    applied_shadow: work.applied_shadow,
                    attempted_tree: target_tree,
                    url_updates: work.url_updates,
                    added_url_ids: work.added_url_ids,
                    key_updates,
                },
                guard,
            );
        });
    }

    fn finish_bookmark_work(&self, engine: &str) {
        let again = {
            let mut bridge = self.bridge.lock();
            let Some(state) = bridge.bookmark_sync.engines.get_mut(engine) else {
                return;
            };
            state.busy = false;
            !self.is_shutting_down() && (state.need_read || state.need_push)
        };
        if again {
            let me = self.weak();
            let engine = engine.to_owned();
            self.post(move |_| {
                if let Some(me) = me.upgrade() {
                    me.work_engine_bookmarks(&engine);
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> ardia_state::IdGen {
        ardia_state::IdGen::with_launch("bm")
    }

    fn tree() -> BookmarkTree {
        let ids = ids();
        let mut tree = BookmarkTree::new("", 1);
        let bar = tree.bar();
        let folder = tree.add_folder(&ids, &bar, None, "Work", 2).unwrap();
        tree.add_url(&ids, &folder, None, "Docs", "https://docs.example/", 3)
            .unwrap();
        tree.add_url(&ids, &bar, None, "A", "https://a.example/", 4)
            .unwrap();
        let other = tree.other();
        tree.add_url(&ids, &other, None, "O", "https://o.example/", 5)
            .unwrap();
        tree
    }

    fn engine_json(flat: &Flat, id: &str) -> Value {
        let node = &flat.nodes[id];
        let mut value = json!({ "id": id, "k": if node.folder { "f" } else { "u" }, "t": node.title, "a": node.added_at });
        if let Some(url) = &node.url {
            value["u"] = url.clone().into();
        }
        if let Some(key) = &node.key {
            value["key"] = key.clone().into();
        }
        if node.folder {
            value["c"] = Value::Array(
                flat.children[id]
                    .iter()
                    .map(|c| engine_json(flat, c))
                    .collect(),
            );
        }
        value
    }

    #[test]
    fn a_store_tree_round_trips_through_the_engine_shape() {
        let flat = flat_from_tree(&tree());
        let (bar, other) = roots_for("");
        let engine =
            json!({ "bar": engine_json(&flat, &bar), "other": engine_json(&flat, &other) });
        let back = flat_from_engine(&engine, "").unwrap();
        assert_eq!(back.children, flat.children);
        assert_eq!(back.nodes.len(), flat.nodes.len());
        let rebuilt = tree_from_flat(&back, "", None, 9);
        assert_eq!(flat_from_tree(&rebuilt).children, flat.children);
    }

    #[test]
    fn ops_turn_the_old_tree_into_the_new_one_like_flat_bookmarks() {
        let before = tree();
        let mut after = before.clone();
        let bar = after.bar();
        let ids: Vec<BookmarkId> = after.children(bar.as_str()).to_vec();
        after.move_node(ids[1].as_str(), &bar, Some(0)).unwrap();
        after.rename(ids[0].as_str(), "Work 2").unwrap();
        let other = after.other();
        let added = after
            .add_url(
                &ardia_state::IdGen::with_launch("bm2"),
                &other,
                None,
                "New",
                "https://new.example/",
                7,
            )
            .unwrap();
        let docs = after.children(ids[0].as_str()).to_vec();
        after.remove(docs[0].as_str()).unwrap();
        let from = flat_from_tree(&before);
        let to = flat_from_tree(&after);
        let ops = bookmark_ops(&from, &to, "");
        let kinds: Vec<&str> = ops.iter().map(|o| o["op"].as_str().unwrap()).collect();
        assert_eq!(kinds, vec!["move", "update", "add", "remove"]);
        assert_eq!(ops[2]["id"], json!(added.as_str()));
        assert_eq!(ops[2]["parent"], json!("other"));
        let applied = apply_ops(&from, &ops, "");
        assert_eq!(applied.children, to.children);
        assert_eq!(
            applied.nodes.keys().collect::<HashSet<_>>(),
            to.nodes.keys().collect::<HashSet<_>>()
        );
        assert!(bookmark_ops(&to, &to, "").is_empty());
    }

    #[test]
    fn forgetting_a_released_engine_preserves_bookmark_shadow_for_unloaded_edits() {
        use ardia_state::actions::Action;
        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let window = app.store().snapshot().window_order[0].clone();
        let work = app
            .dispatch_action(Action::CreateProfile {
                name: "Work".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .expect("work profile");
        let key = app.store().snapshot().engine_profile(&work);
        let (bar, other) = roots_for(&key);
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": "bm-1", "k": "u", "t": "Initial", "u": "https://initial.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let applied_ops = std::sync::Arc::new(Mutex::new(Vec::<Value>::new()));
        let applied_capture = applied_ops.clone();
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| Ok(initial.clone()));
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                if let Some(ops) = args.get("ops").and_then(Value::as_array) {
                    applied_capture.lock().extend(ops.iter().cloned());
                }
                Ok(json!({ "ok": true, "failed": [] }))
            });

        app.dispatch_action(Action::SwitchProfile {
            window: window.clone(),
            profile: work.clone(),
        })
        .unwrap();
        world.pump();
        assert!(app.engine_bookmarks_read(&key));

        app.dispatch_action(Action::SwitchProfile {
            window: window.clone(),
            profile: ProfileId::default_profile(),
        })
        .unwrap();
        world.pump();

        let work_engine = app.engine_profile(&work).expect("work loaded");
        app.forget_engine_profile(work_engine);
        assert!(app.engine_profile(&work).is_none());

        let bar_id = BookmarkId::new(roots_for(&key).0.as_str());
        app.dispatch_action(Action::AddBookmark {
            profile: work.clone(),
            parent: Some(bar_id),
            title: "Offline Edit".into(),
            url: "https://offline.example/".into(),
        })
        .unwrap();
        world.pump();
        assert!(
            app.engine_profile(&work).is_none(),
            "unloaded space must stay unloaded until reopened"
        );
        assert!(
            applied_ops.lock().is_empty(),
            "edits made while unloaded cannot push until the space reloads"
        );

        app.dispatch_action(Action::SwitchProfile {
            window,
            profile: work,
        })
        .unwrap();
        world.pump();

        let tree = app
            .store()
            .snapshot()
            .bookmarks
            .get(&key)
            .cloned()
            .expect("bookmark tree");
        let has_offline = flat_from_tree(&tree)
            .nodes
            .values()
            .any(|node| node.url.as_deref() == Some("https://offline.example/"));
        assert!(
            has_offline,
            "bookmark edits made while a space was unloaded must survive reload"
        );
        assert!(
            applied_ops
                .lock()
                .iter()
                .any(|op| op.get("u").and_then(Value::as_str) == Some("https://offline.example/")),
            "unloaded bookmark edits must be pushed to Chrome after reload"
        );
    }

    #[test]
    fn bookmark_sync_resumes_when_only_a_sharing_sibling_reopens() {
        use ardia_state::actions::Action;
        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let window = app.store().snapshot().window_order[0].clone();
        let work = app
            .dispatch_action(Action::CreateProfile {
                name: "Work".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .expect("work profile");
        let side = app
            .dispatch_action(Action::CreateProfile {
                name: "Side".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .expect("side profile");
        app.dispatch_action(Action::ShareProfileData {
            profile: side.clone(),
            with: work.clone(),
        })
        .unwrap();

        let key = app.store().snapshot().engine_profile(&work);
        let (bar, other) = roots_for(&key);
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": "bm-1", "k": "u", "t": "Initial", "u": "https://initial.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let applied_ops = std::sync::Arc::new(Mutex::new(Vec::<Value>::new()));
        let applied_capture = applied_ops.clone();
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| Ok(initial.clone()));
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                if let Some(ops) = args.get("ops").and_then(Value::as_array) {
                    applied_capture.lock().extend(ops.iter().cloned());
                }
                Ok(json!({ "ok": true, "failed": [] }))
            });

        app.dispatch_action(Action::SwitchProfile {
            window: window.clone(),
            profile: work.clone(),
        })
        .unwrap();
        world.pump();
        assert!(app.engine_bookmarks_read(&key));

        app.dispatch_action(Action::SwitchProfile {
            window: window.clone(),
            profile: ProfileId::default_profile(),
        })
        .unwrap();
        world.pump();
        let shared_engine = app.engine_profile(&work).expect("work loaded");
        app.forget_engine_profile(shared_engine);
        assert!(app.engine_profile(&work).is_none());
        assert!(app.engine_profile(&side).is_none());

        let bar_id = BookmarkId::new(roots_for(&key).0.as_str());
        app.dispatch_action(Action::AddBookmark {
            profile: side.clone(),
            parent: Some(bar_id),
            title: "Sibling Edit".into(),
            url: "https://sibling.example/".into(),
        })
        .unwrap();
        world.pump();

        app.dispatch_action(Action::SwitchProfile {
            window,
            profile: side.clone(),
        })
        .unwrap();
        world.pump();
        assert!(app.engine_profile(&work).is_none());
        assert!(app.engine_profile(&side).is_some());
        assert!(
            applied_ops
                .lock()
                .iter()
                .any(|op| op.get("u").and_then(Value::as_str) == Some("https://sibling.example/")),
            "reopening only a sharing sibling must sync unloaded bookmark edits to Chrome"
        );
    }

    fn synthetic_large_engine_tree(total_urls: usize) -> Value {
        let mut idx = 0usize;
        let make_url = |n: usize| {
            let url_idx = if n.is_multiple_of(17) { n / 17 } else { n };
            json!({
                "id": bookmark_uuid_for(&format!("chrome-u-{n}")),
                "k": "u",
                "t": format!("Bookmark Item {n}"),
                "u": format!("https://example-{url_idx}.test/item/{url_idx}?n={}", n % 25),
                "a": 1_795_000_000_000i64 + n as i64,
            })
        };
        let mut bar_children = Vec::new();
        for f in 0..40 {
            let mut subfolders = Vec::new();
            for sf in 0..4 {
                let mut items = Vec::new();
                for _ in 0..50 {
                    if idx >= total_urls {
                        break;
                    }
                    items.push(make_url(idx));
                    idx += 1;
                }
                subfolders.push(json!({
                    "id": bookmark_uuid_for(&format!("chrome-sf-{f}-{sf}")),
                    "k": "f",
                    "t": format!("Sub-{f}-{sf}"),
                    "a": 1_795_000_000_000i64,
                    "c": items,
                }));
            }
            bar_children.push(json!({
                "id": bookmark_uuid_for(&format!("chrome-bf-{f}")),
                "k": "f",
                "t": format!("BarFolder-{f}"),
                "a": 1_795_000_000_000i64,
                "c": subfolders,
            }));
        }
        bar_children.push(json!({
            "id": bookmark_uuid_for("chrome-empty-folder"),
            "k": "f",
            "t": "EmptyFolder",
            "a": 1_795_000_000_000i64,
            "c": [],
        }));
        let mut other_children = Vec::new();
        let mut of = 0usize;
        while idx < total_urls {
            let mut items = Vec::new();
            for _ in 0..80 {
                if idx >= total_urls {
                    break;
                }
                items.push(make_url(idx));
                idx += 1;
            }
            other_children.push(json!({
                "id": bookmark_uuid_for(&format!("chrome-of-{of}")),
                "k": "f",
                "t": format!("OtherFolder-{of}"),
                "a": 1_795_000_000_000i64,
                "c": items,
            }));
            of += 1;
        }
        json!({
            "bar": {
                "id": "0bc5d13f-2cba-5d74-951f-3f233fe6c908",
                "k": "f",
                "t": "Bookmarks Bar",
                "a": 1_795_000_000_000i64,
                "c": bar_children,
            },
            "other": {
                "id": "82b081ec-3dd3-529c-8475-ab6c344590dd",
                "k": "f",
                "t": "Other Bookmarks",
                "a": 1_795_000_000_000i64,
                "c": other_children,
            },
            "synced": {
                "id": "4cf2e351-0e85-532b-bb37-df045d8f8d0f",
                "k": "f",
                "t": "Mobile Bookmarks",
                "a": 1_795_000_000_000i64,
                "c": [],
            },
        })
    }

    fn mock_chrome_accepts_url(url: &str) -> bool {
        url.starts_with("https://")
            && url.len() > "https://".len()
            && !url.contains('[')
            && !url.contains(' ')
            && !url.contains("chrome-rejected.invalid")
    }

    fn strict_chrome_apply(tree: &mut Flat, ops: &[Value], engine: &str) -> Value {
        let mut applied = 0usize;
        let mut invalid = Vec::new();
        for op in ops {
            let Some(id) = op.get("id").and_then(Value::as_str) else {
                break;
            };
            let kind = op.get("op").and_then(Value::as_str).unwrap_or_default();
            if !is_bookmark_uuid(id) {
                break;
            }
            if kind == "update"
                && op
                    .get("key")
                    .is_some_and(|key| !key.is_null() && !key.is_string())
            {
                invalid.push(Value::String(id.to_owned()));
                continue;
            }
            if kind == "add" {
                let folder = op.get("k").and_then(Value::as_str) != Some("u");
                if !folder {
                    let url = op.get("u").and_then(Value::as_str).unwrap_or_default();
                    if !mock_chrome_accepts_url(url) {
                        invalid.push(Value::String(id.to_owned()));
                        continue;
                    }
                }
            }
            if kind == "update"
                && op
                    .get("u")
                    .and_then(Value::as_str)
                    .is_some_and(|u| !mock_chrome_accepts_url(u))
            {
                let mut stripped = op.clone();
                if let Some(obj) = stripped.as_object_mut() {
                    obj.remove("u");
                }
                *tree = apply_ops(tree, std::slice::from_ref(&stripped), engine);
                applied += 1;
                continue;
            }
            *tree = apply_ops(tree, std::slice::from_ref(op), engine);
            applied += 1;
        }
        let skipped = ops.len().saturating_sub(applied + invalid.len());
        json!({ "applied": applied, "skipped": skipped, "invalid": invalid })
    }

    fn engine_tree_from_flat(flat: &Flat, engine: &str) -> Value {
        let (bar, other) = roots_for(engine);
        json!({
            "bar": engine_json(flat, &bar),
            "other": engine_json(flat, &other),
        })
    }

    #[test]
    fn large_tree_adding_bookmark_converges_with_valid_uuid_and_quiesces() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let initial = synthetic_large_engine_tree(13_200);
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let apply_calls = Arc::new(AtomicUsize::new(0));

        let chrome_read = Arc::clone(&chrome);
        let tree_count = Arc::clone(&tree_calls);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                tree_count.fetch_add(1, Ordering::Relaxed);
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        let chrome_write = Arc::clone(&chrome);
        let apply_count = Arc::clone(&apply_calls);
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                apply_count.fetch_add(1, Ordering::Relaxed);
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();
        assert!(app.engine_bookmarks_read(""));
        assert_eq!(tree_calls.load(Ordering::Relaxed), 1);
        assert_eq!(apply_calls.load(Ordering::Relaxed), 0);

        let bar = BookmarkId::new(roots_for("").0.as_str());
        let added = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar),
                index: Some(0),
                title: "Added Live".into(),
                url: "https://added-live.example/".into(),
            })
            .unwrap()
            .bookmark
            .expect("bookmark id");
        assert!(is_bookmark_uuid(added.as_str()));
        world.pump();

        assert_eq!(tree_calls.load(Ordering::Relaxed), 1);
        assert_eq!(apply_calls.load(Ordering::Relaxed), 1);
        assert!(chrome.lock().nodes.contains_key(added.as_str()));

        for _ in 0..10 {
            let state = (*app.store().snapshot()).clone();
            app.store().replace(state);
            world.pump();
        }
        assert_eq!(tree_calls.load(Ordering::Relaxed), 1);
        assert_eq!(apply_calls.load(Ordering::Relaxed), 1);
        assert!(!app.bookmarks_need_push(&app.store().snapshot()));
    }

    #[test]
    fn legacy_non_uuid_bookmarks_heal_and_quiesce_without_looping() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let initial = synthetic_large_engine_tree(500);
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let apply_calls = Arc::new(AtomicUsize::new(0));

        let chrome_read = Arc::clone(&chrome);
        let tree_count = Arc::clone(&tree_calls);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                tree_count.fetch_add(1, Ordering::Relaxed);
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        let chrome_write = Arc::clone(&chrome);
        let apply_count = Arc::clone(&apply_calls);
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                apply_count.fetch_add(1, Ordering::Relaxed);
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        let state = app.store().snapshot();
        let current = state.bookmarks.get("").unwrap();
        let mut nodes: Vec<BookmarkNode> = current.nodes().cloned().collect();
        let bar = current.bar();
        let legacy_id = BookmarkId::new("bm-legacy-non-uuid-1");
        for node in &mut nodes {
            if let BookmarkNode::Folder { id, children, .. } = node
                && *id == bar
            {
                children.push(legacy_id.clone());
            }
        }
        nodes.push(BookmarkNode::Url {
            id: legacy_id,
            parent_id: bar,
            title: "Legacy Saved".into(),
            url: "https://legacy-saved.example/".into(),
            favicon: None,
            added_at: 10,
            sync_key: None,
        });
        let poisoned = BookmarkTree::from_nodes("", nodes, 11);
        let mut next = (*state).clone();
        Arc::make_mut(&mut next.bookmarks).insert("".into(), Arc::new(poisoned));
        app.store().replace(next);
        world.pump();

        let healed = bookmark_uuid_for("bm-legacy-non-uuid-1");
        assert!(is_bookmark_uuid(&healed));
        assert_eq!(
            chrome.lock().nodes[&healed].key.as_deref(),
            Some("bm-legacy-non-uuid-1")
        );
        assert_eq!(tree_calls.load(Ordering::Relaxed), 2);
        assert_eq!(apply_calls.load(Ordering::Relaxed), 1);
        assert!(!app.bookmarks_need_push(&app.store().snapshot()));
        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(matches!(
            stored.get(&healed),
            Some(BookmarkNode::Url { sync_key: Some(key), .. }) if key == "bm-legacy-non-uuid-1"
        ));
    }

    #[test]
    fn invalid_url_and_persistent_apply_failures_quiesce_bounded() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let initial = synthetic_large_engine_tree(200);
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let apply_calls = Arc::new(AtomicUsize::new(0));
        let fail_all = Arc::new(AtomicBool::new(false));

        let chrome_read = Arc::clone(&chrome);
        let tree_count = Arc::clone(&tree_calls);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                tree_count.fetch_add(1, Ordering::Relaxed);
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        let chrome_write = Arc::clone(&chrome);
        let apply_count = Arc::clone(&apply_calls);
        let fail_flag = Arc::clone(&fail_all);
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                apply_count.fetch_add(1, Ordering::Relaxed);
                if fail_flag.load(Ordering::Relaxed) {
                    return Ok(json!({ "applied": 0, "skipped": 1, "invalid": [] }));
                }
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        let bar = BookmarkId::new(roots_for("").0.as_str());
        app.dispatch_action(Action::AddBookmarkAt {
            profile: ProfileId::default_profile(),
            parent: Some(bar.clone()),
            index: None,
            title: "Bad URL".into(),
            url: "https://[bad".into(),
        })
        .unwrap();
        app.dispatch_action(Action::AddBookmarkAt {
            profile: ProfileId::default_profile(),
            parent: Some(bar.clone()),
            index: None,
            title: "Good URL".into(),
            url: "https://good-sibling.example/".into(),
        })
        .unwrap();
        world.pump();
        let reads_after_invalid = tree_calls.load(Ordering::Relaxed);
        let applies_after_invalid = apply_calls.load(Ordering::Relaxed);
        assert!(
            reads_after_invalid <= 3,
            "invalid URL must quiesce, saw {reads_after_invalid} reads"
        );
        assert!(
            applies_after_invalid <= 2,
            "invalid URL must not loop apply, saw {applies_after_invalid} applies"
        );
        assert!(
            chrome
                .lock()
                .nodes
                .values()
                .any(|n| n.url.as_deref() == Some("https://good-sibling.example/"))
        );

        fail_all.store(true, Ordering::Relaxed);
        let reads_before = tree_calls.load(Ordering::Relaxed);
        let applies_before = apply_calls.load(Ordering::Relaxed);
        app.dispatch_action(Action::AddBookmarkAt {
            profile: ProfileId::default_profile(),
            parent: Some(bar),
            index: None,
            title: "Failing Push".into(),
            url: "https://failing.example/".into(),
        })
        .unwrap();
        for _ in 0..20 {
            world.pump();
        }
        let reads_spent = tree_calls.load(Ordering::Relaxed) - reads_before;
        let applies_spent = apply_calls.load(Ordering::Relaxed) - applies_before;
        assert_eq!(reads_spent, usize::from(MAX_APPLY_RETRIES));
        assert_eq!(applies_spent, usize::from(MAX_APPLY_RETRIES) + 1);
        assert!(!app.bookmarks_need_push(&app.store().snapshot()));
    }

    #[test]
    fn self_echo_bookmarks_changed_and_deep_folders_quiesce() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let mut deep_over = json!({
            "id": bookmark_uuid_for("deep-leaf"),
            "k": "u",
            "t": "Leaf",
            "u": "https://deep-leaf.example/",
            "a": 1,
        });
        for d in (0..=ardia_state::bookmarks::MAX_BOOKMARK_DEPTH + 3).rev() {
            deep_over = json!({
                "id": bookmark_uuid_for(&format!("deep-folder-{d}")),
                "k": "f",
                "t": format!("Depth-{d}"),
                "a": 1,
                "c": [deep_over],
            });
        }
        let over_tree = json!({
            "bar": {
                "id": "0bc5d13f-2cba-5d74-951f-3f233fe6c908",
                "k": "f",
                "t": "Bookmarks Bar",
                "a": 1,
                "c": [deep_over],
            },
            "other": {
                "id": "82b081ec-3dd3-529c-8475-ab6c344590dd",
                "k": "f",
                "t": "Other Bookmarks",
                "a": 1,
                "c": [],
            },
        });
        let over_flat = flat_from_engine(&over_tree, "").unwrap();
        for kids in over_flat.children.values() {
            for kid in kids {
                assert!(
                    over_flat.nodes.contains_key(kid),
                    "engine_node must never leave dangling children beyond max depth"
                );
            }
        }

        let mut deep = json!({
            "id": bookmark_uuid_for("deep-echo-leaf"),
            "k": "u",
            "t": "Echo Leaf",
            "u": "https://deep-echo-leaf.example/",
            "a": 1,
        });
        for d in (0..30).rev() {
            deep = json!({
                "id": bookmark_uuid_for(&format!("deep-echo-folder-{d}")),
                "k": "f",
                "t": format!("EchoDepth-{d}"),
                "a": 1,
                "c": [deep],
            });
        }
        let initial = json!({
            "bar": {
                "id": "0bc5d13f-2cba-5d74-951f-3f233fe6c908",
                "k": "f",
                "t": "Bookmarks Bar",
                "a": 1,
                "c": [deep],
            },
            "other": {
                "id": "82b081ec-3dd3-529c-8475-ab6c344590dd",
                "k": "f",
                "t": "Other Bookmarks",
                "a": 1,
                "c": [],
            },
        });
        let flat = flat_from_engine(&initial, "").unwrap();

        let chrome = Arc::new(Mutex::new(flat));
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let apply_calls = Arc::new(AtomicUsize::new(0));

        let chrome_read = Arc::clone(&chrome);
        let tree_count = Arc::clone(&tree_calls);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                tree_count.fetch_add(1, Ordering::Relaxed);
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        let chrome_write = Arc::clone(&chrome);
        let apply_count = Arc::clone(&apply_calls);
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                apply_count.fetch_add(1, Ordering::Relaxed);
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();
        assert!(app.engine_bookmarks_read(""));
        assert_eq!(tree_calls.load(Ordering::Relaxed), 1);

        let bar = BookmarkId::new(roots_for("").0.as_str());
        app.dispatch_action(Action::AddBookmarkAt {
            profile: ProfileId::default_profile(),
            parent: Some(bar),
            index: None,
            title: "Echo Test".into(),
            url: "https://echo-test.example/".into(),
        })
        .unwrap();
        world.pump();
        assert_eq!(apply_calls.load(Ordering::Relaxed), 1);

        let echo = ardia_engine::ServiceEvent {
            topic: "bookmarks.changed".into(),
            profile: Some("/mock/Default".into()),
            off_the_record: false,
            payload: json!({ "profile": "/mock/Default" }),
        };
        app.engine_bookmarks_changed(&echo);
        world.pump();
        assert_eq!(tree_calls.load(Ordering::Relaxed), 2);
        assert_eq!(apply_calls.load(Ordering::Relaxed), 1);
        assert!(!app.bookmarks_need_push(&app.store().snapshot()));
    }

    #[test]
    fn off_main_thread_worker_handles_13200_bookmarks_without_blocking_main() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Context, Poll, Wake, Waker};

        struct FlagWake(std::sync::atomic::AtomicBool);
        impl Wake for FlagWake {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Release);
            }
        }

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let initial = synthetic_large_engine_tree(13_200);
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let apply_calls = Arc::new(AtomicUsize::new(0));

        let chrome_read = Arc::clone(&chrome);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        let chrome_write = Arc::clone(&chrome);
        let apply_count = Arc::clone(&apply_calls);
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                apply_count.fetch_add(1, Ordering::Relaxed);
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        let tasks: std::rc::Rc<std::cell::RefCell<Vec<crate::coordinator::LocalTask>>> =
            std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = std::rc::Rc::clone(&tasks);
        app.attach_spawner(move |task| sink.borrow_mut().push(task));
        assert!(app.has_spawner());

        let flag = Arc::new(FlagWake(std::sync::atomic::AtomicBool::new(false)));
        let waker = Waker::from(Arc::clone(&flag));
        let drain_until = |app: &AppCoordinator, ready: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                app.pump();
                let mut pending = std::mem::take(&mut *tasks.borrow_mut());
                let mut still = Vec::new();
                let mut cx = Context::from_waker(&waker);
                for mut task in pending.drain(..) {
                    if matches!(task.as_mut().poll(&mut cx), Poll::Pending) {
                        still.push(task);
                    }
                }
                tasks.borrow_mut().extend(still);
                let busy = app
                    .bridge
                    .lock()
                    .bookmark_sync
                    .engines
                    .get("")
                    .is_some_and(|e| e.busy || e.need_read || e.need_push);
                if !busy && ready() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            panic!("bookmark off-main-thread worker did not settle in time");
        };

        let main_tid = std::thread::current().id();
        app.bridge.lock().bookmark_sync.engines.clear();
        {
            let mut bridge = app.bridge.lock();
            bridge.bookmark_sync.prep_threads.clear();
            bridge.bookmark_sync.prep_count = 0;
        }
        drain_until(app, &|| app.engine_bookmarks_read(""));
        assert!(app.engine_bookmarks_read(""));

        let bar = BookmarkId::new(roots_for("").0.as_str());
        let added = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar),
                index: Some(0),
                title: "Off Main".into(),
                url: "https://off-main.example/".into(),
            })
            .unwrap()
            .bookmark
            .expect("id");
        drain_until(app, &|| chrome.lock().nodes.contains_key(added.as_str()));

        assert!(chrome.lock().nodes.contains_key(added.as_str()));
        assert_eq!(apply_calls.load(Ordering::Relaxed), 1);
        let (prep_threads, preps_before_idle) = {
            let bridge = app.bridge.lock();
            (
                bridge.bookmark_sync.prep_threads.clone(),
                bridge.bookmark_sync.prep_count,
            )
        };
        assert!(
            prep_threads.len() >= 2,
            "expected read and push prep to run off main, saw {}",
            prep_threads.len()
        );
        assert!(
            prep_threads.iter().all(|tid| *tid != main_tid),
            "every bookmark prep must run off the main thread"
        );

        for _ in 0..20 {
            app.push_engine_bookmarks();
        }
        for _ in 0..10 {
            let state = (*app.store().snapshot()).clone();
            app.store().replace(state);
            drain_until(app, &|| true);
        }
        assert_eq!(
            app.bridge.lock().bookmark_sync.prep_count,
            preps_before_idle,
            "idle push checks and unrelated state replacements must run zero bookmark preps"
        );
        assert_eq!(apply_calls.load(Ordering::Relaxed), 1);
    }

    fn manual_spawner(
        app: &AppCoordinator,
    ) -> (
        std::rc::Rc<std::cell::RefCell<Vec<crate::coordinator::LocalTask>>>,
        std::task::Waker,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::task::{Wake, Waker};

        struct FlagWake(AtomicBool);
        impl Wake for FlagWake {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Release);
            }
        }

        let tasks: std::rc::Rc<std::cell::RefCell<Vec<crate::coordinator::LocalTask>>> =
            std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = std::rc::Rc::clone(&tasks);
        app.attach_spawner(move |task| sink.borrow_mut().push(task));
        let flag = Arc::new(FlagWake(AtomicBool::new(false)));
        (tasks, Waker::from(flag))
    }

    fn poll_once(
        app: &AppCoordinator,
        tasks: &std::rc::Rc<std::cell::RefCell<Vec<crate::coordinator::LocalTask>>>,
        waker: &std::task::Waker,
    ) {
        use std::task::{Context, Poll};

        app.pump();
        let mut pending = std::mem::take(&mut *tasks.borrow_mut());
        let mut still = Vec::new();
        let mut cx = Context::from_waker(waker);
        for mut task in pending.drain(..) {
            if matches!(task.as_mut().poll(&mut cx), Poll::Pending) {
                still.push(task);
            }
        }
        tasks.borrow_mut().extend(still);
    }

    fn drain_manual(
        app: &AppCoordinator,
        engine: &str,
        tasks: &std::rc::Rc<std::cell::RefCell<Vec<crate::coordinator::LocalTask>>>,
        waker: &std::task::Waker,
        ready: &dyn Fn() -> bool,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            poll_once(app, tasks, waker);
            let busy = app
                .bridge
                .lock()
                .bookmark_sync
                .engines
                .get(engine)
                .is_some_and(|e| e.busy || e.need_read || e.need_push);
            if !busy && ready() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("manual bookmark test did not settle in time");
    }

    #[test]
    fn stale_read_retry_preserves_old_shadow_and_keeps_both_chrome_and_local_edits() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let a_id = bookmark_uuid_for("stale-read-a");
        let b_id = bookmark_uuid_for("stale-read-b");
        let (bar, other) = roots_for("");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": a_id, "k": "u", "t": "Old Title", "u": "https://a.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let tree_calls = Arc::new(AtomicUsize::new(0));

        let chrome_read = Arc::clone(&chrome);
        let tree_count = Arc::clone(&tree_calls);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                tree_count.fetch_add(1, Ordering::Relaxed);
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        let chrome_write = Arc::clone(&chrome);
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        let (tasks, waker) = manual_spawner(app);
        app.bridge.lock().bookmark_sync.engines.clear();
        drain_manual(app, "", &tasks, &waker, &|| app.engine_bookmarks_read(""));
        assert_eq!(tree_calls.load(Ordering::Relaxed), 1);

        {
            let mut guard = chrome.lock();
            *guard = apply_ops(
                &guard,
                &[json!({
                    "op": "add",
                    "id": b_id,
                    "k": "u",
                    "t": "Chrome Added B",
                    "u": "https://b.example/",
                    "a": 3,
                    "parent": "bar"
                })],
                "",
            );
        }
        let app_for_hook = Arc::clone(app);
        let a_for_hook = a_id.clone();
        app.bridge.lock().bookmark_sync.before_read_install = Some(Box::new(move || {
            app_for_hook
                .dispatch_action(Action::RenameBookmark {
                    profile: ProfileId::default_profile(),
                    id: BookmarkId::new(a_for_hook.as_str()),
                    title: "Renamed A".into(),
                })
                .unwrap();
        }));
        let changed = ardia_engine::ServiceEvent {
            topic: "bookmarks.changed".into(),
            profile: Some("/mock/Default".into()),
            off_the_record: false,
            payload: json!({ "profile": "/mock/Default" }),
        };
        app.engine_bookmarks_changed(&changed);

        drain_manual(app, "", &tasks, &waker, &|| {
            chrome
                .lock()
                .nodes
                .get(&a_id)
                .is_some_and(|n| n.title == "Renamed A")
                && chrome.lock().nodes.contains_key(&b_id)
        });

        assert!(
            tree_calls.load(Ordering::Relaxed) >= 3,
            "stale CAS must retry read"
        );
        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(matches!(
            stored.get(&a_id),
            Some(BookmarkNode::Url { title, .. }) if title == "Renamed A"
        ));
        assert!(stored.get(&b_id).is_some());
        let chrome_state = chrome.lock();
        assert_eq!(chrome_state.nodes[&a_id].title, "Renamed A");
        assert!(chrome_state.nodes.contains_key(&b_id));
    }

    #[test]
    fn first_read_heals_cached_legacy_bookmarks_without_resurrecting_deleted_uuids() {
        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let bar_id = BookmarkId::new(bar.as_str());
        let other_id = BookmarkId::new(other.as_str());
        let kept_uuid = bookmark_uuid_for("chrome-kept");
        let deleted_folder_uuid = bookmark_uuid_for("chrome-deleted-folder");
        let deleted_url_uuid = bookmark_uuid_for("chrome-deleted-url");

        let cached_nodes = vec![
            BookmarkNode::Folder {
                id: bar_id.clone(),
                parent_id: None,
                title: "Bookmarks Bar".into(),
                children: vec![
                    BookmarkId::new(kept_uuid.as_str()),
                    BookmarkId::new(deleted_folder_uuid.as_str()),
                    BookmarkId::new(deleted_url_uuid.as_str()),
                    BookmarkId::new("bf-legacy-folder"),
                    BookmarkId::new("bm-legacy-top"),
                ],
                added_at: 1,
                sync_key: None,
            },
            BookmarkNode::Folder {
                id: other_id.clone(),
                parent_id: None,
                title: "Other Bookmarks".into(),
                children: Vec::new(),
                added_at: 1,
                sync_key: None,
            },
            BookmarkNode::Url {
                id: BookmarkId::new(kept_uuid.as_str()),
                parent_id: bar_id.clone(),
                title: "Kept".into(),
                url: "https://kept.example/".into(),
                favicon: None,
                added_at: 2,
                sync_key: None,
            },
            BookmarkNode::Folder {
                id: BookmarkId::new(deleted_folder_uuid.as_str()),
                parent_id: Some(bar_id.clone()),
                title: "Deleted Folder".into(),
                children: vec![BookmarkId::new("bm-legacy-orphan")],
                added_at: 3,
                sync_key: None,
            },
            BookmarkNode::Url {
                id: BookmarkId::new("bm-legacy-orphan"),
                parent_id: BookmarkId::new(deleted_folder_uuid.as_str()),
                title: "Legacy Under Deleted".into(),
                url: "https://legacy-orphan.example/".into(),
                favicon: None,
                added_at: 4,
                sync_key: None,
            },
            BookmarkNode::Url {
                id: BookmarkId::new(deleted_url_uuid.as_str()),
                parent_id: bar_id.clone(),
                title: "Deleted UUID".into(),
                url: "https://deleted.example/".into(),
                favicon: None,
                added_at: 5,
                sync_key: None,
            },
            BookmarkNode::Folder {
                id: BookmarkId::new("bf-legacy-folder"),
                parent_id: Some(bar_id.clone()),
                title: "Legacy Folder".into(),
                children: vec![BookmarkId::new("bm-legacy-child")],
                added_at: 6,
                sync_key: None,
            },
            BookmarkNode::Url {
                id: BookmarkId::new("bm-legacy-child"),
                parent_id: BookmarkId::new("bf-legacy-folder"),
                title: "Legacy Child".into(),
                url: "https://legacy-child.example/".into(),
                favicon: None,
                added_at: 7,
                sync_key: None,
            },
            BookmarkNode::Url {
                id: BookmarkId::new("bm-legacy-top"),
                parent_id: bar_id,
                title: "Legacy Top".into(),
                url: "https://legacy-top.example/".into(),
                favicon: None,
                added_at: 8,
                sync_key: None,
            },
        ];
        let cached_tree = BookmarkTree::from_nodes("", cached_nodes, 9);
        let mut next = (*app.store().snapshot()).clone();
        Arc::make_mut(&mut next.bookmarks).insert("".into(), Arc::new(cached_tree));
        app.store().replace(next);

        let chrome_initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": kept_uuid, "k": "u", "t": "Kept", "u": "https://kept.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&chrome_initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        let healed_folder = bookmark_uuid_for("bf-legacy-folder");
        let healed_top = bookmark_uuid_for("bm-legacy-top");
        let healed_child = bookmark_uuid_for("bm-legacy-child");
        let healed_orphan = bookmark_uuid_for("bm-legacy-orphan");
        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(stored.get(&kept_uuid).is_some());
        assert!(stored.get(&deleted_folder_uuid).is_none());
        assert!(stored.get(&deleted_url_uuid).is_none());
        assert!(matches!(
            stored.get(&healed_folder),
            Some(BookmarkNode::Folder { sync_key: Some(k), .. }) if k == "bf-legacy-folder"
        ));
        assert!(matches!(
            stored.get(&healed_top),
            Some(BookmarkNode::Url { sync_key: Some(k), .. }) if k == "bm-legacy-top"
        ));
        assert!(matches!(
            stored.get(&healed_child),
            Some(BookmarkNode::Url { parent_id, sync_key: Some(k), .. })
                if parent_id.as_str() == healed_folder && k == "bm-legacy-child"
        ));
        assert!(matches!(
            stored.get(&healed_orphan),
            Some(BookmarkNode::Url { parent_id, sync_key: Some(k), .. })
                if parent_id == &other_id && k == "bm-legacy-orphan"
        ));
        let chrome_state = chrome.lock();
        assert!(chrome_state.nodes.contains_key(&healed_folder));
        assert!(chrome_state.nodes.contains_key(&healed_top));
        assert!(chrome_state.nodes.contains_key(&healed_child));
        assert!(chrome_state.nodes.contains_key(&healed_orphan));
        assert!(!chrome_state.nodes.contains_key(&deleted_folder_uuid));
        assert!(!chrome_state.nodes.contains_key(&deleted_url_uuid));
        assert!(!app.bookmarks_need_push(&app.store().snapshot()));
    }

    #[test]
    fn edit_during_final_failed_apply_is_not_paused_and_pushes() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicBool, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let fail_all = Arc::new(AtomicBool::new(false));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        let fail_flag = Arc::clone(&fail_all);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                if fail_flag.load(Ordering::Relaxed) {
                    return Ok(json!({ "applied": 0, "skipped": 1, "invalid": [] }));
                }
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        let (tasks, waker) = manual_spawner(app);
        app.bridge.lock().bookmark_sync.engines.clear();
        drain_manual(app, "", &tasks, &waker, &|| app.engine_bookmarks_read(""));

        fail_all.store(true, Ordering::Relaxed);
        world.engine.gate().hold_services(&["ac_bookmarks_apply"]);
        let bar_id = BookmarkId::new(bar.as_str());
        let id_a = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar_id.clone()),
                index: None,
                title: "A".into(),
                url: "https://a.example/".into(),
            })
            .unwrap()
            .bookmark
            .expect("a");

        for _ in 0..MAX_APPLY_RETRIES {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while world.engine.gate().held().is_empty() {
                assert!(std::time::Instant::now() < deadline);
                poll_once(app, &tasks, &waker);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            world.engine.gate().release_all();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while world.engine.gate().held().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            poll_once(app, &tasks, &waker);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        let id_b = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar_id),
                index: None,
                title: "B".into(),
                url: "https://b.example/".into(),
            })
            .unwrap()
            .bookmark
            .expect("b");
        fail_all.store(false, Ordering::Relaxed);
        world.engine.gate().stop_holding();
        world.engine.gate().release_all();

        drain_manual(app, "", &tasks, &waker, &|| {
            chrome.lock().nodes.contains_key(id_b.as_str())
        });
        let chrome_state = chrome.lock();
        assert!(chrome_state.nodes.contains_key(id_a.as_str()));
        assert!(chrome_state.nodes.contains_key(id_b.as_str()));
        assert!(!app.bookmarks_need_push(&app.store().snapshot()));
    }

    #[test]
    fn bookmarks_changed_after_retry_exhaustion_merges_unsaved_local_edits() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicBool, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let fail_all = Arc::new(AtomicBool::new(false));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        let fail_flag = Arc::clone(&fail_all);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                if fail_flag.load(Ordering::Relaxed) {
                    return Ok(json!({ "applied": 0, "skipped": 1, "invalid": [] }));
                }
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        fail_all.store(true, Ordering::Relaxed);
        let bar_id = BookmarkId::new(bar.as_str());
        let id_a = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar_id),
                index: None,
                title: "Unsaved Local".into(),
                url: "https://unsaved-local.example/".into(),
            })
            .unwrap()
            .bookmark
            .expect("a");
        for _ in 0..10 {
            world.pump();
        }
        assert!(
            app.bridge
                .lock()
                .bookmark_sync
                .engines
                .get("")
                .is_some_and(|e| e.paused_tree.is_some())
        );
        assert!(!app.bookmarks_need_push(&app.store().snapshot()));

        fail_all.store(false, Ordering::Relaxed);
        let id_c = bookmark_uuid_for("chrome-added-c");
        {
            let mut guard = chrome.lock();
            *guard = apply_ops(
                &guard,
                &[json!({
                    "op": "add",
                    "id": id_c,
                    "k": "u",
                    "t": "Chrome C",
                    "u": "https://chrome-c.example/",
                    "a": 5,
                    "parent": "bar"
                })],
                "",
            );
        }
        let changed = ardia_engine::ServiceEvent {
            topic: "bookmarks.changed".into(),
            profile: Some("/mock/Default".into()),
            off_the_record: false,
            payload: json!({ "profile": "/mock/Default" }),
        };
        app.engine_bookmarks_changed(&changed);
        world.pump();

        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(stored.get(id_a.as_str()).is_some());
        assert!(stored.get(&id_c).is_some());
        let chrome_state = chrome.lock();
        assert!(chrome_state.nodes.contains_key(id_a.as_str()));
        assert!(chrome_state.nodes.contains_key(&id_c));
    }

    #[test]
    fn deleting_profile_mid_read_or_mid_push_does_not_recreate_bookmarks_cache() {
        use ardia_state::actions::Action;

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let window = app.store().snapshot().window_order[0].clone();
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(json!({
                    "bar": { "id": "bar", "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                        { "id": bookmark_uuid_for("deleted-read-bm"), "k": "u", "t": "From Chrome", "u": "https://deleted-read.example/", "a": 2 }
                    ] },
                    "other": { "id": "other", "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
                }))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", |_, _| {
                Ok(json!({ "applied": 1, "skipped": 0, "invalid": [] }))
            });

        let (tasks, waker) = manual_spawner(app);
        drain_manual(app, "", &tasks, &waker, &|| app.engine_bookmarks_read(""));

        let work_read = app
            .dispatch_action(Action::CreateProfile {
                name: "DeleteMidRead".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .expect("work_read");
        let key_read = app.store().snapshot().engine_profile(&work_read);
        world.engine.gate().hold_services(&["ac_bookmarks_tree"]);
        app.dispatch_action(Action::SwitchProfile {
            window: window.clone(),
            profile: work_read.clone(),
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while world.engine.gate().held().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            poll_once(app, &tasks, &waker);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        app.dispatch_action(Action::DeleteProfile { profile: work_read })
            .unwrap();
        world.engine.gate().stop_holding();
        world.engine.gate().release_all();
        drain_manual(app, &key_read, &tasks, &waker, &|| true);
        assert!(app.store().snapshot().bookmarks.get(&key_read).is_none());
        assert!(
            !app.bridge
                .lock()
                .bookmark_sync
                .engines
                .contains_key(&key_read)
        );

        let work_push = app
            .dispatch_action(Action::CreateProfile {
                name: "DeleteMidPush".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .expect("work_push");
        let key_push = app.store().snapshot().engine_profile(&work_push);
        app.dispatch_action(Action::SwitchProfile {
            window,
            profile: work_push.clone(),
        })
        .unwrap();
        drain_manual(app, &key_push, &tasks, &waker, &|| {
            app.engine_bookmarks_read(&key_push)
        });

        world.engine.gate().hold_services(&["ac_bookmarks_apply"]);
        let bar_id = BookmarkId::new(roots_for(&key_push).0.as_str());
        app.dispatch_action(Action::AddBookmarkAt {
            profile: work_push.clone(),
            parent: Some(bar_id),
            index: None,
            title: "Mid Push".into(),
            url: "https://mid-push.example/".into(),
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while world.engine.gate().held().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            poll_once(app, &tasks, &waker);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        app.dispatch_action(Action::DeleteProfile { profile: work_push })
            .unwrap();
        world.engine.gate().stop_holding();
        world.engine.gate().release_all();
        drain_manual(app, &key_push, &tasks, &waker, &|| true);
        assert!(app.store().snapshot().bookmarks.get(&key_push).is_none());
        assert!(
            !app.bridge
                .lock()
                .bookmark_sync
                .engines
                .contains_key(&key_push)
        );
    }

    #[test]
    fn normalization_avoids_colliding_with_existing_chrome_uuid() {
        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let bar_id = BookmarkId::new(bar.as_str());
        let other_id = BookmarkId::new(other.as_str());
        let colliding_uuid = bookmark_uuid_for("bm-collide");

        let cached_nodes = vec![
            BookmarkNode::Folder {
                id: bar_id.clone(),
                parent_id: None,
                title: "Bookmarks Bar".into(),
                children: vec![BookmarkId::new("bm-collide")],
                added_at: 1,
                sync_key: None,
            },
            BookmarkNode::Folder {
                id: other_id,
                parent_id: None,
                title: "Other Bookmarks".into(),
                children: Vec::new(),
                added_at: 1,
                sync_key: None,
            },
            BookmarkNode::Url {
                id: BookmarkId::new("bm-collide"),
                parent_id: bar_id,
                title: "Local Legacy".into(),
                url: "https://local-legacy.example/".into(),
                favicon: None,
                added_at: 2,
                sync_key: None,
            },
        ];
        let mut next = (*app.store().snapshot()).clone();
        Arc::make_mut(&mut next.bookmarks).insert(
            "".into(),
            Arc::new(BookmarkTree::from_nodes("", cached_nodes, 3)),
        );
        app.store().replace(next);

        let chrome_initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": colliding_uuid, "k": "u", "t": "Chrome Native", "u": "https://chrome-native.example/", "a": 10 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&chrome_initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        let salted_uuid = bookmark_uuid_for("bm-collide#1");
        let chrome_state = chrome.lock();
        assert_eq!(chrome_state.nodes[&colliding_uuid].title, "Chrome Native");
        assert_eq!(
            chrome_state.nodes[&colliding_uuid].url.as_deref(),
            Some("https://chrome-native.example/")
        );
        assert_eq!(chrome_state.nodes[&salted_uuid].title, "Local Legacy");
        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(matches!(
            stored.get(&colliding_uuid),
            Some(BookmarkNode::Url { title, .. }) if title == "Chrome Native"
        ));
        assert!(matches!(
            stored.get(&salted_uuid),
            Some(BookmarkNode::Url { title, sync_key: Some(k), .. })
                if title == "Local Legacy" && k == "bm-collide"
        ));
    }

    #[test]
    fn apply_ops_continues_past_stale_op_and_partial_update_preserves_concurrent_url() {
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("batch-a");
        let id_b = bookmark_uuid_for("batch-b");
        let base_json = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "A", "u": "https://a-old.example/", "a": 2 },
                { "id": id_b, "k": "u", "t": "B", "u": "https://b.example/", "a": 3 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let base = flat_from_engine(&base_json, "").unwrap();

        let chrome_removed_a = apply_ops(&base, &[json!({ "op": "remove", "id": id_a })], "");
        let after_local_removed_both = apply_ops(
            &chrome_removed_a,
            &[
                json!({ "op": "remove", "id": id_a }),
                json!({ "op": "remove", "id": id_b }),
            ],
            "",
        );
        assert!(!after_local_removed_both.nodes.contains_key(&id_a));
        assert!(!after_local_removed_both.nodes.contains_key(&id_b));

        let mut local_renamed = base.clone();
        local_renamed.nodes.get_mut(&id_a).unwrap().title = "A Renamed".into();
        let rename_ops = bookmark_ops(&base, &local_renamed, "");
        assert_eq!(rename_ops.len(), 1);
        assert_eq!(rename_ops[0]["op"], json!("update"));
        assert_eq!(rename_ops[0]["t"], json!("A Renamed"));
        assert!(rename_ops[0].get("u").is_none());

        let mut chrome_url_changed = base;
        chrome_url_changed.nodes.get_mut(&id_a).unwrap().url =
            Some("https://a-chrome-new.example/".into());
        let merged = apply_ops(&chrome_url_changed, &rename_ops, "");
        assert_eq!(merged.nodes[&id_a].title, "A Renamed");
        assert_eq!(
            merged.nodes[&id_a].url.as_deref(),
            Some("https://a-chrome-new.example/")
        );
    }

    #[test]
    fn bookmarks_changed_during_initial_read_schedules_followup_read() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("init-a");
        let id_b = bookmark_uuid_for("init-b");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "A", "u": "https://a.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let chrome_read = Arc::clone(&chrome);
        let tree_count = Arc::clone(&tree_calls);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                tree_count.fetch_add(1, Ordering::Relaxed);
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });

        let (tasks, waker) = manual_spawner(app);
        app.bridge.lock().bookmark_sync.engines.clear();
        world.engine.gate().hold_services(&["ac_bookmarks_tree"]);
        app.load_engine_bookmarks();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while world.engine.gate().held().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            poll_once(app, &tasks, &waker);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(!app.engine_bookmarks_read(""));

        {
            let mut guard = chrome.lock();
            *guard = apply_ops(
                &guard,
                &[json!({
                    "op": "add",
                    "id": id_b,
                    "k": "u",
                    "t": "B",
                    "u": "https://b.example/",
                    "a": 3,
                    "parent": "bar"
                })],
                "",
            );
        }
        let changed = ardia_engine::ServiceEvent {
            topic: "bookmarks.changed".into(),
            profile: Some("/mock/Default".into()),
            off_the_record: false,
            payload: json!({ "profile": "/mock/Default" }),
        };
        app.engine_bookmarks_changed(&changed);

        world.engine.gate().stop_holding();
        world.engine.gate().release_all();
        drain_manual(app, "", &tasks, &waker, &|| {
            app.store()
                .snapshot()
                .bookmarks
                .get("")
                .is_some_and(|t| t.get(&id_b).is_some())
        });
        assert_eq!(tree_calls.load(Ordering::Relaxed), 2);
        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(stored.get(&id_a).is_some());
        assert!(stored.get(&id_b).is_some());
    }

    #[test]
    fn rejected_invalid_url_stays_in_store_excluded_from_shadow_and_pushes_when_fixed() {
        use ardia_state::actions::Action;

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        let bar_id = BookmarkId::new(bar.as_str());
        let bad_id = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar_id.clone()),
                index: None,
                title: "Bad".into(),
                url: "https://[bad".into(),
            })
            .unwrap()
            .bookmark
            .expect("bad");
        let good_id = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar_id),
                index: None,
                title: "Good".into(),
                url: "https://good.example/".into(),
            })
            .unwrap()
            .bookmark
            .expect("good");
        world.pump();

        assert!(chrome.lock().nodes.contains_key(good_id.as_str()));
        assert!(!chrome.lock().nodes.contains_key(bad_id.as_str()));
        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(stored.get(bad_id.as_str()).is_some());
        assert!(
            !app.bridge
                .lock()
                .bookmark_sync
                .engines
                .get("")
                .and_then(|e| e.shadow.as_ref())
                .unwrap()
                .nodes
                .contains_key(bad_id.as_str()),
            "shadow must never record a bookmark Chrome rejected"
        );
        assert!(!app.bookmarks_need_push(&app.store().snapshot()));

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: bad_id.clone(),
            title: None,
            url: Some("https://fixed.example/".into()),
        })
        .unwrap();
        world.pump();

        assert_eq!(
            chrome
                .lock()
                .nodes
                .get(bad_id.as_str())
                .and_then(|n| n.url.as_deref()),
            Some("https://fixed.example/")
        );
        assert!(
            app.bridge
                .lock()
                .bookmark_sync
                .engines
                .get("")
                .unwrap()
                .rejected_urls
                .is_empty()
        );
        assert!(!app.bookmarks_need_push(&app.store().snapshot()));
    }

    #[test]
    fn dropping_inflight_bookmark_task_clears_busy_via_guard() {
        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("guard-a");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "Guard A", "u": "https://guard-a.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| Ok(initial.clone()));

        let (tasks, waker) = manual_spawner(app);
        app.bridge.lock().bookmark_sync.engines.clear();
        world.engine.gate().hold_services(&["ac_bookmarks_tree"]);
        app.load_engine_bookmarks();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while world.engine.gate().held().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            poll_once(app, &tasks, &waker);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(
            app.bridge
                .lock()
                .bookmark_sync
                .engines
                .get("")
                .is_some_and(|e| e.busy)
        );

        tasks.borrow_mut().clear();
        assert!(
            app.bridge
                .lock()
                .bookmark_sync
                .engines
                .get("")
                .is_some_and(|e| !e.busy),
            "dropping an in-flight bookmark task must clear busy via BusyGuard"
        );

        world.engine.gate().stop_holding();
        world.engine.gate().release_all();
        let changed = ardia_engine::ServiceEvent {
            topic: "bookmarks.changed".into(),
            profile: Some("/mock/Default".into()),
            off_the_record: false,
            payload: json!({ "profile": "/mock/Default" }),
        };
        app.engine_bookmarks_changed(&changed);
        drain_manual(app, "", &tasks, &waker, &|| app.engine_bookmarks_read(""));
        assert!(
            app.store()
                .snapshot()
                .bookmarks
                .get("")
                .is_some_and(|t| t.get(&id_a).is_some())
        );
    }

    #[test]
    fn deep_tree_json_round_trip_and_decoder_recursion_error_quiesce() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let leaf_id = bookmark_uuid_for("json-deep-leaf");
        let mut nested = format!(
            r#"{{"id":"{leaf_id}","k":"u","t":"Leaf","u":"https://json-deep.example/","a":1}}"#
        );
        for d in (0..60).rev() {
            let fid = bookmark_uuid_for(&format!("json-deep-f-{d}"));
            nested = format!(r#"{{"id":"{fid}","k":"f","t":"D-{d}","a":1,"c":[{nested}]}}"#);
        }
        let raw_json = format!(
            r#"{{"bar":{{"id":"0bc5d13f-2cba-5d74-951f-3f233fe6c908","k":"f","t":"Bookmarks Bar","a":1,"c":[{nested}]}},"other":{{"id":"82b081ec-3dd3-529c-8475-ab6c344590dd","k":"f","t":"Other Bookmarks","a":1,"c":[]}}}}"#
        );
        let parsed: Value = serde_json::from_str(&raw_json).expect("depth 60 JSON parses");
        let flat = flat_from_engine(&parsed, "").expect("flat_from_engine parses depth 60");
        assert!(flat.nodes.contains_key(&leaf_id));
        for kids in flat.children.values() {
            for kid in kids {
                assert!(flat.nodes.contains_key(kid));
            }
        }

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let fail_recursion = Arc::new(AtomicBool::new(true));
        let fail_flag = Arc::clone(&fail_recursion);
        let ok_tree = parsed;
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                if fail_flag.load(Ordering::Relaxed) {
                    return Err(ardia_engine::EngineError::BadReply(
                        "recursion limit exceeded".into(),
                    ));
                }
                Ok(ok_tree.clone())
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();
        assert!(!app.engine_bookmarks_read(""));
        assert!(
            app.bridge
                .lock()
                .bookmark_sync
                .engines
                .get("")
                .is_some_and(|e| !e.busy && !e.need_read && !e.need_push)
        );

        fail_recursion.store(false, Ordering::Relaxed);
        let changed = ardia_engine::ServiceEvent {
            topic: "bookmarks.changed".into(),
            profile: Some("/mock/Default".into()),
            off_the_record: false,
            payload: json!({ "profile": "/mock/Default" }),
        };
        app.engine_bookmarks_changed(&changed);
        world.pump();
        assert!(app.engine_bookmarks_read(""));
        assert!(
            app.store()
                .snapshot()
                .bookmarks
                .get("")
                .is_some_and(|t| t.get(&leaf_id).is_some())
        );
    }

    #[test]
    fn failed_recovery_read_preserves_pending_push() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicBool, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let fail_tree = Arc::new(AtomicBool::new(false));
        let chrome_read = Arc::clone(&chrome);
        let fail_tree_flag = Arc::clone(&fail_tree);
        let chrome_write = Arc::clone(&chrome);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                if fail_tree_flag.load(Ordering::Relaxed) {
                    return Err(ardia_engine::EngineError::BadReply("transient".into()));
                }
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();
        assert!(app.engine_bookmarks_read(""));

        fail_tree.store(true, Ordering::Relaxed);
        let bar_id = BookmarkId::new(bar.as_str());
        let added = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar_id),
                index: None,
                title: "Kept Across Failed Read".into(),
                url: "https://kept-push.example/".into(),
            })
            .unwrap()
            .bookmark
            .expect("added");
        {
            let mut bridge = app.bridge.lock();
            let entry = bridge.bookmark_sync.engines.get_mut("").unwrap();
            entry.need_read = true;
            entry.need_push = true;
        }
        app.work_engine_bookmarks("");
        world.pump();

        assert!(
            chrome.lock().nodes.contains_key(added.as_str()),
            "a failed recovery read must restore need_push so the local edit still reaches Chrome"
        );
    }

    #[test]
    fn partial_apply_reconciles_newer_local_revert_without_overwriting() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_x = bookmark_uuid_for("partial-x");
        let id_y = bookmark_uuid_for("partial-y");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_x, "k": "u", "t": "Old", "u": "https://x.example/", "a": 2 },
                { "id": id_y, "k": "u", "t": "Old", "u": "https://y.example/", "a": 3 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let apply_calls = Arc::new(AtomicUsize::new(0));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        let apply_count = Arc::clone(&apply_calls);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let n = apply_count.fetch_add(1, Ordering::Relaxed);
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                if n == 0 && ops.len() >= 2 {
                    *guard = apply_ops(&guard, &ops[..1], "");
                    return Ok(json!({ "applied": 1, "skipped": ops.len() - 1, "invalid": [] }));
                }
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        let (tasks, waker) = manual_spawner(app);
        app.bridge.lock().bookmark_sync.engines.clear();
        drain_manual(app, "", &tasks, &waker, &|| app.engine_bookmarks_read(""));

        world.engine.gate().hold_services(&["ac_bookmarks_apply"]);
        app.dispatch_action(Action::RenameBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_x.as_str()),
            title: "New".into(),
        })
        .unwrap();
        app.dispatch_action(Action::RenameBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_y.as_str()),
            title: "New".into(),
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while world.engine.gate().held().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            poll_once(app, &tasks, &waker);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        app.dispatch_action(Action::RenameBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_x.as_str()),
            title: "Old".into(),
        })
        .unwrap();
        world.engine.gate().stop_holding();
        world.engine.gate().release_all();

        drain_manual(app, "", &tasks, &waker, &|| {
            let guard = chrome.lock();
            guard.nodes[&id_x].title == "Old" && guard.nodes[&id_y].title == "New"
        });
        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert_eq!(stored.get(&id_x).unwrap().title(), "Old");
        assert_eq!(stored.get(&id_y).unwrap().title(), "New");
        let chrome_state = chrome.lock();
        assert_eq!(chrome_state.nodes[&id_x].title, "Old");
        assert_eq!(chrome_state.nodes[&id_y].title, "New");
    }

    #[test]
    fn stale_profile_token_on_shared_engine_requeues_read_for_surviving_profile() {
        use ardia_state::actions::Action;

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let window = app.store().snapshot().window_order[0].clone();
        let shared_bm = bookmark_uuid_for("shared-surviving-bm");
        let shared_bm_reply = shared_bm.clone();
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(json!({
                    "bar": { "id": "bar", "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                        { "id": shared_bm_reply, "k": "u", "t": "Shared BM", "u": "https://shared.example/", "a": 2 }
                    ] },
                    "other": { "id": "other", "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
                }))
            });

        let (tasks, waker) = manual_spawner(app);
        drain_manual(app, "", &tasks, &waker, &|| app.engine_bookmarks_read(""));

        let prof_a = app
            .dispatch_action(Action::CreateProfile {
                name: "SharedA".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .expect("prof_a");
        let prof_b = app
            .dispatch_action(Action::CreateProfile {
                name: "SharedB".into(),
                color: None,
                icon: None,
            })
            .unwrap()
            .profile
            .expect("prof_b");
        app.dispatch_action(Action::ShareProfileData {
            profile: prof_b.clone(),
            with: prof_a.clone(),
        })
        .unwrap();
        let key = app.store().snapshot().engine_profile(&prof_a);
        assert_eq!(key, app.store().snapshot().engine_profile(&prof_b));

        world.engine.gate().hold_services(&["ac_bookmarks_tree"]);
        app.dispatch_action(Action::SwitchProfile {
            window: window.clone(),
            profile: prof_a.clone(),
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while world.engine.gate().held().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            poll_once(app, &tasks, &waker);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        app.dispatch_action(Action::SwitchProfile {
            window,
            profile: prof_b,
        })
        .unwrap();
        poll_once(app, &tasks, &waker);
        app.dispatch_action(Action::DeleteProfile { profile: prof_a })
            .unwrap();
        world.engine.gate().stop_holding();
        world.engine.gate().release_all();

        drain_manual(app, &key, &tasks, &waker, &|| {
            app.engine_bookmarks_read(&key)
        });
        let stored = app.store().snapshot().bookmarks.get(&key).unwrap().clone();
        assert!(stored.get(&shared_bm).is_some());
    }

    #[test]
    fn startup_rescues_persisted_unacknowledged_uuid_and_locally_invalid_legacy_url() {
        use ardia_state::actions::Action;

        let dir = tempfile::tempdir().unwrap();
        let data_dir = ardia_state::persistence::DataDir::new(dir.path());

        let (bar, other) = roots_for("");
        let bar_id = BookmarkId::new(bar.as_str());
        let other_id = BookmarkId::new(other.as_str());
        let kept_uuid = bookmark_uuid_for("startup-kept");
        let deleted_uuid = bookmark_uuid_for("startup-deleted");

        let mut cached = BookmarkTree::from_nodes(
            "",
            vec![
                BookmarkNode::Folder {
                    id: bar_id.clone(),
                    parent_id: None,
                    title: "Bookmarks Bar".into(),
                    children: vec![
                        BookmarkId::new(kept_uuid.as_str()),
                        BookmarkId::new(deleted_uuid.as_str()),
                        BookmarkId::new("bm-invalid-https-colon"),
                    ],
                    added_at: 1,
                    sync_key: None,
                },
                BookmarkNode::Folder {
                    id: other_id,
                    parent_id: None,
                    title: "Other Bookmarks".into(),
                    children: Vec::new(),
                    added_at: 1,
                    sync_key: None,
                },
                BookmarkNode::Url {
                    id: BookmarkId::new(kept_uuid.as_str()),
                    parent_id: bar_id.clone(),
                    title: "Kept".into(),
                    url: "https://kept.example/".into(),
                    favicon: None,
                    added_at: 2,
                    sync_key: None,
                },
                BookmarkNode::Url {
                    id: BookmarkId::new(deleted_uuid.as_str()),
                    parent_id: bar_id.clone(),
                    title: "Deleted".into(),
                    url: "https://deleted.example/".into(),
                    favicon: None,
                    added_at: 3,
                    sync_key: None,
                },
                BookmarkNode::Url {
                    id: BookmarkId::new("bm-invalid-https-colon"),
                    parent_id: bar_id.clone(),
                    title: "Bad Legacy URL".into(),
                    url: "https:".into(),
                    favicon: None,
                    added_at: 4,
                    sync_key: None,
                },
            ],
            5,
        );
        let unacked_uuid = cached
            .add_url(
                &ids(),
                &bar_id,
                None,
                "Unacked Local UUID",
                "https://unacked.example/",
                6,
            )
            .unwrap();
        assert!(is_bookmark_uuid(unacked_uuid.as_str()));
        assert!(cached.is_pending_engine(unacked_uuid.as_str()));

        let key = String::new();
        ardia_state::persistence::documents::save_bookmarks(&data_dir, [(&key, &cached)]).unwrap();
        let reloaded = ardia_state::persistence::documents::load_bookmarks(&data_dir, 10);
        let loaded_tree = reloaded.get("").unwrap().clone();
        assert!(loaded_tree.is_pending_engine(unacked_uuid.as_str()));
        assert!(!loaded_tree.is_pending_engine(&deleted_uuid));

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let mut next = (*app.store().snapshot()).clone();
        Arc::make_mut(&mut next.bookmarks).insert("".into(), Arc::new(loaded_tree));
        app.store().replace(next);

        let chrome_initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": kept_uuid, "k": "u", "t": "Kept", "u": "https://kept.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&chrome_initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        let bad_healed = bookmark_uuid_for("bm-invalid-https-colon");
        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(stored.get(&kept_uuid).is_some());
        assert!(stored.get(&deleted_uuid).is_none());
        assert!(stored.get(unacked_uuid.as_str()).is_some());
        assert!(!stored.is_pending_engine(unacked_uuid.as_str()));
        assert!(matches!(
            stored.get(&bad_healed),
            Some(BookmarkNode::Url { url, sync_key: Some(k), .. })
                if url == "https:" && k == "bm-invalid-https-colon"
        ));
        assert!(stored.is_pending_engine(&bad_healed));

        assert!(chrome.lock().nodes.contains_key(unacked_uuid.as_str()));
        assert!(!chrome.lock().nodes.contains_key(&deleted_uuid));
        assert!(!chrome.lock().nodes.contains_key(&bad_healed));
        assert!(!app.bookmarks_need_push(&app.store().snapshot()));

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(bad_healed.as_str()),
            title: None,
            url: Some("https://fixed-legacy.example/".into()),
        })
        .unwrap();
        world.pump();

        assert_eq!(
            chrome
                .lock()
                .nodes
                .get(&bad_healed)
                .and_then(|n| n.url.as_deref()),
            Some("https://fixed-legacy.example/")
        );
        assert!(
            !app.store()
                .snapshot()
                .bookmarks
                .get("")
                .unwrap()
                .is_pending_engine(&bad_healed)
        );
    }

    #[test]
    fn rejected_addition_preserves_sibling_order_in_both_chrome_and_store() {
        use ardia_state::actions::Action;

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("order-a");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "A", "u": "https://a.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        let bar_id = BookmarkId::new(bar.as_str());
        let bad_id = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar_id.clone()),
                index: Some(0),
                title: "Bad".into(),
                url: "https://chrome-rejected.invalid/".into(),
            })
            .unwrap()
            .bookmark
            .expect("bad");
        world.pump();
        assert!(!chrome.lock().nodes.contains_key(bad_id.as_str()));

        let b_id = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar_id),
                index: Some(1),
                title: "B".into(),
                url: "https://b.example/".into(),
            })
            .unwrap()
            .bookmark
            .expect("b");
        world.pump();

        let chrome_bar = chrome.lock().children[&bar].clone();
        assert_eq!(chrome_bar, vec![b_id.as_str().to_owned(), id_a.clone()]);
        let stored_bar: Vec<String> = app
            .store()
            .snapshot()
            .bookmarks
            .get("")
            .unwrap()
            .children(bar.as_str())
            .iter()
            .map(|id| id.as_str().to_owned())
            .collect();
        assert_eq!(
            stored_bar,
            vec![bad_id.as_str().to_owned(), b_id.as_str().to_owned(), id_a]
        );
        assert!(!app.bookmarks_need_push(&app.store().snapshot()));
    }

    #[test]
    fn failed_recovery_read_retries_within_budget_and_recovers() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let apply_calls = Arc::new(AtomicUsize::new(0));
        let chrome_read = Arc::clone(&chrome);
        let tree_count = Arc::clone(&tree_calls);
        let chrome_write = Arc::clone(&chrome);
        let apply_count = Arc::clone(&apply_calls);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                let n = tree_count.fetch_add(1, Ordering::Relaxed);
                if n == 1 {
                    return Err(ardia_engine::EngineError::BadReply(
                        "transient recovery read error".into(),
                    ));
                }
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let n = apply_count.fetch_add(1, Ordering::Relaxed);
                if n == 0 {
                    return Ok(json!({ "applied": 0, "skipped": 1, "invalid": [] }));
                }
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();
        assert!(app.engine_bookmarks_read(""));

        let bar_id = BookmarkId::new(bar.as_str());
        let added = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar_id.clone()),
                index: None,
                title: "Recovered After Read Error".into(),
                url: "https://recovered-read.example/".into(),
            })
            .unwrap()
            .bookmark
            .expect("added");
        world.pump();

        assert!(
            chrome.lock().nodes.contains_key(added.as_str()),
            "recovery read failure must retry within budget and push the edit"
        );
        assert_eq!(tree_calls.load(Ordering::Relaxed), 3);

        app.bridge.lock().bookmark_sync.fail_next_offload = true;
        let second = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar_id),
                index: None,
                title: "Recovered After Dropped Prep".into(),
                url: "https://recovered-prep.example/".into(),
            })
            .unwrap()
            .bookmark
            .expect("second");
        world.pump();
        assert!(
            chrome.lock().nodes.contains_key(second.as_str()),
            "dropped offload prep must retry within budget and push the edit"
        );
    }

    #[test]
    fn legacy_rescue_matches_existing_chrome_sync_key_without_duplicating() {
        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let bar_id = BookmarkId::new(bar.as_str());
        let other_id = BookmarkId::new(other.as_str());
        let existing_bm_uuid = bookmark_uuid_for("bm-already-in-chrome");
        let existing_folder_uuid = bookmark_uuid_for("bf-already-in-chrome");

        let cached_nodes = vec![
            BookmarkNode::Folder {
                id: bar_id.clone(),
                parent_id: None,
                title: "Bookmarks Bar".into(),
                children: vec![
                    BookmarkId::new("bm-already-in-chrome"),
                    BookmarkId::new("bf-already-in-chrome"),
                ],
                added_at: 1,
                sync_key: None,
            },
            BookmarkNode::Folder {
                id: other_id,
                parent_id: None,
                title: "Other Bookmarks".into(),
                children: Vec::new(),
                added_at: 1,
                sync_key: None,
            },
            BookmarkNode::Url {
                id: BookmarkId::new("bm-already-in-chrome"),
                parent_id: bar_id.clone(),
                title: "Already Synced".into(),
                url: "https://already-synced.example/".into(),
                favicon: None,
                added_at: 2,
                sync_key: None,
            },
            BookmarkNode::Folder {
                id: BookmarkId::new("bf-already-in-chrome"),
                parent_id: Some(bar_id),
                title: "Existing Folder".into(),
                children: vec![BookmarkId::new("bm-new-child")],
                added_at: 3,
                sync_key: None,
            },
            BookmarkNode::Url {
                id: BookmarkId::new("bm-new-child"),
                parent_id: BookmarkId::new("bf-already-in-chrome"),
                title: "New Child".into(),
                url: "https://new-child.example/".into(),
                favicon: None,
                added_at: 4,
                sync_key: None,
            },
        ];
        let mut next = (*app.store().snapshot()).clone();
        Arc::make_mut(&mut next.bookmarks).insert(
            "".into(),
            Arc::new(BookmarkTree::from_nodes("", cached_nodes, 5)),
        );
        app.store().replace(next);

        let chrome_initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": existing_bm_uuid, "k": "u", "t": "Already Synced", "u": "https://already-synced.example/", "a": 2, "key": "bm-already-in-chrome" },
                { "id": existing_folder_uuid, "k": "f", "t": "Existing Folder", "a": 3, "key": "bf-already-in-chrome", "c": [] }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&chrome_initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        let new_child_uuid = bookmark_uuid_for("bm-new-child");
        let chrome_state = chrome.lock();
        assert_eq!(chrome_state.children[&bar].len(), 2);
        assert!(chrome_state.nodes.contains_key(&existing_bm_uuid));
        assert!(
            !chrome_state
                .nodes
                .contains_key(&bookmark_uuid_for("bm-already-in-chrome#1"))
        );
        assert_eq!(
            chrome_state.children[&existing_folder_uuid],
            vec![new_child_uuid.clone()]
        );
        assert!(chrome_state.nodes.contains_key(&new_child_uuid));
    }

    #[test]
    fn invalid_url_update_is_not_recorded_as_synced_and_survives_subsequent_read() {
        use ardia_state::actions::Action;

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("update-invalid-a");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "Old Title", "u": "https://valid-old.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: Some("Renamed With Bad URL".into()),
            url: Some("https://[bad".into()),
        })
        .unwrap();
        world.pump();

        assert_eq!(chrome.lock().nodes[&id_a].title, "Renamed With Bad URL");
        assert_eq!(
            chrome.lock().nodes[&id_a].url.as_deref(),
            Some("https://valid-old.example/")
        );
        {
            let bridge = app.bridge.lock();
            let entry = bridge.bookmark_sync.engines.get("").unwrap();
            assert_eq!(
                entry.shadow.as_ref().unwrap().nodes[&id_a].url.as_deref(),
                Some("https://valid-old.example/")
            );
            assert_eq!(
                entry.rejected_urls.get(&id_a).map(|r| r.desired.as_str()),
                Some("https://[bad")
            );
        }

        let changed = ardia_engine::ServiceEvent {
            topic: "bookmarks.changed".into(),
            profile: Some("/mock/Default".into()),
            off_the_record: false,
            payload: json!({ "profile": "/mock/Default" }),
        };
        app.engine_bookmarks_changed(&changed);
        world.pump();

        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(matches!(
            stored.get(&id_a),
            Some(BookmarkNode::Url { title, url, .. })
                if title == "Renamed With Bad URL" && url == "https://[bad"
        ));
        assert!(!app.bookmarks_need_push(&app.store().snapshot()));

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://valid-fixed.example/".into()),
        })
        .unwrap();
        world.pump();

        assert_eq!(
            chrome.lock().nodes[&id_a].url.as_deref(),
            Some("https://valid-fixed.example/")
        );
        assert!(
            app.bridge
                .lock()
                .bookmark_sync
                .engines
                .get("")
                .unwrap()
                .rejected_urls
                .is_empty()
        );
    }

    #[test]
    fn edit_after_paused_pending_attempt_reads_chrome_before_pushing() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let fail_apply = Arc::new(AtomicBool::new(true));
        let event_log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let tree_calls = Arc::new(AtomicUsize::new(0));

        let chrome_read = Arc::clone(&chrome);
        let log_read = Arc::clone(&event_log);
        let tree_count = Arc::clone(&tree_calls);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                tree_count.fetch_add(1, Ordering::Relaxed);
                log_read.lock().push("tree");
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        let chrome_write = Arc::clone(&chrome);
        let fail_flag = Arc::clone(&fail_apply);
        let log_write = Arc::clone(&event_log);
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                log_write.lock().push("apply");
                if fail_flag.load(Ordering::Relaxed) {
                    return Ok(json!({ "applied": 0, "skipped": 1, "invalid": [] }));
                }
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        let bar_id = BookmarkId::new(bar.as_str());
        let first = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar_id.clone()),
                index: None,
                title: "First".into(),
                url: "https://first.example/".into(),
            })
            .unwrap()
            .bookmark
            .expect("first");
        world.pump();

        {
            let bridge = app.bridge.lock();
            let entry = bridge.bookmark_sync.engines.get("").unwrap();
            assert!(entry.paused_tree.is_some());
            assert!(entry.pending_attempt.is_some());
        }

        event_log.lock().clear();
        fail_apply.store(false, Ordering::Relaxed);
        let second = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar_id),
                index: None,
                title: "Second".into(),
                url: "https://second.example/".into(),
            })
            .unwrap()
            .bookmark
            .expect("second");
        world.pump();

        let log = event_log.lock().clone();
        assert_eq!(log.first().copied(), Some("tree"));
        assert!(chrome.lock().nodes.contains_key(first.as_str()));
        assert!(chrome.lock().nodes.contains_key(second.as_str()));
        assert!(
            app.bridge
                .lock()
                .bookmark_sync
                .engines
                .get("")
                .unwrap()
                .pending_attempt
                .is_none()
        );
    }

    #[test]
    fn bookmark_ops_updates_legacy_sync_keys_without_recreating_nodes() {
        let (bar, other) = roots_for("");
        let reused_id = bookmark_uuid_for("legacy-key");
        let salted_id = bookmark_uuid_for("legacy-key#1");
        let folder_id = bookmark_uuid_for("folder-key");
        let kept_child_id = bookmark_uuid_for("kept-child");
        let dropped_child_id = bookmark_uuid_for("dropped-child");

        let from = flat_from_engine(
            &json!({
                "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                    { "id": reused_id, "k": "u", "t": "Old Legacy", "u": "https://old.example/", "a": 2, "key": "legacy-key" },
                    { "id": folder_id, "k": "f", "t": "Folder", "a": 3, "key": "folder-old", "c": [
                        { "id": kept_child_id, "k": "u", "t": "Kept", "u": "https://kept.example/", "a": 4 },
                        { "id": dropped_child_id, "k": "u", "t": "Dropped", "u": "https://dropped.example/", "a": 5 }
                    ] }
                ] },
                "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
            }),
            "",
        )
        .unwrap();
        let to = flat_from_engine(
            &json!({
                "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                    { "id": reused_id, "k": "u", "t": "Native UUID Now", "u": "https://native.example/", "a": 6 },
                    { "id": salted_id, "k": "u", "t": "New Legacy", "u": "https://new-legacy.example/", "a": 7, "key": "legacy-key" },
                    { "id": folder_id, "k": "f", "t": "Folder", "a": 3, "key": "folder-new", "c": [
                        { "id": kept_child_id, "k": "u", "t": "Kept", "u": "https://kept.example/", "a": 4 }
                    ] }
                ] },
                "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
            }),
            "",
        )
        .unwrap();

        let ops = bookmark_ops(&from, &to, "");
        assert!(ops.contains(&json!({
            "op": "update", "id": reused_id, "t": "Native UUID Now",
            "u": "https://native.example/", "key": null
        })));
        assert!(ops.contains(&json!({
            "op": "update", "id": folder_id, "key": "folder-new"
        })));
        assert!(
            !ops.iter()
                .any(|op| op["op"] == "remove" && op["id"] == folder_id),
            "existing folder with different sync key must never be removed and recreated"
        );
        assert!(
            !ops.iter()
                .any(|op| op["op"] == "remove" && op["id"] == reused_id),
            "existing URL with different sync key must be updated in place rather than removed"
        );
        assert!(
            ops.iter()
                .any(|op| op["op"] == "remove" && op["id"] == dropped_child_id),
            "dropped child under existing folder must be removed individually"
        );
        let mut simulated = from;
        let reply = strict_chrome_apply(&mut simulated, &ops, "");
        assert_eq!(reply["skipped"], 0);
        assert_eq!(reply["invalid"], json!([]));
        assert_eq!(simulated.nodes[&reused_id].key, None);
        assert_eq!(
            simulated.nodes[&reused_id].url.as_deref(),
            Some("https://native.example/")
        );
        assert_eq!(
            simulated.nodes[&salted_id].key.as_deref(),
            Some("legacy-key")
        );
        assert_eq!(
            simulated.nodes[&folder_id].key.as_deref(),
            Some("folder-new")
        );
        assert_eq!(simulated.children[&folder_id], vec![kept_child_id]);
        assert!(!simulated.nodes.contains_key(&dropped_child_id));
    }

    #[test]
    fn bookmark_key_updates_round_trip_in_place_and_rebuild_stale_cache() {
        let (bar, other) = roots_for("");
        let folder = bookmark_uuid_for("key-round-trip-folder");
        let child = bookmark_uuid_for("key-round-trip-child");
        let original = flat_from_engine(
            &json!({
                "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                    { "id": folder, "k": "f", "t": "Folder", "a": 2, "c": [
                        { "id": child, "k": "u", "t": "Child", "u": "https://child.example/", "a": 3 }
                    ] }
                ] },
                "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
            }),
            "",
        ).unwrap();
        let mut live = original.clone();
        for key in [Some("first"), Some("second"), None] {
            let stale = tree_from_flat(&live, "", None, 10);
            let mut desired = live.clone();
            for id in [&folder, &child] {
                desired.nodes.get_mut(id).unwrap().key = key.map(str::to_owned);
            }
            let ops = bookmark_ops(&live, &desired, "");
            assert_eq!(
                ops,
                vec![
                    json!({ "op": "update", "id": folder, "key": key }),
                    json!({ "op": "update", "id": child, "key": key }),
                ]
            );
            let current = Arc::new(
                tree_from_flat(&desired, "", None, 11)
                    .with_pending_engine_keys([&folder, &child].into_iter().map(BookmarkId::new)),
            );
            let ReadWork::Apply { to_send, .. } = prepare_read_work(ReadInputs {
                engine: String::new(),
                answer: engine_tree_from_flat(&live, ""),
                shadow: None,
                pending_attempt: None,
                shown_tree: Some(Arc::clone(&current)),
                synced_tree: None,
                current_tree: Some(current),
                rejected_urls: HashMap::new(),
                verify_url_updates: HashMap::new(),
                unconfirmed_keys: HashMap::new(),
                now: 12,
            })
            .expect("recover pending key updates") else {
                panic!("expected ReadWork::Apply");
            };
            assert_eq!(to_send, ops);
            let reply = strict_chrome_apply(&mut live, &ops, "");
            assert_eq!(reply, json!({ "applied": 2, "skipped": 0, "invalid": [] }));
            assert_eq!(live, desired);
            let fetched = flat_from_engine(&engine_tree_from_flat(&live, ""), "").unwrap();
            for prior in [None, Some(&stale)] {
                let rebuilt = tree_from_flat(&fetched, "", prior, 20);
                assert_eq!(node_sync_key(rebuilt.get(&folder).unwrap()), key);
                assert_eq!(node_sync_key(rebuilt.get(&child).unwrap()), key);
                assert_eq!(rebuilt.children(&folder), &[BookmarkId::new(&child)]);
                assert_eq!(rebuilt.get(&child).unwrap().title(), "Child");
            }
        }
        assert_eq!(live, original);
    }

    #[test]
    fn cold_start_recovers_child_rename_when_synced_folder_only_changes_key() {
        use crate::sync_engine::adapters::bookmarks::applied_tree;

        let (bar, other) = roots_for("");
        let legacy = "bf-key-change-with-child-rename";
        let folder = bookmark_uuid_for(legacy);
        let renamed = bookmark_uuid_for("synced-renamed-child");
        let untouched = bookmark_uuid_for("synced-untouched-child");
        let answer = |untouched_title| {
            json!({
                "bar": { "id": bar, "k": "f", "c": [
                    { "id": folder, "k": "f", "t": "Folder", "key": legacy, "c": [
                        { "id": renamed, "k": "u", "t": "Old title", "u": "https://renamed.example/" },
                        { "id": untouched, "k": "u", "t": untouched_title, "u": "https://untouched.example/" }
                    ] }
                ] },
                "other": { "id": other, "k": "f", "c": [] }
            })
        };
        let original = flat_from_engine(&answer("Original sibling"), "").unwrap();
        let original = tree_from_flat(&original, "", None, 10);
        let updates = [
            (format!("bm:{folder}"), json!({ "k": "f", "p": "bar", "t": "Folder", "a": 0, "pos": "V" })),
            (format!("bm:{renamed}"), json!({ "k": "u", "p": folder, "t": "Synced title", "u": "https://renamed.example/", "a": 0, "pos": "V" })),
            (format!("bm:{untouched}"), json!({ "k": "u", "p": folder, "t": "Original sibling", "u": "https://untouched.example/", "a": 0, "pos": "W" })),
        ].into_iter().collect();
        let synced = applied_tree(&original, &updates, 20).unwrap();
        assert_eq!(synced.get(&renamed).unwrap().title(), "Synced title");
        assert!(synced.pending_engine_keys().contains(folder.as_str()));
        assert!(!synced.is_pending_engine(&folder));
        let scratch = tempfile::tempdir().unwrap();
        let data = ardia_state::persistence::DataDir::new(scratch.path());
        let profile = String::new();
        ardia_state::persistence::documents::save_bookmarks(&data, [(&profile, &synced)]).unwrap();
        let cached = Arc::new(
            ardia_state::persistence::documents::load_bookmarks(&data, 30)[&profile].clone(),
        );
        let ReadWork::Apply {
            next_tree, to_send, ..
        } = prepare_read_work(ReadInputs {
            engine: profile,
            answer: answer("New Chromium sibling"),
            shadow: None,
            pending_attempt: None,
            shown_tree: Some(Arc::clone(&cached)),
            synced_tree: None,
            current_tree: Some(cached),
            rejected_urls: HashMap::new(),
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 31,
        })
        .unwrap()
        else {
            panic!("expected cold-start bookmark recovery");
        };
        assert_eq!(
            to_send,
            vec![
                json!({ "op": "update", "id": folder, "key": null }),
                json!({ "op": "update", "id": renamed, "t": "Synced title" }),
            ]
        );
        assert_eq!(next_tree.get(&renamed).unwrap().title(), "Synced title");
        assert_eq!(
            next_tree.get(&untouched).unwrap().title(),
            "New Chromium sibling"
        );
    }

    #[test]
    fn bookmark_recovery_keeps_new_legacy_key_with_or_without_chromium_node() {
        use crate::sync_engine::adapters::bookmarks::applied_tree;

        let profile = String::new();
        let (bar, other) = roots_for(&profile);
        let legacy = "bm-new-legacy-key";
        let id = bookmark_uuid_for(legacy);
        let visible = [(
            format!("bm:{legacy}"),
            json!({ "k": "u", "p": "bar", "t": "Bookmark", "u": "https://example.com/", "a": 1, "pos": "V" }),
        )]
        .into_iter()
        .collect();
        let original = BookmarkTree::new(&profile, 0);
        let synced = applied_tree(&original, &visible, 1).unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let data = ardia_state::persistence::DataDir::new(scratch.path());
        ardia_state::persistence::documents::save_bookmarks(&data, [(&profile, &synced)]).unwrap();
        let cached = Arc::new(
            ardia_state::persistence::documents::load_bookmarks(&data, 2)[&profile].clone(),
        );
        for (children, expected_op) in [
            (vec![], "add"),
            (
                vec![
                    json!({ "id": id, "k": "u", "t": "Bookmark", "u": "https://example.com/", "a": 1, "key": "chromium-key" }),
                ],
                "update",
            ),
        ] {
            let answer = json!({
                "bar": { "id": bar, "k": "f", "c": children },
                "other": { "id": other, "k": "f", "c": [] }
            });
            let ReadWork::Apply {
                next_tree, to_send, ..
            } = prepare_read_work(ReadInputs {
                engine: profile.clone(),
                answer,
                shadow: None,
                pending_attempt: None,
                shown_tree: Some(Arc::clone(&cached)),
                synced_tree: None,
                current_tree: Some(Arc::clone(&cached)),
                rejected_urls: HashMap::new(),
                verify_url_updates: HashMap::new(),
                unconfirmed_keys: HashMap::new(),
                now: 3,
            })
            .unwrap()
            else {
                panic!("expected cold-start bookmark recovery");
            };
            assert_eq!(node_sync_key(next_tree.get(&id).unwrap()), Some(legacy));
            assert_eq!(to_send.len(), 1, "{to_send:?}");
            assert_eq!(to_send[0]["op"], expected_op);
            assert_eq!(to_send[0]["id"], id);
            assert_eq!(to_send[0]["key"], legacy);
        }
        assert!(cached.pending_engine_keys().contains(id.as_str()));
    }

    #[test]
    fn cold_start_pushes_persisted_bookmark_keys_without_replaying_old_content() {
        let (bar, other) = roots_for("");
        let url = bookmark_uuid_for("cold-key-url");
        let folder = bookmark_uuid_for("cold-key-folder");
        let answer = json!({
            "bar": { "id": bar, "k": "f", "c": [
                { "id": folder, "k": "f", "t": "Chromium folder", "key": "legacy-folder", "c": [] },
                { "id": url, "k": "u", "t": "Chromium title", "u": "https://chromium.example/", "key": "legacy-url" }
            ] },
            "other": { "id": other, "k": "f", "c": [] }
        });
        let mut local = flat_from_engine(&answer, "").unwrap();
        local.nodes.get_mut(&folder).unwrap().key = Some("persisted-folder".into());
        let leaf = local.nodes.get_mut(&url).unwrap();
        leaf.key = None;
        leaf.title = "Cached title".into();
        leaf.url = Some("https://cached.example/".into());
        let clean = tree_from_flat(&local, "", None, 10);
        let temp = tempfile::tempdir().unwrap();
        let data = ardia_state::persistence::DataDir::new(temp.path());
        let profile = String::new();
        let pending = clean
            .clone()
            .with_pending_engine_keys([&folder, &url].into_iter().map(BookmarkId::new));
        ardia_state::persistence::documents::save_bookmarks(&data, [(&profile, &pending)]).unwrap();
        let loaded = ardia_state::persistence::documents::load_bookmarks(&data, 11);
        let current = Arc::new(loaded[&profile].clone());
        assert!(current.pending_engine().is_empty());
        assert_eq!(current.pending_engine_keys(), pending.pending_engine_keys());
        for clean in [clean.clone(), {
            let mut title_pending = clean;
            title_pending.mark_pending_engine(BookmarkId::new(&url));
            title_pending
        }] {
            let clean = Arc::new(clean);
            let ReadWork::Apply {
                next_tree, to_send, ..
            } = prepare_read_work(ReadInputs {
                engine: String::new(),
                answer: answer.clone(),
                shadow: None,
                pending_attempt: None,
                shown_tree: Some(Arc::clone(&clean)),
                synced_tree: None,
                current_tree: Some(clean),
                rejected_urls: HashMap::new(),
                verify_url_updates: HashMap::new(),
                unconfirmed_keys: HashMap::new(),
                now: 20,
            })
            .unwrap()
            else {
                panic!("expected cache reconciliation");
            };
            assert!(to_send.iter().all(|op| op.get("key").is_none()));
            assert_eq!(
                node_sync_key(next_tree.get(&url).unwrap()),
                Some("legacy-url")
            );
            assert_eq!(
                node_sync_key(next_tree.get(&folder).unwrap()),
                Some("legacy-folder")
            );
        }
        let ReadWork::Apply {
            next_tree, to_send, ..
        } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer,
            shadow: None,
            pending_attempt: None,
            shown_tree: Some(Arc::clone(&current)),
            synced_tree: None,
            current_tree: Some(current),
            rejected_urls: HashMap::new(),
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 20,
        })
        .unwrap()
        else {
            panic!("expected cold-start recovery");
        };
        assert_eq!(
            to_send,
            vec![
                json!({ "op": "update", "id": folder, "key": "persisted-folder" }),
                json!({ "op": "update", "id": url, "key": null }),
            ]
        );
        assert!(
            matches!(next_tree.get(&url), Some(BookmarkNode::Url { title, url, sync_key: None, .. })
            if title == "Chromium title" && url == "https://chromium.example/")
        );
    }

    #[test]
    fn key_verification_preserves_ignored_updates_and_quiesces_until_chromium_confirms() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id = bookmark_uuid_for("ignored-key-write");
        let answer = json!({
            "bar": { "id": bar, "k": "f", "c": [
                { "id": id, "k": "u", "t": "Leaf", "u": "https://leaf.example/", "key": "legacy" }
            ] },
            "other": { "id": other, "k": "f", "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&answer, "").unwrap()));
        let engine_read = Arc::clone(&chrome);
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&engine_read.lock(), ""))
            });
        let capable = Arc::new(AtomicBool::new(false));
        let writes = Arc::new(AtomicUsize::new(0));
        let engine_write = Arc::clone(&chrome);
        let engine_capable = Arc::clone(&capable);
        let write_count = Arc::clone(&writes);
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                write_count.fetch_add(1, Ordering::Relaxed);
                let mut ops = args["ops"].as_array().unwrap().clone();
                if !engine_capable.load(Ordering::Relaxed) {
                    for op in &mut ops {
                        op.as_object_mut().unwrap().remove("key");
                    }
                }
                Ok(strict_chrome_apply(&mut engine_write.lock(), &ops, ""))
            });
        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();
        let change = |key: Option<&str>| {
            let mut state = (*app.store().snapshot()).clone();
            let mut local = flat_from_tree(&state.bookmarks[""]);
            local.nodes.get_mut(&id).unwrap().key = key.map(str::to_owned);
            Arc::make_mut(&mut state.bookmarks).insert(
                "".into(),
                Arc::new(tree_from_flat_with_pending(
                    &local,
                    "",
                    None,
                    HashSet::from([BookmarkId::new(&id)]),
                    10,
                )),
            );
            app.store().replace(state);
            app.push_engine_bookmarks();
            world.pump();
        };
        let read = || {
            app.read_engine_bookmarks("");
            world.pump();
            app.store().snapshot().bookmarks[""].clone()
        };
        change(None);
        for _ in 0..3 {
            let local = read();
            assert_eq!(node_sync_key(local.get(&id).unwrap()), None);
            assert!(!local.is_pending_engine(&id));
            assert_eq!(chrome.lock().nodes[&id].key.as_deref(), Some("legacy"));
            assert_eq!(writes.load(Ordering::Relaxed), 1);
        }
        let cached = read();
        let new_url = "https://new-chromium.example/";
        let answer = {
            let mut chrome = chrome.lock();
            let node = chrome.nodes.get_mut(&id).unwrap();
            node.url = Some(new_url.into());
            node.title = "New Chromium title".into();
            engine_tree_from_flat(&chrome, "")
        };
        let ReadWork::Apply {
            next_tree, to_send, ..
        } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer,
            shadow: None,
            pending_attempt: None,
            shown_tree: Some(Arc::clone(&cached)),
            synced_tree: None,
            current_tree: Some(cached),
            rejected_urls: HashMap::new(),
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 20,
        })
        .unwrap()
        else {
            panic!("expected restart recovery");
        };
        assert_eq!(
            to_send,
            vec![json!({ "op": "update", "id": id, "key": null })]
        );
        assert!(
            matches!(next_tree.get(&id), Some(BookmarkNode::Url { title, url, .. })
            if title == "New Chromium title" && url == new_url)
        );
        capable.store(true, Ordering::Relaxed);
        change(Some("replacement"));
        let local = read();
        assert_eq!(node_sync_key(local.get(&id).unwrap()), Some("replacement"));
        assert!(!local.is_pending_engine(&id));
        assert_eq!(chrome.lock().nodes[&id].key.as_deref(), Some("replacement"));
        assert_eq!(writes.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn rebase_keeps_newer_chromium_keys_on_kind_changes_and_partial_apply() {
        let (bar, other) = roots_for("");
        let id = bookmark_uuid_for("rebase-key-conflict");
        let flat = |node| {
            flat_from_engine(
                &json!({
                    "bar": { "id": bar, "k": "f", "c": [node] },
                    "other": { "id": other, "k": "f", "c": [] }
                }),
                "",
            )
            .unwrap()
        };
        let folder = |key| json!({ "id": id, "k": "f", "key": key, "c": [] });
        let base = flat(folder("baseline"));
        let desired = flat(folder("attempted"));
        let url =
            flat(json!({ "id": id, "k": "u", "u": "https://example.com/", "key": "url-key" }));
        assert!(rebase_ops_for_target(&base, &desired, &url, "", false).is_empty());
        let remote = flat(folder("newer-key"));
        assert!(rebase_ops_for_target(&base, &desired, &remote, "", true).is_empty());
        assert_eq!(
            rebase_ops_for_target(&base, &desired, &base, "", true),
            vec![json!({ "op": "update", "id": id, "key": "attempted" })]
        );
    }

    #[test]
    fn bookmark_recovery_preserves_chromium_folder_at_same_uuid() {
        let (bar, other) = roots_for("");
        let id = bookmark_uuid_for("add-collides-with-chromium-folder");
        let child = bookmark_uuid_for("chromium-folder-child");
        let answer = |children| {
            json!({
                "bar": { "id": bar, "k": "f", "c": children },
                "other": { "id": other, "k": "f", "c": [] }
            })
        };
        let base = Arc::new(flat_from_engine(&answer(vec![]), "").unwrap());
        let desired = Arc::new(
            flat_from_engine(
                &answer(vec![json!({ "id": id, "k": "u", "t": "Bookmark", "u": "https://local.example/", "key": "local-key" })]),
                "",
            )
            .unwrap(),
        );
        let synced = Arc::new(tree_from_flat(&base, "", None, 0));
        let current = Arc::new(tree_from_flat(&desired, "", None, 1));
        let fetched = answer(vec![
            json!({ "id": id, "k": "f", "t": "Bookmark", "key": "chromium-key", "c": [
            { "id": child, "k": "u", "u": "https://child.example/" }
        ] }),
        ]);

        for pending_attempt in [None, Some(desired)] {
            let ReadWork::Apply {
                next_tree, to_send, ..
            } = prepare_read_work(ReadInputs {
                engine: String::new(),
                answer: fetched.clone(),
                shadow: Some(Arc::clone(&base)),
                pending_attempt,
                shown_tree: Some(Arc::clone(&synced)),
                synced_tree: Some(Arc::clone(&synced)),
                current_tree: Some(Arc::clone(&current)),
                rejected_urls: HashMap::new(),
                verify_url_updates: HashMap::new(),
                unconfirmed_keys: HashMap::new(),
                now: 2,
            })
            .unwrap()
            else {
                panic!("expected bookmark recovery");
            };
            assert!(to_send.is_empty(), "{to_send:?}");
            assert_eq!(next_tree.children(&id), &[BookmarkId::new(&child)]);
            assert_eq!(
                node_sync_key(next_tree.get(&id).unwrap()),
                Some("chromium-key")
            );
        }
    }

    #[test]
    fn rebase_saves_reused_folder_and_children_before_removing_chromium_ancestor() {
        let (bar, other) = roots_for("");
        let x = bookmark_uuid_for("reused-x");
        let z = bookmark_uuid_for("removed-z");
        let child = bookmark_uuid_for("nested-child");
        let url = |id: &str| json!({ "id": id, "k": "u", "u": "https://example.com/" });
        let folder = |id: &str, kids: Vec<Value>| json!({ "id": id, "k": "f", "c": kids });
        let flat = |kids| {
            flat_from_engine(
                &json!({ "bar": folder(&bar, kids), "other": folder(&other, vec![]) }),
                "",
            )
            .unwrap()
        };
        let from = flat(vec![url(&x), folder(&z, vec![])]);
        let to = flat(vec![folder(&x, vec![url(&child)]), url(&z)]);
        let target = flat(vec![folder(&z, vec![folder(&x, vec![url(&child)])])]);
        let rebased = apply_ops(
            &target,
            &rebase_ops_for_target(&from, &to, &target, "", false),
            "",
        );
        assert_eq!(rebased.children, to.children);
        assert_eq!(rebased.nodes[&x], to.nodes[&x]);
        assert_eq!(rebased.nodes[&child], to.nodes[&child]);
    }

    #[test]
    fn rebase_replaces_nested_wrong_kind_even_when_ancestor_remove_is_elided() {
        let (bar, other) = roots_for("");
        let f = bookmark_uuid_for("nested-convert-f");
        let y = bookmark_uuid_for("nested-convert-y");
        let c = bookmark_uuid_for("nested-convert-child");
        let url = |id: &str| json!({ "id": id, "k": "u", "u": "https://example.com/" });
        let flat = |kids| {
            flat_from_engine(
                &json!({
                    "bar": { "id": bar, "k": "f", "c": kids },
                    "other": { "id": other, "k": "f", "c": [] }
                }),
                "",
            )
            .unwrap()
        };
        let from = flat(vec![json!({ "id": f, "k": "f", "c": [url(&y)] })]);
        let to = flat(vec![
            url(&f),
            json!({ "id": y, "k": "f", "key": "folder-key", "c": [url(&c)] }),
        ]);
        let target = flat(vec![url(&f), url(&y)]);
        let rebased = apply_ops(
            &target,
            &rebase_ops_for_target(&from, &to, &target, "", false),
            "",
        );
        assert!(rebased.nodes[&y].folder);
        assert_eq!(rebased.nodes[&y].key.as_deref(), Some("folder-key"));
        assert_eq!(rebased.children[&y], vec![c]);
    }

    #[test]
    fn rebase_applies_explicit_keys_to_children_that_survive_a_folder_replacement() {
        let (bar, other) = roots_for("");
        let f = bookmark_uuid_for("replaced-f");
        let y = bookmark_uuid_for("surviving-y");
        let url = |id: &str, key: Option<&str>| json!({ "id": id, "k": "u", "u": "https://example.com/", "key": key });
        let flat = |kids| {
            flat_from_engine(
                &json!({
                    "bar": { "id": bar, "k": "f", "c": kids },
                    "other": { "id": other, "k": "f", "c": [] }
                }),
                "",
            )
            .unwrap()
        };
        let from = flat(vec![
            json!({ "id": f, "k": "f", "c": [url(&y, Some("old"))] }),
        ]);
        let target = flat(vec![url(&f, None), url(&y, Some("old"))]);
        for key in [Some("new"), None] {
            let to = flat(vec![url(&f, None), url(&y, key)]);
            let ops = rebase_ops_for_target(&from, &to, &target, "", false);
            assert!(ops.iter().any(|op| op["op"] == "add"
                && op["id"] == y
                && op.get("key") == Some(&json!(key))));
            let rebased = apply_ops(&target, &ops, "");
            assert_eq!(rebased.nodes[&y], to.nodes[&y]);
        }
    }

    #[test]
    fn rebase_preserves_chromiums_changed_key_on_a_surviving_child() {
        let (bar, other) = roots_for("");
        let f = bookmark_uuid_for("key-preserve-f");
        let y = bookmark_uuid_for("key-preserve-y");
        let url = |id: &str, key: Option<&str>| json!({ "id": id, "k": "u", "u": "https://example.com/", "key": key });
        let flat = |kids| {
            flat_from_engine(
                &json!({
                    "bar": { "id": bar, "k": "f", "c": kids },
                    "other": { "id": other, "k": "f", "c": [] }
                }),
                "",
            )
            .unwrap()
        };
        let from = flat(vec![
            json!({ "id": f, "k": "f", "c": [url(&y, Some("old"))] }),
        ]);
        let target = flat(vec![url(&f, None), url(&y, Some("chromium"))]);
        let to = flat(vec![url(&f, None), url(&y, Some("old"))]);
        let rebased = apply_ops(
            &target,
            &rebase_ops_for_target(&from, &to, &target, "", false),
            "",
        );
        assert_eq!(rebased.nodes[&y].key.as_deref(), Some("chromium"));
        let target = flat(vec![
            url(&f, None),
            json!({ "id": y, "k": "f", "key": "chromium", "c": [] }),
        ]);
        let rebased = apply_ops(
            &target,
            &rebase_ops_for_target(&from, &to, &target, "", false),
            "",
        );
        assert!(rebased.nodes[&y].folder);
        assert_eq!(rebased.nodes[&y].key.as_deref(), Some("chromium"));
    }

    #[test]
    fn verifies_key_on_add_when_chromium_already_has_the_node() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id = bookmark_uuid_for("raced-bookmark-add");
        let answer = json!({
            "bar": { "id": bar, "k": "f", "c": [] },
            "other": { "id": other, "k": "f", "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&answer, "").unwrap()));
        let engine_read = Arc::clone(&chrome);
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&engine_read.lock(), ""))
            });
        let writes = Arc::new(AtomicUsize::new(0));
        let engine_write = Arc::clone(&chrome);
        let write_count = Arc::clone(&writes);
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                write_count.fetch_add(1, Ordering::Relaxed);
                let mut live = engine_write.lock();
                let mut ops = args["ops"].as_array().unwrap().clone();
                for op in &mut ops {
                    if op["op"] == "add"
                        && op["id"]
                            .as_str()
                            .is_some_and(|id| live.nodes.contains_key(id))
                    {
                        op.as_object_mut().unwrap().remove("key");
                    }
                }
                Ok(strict_chrome_apply(&mut live, &ops, ""))
            });
        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();
        let mut state = (*app.store().snapshot()).clone();
        let local = flat_from_tree(&state.bookmarks[""]);
        let add = |key| json!({ "op": "add", "id": id, "parent": op_parent("", &bar), "k": "u", "u": "https://leaf.example/", "key": key });
        let desired = apply_ops(&local, &[add("desired")], "");
        {
            let mut live = chrome.lock();
            *live = apply_ops(&live, &[add("chromium")], "");
        }
        Arc::make_mut(&mut state.bookmarks).insert(
            "".into(),
            Arc::new(tree_from_flat_with_pending(
                &desired,
                "",
                None,
                HashSet::from([BookmarkId::new(&id)]),
                10,
            )),
        );
        app.store().replace(state);
        app.push_engine_bookmarks();
        world.pump();
        app.read_engine_bookmarks("");
        world.pump();
        assert_eq!(chrome.lock().nodes[&id].key.as_deref(), Some("desired"));
        let local = app.store().snapshot().bookmarks[""].clone();
        assert_eq!(node_sync_key(local.get(&id).unwrap()), Some("desired"));
        assert!(!local.is_pending_engine(&id));
        assert_eq!(writes.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn empty_cached_key_matches_cleared_chromium_key() {
        let id = bookmark_uuid_for("empty-key");
        let mut cached = tree();
        let bar = cached.bar();
        let mut flat = flat_from_tree(&cached);
        flat = apply_ops(
            &flat,
            &[
                json!({ "op": "add", "id": id, "parent": op_parent("", bar.as_str()), "k": "u", "u": "https://example.com/" }),
            ],
            "",
        );
        let clear = flat.clone();
        flat.nodes.get_mut(&id).unwrap().key = Some(String::new());
        cached =
            tree_from_flat_with_pending(&flat, "", None, HashSet::from([BookmarkId::new(&id)]), 10);
        assert!(fetched_matches_tree_node(
            &clear.nodes[&id],
            cached.get(&id).unwrap()
        ));
        assert!(bookmark_ops(&clear, &flat, "").is_empty());
        let mut legacy = clear;
        legacy.nodes.get_mut(&id).unwrap().key = Some("legacy".into());
        assert_eq!(
            bookmark_ops(&legacy, &flat, ""),
            vec![json!({ "op": "update", "id": id, "key": null })]
        );
    }

    #[test]
    fn rescue_pending_ops_preserves_saved_sibling_position() {
        let (bar, other) = roots_for("");
        let a = bookmark_uuid_for("pos-a");
        let b = bookmark_uuid_for("pos-b");
        let p0 = bookmark_uuid_for("pos-p0");
        let p1 = bookmark_uuid_for("pos-p1");
        let p2 = bookmark_uuid_for("pos-p2");

        let desired = flat_from_engine(
            &json!({
                "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                    { "id": p0, "k": "u", "t": "P0", "u": "https://p0.example/", "a": 2 },
                    { "id": a, "k": "u", "t": "A", "u": "https://a.example/", "a": 3 },
                    { "id": p1, "k": "u", "t": "P1", "u": "https://p1.example/", "a": 4 },
                    { "id": p2, "k": "u", "t": "P2", "u": "https://p2.example/", "a": 5 },
                    { "id": b, "k": "u", "t": "B", "u": "https://b.example/", "a": 6 }
                ] },
                "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
            }),
            "",
        )
        .unwrap();
        let target = flat_from_engine(
            &json!({
                "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                    { "id": a, "k": "u", "t": "A", "u": "https://a.example/", "a": 3 },
                    { "id": b, "k": "u", "t": "B", "u": "https://b.example/", "a": 6 }
                ] },
                "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
            }),
            "",
        )
        .unwrap();
        let rescue_ids: HashSet<&str> = [p0.as_str(), p1.as_str(), p2.as_str()]
            .into_iter()
            .collect();
        let ops = rescue_pending_ops(&desired, &rescue_ids, &target, &HashMap::new(), "");
        let applied = apply_ops(&target, &ops, "");
        assert_eq!(applied.children[&bar], vec![p0, a, p1, p2, b]);
    }

    #[test]
    fn folder_key_change_recovery_preserves_concurrent_chrome_child() {
        let (bar, other) = roots_for("");
        let folder_id = bookmark_uuid_for("folder-key-recovery");
        let existing_child = bookmark_uuid_for("existing-child");
        let concurrent_child = bookmark_uuid_for("concurrent-chrome-child");

        let base = Arc::new(
            flat_from_engine(
                &json!({
                    "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                        { "id": folder_id, "k": "f", "t": "Shared Folder", "a": 2, "key": "old-key", "c": [
                            { "id": existing_child, "k": "u", "t": "Existing", "u": "https://existing.example/", "a": 3 }
                        ] }
                    ] },
                    "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
                }),
                "",
            )
            .unwrap(),
        );
        let attempt = Arc::new(
            flat_from_engine(
                &json!({
                    "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                        { "id": folder_id, "k": "f", "t": "Shared Folder", "a": 2, "key": "new-key", "c": [
                            { "id": existing_child, "k": "u", "t": "Existing", "u": "https://existing.example/", "a": 3 }
                        ] }
                    ] },
                    "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
                }),
                "",
            )
            .unwrap(),
        );
        let current = Arc::new(tree_from_flat(&attempt, "", None, 10));

        let fetched_already_applied = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": folder_id, "k": "f", "t": "Shared Folder", "a": 2, "key": "new-key", "c": [
                    { "id": existing_child, "k": "u", "t": "Existing", "u": "https://existing.example/", "a": 3 },
                    { "id": concurrent_child, "k": "u", "t": "Concurrent Chrome", "u": "https://concurrent.example/", "a": 4 }
                ] }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let ReadWork::Apply {
            next_tree, to_send, ..
        } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer: fetched_already_applied,
            shadow: Some(Arc::clone(&base)),
            pending_attempt: Some(Arc::clone(&attempt)),
            shown_tree: None,
            synced_tree: None,
            current_tree: Some(Arc::clone(&current)),
            rejected_urls: HashMap::new(),
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 20,
        })
        .expect("read work")
        else {
            panic!("expected ReadWork::Apply");
        };
        assert!(
            to_send.is_empty(),
            "recovery replay must not delete concurrent Chrome child when folder key already applied"
        );
        assert_eq!(
            next_tree.children(&folder_id),
            &[
                BookmarkId::new(existing_child.as_str()),
                BookmarkId::new(concurrent_child.as_str())
            ]
        );

        let fetched_still_old_key = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": folder_id, "k": "f", "t": "Shared Folder", "a": 2, "key": "old-key", "c": [
                    { "id": existing_child, "k": "u", "t": "Existing", "u": "https://existing.example/", "a": 3 },
                    { "id": concurrent_child, "k": "u", "t": "Concurrent Chrome", "u": "https://concurrent.example/", "a": 4 }
                ] }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let fetched_old_flat = flat_from_engine(&fetched_still_old_key, "").unwrap();
        let ReadWork::Apply {
            next_tree: next_tree_old,
            to_send: to_send_old,
            ..
        } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer: fetched_still_old_key,
            shadow: Some(Arc::clone(&base)),
            pending_attempt: Some(Arc::clone(&attempt)),
            shown_tree: None,
            synced_tree: None,
            current_tree: Some(Arc::clone(&current)),
            rejected_urls: HashMap::new(),
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 21,
        })
        .expect("read work old key")
        else {
            panic!("expected ReadWork::Apply");
        };
        assert!(
            !to_send_old
                .iter()
                .any(|op| op["op"] == "remove" && op["id"] == folder_id),
            "folder key mismatch must never emit destructive remove"
        );
        assert_eq!(
            to_send_old,
            vec![json!({ "op": "update", "id": folder_id, "key": "new-key" })]
        );
        let mut simulated = fetched_old_flat;
        let reply = strict_chrome_apply(&mut simulated, &to_send_old, "");
        assert_eq!(reply["skipped"], 0);
        assert_eq!(reply["invalid"], json!([]));
        assert_eq!(simulated.nodes[&folder_id].key.as_deref(), Some("new-key"));
        assert_eq!(
            simulated.children[&folder_id],
            vec![existing_child.clone(), concurrent_child.clone()]
        );
        assert_eq!(
            next_tree_old.children(&folder_id),
            &[
                BookmarkId::new(existing_child.as_str()),
                BookmarkId::new(concurrent_child.as_str())
            ]
        );

        let base_swap = Arc::new(
            flat_from_engine(
                &json!({
                    "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                        { "id": folder_id, "k": "u", "t": "Old Leaf", "u": "https://old-leaf.example/", "a": 2 }
                    ] },
                    "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
                }),
                "",
            )
            .unwrap(),
        );
        let fetched_after_remove_only = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let ReadWork::Apply {
            next_tree: restored_tree,
            to_send: restore_send,
            ..
        } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer: fetched_after_remove_only.clone(),
            shadow: Some(Arc::clone(&base_swap)),
            pending_attempt: Some(Arc::clone(&attempt)),
            shown_tree: None,
            synced_tree: None,
            current_tree: Some(Arc::clone(&current)),
            rejected_urls: HashMap::new(),
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 22,
        })
        .expect("read work remove only")
        else {
            panic!("expected ReadWork::Apply");
        };
        assert_eq!(
            restored_tree.children(&folder_id),
            &[BookmarkId::new(existing_child.as_str())]
        );
        let mut sim_removed = flat_from_engine(&fetched_after_remove_only, "").unwrap();
        let reply_removed = strict_chrome_apply(&mut sim_removed, &restore_send, "");
        assert_eq!(reply_removed["skipped"], 0);
        assert_eq!(
            sim_removed.nodes[&folder_id].key.as_deref(),
            Some("new-key")
        );
        assert_eq!(
            sim_removed.children[&folder_id],
            vec![existing_child.clone()]
        );

        let fetched_empty_recreated = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": folder_id, "k": "f", "t": "Shared Folder", "a": 2, "key": "new-key", "c": [
                    { "id": concurrent_child, "k": "u", "t": "Concurrent Chrome", "u": "https://concurrent.example/", "a": 4 }
                ] }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let ReadWork::Apply {
            next_tree: restored_child_tree,
            to_send: restore_child_send,
            ..
        } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer: fetched_empty_recreated.clone(),
            shadow: Some(base_swap),
            pending_attempt: Some(Arc::clone(&attempt)),
            shown_tree: None,
            synced_tree: None,
            current_tree: Some(Arc::clone(&current)),
            rejected_urls: HashMap::new(),
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 23,
        })
        .expect("read work missing child")
        else {
            panic!("expected ReadWork::Apply");
        };
        let mut sim_missing_child = flat_from_engine(&fetched_empty_recreated, "").unwrap();
        let reply_missing_child =
            strict_chrome_apply(&mut sim_missing_child, &restore_child_send, "");
        assert_eq!(reply_missing_child["skipped"], 0);
        assert!(sim_missing_child.nodes.contains_key(&existing_child));
        assert!(sim_missing_child.nodes.contains_key(&concurrent_child));
        assert!(restored_child_tree.get(&existing_child).is_some());
        assert!(restored_child_tree.get(&concurrent_child).is_some());
    }

    #[test]
    fn first_read_with_local_edit_normalizes_shown_tree_so_chrome_newer_title_wins() {
        let (bar, other) = roots_for("");
        let bar_id = BookmarkId::new(bar.as_str());
        let other_id = BookmarkId::new(other.as_str());
        let legacy_id = "bm-legacy-first-read";
        let chrome_uuid = bookmark_uuid_for(legacy_id);

        let shown = Arc::new(BookmarkTree::from_nodes(
            "",
            vec![
                BookmarkNode::Folder {
                    id: bar_id.clone(),
                    parent_id: None,
                    title: "Bookmarks Bar".into(),
                    children: vec![BookmarkId::new(legacy_id)],
                    added_at: 1,
                    sync_key: None,
                },
                BookmarkNode::Folder {
                    id: other_id,
                    parent_id: None,
                    title: "Other Bookmarks".into(),
                    children: Vec::new(),
                    added_at: 1,
                    sync_key: None,
                },
                BookmarkNode::Url {
                    id: BookmarkId::new(legacy_id),
                    parent_id: bar_id.clone(),
                    title: "Old Local Title".into(),
                    url: "https://legacy.example/".into(),
                    favicon: None,
                    added_at: 2,
                    sync_key: None,
                },
            ],
            5,
        ));
        let mut edited = (*shown).clone();
        let ids = ardia_state::IdGen::with_launch("first-read-edit");
        let added = edited
            .add_url(
                &ids,
                &bar_id,
                None,
                "Added Local",
                "https://new.example/",
                6,
            )
            .unwrap();
        let current = Arc::new(edited);

        let answer = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": chrome_uuid, "k": "u", "t": "Chrome Newer Title", "u": "https://legacy.example/", "a": 2, "key": legacy_id }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let ReadWork::Apply {
            next_tree, to_send, ..
        } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer,
            shadow: None,
            pending_attempt: None,
            shown_tree: Some(shown),
            synced_tree: None,
            current_tree: Some(current),
            rejected_urls: HashMap::new(),
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 10,
        })
        .expect("read work")
        else {
            panic!("expected ReadWork::Apply");
        };
        assert_eq!(
            next_tree.get(&chrome_uuid).unwrap().title(),
            "Chrome Newer Title"
        );
        assert!(next_tree.get(added.as_str()).is_some());
        assert!(
            !to_send
                .iter()
                .any(|op| op.get("id").and_then(Value::as_str) == Some(chrome_uuid.as_str())),
            "unchanged legacy node must not overwrite Chrome's newer title"
        );
    }

    #[test]
    fn failed_recovery_read_does_not_pause_newer_edit() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let apply_calls = Arc::new(AtomicUsize::new(0));

        let chrome_read = Arc::clone(&chrome);
        let tree_count = Arc::clone(&tree_calls);
        let app_for_read = Arc::clone(app);
        let bar_id = BookmarkId::new(bar.as_str());
        let bar_for_read = bar_id.clone();
        let second_id: Arc<Mutex<Option<BookmarkId>>> = Arc::new(Mutex::new(None));
        let second_id_read = Arc::clone(&second_id);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                let n = tree_count.fetch_add(1, Ordering::Relaxed);
                if n == 1 {
                    return Err(ardia_engine::EngineError::BadReply("recovery err 1".into()));
                }
                if n == 2 {
                    let added = app_for_read
                        .dispatch_action(Action::AddBookmarkAt {
                            profile: ProfileId::default_profile(),
                            parent: Some(bar_for_read.clone()),
                            index: None,
                            title: "Newer During Recovery".into(),
                            url: "https://newer-recovery.example/".into(),
                        })
                        .unwrap()
                        .bookmark
                        .expect("second");
                    *second_id_read.lock() = Some(added);
                    return Err(ardia_engine::EngineError::BadReply("recovery err 2".into()));
                }
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        let chrome_write = Arc::clone(&chrome);
        let apply_count = Arc::clone(&apply_calls);
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let n = apply_count.fetch_add(1, Ordering::Relaxed);
                if n == 0 {
                    return Ok(json!({ "applied": 0, "skipped": 1, "invalid": [] }));
                }
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        let first = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar_id),
                index: None,
                title: "First Recovery".into(),
                url: "https://first-recovery.example/".into(),
            })
            .unwrap()
            .bookmark
            .expect("first");
        world.pump();

        let second = second_id
            .lock()
            .clone()
            .expect("second created during recovery");
        assert!(chrome.lock().nodes.contains_key(first.as_str()));
        assert!(chrome.lock().nodes.contains_key(second.as_str()));
        assert!(
            app.bridge
                .lock()
                .bookmark_sync
                .engines
                .get("")
                .unwrap()
                .paused_tree
                .is_none()
        );
    }

    #[test]
    fn empty_followup_push_clears_already_acked_pending_engine_ids() {
        use ardia_state::actions::Action;

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        let app_for_apply = Arc::clone(app);
        let bar_id = BookmarkId::new(bar.as_str());
        let bar_for_apply = bar_id.clone();
        let invalid_id: Arc<Mutex<Option<BookmarkId>>> = Arc::new(Mutex::new(None));
        let invalid_for_apply = Arc::clone(&invalid_id);

        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                let reply = strict_chrome_apply(&mut guard, &ops, "");
                if invalid_for_apply.lock().is_none() {
                    let bad = app_for_apply
                        .dispatch_action(Action::AddBookmarkAt {
                            profile: ProfileId::default_profile(),
                            parent: Some(bar_for_apply.clone()),
                            index: None,
                            title: "Invalid Concurrent".into(),
                            url: "chrome://".into(),
                        })
                        .unwrap()
                        .bookmark
                        .expect("invalid");
                    *invalid_for_apply.lock() = Some(bad);
                }
                Ok(reply)
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        let valid = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar_id),
                index: None,
                title: "Valid Acked".into(),
                url: "https://valid-acked.example/".into(),
            })
            .unwrap()
            .bookmark
            .expect("valid");
        world.pump();

        let invalid = invalid_id.lock().clone().expect("invalid added");
        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(
            !stored.is_pending_engine(valid.as_str()),
            "acknowledged bookmark must be cleared from pending_engine even when follow-up push has zero ops"
        );
        assert!(stored.is_pending_engine(invalid.as_str()));
        assert!(chrome.lock().nodes.contains_key(valid.as_str()));
        assert!(!chrome.lock().nodes.contains_key(invalid.as_str()));
    }

    #[test]
    fn push_aborts_stale_non_normalized_ops_when_tree_changes_during_prep() {
        use ardia_state::actions::Action;

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let seen_ops = Arc::new(Mutex::new(Vec::<Vec<Value>>::new()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        let ops_log = Arc::clone(&seen_ops);

        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                ops_log.lock().push(ops.clone());
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        let bar_id = BookmarkId::new(bar.as_str());
        let first = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar_id),
                index: None,
                title: "Will Be Undone".into(),
                url: "https://undone.example/".into(),
            })
            .unwrap()
            .bookmark
            .expect("first");
        let app_for_hook = Arc::clone(app);
        let undo_id = first.clone();
        app.bridge.lock().bookmark_sync.before_push_install = Some(Box::new(move || {
            app_for_hook
                .dispatch_action(Action::RemoveBookmark {
                    profile: ProfileId::default_profile(),
                    id: undo_id,
                })
                .unwrap();
        }));
        world.pump();

        assert!(!chrome.lock().nodes.contains_key(first.as_str()));
        assert!(
            seen_ops.lock().is_empty(),
            "stale ops from undone tree must not be applied to Chrome"
        );
    }

    #[test]
    fn url_update_verification_detects_chrome_gurl_rejections_and_accepts_canonicalized_urls() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("gurl-verify-a");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "Original", "u": "https://old.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let apply_calls = Arc::new(AtomicUsize::new(0));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        let apply_count = Arc::clone(&apply_calls);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                apply_count.fetch_add(1, Ordering::Relaxed);
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                let mut applied = 0usize;
                for op in &ops {
                    if op.get("op").and_then(Value::as_str) == Some("update")
                        && let Some(id) = op.get("id").and_then(Value::as_str)
                        && let Some(node) = guard.nodes.get_mut(id)
                    {
                        if let Some(t) = op.get("t").and_then(Value::as_str) {
                            node.title = t.to_owned();
                        }
                        if let Some(u) = op.get("u").and_then(Value::as_str) {
                            if u == "https://canonical.example" {
                                node.url = Some("https://canonical.example/".to_owned());
                            } else if u == "https://old.example/" || u == "https://good.example/" {
                                node.url = Some(u.to_owned());
                            }
                        }
                        applied += 1;
                    }
                }
                Ok(json!({ "applied": applied, "skipped": 0, "invalid": [] }))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        for bad_url in [
            "filesystem:https://example.test/.\t/a",
            "chrome://settings:65536/",
        ] {
            app.dispatch_action(Action::UpdateBookmark {
                profile: ProfileId::default_profile(),
                id: BookmarkId::new(id_a.as_str()),
                title: Some("Kept Title".into()),
                url: Some(bad_url.into()),
            })
            .unwrap();
            world.pump();

            assert_eq!(chrome.lock().nodes[&id_a].title, "Kept Title");
            assert_eq!(
                chrome.lock().nodes[&id_a].url.as_deref(),
                Some("https://old.example/")
            );
            {
                let bridge = app.bridge.lock();
                let entry = bridge.bookmark_sync.engines.get("").unwrap();
                assert_eq!(
                    entry.shadow.as_ref().unwrap().nodes[&id_a].url.as_deref(),
                    Some("https://old.example/")
                );
                assert_eq!(
                    entry.rejected_urls.get(&id_a).map(|r| r.desired.as_str()),
                    Some(bad_url),
                    "ground-truth verification must record Chrome-rejected URL {bad_url}"
                );
            }

            let changed = ardia_engine::ServiceEvent {
                topic: "bookmarks.changed".into(),
                profile: Some("/mock/Default".into()),
                off_the_record: false,
                payload: json!({ "profile": "/mock/Default" }),
            };
            let applies_before_event = apply_calls.load(Ordering::Relaxed);
            app.engine_bookmarks_changed(&changed);
            world.pump();
            assert_eq!(apply_calls.load(Ordering::Relaxed), applies_before_event);
            let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
            assert!(matches!(
                stored.get(&id_a),
                Some(BookmarkNode::Url { url, .. }) if url == bad_url
            ));
        }

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://canonical.example".into()),
        })
        .unwrap();
        world.pump();

        assert_eq!(
            chrome.lock().nodes[&id_a].url.as_deref(),
            Some("https://canonical.example/")
        );
        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(matches!(
            stored.get(&id_a),
            Some(BookmarkNode::Url { url, .. }) if url == "https://canonical.example/"
        ));
        assert!(
            app.bridge
                .lock()
                .bookmark_sync
                .engines
                .get("")
                .unwrap()
                .rejected_urls
                .is_empty()
        );
    }

    #[test]
    fn cold_start_keeps_pending_replacement_with_same_uuid_and_rescues_missing_children() {
        let (bar, other) = roots_for("");
        let bar_id = BookmarkId::new(bar.as_str());
        let other_id = BookmarkId::new(other.as_str());
        let folder_id = bookmark_uuid_for("legacy-replaced-folder");
        let new_child = bookmark_uuid_for("new-replacement-child");
        let old_child = bookmark_uuid_for("old-legacy-child");

        let mut pending = HashSet::new();
        pending.insert(BookmarkId::new(folder_id.as_str()));
        pending.insert(BookmarkId::new(new_child.as_str()));

        let cached = BookmarkTree::from_nodes_with_pending(
            "",
            vec![
                BookmarkNode::Folder {
                    id: bar_id.clone(),
                    parent_id: None,
                    title: "Bookmarks Bar".into(),
                    children: vec![BookmarkId::new(folder_id.as_str())],
                    added_at: 1,
                    sync_key: None,
                },
                BookmarkNode::Folder {
                    id: other_id,
                    parent_id: None,
                    title: "Other Bookmarks".into(),
                    children: Vec::new(),
                    added_at: 1,
                    sync_key: None,
                },
                BookmarkNode::Folder {
                    id: BookmarkId::new(folder_id.as_str()),
                    parent_id: Some(bar_id),
                    title: "New Native Folder".into(),
                    children: vec![BookmarkId::new(new_child.as_str())],
                    added_at: 5,
                    sync_key: None,
                },
                BookmarkNode::Url {
                    id: BookmarkId::new(new_child.as_str()),
                    parent_id: BookmarkId::new(folder_id.as_str()),
                    title: "New Child".into(),
                    url: "https://new-child.example/".into(),
                    favicon: None,
                    added_at: 6,
                    sync_key: None,
                },
            ],
            pending,
            10,
        );
        let cached = Arc::new(cached.with_pending_engine_keys([BookmarkId::new(&folder_id)]));

        let chrome_old_folder = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": folder_id, "k": "f", "t": "Old Legacy Folder", "a": 2, "key": "legacy-replaced-folder", "c": [
                    { "id": old_child, "k": "u", "t": "Old Child", "u": "https://old-child.example/", "a": 3 }
                ] }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let ReadWork::Apply {
            next_tree, to_send, ..
        } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer: chrome_old_folder.clone(),
            shadow: None,
            pending_attempt: None,
            shown_tree: Some(Arc::clone(&cached)),
            synced_tree: None,
            current_tree: Some(Arc::clone(&cached)),
            rejected_urls: HashMap::new(),
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 20,
        })
        .expect("cold start old folder")
        else {
            panic!("expected ReadWork::Apply");
        };
        assert_eq!(
            next_tree.get(&folder_id).unwrap().title(),
            "New Native Folder"
        );
        assert!(next_tree.get(&new_child).is_some());
        assert!(next_tree.get(&old_child).is_some());
        assert!(
            !to_send
                .iter()
                .any(|op| op["op"] == "remove" && op["id"] == folder_id),
            "cold-start folder sync must update folder in place instead of removing it"
        );
        let mut simulated = flat_from_engine(&chrome_old_folder, "").unwrap();
        let reply = strict_chrome_apply(&mut simulated, &to_send, "");
        assert_eq!(reply["skipped"], 0);
        assert_eq!(simulated.nodes[&folder_id].title, "New Native Folder");
        assert_eq!(simulated.nodes[&folder_id].added_at, 2);
        assert_eq!(simulated.nodes[&folder_id].key, None);
        assert!(simulated.children[&folder_id].contains(&new_child));
        assert!(simulated.children[&folder_id].contains(&old_child));

        let chrome_recreated_empty = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": folder_id, "k": "f", "t": "New Native Folder", "a": 5, "c": [] }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let ReadWork::Apply {
            next_tree: empty_next,
            to_send: empty_send,
            ..
        } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer: chrome_recreated_empty.clone(),
            shadow: None,
            pending_attempt: None,
            shown_tree: Some(Arc::clone(&cached)),
            synced_tree: None,
            current_tree: Some(cached),
            rejected_urls: HashMap::new(),
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 21,
        })
        .expect("cold start recreated empty")
        else {
            panic!("expected ReadWork::Apply");
        };
        assert_eq!(
            empty_next.children(&folder_id),
            &[BookmarkId::new(new_child.as_str())]
        );
        let mut sim_empty = flat_from_engine(&chrome_recreated_empty, "").unwrap();
        let reply_empty = strict_chrome_apply(&mut sim_empty, &empty_send, "");
        assert_eq!(reply_empty["skipped"], 0);
        assert_eq!(sim_empty.children[&folder_id], vec![new_child]);
    }

    #[test]
    fn interrupted_folder_key_recreation_respects_chrome_deletion_and_replays_moved_child() {
        let (bar, other) = roots_for("");
        let folder_id = bookmark_uuid_for("recreate-folder-edge");
        let deleted_child = bookmark_uuid_for("deleted-in-chrome");
        let moved_child = bookmark_uuid_for("moved-into-folder");

        let base_del = Arc::new(
            flat_from_engine(
                &json!({
                    "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                        { "id": folder_id, "k": "f", "t": "Folder", "a": 2, "key": "old-key", "c": [
                            { "id": deleted_child, "k": "u", "t": "Deleted", "u": "https://deleted.example/", "a": 3 }
                        ] }
                    ] },
                    "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
                }),
                "",
            )
            .unwrap(),
        );
        let attempt_del = Arc::new(
            flat_from_engine(
                &json!({
                    "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                        { "id": folder_id, "k": "f", "t": "Folder", "a": 2, "key": "new-key", "c": [
                            { "id": deleted_child, "k": "u", "t": "Deleted", "u": "https://deleted.example/", "a": 3 }
                        ] }
                    ] },
                    "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
                }),
                "",
            )
            .unwrap(),
        );
        let current_del = Arc::new(tree_from_flat(&attempt_del, "", None, 10));
        let fetched_old_key_deleted = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": folder_id, "k": "f", "t": "Folder", "a": 2, "key": "old-key", "c": [] }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let ReadWork::Apply {
            next_tree: next_del,
            to_send: send_del,
            ..
        } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer: fetched_old_key_deleted.clone(),
            shadow: Some(base_del),
            pending_attempt: Some(attempt_del),
            shown_tree: None,
            synced_tree: None,
            current_tree: Some(current_del),
            rejected_urls: HashMap::new(),
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 20,
        })
        .expect("read work old key deletion")
        else {
            panic!("expected ReadWork::Apply");
        };
        assert!(
            next_del.get(&deleted_child).is_none(),
            "must not resurrect child deleted in Chrome when folder still has old key"
        );
        assert!(
            !send_del
                .iter()
                .any(|op| op["op"] == "remove" && op["id"] == folder_id),
            "folder key mismatch must never emit destructive remove"
        );
        assert_eq!(
            send_del,
            vec![json!({ "op": "update", "id": folder_id, "key": "new-key" })]
        );
        let mut sim_del = flat_from_engine(&fetched_old_key_deleted, "").unwrap();
        let reply_del = strict_chrome_apply(&mut sim_del, &send_del, "");
        assert_eq!(reply_del["skipped"], 0);
        assert!(!sim_del.nodes.contains_key(&deleted_child));
        assert_eq!(sim_del.nodes[&folder_id].key.as_deref(), Some("new-key"));

        let base_move = Arc::new(
            flat_from_engine(
                &json!({
                    "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                        { "id": folder_id, "k": "u", "t": "Old Leaf", "u": "https://old-leaf.example/", "a": 2 },
                        { "id": moved_child, "k": "u", "t": "Moved", "u": "https://moved.example/", "a": 3 }
                    ] },
                    "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
                }),
                "",
            )
            .unwrap(),
        );
        let attempt_move = Arc::new(
            flat_from_engine(
                &json!({
                    "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                        { "id": folder_id, "k": "f", "t": "Folder", "a": 2, "key": "new-key", "c": [
                            { "id": moved_child, "k": "u", "t": "Moved", "u": "https://moved.example/", "a": 3 }
                        ] }
                    ] },
                    "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
                }),
                "",
            )
            .unwrap(),
        );
        let current_move = Arc::new(tree_from_flat(&attempt_move, "", None, 11));
        let fetched_after_remove_only = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": moved_child, "k": "u", "t": "Moved", "u": "https://moved.example/", "a": 3 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let ReadWork::Apply {
            next_tree: next_move,
            to_send: send_move,
            ..
        } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer: fetched_after_remove_only.clone(),
            shadow: Some(base_move),
            pending_attempt: Some(attempt_move),
            shown_tree: None,
            synced_tree: None,
            current_tree: Some(current_move),
            rejected_urls: HashMap::new(),
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 21,
        })
        .expect("read work moved child")
        else {
            panic!("expected ReadWork::Apply");
        };
        assert_eq!(
            next_move.children(&folder_id),
            &[BookmarkId::new(moved_child.as_str())],
            "move into recreated folder must be replayed after folder is restored"
        );
        let mut sim_move = flat_from_engine(&fetched_after_remove_only, "").unwrap();
        let reply_move = strict_chrome_apply(&mut sim_move, &send_move, "");
        assert_eq!(reply_move["skipped"], 0);
        assert_eq!(sim_move.nodes[&folder_id].key.as_deref(), Some("new-key"));
        assert_eq!(sim_move.children[&folder_id], vec![moved_child]);
    }

    #[test]
    fn newer_edit_during_recovery_gets_full_retry_budget() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let apply_calls = Arc::new(AtomicUsize::new(0));
        let second_id: Arc<Mutex<Option<BookmarkId>>> = Arc::new(Mutex::new(None));

        let chrome_read = Arc::clone(&chrome);
        let tree_count = Arc::clone(&tree_calls);
        let app_for_read = Arc::clone(app);
        let bar_id = BookmarkId::new(bar.as_str());
        let bar_for_read = bar_id.clone();
        let second_for_read = Arc::clone(&second_id);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                let n = tree_count.fetch_add(1, Ordering::Relaxed);
                if n == 2 {
                    let added = app_for_read
                        .dispatch_action(Action::AddBookmarkAt {
                            profile: ProfileId::default_profile(),
                            parent: Some(bar_for_read.clone()),
                            index: None,
                            title: "Second Edit".into(),
                            url: "https://second-budget.example/".into(),
                        })
                        .unwrap()
                        .bookmark
                        .expect("second");
                    *second_for_read.lock() = Some(added);
                }
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        let chrome_write = Arc::clone(&chrome);
        let apply_count = Arc::clone(&apply_calls);
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let n = apply_count.fetch_add(1, Ordering::Relaxed);
                if n < 4 {
                    return Ok(json!({ "applied": 0, "skipped": 1, "invalid": [] }));
                }
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        let first = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar_id),
                index: None,
                title: "First Edit".into(),
                url: "https://first-budget.example/".into(),
            })
            .unwrap()
            .bookmark
            .expect("first");
        world.pump();

        let second = second_id
            .lock()
            .clone()
            .expect("second edit created during second recovery read");
        assert!(
            chrome.lock().nodes.contains_key(first.as_str()),
            "first edit should reach Chrome once second edit succeeds within its fresh budget"
        );
        assert!(
            chrome.lock().nodes.contains_key(second.as_str()),
            "newer edit must receive a full MAX_APPLY_RETRIES budget rather than inheriting prior failures"
        );
        assert!(
            app.bridge
                .lock()
                .bookmark_sync
                .engines
                .get("")
                .unwrap()
                .paused_tree
                .is_none()
        );
    }

    #[test]
    fn rescue_pending_ops_front_insertions_preserve_order_linearly() {
        let (bar, other) = roots_for("");
        let front_count = 1_500usize;
        let existing_count = 3_000usize;
        let mut desired_kids = Vec::with_capacity(front_count + existing_count);
        let mut target_kids = Vec::with_capacity(existing_count);
        let mut front_ids = Vec::with_capacity(front_count);
        let mut existing_ids = Vec::with_capacity(existing_count);
        for i in 0..front_count {
            let id = bookmark_uuid_for(&format!("front-{i}"));
            desired_kids.push(json!({
                "id": id,
                "k": "u",
                "t": format!("F{i}"),
                "u": format!("https://f{i}.example/"),
                "a": 2 + i as i64
            }));
            front_ids.push(id);
        }
        for i in 0..existing_count {
            let id = bookmark_uuid_for(&format!("existing-{i}"));
            let node = json!({
                "id": id,
                "k": "u",
                "t": format!("E{i}"),
                "u": format!("https://e{i}.example/"),
                "a": 10_000 + i as i64
            });
            desired_kids.push(node.clone());
            target_kids.push(node);
            existing_ids.push(id);
        }
        let desired = flat_from_engine(
            &json!({
                "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": desired_kids },
                "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
            }),
            "",
        )
        .unwrap();
        let target = flat_from_engine(
            &json!({
                "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": target_kids },
                "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
            }),
            "",
        )
        .unwrap();
        let rescue_ids: HashSet<&str> = front_ids.iter().map(String::as_str).collect();
        let ops = rescue_pending_ops(&desired, &rescue_ids, &target, &HashMap::new(), "");
        assert_eq!(ops.len(), front_count);
        for (i, op) in ops.iter().enumerate() {
            assert_eq!(op["id"], json!(front_ids[i]));
            assert_eq!(op["index"], json!(i));
        }
        let applied = apply_ops(&target, &ops, "");
        let mut expected = front_ids;
        expected.extend(existing_ids);
        assert_eq!(applied.children[&bar], expected);
    }

    #[test]
    fn url_update_concurrent_revert_before_verification_wins() {
        use ardia_state::actions::Action;

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("revert-before-verify-a");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "A", "u": "https://old.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        let (tasks, waker) = manual_spawner(app);
        app.bridge.lock().bookmark_sync.engines.clear();
        drain_manual(app, "", &tasks, &waker, &|| app.engine_bookmarks_read(""));

        world.engine.gate().hold_services(&["ac_bookmarks_tree"]);
        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://new.example/".into()),
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while world.engine.gate().held().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            poll_once(app, &tasks, &waker);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(
            chrome.lock().nodes[&id_a].url.as_deref(),
            Some("https://new.example/")
        );

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://old.example/".into()),
        })
        .unwrap();
        world.engine.gate().stop_holding();
        world.engine.gate().release_all();

        drain_manual(app, "", &tasks, &waker, &|| {
            let bridge = app.bridge.lock();
            let entry = bridge.bookmark_sync.engines.get("").unwrap();
            !entry.busy
                && !entry.need_read
                && !entry.need_push
                && entry.verify_url_updates.is_empty()
        });
        assert_eq!(
            chrome.lock().nodes[&id_a].url.as_deref(),
            Some("https://old.example/")
        );
        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(matches!(
            stored.get(&id_a),
            Some(BookmarkNode::Url { url, .. }) if url == "https://old.example/"
        ));
    }

    #[test]
    fn cold_start_folder_key_replacement_preserves_chromium_only_children() {
        let (bar, other) = roots_for("");
        let bar_id = BookmarkId::new(bar.as_str());
        let other_id = BookmarkId::new(other.as_str());
        let folder_id = bookmark_uuid_for("cold-start-key-replace");
        let cached_child = bookmark_uuid_for("cold-start-cached-child");
        let chrome_only_child = bookmark_uuid_for("cold-start-chrome-only-child");

        let mut pending = HashSet::new();
        pending.insert(BookmarkId::new(folder_id.as_str()));
        pending.insert(BookmarkId::new(cached_child.as_str()));

        let cached = BookmarkTree::from_nodes_with_pending(
            "",
            vec![
                BookmarkNode::Folder {
                    id: bar_id.clone(),
                    parent_id: None,
                    title: "Bookmarks Bar".into(),
                    children: vec![BookmarkId::new(folder_id.as_str())],
                    added_at: 1,
                    sync_key: None,
                },
                BookmarkNode::Folder {
                    id: other_id,
                    parent_id: None,
                    title: "Other Bookmarks".into(),
                    children: Vec::new(),
                    added_at: 1,
                    sync_key: None,
                },
                BookmarkNode::Folder {
                    id: BookmarkId::new(folder_id.as_str()),
                    parent_id: Some(bar_id),
                    title: "New Native Folder".into(),
                    children: vec![BookmarkId::new(cached_child.as_str())],
                    added_at: 5,
                    sync_key: None,
                },
                BookmarkNode::Url {
                    id: BookmarkId::new(cached_child.as_str()),
                    parent_id: BookmarkId::new(folder_id.as_str()),
                    title: "Cached Child".into(),
                    url: "https://cached-child.example/".into(),
                    favicon: None,
                    added_at: 6,
                    sync_key: None,
                },
            ],
            pending,
            10,
        );
        let cached = Arc::new(cached.with_pending_engine_keys([BookmarkId::new(&folder_id)]));

        let chrome_with_extra_child = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": folder_id, "k": "f", "t": "Old Legacy Folder", "a": 2, "key": "cold-start-key-replace", "c": [
                    { "id": chrome_only_child, "k": "u", "t": "Chrome Only", "u": "https://chrome-only.example/", "a": 3 }
                ] }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let ReadWork::Apply {
            next_tree, to_send, ..
        } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer: chrome_with_extra_child.clone(),
            shadow: None,
            pending_attempt: None,
            shown_tree: Some(Arc::clone(&cached)),
            synced_tree: None,
            current_tree: Some(cached),
            rejected_urls: HashMap::new(),
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 20,
        })
        .expect("cold start key replace")
        else {
            panic!("expected ReadWork::Apply");
        };
        assert_eq!(
            next_tree.get(&folder_id).unwrap().title(),
            "New Native Folder"
        );
        assert!(
            next_tree.get(&chrome_only_child).is_some(),
            "cold-start folder replacement must preserve Chromium-only children"
        );
        assert!(next_tree.get(&cached_child).is_some());
        assert!(
            !to_send
                .iter()
                .any(|op| op["op"] == "remove" && op["id"] == folder_id),
            "cold-start folder key mismatch must never emit destructive remove"
        );
        let mut simulated = flat_from_engine(&chrome_with_extra_child, "").unwrap();
        let reply = strict_chrome_apply(&mut simulated, &to_send, "");
        assert_eq!(reply["skipped"], 0);
        assert_eq!(simulated.nodes[&folder_id].key, None);
        assert_eq!(simulated.nodes[&folder_id].added_at, 2);
        assert_eq!(simulated.nodes[&folder_id].title, "New Native Folder");
        assert!(simulated.children[&folder_id].contains(&chrome_only_child));
        assert!(simulated.children[&folder_id].contains(&cached_child));
    }

    #[test]
    fn recovery_keeps_child_pending_engine_until_folder_recreation_finishes() {
        let (bar, other) = roots_for("");
        let folder_id = bookmark_uuid_for("pending-child-folder");
        let existing_child = bookmark_uuid_for("pending-child-existing");

        let base = Arc::new(
            flat_from_engine(
                &json!({
                    "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                        { "id": folder_id, "k": "u", "t": "Old Leaf", "u": "https://old-leaf.example/", "a": 2 }
                    ] },
                    "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
                }),
                "",
            )
            .unwrap(),
        );
        let attempt = Arc::new(
            flat_from_engine(
                &json!({
                    "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                        { "id": folder_id, "k": "f", "t": "Folder", "a": 2, "key": "new-key", "c": [
                            { "id": existing_child, "k": "u", "t": "Existing", "u": "https://existing.example/", "a": 3 }
                        ] }
                    ] },
                    "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
                }),
                "",
            )
            .unwrap(),
        );
        let mut pending = HashSet::new();
        pending.insert(BookmarkId::new(folder_id.as_str()));
        pending.insert(BookmarkId::new(existing_child.as_str()));
        let current = Arc::new(tree_from_flat_with_pending(&attempt, "", None, pending, 10));

        let fetched_old_kind = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": folder_id, "k": "u", "t": "Old Leaf", "u": "https://old-leaf.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let ReadWork::Apply { next_tree, .. } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer: fetched_old_kind,
            shadow: Some(base),
            pending_attempt: Some(attempt),
            shown_tree: None,
            synced_tree: None,
            current_tree: Some(current),
            rejected_urls: HashMap::new(),
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 20,
        })
        .expect("recovery read before apply") else {
            panic!("expected ReadWork::Apply");
        };
        assert!(next_tree.is_pending_engine(&folder_id));
        assert!(
            next_tree.is_pending_engine(&existing_child),
            "child of folder awaiting recreation must keep pending_engine until recreation finishes"
        );

        let chrome_recreated_empty = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": folder_id, "k": "f", "t": "Folder", "a": 2, "key": "new-key", "c": [] }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let ReadWork::Apply {
            next_tree: after_restart,
            to_send: restart_ops,
            ..
        } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer: chrome_recreated_empty.clone(),
            shadow: None,
            pending_attempt: None,
            shown_tree: Some(Arc::clone(&next_tree)),
            synced_tree: None,
            current_tree: Some(next_tree),
            rejected_urls: HashMap::new(),
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 30,
        })
        .expect("cold start after partial recreate")
        else {
            panic!("expected ReadWork::Apply");
        };
        assert_eq!(
            after_restart.children(&folder_id),
            &[BookmarkId::new(existing_child.as_str())]
        );
        let mut sim = flat_from_engine(&chrome_recreated_empty, "").unwrap();
        let reply = strict_chrome_apply(&mut sim, &restart_ops, "");
        assert_eq!(reply["skipped"], 0);
        assert_eq!(sim.children[&folder_id], vec![existing_child]);
    }

    #[test]
    fn canonicalized_url_update_does_not_mask_later_chromium_edit() {
        use ardia_state::actions::Action;

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("canon-mask-a");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "A", "u": "https://example.test/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                let mut applied = 0usize;
                for op in &ops {
                    if op.get("op").and_then(Value::as_str) == Some("update")
                        && let Some(id) = op.get("id").and_then(Value::as_str)
                        && let Some(node) = guard.nodes.get_mut(id)
                    {
                        if let Some(u) = op.get("u").and_then(Value::as_str) {
                            let canonical = if u == "https://example.test" {
                                "https://example.test/"
                            } else {
                                u
                            };
                            node.url = Some(canonical.to_owned());
                        }
                        applied += 1;
                    }
                }
                Ok(json!({ "applied": applied, "skipped": 0, "invalid": [] }))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://example.test".into()),
        })
        .unwrap();
        world.pump();
        assert!(!app.bookmarks_need_push(&app.store().snapshot()));

        chrome.lock().nodes.get_mut(&id_a).unwrap().url = Some("https://other.test/".to_owned());
        let changed = ardia_engine::ServiceEvent {
            topic: "bookmarks.changed".into(),
            profile: Some("/mock/Default".into()),
            off_the_record: false,
            payload: json!({ "profile": "/mock/Default" }),
        };
        app.engine_bookmarks_changed(&changed);
        world.pump();

        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(
            matches!(
                stored.get(&id_a),
                Some(BookmarkNode::Url { url, .. }) if url == "https://other.test/"
            ),
            "later Chromium edit must not be masked by an earlier canonicalized spelling"
        );
        assert!(
            app.bridge
                .lock()
                .bookmark_sync
                .engines
                .get("")
                .unwrap()
                .rejected_urls
                .is_empty()
        );
    }

    #[test]
    fn fresh_uncanonicalized_add_followed_by_invalid_update_preserves_editable_url() {
        use ardia_state::actions::Action;

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                let mut canonicalized_ops = Vec::with_capacity(ops.len());
                for mut op in ops {
                    if op.get("op").and_then(Value::as_str) == Some("add")
                        && op.get("u").and_then(Value::as_str) == Some("https://example.test")
                        && let Some(obj) = op.as_object_mut()
                    {
                        obj.insert("u".into(), Value::String("https://example.test/".into()));
                    }
                    canonicalized_ops.push(op);
                }
                Ok(strict_chrome_apply(&mut guard, &canonicalized_ops, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        let bar_id = BookmarkId::new(bar.as_str());
        let added = app
            .dispatch_action(Action::AddBookmarkAt {
                profile: ProfileId::default_profile(),
                parent: Some(bar_id),
                index: None,
                title: "Fresh Raw".into(),
                url: "https://example.test".into(),
            })
            .unwrap()
            .bookmark
            .expect("added");
        world.pump();
        assert_eq!(
            chrome.lock().nodes[added.as_str()].url.as_deref(),
            Some("https://example.test/")
        );

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: added.clone(),
            title: None,
            url: Some("https://[bad".into()),
        })
        .unwrap();
        world.pump();

        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(
            matches!(
                stored.get(added.as_str()),
                Some(BookmarkNode::Url { url, .. }) if url == "https://[bad"
            ),
            "invalid update after uncanonicalized fresh add must be detected as rejected and remain editable"
        );
        assert_eq!(
            chrome.lock().nodes[added.as_str()].url.as_deref(),
            Some("https://example.test/")
        );
        assert!(
            app.bridge
                .lock()
                .bookmark_sync
                .engines
                .get("")
                .unwrap()
                .rejected_urls
                .contains_key(added.as_str())
        );
    }

    #[test]
    fn failed_verification_read_does_not_swallow_local_url_revert() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("failed-verify-revert-a");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "A", "u": "https://old.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let chrome_read = Arc::clone(&chrome);
        let tree_count = Arc::clone(&tree_calls);
        let chrome_write = Arc::clone(&chrome);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                let n = tree_count.fetch_add(1, Ordering::Relaxed);
                if (1..=4).contains(&n) {
                    return Err(ardia_engine::EngineError::BadReply(
                        "verification read failed".into(),
                    ));
                }
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        let (tasks, waker) = manual_spawner(app);
        app.bridge.lock().bookmark_sync.engines.clear();
        drain_manual(app, "", &tasks, &waker, &|| app.engine_bookmarks_read(""));

        world.engine.gate().hold_services(&["ac_bookmarks_tree"]);
        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://new.example/".into()),
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while world.engine.gate().held().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            poll_once(app, &tasks, &waker);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(
            chrome.lock().nodes[&id_a].url.as_deref(),
            Some("https://new.example/")
        );

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://old.example/".into()),
        })
        .unwrap();
        world.engine.gate().stop_holding();
        world.engine.gate().release_all();

        drain_manual(app, "", &tasks, &waker, &|| {
            let bridge = app.bridge.lock();
            let entry = bridge.bookmark_sync.engines.get("").unwrap();
            !entry.busy && !entry.need_read && !entry.need_push
        });
        assert_eq!(
            chrome.lock().nodes[&id_a].url.as_deref(),
            Some("https://old.example/"),
            "fallback push after exhausted verification reads must push the reverted URL back to Chrome"
        );
    }

    #[test]
    fn apply_ops_bulk_front_adds_preserve_exact_order() {
        let (bar, other) = roots_for("");
        let existing_count = 3_000usize;
        let front_count = 2_000usize;
        let mut target_kids = Vec::with_capacity(existing_count);
        let mut existing_ids = Vec::with_capacity(existing_count);
        for i in 0..existing_count {
            let id = bookmark_uuid_for(&format!("bulk-existing-{i}"));
            target_kids.push(json!({
                "id": id,
                "k": "u",
                "t": format!("E{i}"),
                "u": format!("https://e{i}.example/"),
                "a": 10_000 + i as i64
            }));
            existing_ids.push(id);
        }
        let target = flat_from_engine(
            &json!({
                "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": target_kids },
                "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
            }),
            "",
        )
        .unwrap();

        let mut ops = Vec::with_capacity(front_count + 2);
        let mut front_ids = Vec::with_capacity(front_count);
        for i in 0..front_count {
            let id = bookmark_uuid_for(&format!("bulk-front-{i}"));
            ops.push(json!({
                "op": "add",
                "id": id,
                "k": "u",
                "t": format!("F{i}"),
                "u": format!("https://f{i}.example/"),
                "a": 2 + i as i64,
                "parent": "bar",
                "index": i
            }));
            front_ids.push(id);
        }
        let mid_id = bookmark_uuid_for("bulk-mid");
        ops.push(json!({
            "op": "add",
            "id": mid_id,
            "k": "u",
            "t": "Mid",
            "u": "https://mid.example/",
            "a": 9_999,
            "parent": "bar",
            "index": front_count + 1
        }));
        let tail_id = bookmark_uuid_for("bulk-tail");
        ops.push(json!({
            "op": "add",
            "id": tail_id,
            "k": "u",
            "t": "Tail",
            "u": "https://tail.example/",
            "a": 100_000,
            "parent": "bar",
            "index": front_count + existing_count + 1
        }));

        let applied = apply_ops(&target, &ops, "");
        let mut expected = Vec::with_capacity(front_count + existing_count + 2);
        expected.extend(front_ids);
        expected.push(existing_ids[0].clone());
        expected.push(mid_id);
        expected.extend_from_slice(&existing_ids[1..]);
        expected.push(tail_id);
        assert_eq!(applied.children[&bar], expected);

        let rev_a = bookmark_uuid_for("rev-a");
        let rev_b = bookmark_uuid_for("rev-b");
        let rev_ops = vec![
            json!({ "op": "add", "id": rev_a, "k": "u", "t": "RA", "u": "https://ra.example/", "a": 1, "parent": "bar", "index": 0 }),
            json!({ "op": "add", "id": rev_b, "k": "u", "t": "RB", "u": "https://rb.example/", "a": 2, "parent": "bar", "index": 0 }),
        ];
        let applied_rev = apply_ops(&target, &rev_ops, "");
        assert_eq!(applied_rev.children[&bar][0], rev_b);
        assert_eq!(applied_rev.children[&bar][1], rev_a);
        assert_eq!(applied_rev.children[&bar][2], existing_ids[0]);
    }

    #[test]
    fn folder_key_difference_never_removes_folder_or_overwrites_added_at() {
        let (bar, other) = roots_for("");
        let folder_id = bookmark_uuid_for("no-recreate-folder");
        let existing_child = bookmark_uuid_for("no-recreate-existing-child");
        let concurrent_child = bookmark_uuid_for("no-recreate-concurrent-child");

        let from = flat_from_engine(
            &json!({
                "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                    { "id": folder_id, "k": "f", "t": "Old Folder", "a": 42, "key": "legacy-folder", "c": [
                        { "id": existing_child, "k": "u", "t": "Existing", "u": "https://existing.example/", "a": 43 }
                    ] }
                ] },
                "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
            }),
            "",
        )
        .unwrap();
        let to = flat_from_engine(
            &json!({
                "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                    { "id": folder_id, "k": "f", "t": "Renamed Folder", "a": 999, "c": [
                        { "id": existing_child, "k": "u", "t": "Existing", "u": "https://existing.example/", "a": 43 }
                    ] }
                ] },
                "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
            }),
            "",
        )
        .unwrap();

        let ops = bookmark_ops(&from, &to, "");
        assert!(
            !ops.iter()
                .any(|op| op["op"] == "remove" && op["id"] == folder_id),
            "folder key difference must never emit destructive remove on an existing folder"
        );
        let mut live_chrome = flat_from_engine(
            &json!({
                "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                    { "id": folder_id, "k": "f", "t": "Old Folder", "a": 42, "key": "legacy-folder", "c": [
                        { "id": existing_child, "k": "u", "t": "Existing", "u": "https://existing.example/", "a": 43 },
                        { "id": concurrent_child, "k": "u", "t": "Concurrent", "u": "https://concurrent.example/", "a": 44 }
                    ] }
                ] },
                "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
            }),
            "",
        )
        .unwrap();
        let reply = strict_chrome_apply(&mut live_chrome, &ops, "");
        assert_eq!(reply["skipped"], 0);
        assert_eq!(live_chrome.nodes[&folder_id].title, "Renamed Folder");
        assert_eq!(live_chrome.nodes[&folder_id].added_at, 42);
        assert!(live_chrome.nodes.contains_key(&concurrent_child));
        assert_eq!(
            live_chrome.children[&folder_id],
            vec![existing_child, concurrent_child]
        );

        let local_native = Arc::new(tree_from_flat(&to, "", None, 10));
        let ReadWork::Apply {
            next_tree, to_send, ..
        } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer: engine_tree_from_flat(&live_chrome, ""),
            shadow: Some(Arc::new(from)),
            pending_attempt: None,
            shown_tree: None,
            synced_tree: None,
            current_tree: Some(local_native),
            rejected_urls: HashMap::new(),
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 20,
        })
        .expect("read work after folder key replacement")
        else {
            panic!("expected ReadWork::Apply");
        };
        assert!(to_send.is_empty());
        assert!(
            matches!(
                next_tree.get(&folder_id),
                Some(BookmarkNode::Folder { sync_key: None, .. })
            ),
            "the subsequent Chromium read must recover the cleared folder sync_key"
        );
    }

    #[test]
    fn failed_verification_of_raw_url_reads_canonical_baseline_before_later_invalid_edit() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("raw-fallback-a");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "A", "u": "https://old.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let chrome_read = Arc::clone(&chrome);
        let tree_count = Arc::clone(&tree_calls);
        let chrome_write = Arc::clone(&chrome);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                let n = tree_count.fetch_add(1, Ordering::Relaxed);
                if (1..=3).contains(&n) {
                    return Err(ardia_engine::EngineError::BadReply(
                        "transient verification error".into(),
                    ));
                }
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                let mut canonicalized = Vec::with_capacity(ops.len());
                for mut op in ops {
                    if op.get("op").and_then(Value::as_str) == Some("update")
                        && op.get("u").and_then(Value::as_str) == Some("https://new.example")
                        && let Some(obj) = op.as_object_mut()
                    {
                        obj.insert("u".into(), Value::String("https://new.example/".into()));
                    }
                    canonicalized.push(op);
                }
                Ok(strict_chrome_apply(&mut guard, &canonicalized, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://new.example".into()),
        })
        .unwrap();
        world.pump();
        assert_eq!(
            chrome.lock().nodes[&id_a].url.as_deref(),
            Some("https://new.example/")
        );

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://[bad".into()),
        })
        .unwrap();
        world.pump();

        assert_eq!(
            chrome.lock().nodes[&id_a].url.as_deref(),
            Some("https://new.example/")
        );
        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(
            matches!(
                stored.get(&id_a),
                Some(BookmarkNode::Url { url, .. }) if url == "https://[bad"
            ),
            "invalid edit after failed raw-URL verification must read canonical baseline and keep invalid URL editable"
        );
        assert!(
            app.bridge
                .lock()
                .bookmark_sync
                .engines
                .get("")
                .unwrap()
                .rejected_urls
                .contains_key(&id_a)
        );
    }

    #[test]
    fn unrelated_local_edit_does_not_hide_newer_chromium_url_for_previously_rejected_bookmark() {
        use ardia_state::actions::Action;

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_x = bookmark_uuid_for("rej-concurrent-x");
        let id_y = bookmark_uuid_for("rej-concurrent-y");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_x, "k": "u", "t": "X", "u": "https://old.example/", "a": 2 },
                { "id": id_y, "k": "u", "t": "Y", "u": "https://y.example/", "a": 3 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                Ok(strict_chrome_apply(&mut guard, &ops, ""))
            });

        let (tasks, waker) = manual_spawner(app);
        app.bridge.lock().bookmark_sync.engines.clear();
        drain_manual(app, "", &tasks, &waker, &|| app.engine_bookmarks_read(""));

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_x.as_str()),
            title: None,
            url: Some("https://[bad".into()),
        })
        .unwrap();
        drain_manual(app, "", &tasks, &waker, &|| {
            let bridge = app.bridge.lock();
            let entry = bridge.bookmark_sync.engines.get("").unwrap();
            !entry.busy
                && !entry.need_read
                && !entry.need_push
                && entry.rejected_urls.contains_key(&id_x)
        });

        world.engine.gate().hold_services(&["ac_bookmarks_tree"]);
        chrome.lock().nodes.get_mut(&id_x).unwrap().url =
            Some("https://chrome-new.example/".to_owned());
        let changed = ardia_engine::ServiceEvent {
            topic: "bookmarks.changed".into(),
            profile: Some("/mock/Default".into()),
            off_the_record: false,
            payload: json!({ "profile": "/mock/Default" }),
        };
        app.engine_bookmarks_changed(&changed);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while world.engine.gate().held().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            poll_once(app, &tasks, &waker);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        app.dispatch_action(Action::RenameBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_y.as_str()),
            title: "Renamed Y".into(),
        })
        .unwrap();
        world.engine.gate().stop_holding();
        world.engine.gate().release_all();

        drain_manual(app, "", &tasks, &waker, &|| {
            let bridge = app.bridge.lock();
            let entry = bridge.bookmark_sync.engines.get("").unwrap();
            !entry.busy && !entry.need_read && !entry.need_push
        });

        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert_eq!(stored.get(&id_y).unwrap().title(), "Renamed Y");
        assert!(
            matches!(
                stored.get(&id_x),
                Some(BookmarkNode::Url { url, .. }) if url == "https://chrome-new.example/"
            ),
            "unrelated local edit must not re-send old rejected URL and hide Chrome's newer URL"
        );
        assert_eq!(
            chrome.lock().nodes[&id_x].url.as_deref(),
            Some("https://chrome-new.example/")
        );
        assert_eq!(chrome.lock().nodes[&id_y].title, "Renamed Y");
        assert!(
            app.bridge
                .lock()
                .bookmark_sync
                .engines
                .get("")
                .unwrap()
                .rejected_urls
                .is_empty()
        );
    }

    #[test]
    fn apply_ops_bulk_append_and_interleaved_move_batches_preserve_order() {
        let (bar, other) = roots_for("");
        let existing_count = 3_000usize;
        let append_count = 2_000usize;
        let mut target_kids = Vec::with_capacity(existing_count);
        let mut existing_ids = Vec::with_capacity(existing_count);
        for i in 0..existing_count {
            let id = bookmark_uuid_for(&format!("append-existing-{i}"));
            target_kids.push(json!({
                "id": id,
                "k": "u",
                "t": format!("E{i}"),
                "u": format!("https://e{i}.example/"),
                "a": 100 + i as i64
            }));
            existing_ids.push(id);
        }
        let target = flat_from_engine(
            &json!({
                "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": target_kids },
                "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
            }),
            "",
        )
        .unwrap();

        let mut ops = Vec::with_capacity(append_count + 3);
        let mut appended_ids = Vec::with_capacity(append_count);
        for i in 0..append_count {
            let id = bookmark_uuid_for(&format!("append-new-{i}"));
            ops.push(json!({
                "op": "add",
                "id": id,
                "k": "u",
                "t": format!("A{i}"),
                "u": format!("https://a{i}.example/"),
                "a": 50_000 + i as i64,
                "parent": "bar",
                "index": existing_count + i
            }));
            appended_ids.push(id);
        }
        ops.push(json!({
            "op": "move",
            "id": existing_ids[0],
            "parent": "bar",
            "index": existing_count + append_count - 1
        }));
        let tail_after_move = bookmark_uuid_for("append-after-move");
        ops.push(json!({
            "op": "add",
            "id": tail_after_move,
            "k": "u",
            "t": "Tail",
            "u": "https://tail.example/",
            "a": 99_999,
            "parent": "bar"
        }));

        let applied = apply_ops(&target, &ops, "");
        let mut expected = Vec::with_capacity(existing_count + append_count + 1);
        expected.extend_from_slice(&existing_ids[1..]);
        expected.extend(appended_ids);
        expected.push(existing_ids[0].clone());
        expected.push(tail_after_move);
        assert_eq!(applied.children[&bar], expected);
    }

    #[test]
    fn second_invalid_url_edit_during_failed_verification_stays_editable() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("second-invalid-during-verify");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "A", "u": "https://old.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let tree_count = Arc::clone(&tree_calls);

        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                let n = tree_count.fetch_add(1, Ordering::Relaxed);
                if (1..=3).contains(&n) {
                    return Err(ardia_engine::EngineError::BadReply(
                        "transient read error".into(),
                    ));
                }
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                let mut filtered = Vec::new();
                for op in ops {
                    if op.get("op").and_then(Value::as_str) == Some("update")
                        && op
                            .get("u")
                            .and_then(Value::as_str)
                            .is_some_and(|u| u.contains('['))
                    {
                        continue;
                    }
                    filtered.push(op);
                }
                let reply = strict_chrome_apply(&mut guard, &filtered, "");
                Ok(json!({
                    "applied": reply["applied"].as_u64().unwrap_or(0) + 1,
                    "skipped": 0,
                    "invalid": []
                }))
            });

        let (tasks, waker) = manual_spawner(app);
        app.bridge.lock().bookmark_sync.engines.clear();
        drain_manual(app, "", &tasks, &waker, &|| app.engine_bookmarks_read(""));

        world.engine.gate().hold_services(&["ac_bookmarks_tree"]);
        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://[bad1".into()),
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while world.engine.gate().held().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            poll_once(app, &tasks, &waker);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://[bad2".into()),
        })
        .unwrap();
        world.engine.gate().stop_holding();
        world.engine.gate().release_all();

        drain_manual(app, "", &tasks, &waker, &|| {
            let bridge = app.bridge.lock();
            let entry = bridge.bookmark_sync.engines.get("").unwrap();
            !entry.busy
                && !entry.need_read
                && !entry.need_push
                && entry.verify_url_updates.is_empty()
        });

        assert_eq!(
            chrome.lock().nodes[&id_a].url.as_deref(),
            Some("https://old.example/")
        );
        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(
            matches!(
                stored.get(&id_a),
                Some(BookmarkNode::Url { url, .. }) if url == "https://[bad2"
            ),
            "second invalid edit during failed verification must stay editable in store"
        );
        let bridge = app.bridge.lock();
        let entry = bridge.bookmark_sync.engines.get("").unwrap();
        assert_eq!(
            entry.rejected_urls.get(&id_a),
            Some(&RejectedUrl {
                desired: "https://[bad2".into(),
                chromium_baseline: Some("https://old.example/".into()),
            })
        );
    }

    #[test]
    fn failed_verification_read_exhaustion_preserves_invalid_url_on_later_read() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("exhaust-verify-preserves-invalid");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "A", "u": "https://old.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let tree_count = Arc::clone(&tree_calls);

        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                let n = tree_count.fetch_add(1, Ordering::Relaxed);
                if (1..=3).contains(&n) {
                    return Err(ardia_engine::EngineError::BadReply(
                        "transient verification error".into(),
                    ));
                }
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                let mut filtered = Vec::new();
                for op in ops {
                    if op.get("op").and_then(Value::as_str) == Some("update")
                        && op
                            .get("u")
                            .and_then(Value::as_str)
                            .is_some_and(|u| u.contains('['))
                    {
                        continue;
                    }
                    filtered.push(op);
                }
                let reply = strict_chrome_apply(&mut guard, &filtered, "");
                Ok(json!({
                    "applied": reply["applied"].as_u64().unwrap_or(0) + 1,
                    "skipped": 0,
                    "invalid": []
                }))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://[bad".into()),
        })
        .unwrap();
        world.pump();
        assert_eq!(tree_calls.load(Ordering::Relaxed), 4);

        let changed = ardia_engine::ServiceEvent {
            topic: "bookmarks.changed".into(),
            profile: Some("/mock/Default".into()),
            off_the_record: false,
            payload: json!({ "profile": "/mock/Default" }),
        };
        app.engine_bookmarks_changed(&changed);
        world.pump();

        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(
            matches!(
                stored.get(&id_a),
                Some(BookmarkNode::Url { url, .. }) if url == "https://[bad"
            ),
            "later successful read after verification retry exhaustion must preserve editable invalid URL"
        );
        let bridge = app.bridge.lock();
        let entry = bridge.bookmark_sync.engines.get("").unwrap();
        assert!(entry.verify_url_updates.is_empty());
        assert_eq!(
            entry.rejected_urls.get(&id_a),
            Some(&RejectedUrl {
                desired: "https://[bad".into(),
                chromium_baseline: Some("https://old.example/".into()),
            })
        );
    }

    #[test]
    fn invalid_edit_after_canonicalized_url_during_failed_verification_stays_editable() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("canon-then-invalid-during-verify");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "A", "u": "https://old.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let tree_count = Arc::clone(&tree_calls);

        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                let n = tree_count.fetch_add(1, Ordering::Relaxed);
                if (1..=3).contains(&n) {
                    return Err(ardia_engine::EngineError::BadReply(
                        "transient read error".into(),
                    ));
                }
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                let mut filtered = Vec::new();
                for mut op in ops {
                    if op.get("op").and_then(Value::as_str) == Some("update")
                        && let Some(u) = op.get("u").and_then(Value::as_str)
                    {
                        if u.contains('[') {
                            continue;
                        }
                        if u == "https://new.example"
                            && let Some(obj) = op.as_object_mut()
                        {
                            obj.insert("u".into(), Value::String("https://new.example/".into()));
                        }
                    }
                    filtered.push(op);
                }
                let reply = strict_chrome_apply(&mut guard, &filtered, "");
                Ok(json!({
                    "applied": reply["applied"].as_u64().unwrap_or(0) + 1,
                    "skipped": 0,
                    "invalid": []
                }))
            });

        let (tasks, waker) = manual_spawner(app);
        app.bridge.lock().bookmark_sync.engines.clear();
        drain_manual(app, "", &tasks, &waker, &|| app.engine_bookmarks_read(""));

        world.engine.gate().hold_services(&["ac_bookmarks_tree"]);
        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://new.example".into()),
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while world.engine.gate().held().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            poll_once(app, &tasks, &waker);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://[bad".into()),
        })
        .unwrap();
        world.engine.gate().stop_holding();
        world.engine.gate().release_all();

        drain_manual(app, "", &tasks, &waker, &|| {
            let bridge = app.bridge.lock();
            let entry = bridge.bookmark_sync.engines.get("").unwrap();
            !entry.busy
                && !entry.need_read
                && !entry.need_push
                && entry.verify_url_updates.is_empty()
        });

        assert_eq!(
            chrome.lock().nodes[&id_a].url.as_deref(),
            Some("https://new.example/")
        );
        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(
            matches!(
                stored.get(&id_a),
                Some(BookmarkNode::Url { url, .. }) if url == "https://[bad"
            ),
            "invalid URL queued during failed verification after canonicalized update must stay editable"
        );
        assert!(!app.bookmarks_need_push(&app.store().snapshot()));
        let bridge = app.bridge.lock();
        let entry = bridge.bookmark_sync.engines.get("").unwrap();
        assert_eq!(
            entry.rejected_urls.get(&id_a),
            Some(&RejectedUrl {
                desired: "https://[bad".into(),
                chromium_baseline: Some("https://new.example/".into()),
            })
        );
    }

    #[test]
    fn recovery_with_pending_attempt_does_not_replay_superseded_rejected_url() {
        let (bar, other) = roots_for("");
        let id_x = bookmark_uuid_for("superseded-pending-x");
        let id_y = bookmark_uuid_for("superseded-pending-y");

        let base = Arc::new(
            flat_from_engine(
                &json!({
                    "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                        { "id": id_x, "k": "u", "t": "X", "u": "https://old.example/", "a": 2 },
                        { "id": id_y, "k": "u", "t": "Y1", "u": "https://y.example/", "a": 3 }
                    ] },
                    "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
                }),
                "",
            )
            .unwrap(),
        );
        let attempt = Arc::new(
            flat_from_engine(
                &json!({
                    "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                        { "id": id_x, "k": "u", "t": "X", "u": "https://old.example/", "a": 2 },
                        { "id": id_y, "k": "u", "t": "Y2", "u": "https://y.example/", "a": 3 }
                    ] },
                    "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
                }),
                "",
            )
            .unwrap(),
        );
        let current_flat = flat_from_engine(
            &json!({
                "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                    { "id": id_x, "k": "u", "t": "X", "u": "https://[bad", "a": 2 },
                    { "id": id_y, "k": "u", "t": "Y2", "u": "https://y.example/", "a": 3 }
                ] },
                "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
            }),
            "",
        )
        .unwrap();
        let current = Arc::new(tree_from_flat(&current_flat, "", None, 10));

        let mut rejected_urls = HashMap::new();
        rejected_urls.insert(
            id_x.clone(),
            RejectedUrl {
                desired: "https://[bad".into(),
                chromium_baseline: Some("https://old.example/".into()),
            },
        );
        let fetched = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_x, "k": "u", "t": "X", "u": "https://chrome-new.example/", "a": 2 },
                { "id": id_y, "k": "u", "t": "Y1", "u": "https://y.example/", "a": 3 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });

        let ReadWork::Apply {
            next_tree, to_send, ..
        } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer: fetched.clone(),
            shadow: Some(base),
            pending_attempt: Some(attempt),
            shown_tree: None,
            synced_tree: None,
            current_tree: Some(current),
            rejected_urls,
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 20,
        })
        .expect("recovery read with superseded rejected URL")
        else {
            panic!("expected ReadWork::Apply");
        };

        assert!(
            matches!(
                next_tree.get(&id_x),
                Some(BookmarkNode::Url { url, .. }) if url == "https://chrome-new.example/"
            ),
            "recovery with pending_attempt must adopt Chrome's newer URL instead of replaying superseded rejected URL"
        );
        assert_eq!(next_tree.get(&id_y).unwrap().title(), "Y2");
        assert!(
            !to_send
                .iter()
                .any(|op| op["id"] == id_x && op.get("u").is_some()),
            "recovery must not emit a URL update for superseded rejected bookmark X"
        );
        let mut sim = flat_from_engine(&fetched, "").unwrap();
        let reply = strict_chrome_apply(&mut sim, &to_send, "");
        assert_eq!(reply["skipped"], 0);
        assert_eq!(
            sim.nodes[&id_x].url.as_deref(),
            Some("https://chrome-new.example/")
        );
        assert_eq!(sim.nodes[&id_y].title, "Y2");
    }

    #[test]
    fn non_revert_edit_over_failed_verification_does_not_overwrite_later_external_chrome_url() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("no-push-over-unverified");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "A", "u": "https://old.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let tree_count = Arc::clone(&tree_calls);
        let apply_calls = Arc::new(AtomicUsize::new(0));
        let apply_count = Arc::clone(&apply_calls);
        let id_for_apply = id_a.clone();

        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                let n = tree_count.fetch_add(1, Ordering::Relaxed);
                if (1..=3).contains(&n) {
                    return Err(ardia_engine::EngineError::BadReply(
                        "transient read error".into(),
                    ));
                }
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let call = apply_count.fetch_add(1, Ordering::Relaxed);
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                let mut rewritten = Vec::with_capacity(ops.len());
                let mut saw_local = false;
                for mut op in ops {
                    if op.get("op").and_then(Value::as_str) == Some("update") {
                        let url_val = op.get("u").and_then(Value::as_str).map(str::to_owned);
                        if url_val.as_deref() == Some("https://new.example")
                            && let Some(obj) = op.as_object_mut()
                        {
                            obj.insert("u".into(), Value::String("https://new.example/".into()));
                        } else if url_val.as_deref() == Some("https://local.example/") {
                            saw_local = true;
                        }
                    }
                    rewritten.push(op);
                }
                let reply = strict_chrome_apply(&mut guard, &rewritten, "");
                if call == 1 && saw_local {
                    guard.nodes.get_mut(&id_for_apply).unwrap().url =
                        Some("https://external.example/".into());
                }
                Ok(reply)
            });

        let (tasks, waker) = manual_spawner(app);
        app.bridge.lock().bookmark_sync.engines.clear();
        drain_manual(app, "", &tasks, &waker, &|| app.engine_bookmarks_read(""));

        world.engine.gate().hold_services(&["ac_bookmarks_tree"]);
        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://new.example".into()),
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while world.engine.gate().held().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            poll_once(app, &tasks, &waker);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://local.example/".into()),
        })
        .unwrap();
        world.engine.gate().stop_holding();
        world.engine.gate().release_all();

        drain_manual(app, "", &tasks, &waker, &|| {
            let bridge = app.bridge.lock();
            let entry = bridge.bookmark_sync.engines.get("").unwrap();
            !entry.busy
                && !entry.need_read
                && !entry.need_push
                && entry.verify_url_updates.is_empty()
        });

        assert_eq!(
            chrome.lock().nodes[&id_a].url.as_deref(),
            Some("https://external.example/"),
            "external Chromium change after confirmed push must not be overwritten by older local URL"
        );
        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(
            matches!(
                stored.get(&id_a),
                Some(BookmarkNode::Url { url, .. }) if url == "https://external.example/"
            ),
            "store must adopt external Chromium URL cleanly"
        );
        assert_eq!(apply_calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn folder_to_url_rebase_updates_existing_url_in_place_preserving_invalid_url() {
        let (bar, other) = roots_for("");
        let node_id = bookmark_uuid_for("folder-to-url-invalid-inplace");

        let base = Arc::new(
            flat_from_engine(
                &json!({
                    "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                        { "id": node_id, "k": "f", "t": "Old Folder", "a": 2, "key": "stale-key", "c": [] }
                    ] },
                    "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
                }),
                "",
            )
            .unwrap(),
        );
        let desired_flat = flat_from_engine(
            &json!({
                "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                    { "id": node_id, "k": "u", "t": "Edited Leaf", "u": "https://[bad", "a": 5 }
                ] },
                "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
            }),
            "",
        )
        .unwrap();
        let current = Arc::new(tree_from_flat(&desired_flat, "", None, 10));
        let fetched = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": node_id, "k": "u", "t": "Valid Chrome Leaf", "u": "https://valid-chrome.example/", "a": 3, "key": "stale-key" }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });

        let ReadWork::Apply {
            fetched: fetched_flat,
            next_tree,
            to_send,
            url_updates,
            ..
        } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer: fetched,
            shadow: Some(base),
            pending_attempt: None,
            shown_tree: None,
            synced_tree: None,
            current_tree: Some(current),
            rejected_urls: HashMap::new(),
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 20,
        })
        .expect("folder to url invalid rebase")
        else {
            panic!("expected ReadWork::Apply");
        };

        assert!(
            !to_send
                .iter()
                .any(|op| op["op"] == "remove" && op["id"] == node_id),
            "existing Chromium URL must be updated in place rather than removed before invalid URL update"
        );
        assert!(
            to_send.iter().any(|op| op["op"] == "update"
                && op["id"] == node_id
                && op.get("key") == Some(&Value::Null)),
            "the in-place update clears the old key even when the URL is invalid"
        );
        assert!(
            matches!(
                next_tree.get(&node_id),
                Some(BookmarkNode::Url { sync_key: None, url, .. }) if url == "https://[bad"
            ),
            "next_tree must keep editable invalid URL and local sync_key"
        );

        let chrome_after_rejected_update = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": node_id, "k": "u", "t": "Edited Leaf", "u": "https://valid-chrome.example/", "a": 3 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let ReadWork::Apply {
            next_tree: verified_tree,
            to_send: verified_send,
            verified_rejected,
            ..
        } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer: chrome_after_rejected_update,
            shadow: Some(fetched_flat),
            pending_attempt: None,
            shown_tree: None,
            synced_tree: Some(Arc::clone(&next_tree)),
            current_tree: Some(next_tree),
            rejected_urls: HashMap::new(),
            verify_url_updates: url_updates,
            unconfirmed_keys: HashMap::new(),
            now: 30,
        })
        .expect("verification read after rejected in-place update")
        else {
            panic!("expected ReadWork::Apply");
        };
        assert!(verified_send.is_empty());
        assert!(matches!(
            verified_tree.get(&node_id),
            Some(BookmarkNode::Url { sync_key: None, url, .. }) if url == "https://[bad"
        ));
        assert_eq!(
            verified_rejected.get(&node_id),
            Some(&RejectedUrl {
                desired: "https://[bad".into(),
                chromium_baseline: Some("https://valid-chrome.example/".into()),
            })
        );
    }

    #[test]
    fn fourth_failed_read_after_verification_exhaustion_still_recovers_newer_url_edit() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("fourth-failed-read-recovers-c");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "A", "u": "https://old.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let tree_count = Arc::clone(&tree_calls);

        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                let n = tree_count.fetch_add(1, Ordering::Relaxed);
                if (1..=4).contains(&n) {
                    return Err(ardia_engine::EngineError::BadReply(
                        "transient read error".into(),
                    ));
                }
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                let mut rewritten = Vec::with_capacity(ops.len());
                for mut op in ops {
                    if op.get("op").and_then(Value::as_str) == Some("update")
                        && op.get("u").and_then(Value::as_str) == Some("https://new.example")
                        && let Some(obj) = op.as_object_mut()
                    {
                        obj.insert("u".into(), Value::String("https://new.example/".into()));
                    }
                    rewritten.push(op);
                }
                Ok(strict_chrome_apply(&mut guard, &rewritten, ""))
            });

        let (tasks, waker) = manual_spawner(app);
        app.bridge.lock().bookmark_sync.engines.clear();
        drain_manual(app, "", &tasks, &waker, &|| app.engine_bookmarks_read(""));

        world.engine.gate().hold_services(&["ac_bookmarks_tree"]);
        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://new.example".into()),
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while world.engine.gate().held().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            poll_once(app, &tasks, &waker);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://c.example/".into()),
        })
        .unwrap();
        world.engine.gate().stop_holding();
        world.engine.gate().release_all();

        drain_manual(app, "", &tasks, &waker, &|| {
            let bridge = app.bridge.lock();
            let entry = bridge.bookmark_sync.engines.get("").unwrap();
            !entry.busy && !entry.need_read && !entry.need_push
        });

        assert_eq!(
            chrome.lock().nodes[&id_a].url.as_deref(),
            Some("https://c.example/"),
            "newer URL edit must get its own canonical read retry budget and push once Chrome recovers on the 5th read"
        );
        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(matches!(
            stored.get(&id_a),
            Some(BookmarkNode::Url { url, .. }) if url == "https://c.example/"
        ));
        assert!(
            app.bridge
                .lock()
                .bookmark_sync
                .engines
                .get("")
                .unwrap()
                .paused_tree
                .is_none()
        );
    }

    #[test]
    fn persistent_read_failure_falls_back_to_pushing_newer_url_edit_and_survives_restart() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("persistent-read-fail-fallback-c");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "A", "u": "https://old.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let tree_count = Arc::clone(&tree_calls);

        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                let n = tree_count.fetch_add(1, Ordering::Relaxed);
                if n >= 1 {
                    return Err(ardia_engine::EngineError::BadReply(
                        "persistent read error".into(),
                    ));
                }
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                let mut rewritten = Vec::with_capacity(ops.len());
                for mut op in ops {
                    if op.get("op").and_then(Value::as_str) == Some("update")
                        && op.get("u").and_then(Value::as_str) == Some("https://new.example")
                        && let Some(obj) = op.as_object_mut()
                    {
                        obj.insert("u".into(), Value::String("https://new.example/".into()));
                    }
                    rewritten.push(op);
                }
                Ok(strict_chrome_apply(&mut guard, &rewritten, ""))
            });

        let (tasks, waker) = manual_spawner(app);
        app.bridge.lock().bookmark_sync.engines.clear();
        drain_manual(app, "", &tasks, &waker, &|| app.engine_bookmarks_read(""));

        world.engine.gate().hold_services(&["ac_bookmarks_tree"]);
        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://new.example".into()),
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while world.engine.gate().held().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            poll_once(app, &tasks, &waker);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://c.example/".into()),
        })
        .unwrap();
        world.engine.gate().stop_holding();
        world.engine.gate().release_all();

        drain_manual(app, "", &tasks, &waker, &|| {
            let bridge = app.bridge.lock();
            let entry = bridge.bookmark_sync.engines.get("").unwrap();
            !entry.busy && !entry.need_read && !entry.need_push
        });

        assert_eq!(
            chrome.lock().nodes[&id_a].url.as_deref(),
            Some("https://c.example/"),
            "exhausted canonical pre-read must fall back to pushing newer URL edit to Chromium"
        );
        assert_eq!(tree_calls.load(Ordering::Relaxed), 10);
        let persisted = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(!persisted.is_pending_engine(&id_a));

        chrome.lock().nodes.get_mut(&id_a).unwrap().title = "Renamed in Chrome".into();
        let chrome_after_restart = engine_tree_from_flat(&chrome.lock(), "");
        let ReadWork::Apply {
            next_tree, to_send, ..
        } = prepare_read_work(ReadInputs {
            engine: String::new(),
            answer: chrome_after_restart,
            shadow: None,
            pending_attempt: None,
            shown_tree: Some(Arc::clone(&persisted)),
            synced_tree: None,
            current_tree: Some(persisted),
            rejected_urls: HashMap::new(),
            verify_url_updates: HashMap::new(),
            unconfirmed_keys: HashMap::new(),
            now: 50,
        })
        .expect("cold start after restart")
        else {
            panic!("expected ReadWork::Apply");
        };
        assert!(to_send.is_empty());
        assert!(matches!(
            next_tree.get(&id_a),
            Some(BookmarkNode::Url { title, url, .. })
                if title == "Renamed in Chrome" && url == "https://c.example/"
        ));
    }

    #[test]
    fn delayed_url_edit_after_verification_exhaustion_pushes_when_reads_stay_broken() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("delayed-edit-persistent-read-fail");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "A", "u": "https://old.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let tree_count = Arc::clone(&tree_calls);

        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                let n = tree_count.fetch_add(1, Ordering::Relaxed);
                if n >= 1 {
                    return Err(ardia_engine::EngineError::BadReply(
                        "persistent read error".into(),
                    ));
                }
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                let mut rewritten = Vec::with_capacity(ops.len());
                for mut op in ops {
                    if op.get("op").and_then(Value::as_str) == Some("update")
                        && op.get("u").and_then(Value::as_str) == Some("https://new.example")
                        && let Some(obj) = op.as_object_mut()
                    {
                        obj.insert("u".into(), Value::String("https://new.example/".into()));
                    }
                    rewritten.push(op);
                }
                Ok(strict_chrome_apply(&mut guard, &rewritten, ""))
            });

        app.bridge.lock().bookmark_sync.engines.clear();
        world.pump();

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://new.example".into()),
        })
        .unwrap();
        world.pump();
        assert_eq!(tree_calls.load(Ordering::Relaxed), 4);
        assert_eq!(
            chrome.lock().nodes[&id_a].url.as_deref(),
            Some("https://new.example/")
        );

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://c.example/".into()),
        })
        .unwrap();
        world.pump();

        assert_eq!(
            chrome.lock().nodes[&id_a].url.as_deref(),
            Some("https://c.example/"),
            "delayed URL edit after verification exhaustion must fall back to pushing when canonical pre-reads exhaust"
        );
        assert_eq!(tree_calls.load(Ordering::Relaxed), 10);
        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(matches!(
            stored.get(&id_a),
            Some(BookmarkNode::Url { url, .. }) if url == "https://c.example/"
        ));
    }

    #[test]
    fn fallback_push_after_canonical_read_exhaustion_preserves_rejected_invalid_url_when_reads_recover()
     {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("fallback-push-preserves-invalid-on-recover");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "A", "u": "https://old.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let tree_count = Arc::clone(&tree_calls);

        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                let n = tree_count.fetch_add(1, Ordering::Relaxed);
                if (1..=9).contains(&n) {
                    return Err(ardia_engine::EngineError::BadReply(
                        "transient read error".into(),
                    ));
                }
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                let mut filtered = Vec::new();
                for mut op in ops {
                    if op.get("op").and_then(Value::as_str) == Some("update")
                        && let Some(u) = op.get("u").and_then(Value::as_str)
                    {
                        if u.contains('[') {
                            continue;
                        }
                        if u == "https://new.example"
                            && let Some(obj) = op.as_object_mut()
                        {
                            obj.insert("u".into(), Value::String("https://new.example/".into()));
                        }
                    }
                    filtered.push(op);
                }
                let reply = strict_chrome_apply(&mut guard, &filtered, "");
                Ok(json!({
                    "applied": reply["applied"].as_u64().unwrap_or(0) + 1,
                    "skipped": 0,
                    "invalid": []
                }))
            });

        let (tasks, waker) = manual_spawner(app);
        app.bridge.lock().bookmark_sync.engines.clear();
        drain_manual(app, "", &tasks, &waker, &|| app.engine_bookmarks_read(""));

        world.engine.gate().hold_services(&["ac_bookmarks_tree"]);
        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://new.example".into()),
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while world.engine.gate().held().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            poll_once(app, &tasks, &waker);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://[bad".into()),
        })
        .unwrap();
        world.engine.gate().stop_holding();
        world.engine.gate().release_all();

        drain_manual(app, "", &tasks, &waker, &|| {
            let bridge = app.bridge.lock();
            let entry = bridge.bookmark_sync.engines.get("").unwrap();
            !entry.busy && !entry.need_read && !entry.need_push
        });
        assert_eq!(tree_calls.load(Ordering::Relaxed), 10);
        assert_eq!(
            chrome.lock().nodes[&id_a].url.as_deref(),
            Some("https://new.example/")
        );

        let changed = ardia_engine::ServiceEvent {
            topic: "bookmarks.changed".into(),
            profile: Some("/mock/Default".into()),
            off_the_record: false,
            payload: json!({ "profile": "/mock/Default" }),
        };
        app.engine_bookmarks_changed(&changed);
        drain_manual(app, "", &tasks, &waker, &|| {
            let bridge = app.bridge.lock();
            let entry = bridge.bookmark_sync.engines.get("").unwrap();
            !entry.busy
                && !entry.need_read
                && !entry.need_push
                && entry.verify_url_updates.is_empty()
        });

        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(
            matches!(
                stored.get(&id_a),
                Some(BookmarkNode::Url { url, .. }) if url == "https://[bad"
            ),
            "rejected invalid URL sent via canonical fallback push must remain editable once reads recover"
        );
        let bridge = app.bridge.lock();
        let entry = bridge.bookmark_sync.engines.get("").unwrap();
        assert_eq!(
            entry.rejected_urls.get(&id_a),
            Some(&RejectedUrl {
                desired: "https://[bad".into(),
                chromium_baseline: Some("https://new.example/".into()),
            })
        );
    }

    #[test]
    fn fallback_push_transient_apply_error_gets_write_retry_budget_and_succeeds() {
        use ardia_state::actions::Action;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let world = crate::tab_lifecycle::tests::World::new(0);
        let app = &world.app;
        let (bar, other) = roots_for("");
        let id_a = bookmark_uuid_for("fallback-push-transient-apply-err");
        let initial = json!({
            "bar": { "id": bar, "k": "f", "t": "Bookmarks Bar", "a": 1, "c": [
                { "id": id_a, "k": "u", "t": "A", "u": "https://old.example/", "a": 2 }
            ] },
            "other": { "id": other, "k": "f", "t": "Other Bookmarks", "a": 1, "c": [] }
        });
        let chrome = Arc::new(Mutex::new(flat_from_engine(&initial, "").unwrap()));
        let chrome_read = Arc::clone(&chrome);
        let chrome_write = Arc::clone(&chrome);
        let tree_calls = Arc::new(AtomicUsize::new(0));
        let tree_count = Arc::clone(&tree_calls);
        let apply_calls = Arc::new(AtomicUsize::new(0));
        let apply_count = Arc::clone(&apply_calls);

        world
            .engine
            .set_service_handler("ac_bookmarks_watch", |_, _| Ok(json!({ "ok": true })));
        world
            .engine
            .set_service_handler("ac_bookmarks_tree", move |_, _| {
                let n = tree_count.fetch_add(1, Ordering::Relaxed);
                if (1..=6).contains(&n) {
                    return Err(ardia_engine::EngineError::BadReply(
                        "transient read error".into(),
                    ));
                }
                Ok(engine_tree_from_flat(&chrome_read.lock(), ""))
            });
        world
            .engine
            .set_service_handler("ac_bookmarks_apply", move |_, args| {
                let n = apply_count.fetch_add(1, Ordering::Relaxed);
                if n == 1 {
                    return Err(ardia_engine::EngineError::BadReply(
                        "transient apply error".into(),
                    ));
                }
                let ops = args
                    .get("ops")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut guard = chrome_write.lock();
                let mut rewritten = Vec::with_capacity(ops.len());
                for mut op in ops {
                    if op.get("op").and_then(Value::as_str) == Some("update")
                        && op.get("u").and_then(Value::as_str) == Some("https://new.example")
                        && let Some(obj) = op.as_object_mut()
                    {
                        obj.insert("u".into(), Value::String("https://new.example/".into()));
                    }
                    rewritten.push(op);
                }
                Ok(strict_chrome_apply(&mut guard, &rewritten, ""))
            });

        let (tasks, waker) = manual_spawner(app);
        app.bridge.lock().bookmark_sync.engines.clear();
        drain_manual(app, "", &tasks, &waker, &|| app.engine_bookmarks_read(""));

        world.engine.gate().hold_services(&["ac_bookmarks_tree"]);
        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://new.example".into()),
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while world.engine.gate().held().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            poll_once(app, &tasks, &waker);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }

        app.dispatch_action(Action::UpdateBookmark {
            profile: ProfileId::default_profile(),
            id: BookmarkId::new(id_a.as_str()),
            title: None,
            url: Some("https://c.example/".into()),
        })
        .unwrap();
        world.engine.gate().stop_holding();
        world.engine.gate().release_all();

        drain_manual(app, "", &tasks, &waker, &|| {
            let bridge = app.bridge.lock();
            let entry = bridge.bookmark_sync.engines.get("").unwrap();
            !entry.busy && !entry.need_read && !entry.need_push
        });

        assert_eq!(
            chrome.lock().nodes[&id_a].url.as_deref(),
            Some("https://c.example/"),
            "fallback push must get a fresh write retry budget after a transient apply error"
        );
        assert_eq!(apply_calls.load(Ordering::Relaxed), 3);
        let stored = app.store().snapshot().bookmarks.get("").unwrap().clone();
        assert!(matches!(
            stored.get(&id_a),
            Some(BookmarkNode::Url { url, .. }) if url == "https://c.example/"
        ));
        assert!(
            app.bridge
                .lock()
                .bookmark_sync
                .engines
                .get("")
                .unwrap()
                .paused_tree
                .is_none()
        );
    }
}
