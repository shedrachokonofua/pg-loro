//! `loro.patch`: CRDT edits from plain JSON operations.
//!
//! Agents and SQL callers describe intent ("set this field", "replace this text",
//! "move this block under that frame"); the database turns it into Loro ops under a
//! stable per-actor peer, so the result merges with every client like any other edit.
use crate::doc::Doc;
use crate::error::{Code, OrFail, fail};
use crate::metrics::{M, add};
use loro::{
    Container, ExpandType, LoroDoc, LoroList, LoroMap, LoroMovableList, LoroText, LoroTree,
    LoroValue, StyleConfig, StyleConfigMap, TreeID, TreeParentId, UpdateOptions, ValueOrContainer,
};
use serde_json::{Map, Value};
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Map,
    List,
    MovableList,
    Text,
    Tree,
}

impl Kind {
    fn parse(s: &str) -> Kind {
        match s {
            "map" => Kind::Map,
            "list" => Kind::List,
            "movable_list" | "movablelist" => Kind::MovableList,
            "text" => Kind::Text,
            "tree" => Kind::Tree,
            other => fail(Code::Invalid, &format!("unknown container kind '{other}'")),
        }
    }
    fn of(c: &Container) -> Option<Kind> {
        Some(match c {
            Container::Map(_) => Kind::Map,
            Container::List(_) => Kind::List,
            Container::MovableList(_) => Kind::MovableList,
            Container::Text(_) => Kind::Text,
            Container::Tree(_) => Kind::Tree,
            _ => return None,
        })
    }
}

pub struct Patcher<'a> {
    doc: &'a LoroDoc,
    aliases: HashMap<String, TreeID>,
    pub created: Map<String, Value>,
}

fn s<'v>(op: &'v Value, k: &str) -> Option<&'v str> {
    op.get(k).and_then(Value::as_str)
}
fn req<'v>(op: &'v Value, k: &str) -> &'v str {
    s(op, k).or_fail(Code::Invalid, &format!("patch op needs string field '{k}'"))
}
fn idx(op: &Value, k: &str) -> Option<usize> {
    op.get(k).map(|v| {
        v.as_u64().or_fail(
            Code::Invalid,
            &format!("patch op field '{k}' must be a non-negative integer"),
        ) as usize
    })
}

fn configure_styles(doc: &LoroDoc) {
    // Rich text marks: expand like a typical editor (bold extends while typing).
    let mut m = StyleConfigMap::new();
    for k in [
        "bold",
        "italic",
        "underline",
        "strike",
        "code",
        "highlight",
        "color",
    ] {
        m.insert(
            k.into(),
            StyleConfig {
                expand: ExpandType::After,
            },
        );
    }
    for k in ["link", "comment", "mention", "agent"] {
        m.insert(
            k.into(),
            StyleConfig {
                expand: ExpandType::None,
            },
        );
    }
    doc.config_text_style(m);
    doc.config_default_text_style(Some(StyleConfig {
        expand: ExpandType::After,
    }));
}

impl<'a> Patcher<'a> {
    pub fn new(doc: &'a LoroDoc) -> Self {
        configure_styles(doc);
        Patcher {
            doc,
            aliases: HashMap::new(),
            created: Map::new(),
        }
    }

    fn sub(&self, seg: &str) -> String {
        match seg.strip_prefix('$').and_then(|a| self.aliases.get(a)) {
            Some(id) => id.to_string(),
            None => seg.to_string(),
        }
    }

    fn segments(&self, path: &str) -> Vec<String> {
        let segs: Vec<String> = path
            .split('/')
            .filter(|p| !p.is_empty())
            .map(|p| self.sub(p))
            .collect();
        if segs.is_empty() {
            fail(Code::Invalid, "empty path");
        }
        segs
    }

    fn root(&self, name: &str, kind: Kind) -> Container {
        // Loro allows a Text "a" and a List "a" side by side; their projections would
        // collide in JSON, so a root name has one kind per document.
        if let Some(vc @ ValueOrContainer::Container(_)) = self.doc.get_by_str_path(name) {
            let ValueOrContainer::Container(c) = &vc else {
                unreachable!()
            };
            let empty = match vc.get_deep_value() {
                LoroValue::Null => true,
                LoroValue::String(s) => s.is_empty(),
                LoroValue::List(l) => l.is_empty(),
                LoroValue::Map(m) => m.is_empty(),
                _ => false,
            };
            if Kind::of(c) != Some(kind) && !empty {
                fail(
                    Code::Invalid,
                    &format!(
                        "root '{name}' is a {:?}, not a {:?}",
                        Kind::of(c).unwrap_or(Kind::Map),
                        kind
                    ),
                );
            }
        }
        match kind {
            Kind::Map => Container::Map(self.doc.get_map(name)),
            Kind::List => Container::List(self.doc.get_list(name)),
            Kind::MovableList => Container::MovableList(self.doc.get_movable_list(name)),
            Kind::Text => Container::Text(self.doc.get_text(name)),
            Kind::Tree => {
                let t = self.doc.get_tree(name);
                t.enable_fractional_index(0);
                Container::Tree(t)
            }
        }
    }

    fn lookup(&self, segs: &[String]) -> Option<Container> {
        match self.doc.get_by_str_path(&segs.join("/")) {
            Some(ValueOrContainer::Container(c)) => Some(c),
            _ => None,
        }
    }

    /// Resolve `path` to a container of `kind`, creating it (and map parents) if missing.
    fn container(&self, path: &str, kind: Kind) -> Container {
        let segs = self.segments(path);
        self.container_segs(&segs, kind)
    }

    fn container_segs(&self, segs: &[String], kind: Kind) -> Container {
        if segs.len() == 1 {
            return self.root(&segs[0], kind);
        }
        if let Some(c) = self.lookup(segs) {
            if Kind::of(&c) != Some(kind) {
                fail(
                    Code::Invalid,
                    &format!(
                        "'{}' is a {:?}, not a {:?}",
                        segs.join("/"),
                        Kind::of(&c),
                        kind
                    ),
                );
            }
            return c;
        }
        let parent = self.map_parent(&segs[..segs.len() - 1]);
        let key = segs.last().unwrap();
        let created = match kind {
            // Mergeable children: concurrent creation of the same path converges.
            Kind::Map => parent.ensure_mergeable_map(key).map(Container::Map),
            Kind::List => parent.ensure_mergeable_list(key).map(Container::List),
            Kind::MovableList => parent
                .ensure_mergeable_movable_list(key)
                .map(Container::MovableList),
            Kind::Text => parent.ensure_mergeable_text(key).map(Container::Text),
            Kind::Tree => parent.ensure_mergeable_tree(key).map(|t| {
                t.enable_fractional_index(0);
                Container::Tree(t)
            }),
        };
        created.or_fail(
            Code::Invalid,
            &format!("cannot create container at '{}'", segs.join("/")),
        )
    }

    /// Parent for a keyed write: a map, or a tree node's metadata map.
    fn map_parent(&self, segs: &[String]) -> LoroMap {
        if segs.len() >= 2 {
            if let Ok(node) = TreeID::try_from(segs[segs.len() - 1].as_str()) {
                if let Some(Container::Tree(t)) =
                    self.lookup(&segs[..segs.len() - 1]).or_else(|| {
                        (segs.len() == 2)
                            .then(|| Container::Tree(self.doc.get_tree(segs[0].as_str())))
                    })
                {
                    return t
                        .get_meta(node)
                        .or_fail(Code::Invalid, &format!("no tree node {node}"));
                }
            }
        }
        match self.container_segs(segs, Kind::Map) {
            Container::Map(m) => m,
            _ => unreachable!(),
        }
    }

    fn list_like(&self, path: &str) -> Container {
        let segs = self.segments(path);
        if let Some(c) = self.lookup(&segs) {
            if matches!(c, Container::List(_) | Container::MovableList(_)) {
                return c;
            }
        }
        self.container_segs(&segs, Kind::List)
    }

    fn text(&self, path: &str) -> LoroText {
        match self.container(path, Kind::Text) {
            Container::Text(t) => t,
            _ => unreachable!(),
        }
    }

    fn tree(&self, op: &Value) -> LoroTree {
        match self.container(req(op, "tree"), Kind::Tree) {
            Container::Tree(t) => t,
            _ => unreachable!(),
        }
    }

    fn node(&self, op: &Value, k: &str) -> TreeID {
        let raw = self.sub(req(op, k));
        TreeID::try_from(raw.as_str())
            .or_fail(Code::Invalid, &format!("invalid tree node id '{raw}'"))
    }

    fn parent(&self, op: &Value) -> TreeParentId {
        match op.get("parent") {
            None | Some(Value::Null) => TreeParentId::Root,
            Some(_) => TreeParentId::Node(self.node(op, "parent")),
        }
    }

    /// Insert `value` (or a new container described by `container`) into a map key.
    fn set_in_map(&self, m: &LoroMap, key: &str, op: &Value) {
        let value = op.get("value").cloned().unwrap_or(Value::Null);
        match s(op, "container") {
            None => m
                .insert(key, LoroValue::from(value))
                .or_fail(Code::Invalid, "map insert failed"),
            Some(k) => {
                let c = match Kind::parse(k) {
                    Kind::Map => m.insert_container(key, LoroMap::new()).map(Container::Map),
                    Kind::List => m
                        .insert_container(key, LoroList::new())
                        .map(Container::List),
                    Kind::MovableList => m
                        .insert_container(key, LoroMovableList::new())
                        .map(Container::MovableList),
                    Kind::Text => m
                        .insert_container(key, LoroText::new())
                        .map(Container::Text),
                    Kind::Tree => m
                        .insert_container(key, LoroTree::new())
                        .map(Container::Tree),
                }
                .or_fail(Code::Invalid, "cannot create container");
                self.fill(&c, &value);
            }
        }
    }

    /// Initial content for a newly created container.
    fn fill(&self, c: &Container, v: &Value) {
        match (c, v) {
            (_, Value::Null) => {}
            (Container::Text(t), Value::String(s)) => {
                t.insert(0, s).or_fail(Code::Invalid, "text insert failed")
            }
            (Container::Map(m), Value::Object(o)) => {
                for (k, v) in o {
                    m.insert(k, LoroValue::from(v.clone()))
                        .or_fail(Code::Invalid, "map insert failed");
                }
            }
            (Container::List(l), Value::Array(a)) => {
                for v in a {
                    l.push(LoroValue::from(v.clone()))
                        .or_fail(Code::Invalid, "list push failed");
                }
            }
            (Container::MovableList(l), Value::Array(a)) => {
                for v in a {
                    l.push(LoroValue::from(v.clone()))
                        .or_fail(Code::Invalid, "list push failed");
                }
            }
            _ => fail(Code::Invalid, "initial value does not match container kind"),
        }
    }

    fn insert_list(&self, c: &Container, at: Option<usize>, v: Value) {
        let r = match c {
            Container::List(l) => l.insert(at.unwrap_or(l.len()).min(l.len()), LoroValue::from(v)),
            Container::MovableList(l) => {
                l.insert(at.unwrap_or(l.len()).min(l.len()), LoroValue::from(v))
            }
            _ => fail(Code::Invalid, "target is not a list"),
        };
        r.or_fail(Code::Invalid, "list insert failed");
    }

    pub fn apply(&mut self, op: &Value) {
        let name = req(op, "op");
        match name {
            "set" => {
                let segs = self.segments(req(op, "path"));
                if segs.len() < 2 {
                    fail(
                        Code::Invalid,
                        "set needs a path of at least two segments (root/key)",
                    );
                }
                let (parent, key) = segs.split_at(segs.len() - 1);
                // A numeric key under a movable list sets that element.
                if let (Some(Container::MovableList(l)), Ok(i)) =
                    (self.lookup(parent), key[0].parse::<usize>())
                {
                    let v = op.get("value").cloned().unwrap_or(Value::Null);
                    l.set(i, LoroValue::from(v))
                        .or_fail(Code::Invalid, "list set failed");
                    return;
                }
                let m = self.map_parent(parent);
                self.set_in_map(&m, &key[0], op);
            }
            "merge" => {
                // Shallow-merge an object into a map: one op per key.
                let m = self.map_parent(&self.segments(req(op, "path")));
                let o = op
                    .get("value")
                    .and_then(Value::as_object)
                    .or_fail(Code::Invalid, "merge needs an object 'value'");
                for (k, v) in o {
                    if v.is_null()
                        && op
                            .get("null_deletes")
                            .and_then(Value::as_bool)
                            .unwrap_or(false)
                    {
                        m.delete(k).or_fail(Code::Invalid, "map delete failed");
                    } else {
                        m.insert(k, LoroValue::from(v.clone()))
                            .or_fail(Code::Invalid, "map insert failed");
                    }
                }
            }
            "delete" => {
                let segs = self.segments(req(op, "path"));
                if segs.len() < 2 {
                    fail(Code::Invalid, "delete needs root/key; use clear for roots");
                }
                let (parent, key) = segs.split_at(segs.len() - 1);
                let key = &key[0];
                match self.lookup(parent).or_else(|| {
                    (parent.len() == 1)
                        .then(|| self.doc.get_by_str_path(&parent[0]))
                        .flatten()
                        .and_then(|v| match v {
                            ValueOrContainer::Container(c) => Some(c),
                            _ => None,
                        })
                }) {
                    Some(Container::List(l)) => {
                        let i = key.parse::<usize>().or_fail(Code::Invalid, "list index");
                        l.delete(i, idx(op, "len").unwrap_or(1))
                            .or_fail(Code::Invalid, "list delete failed")
                    }
                    Some(Container::MovableList(l)) => {
                        let i = key.parse::<usize>().or_fail(Code::Invalid, "list index");
                        l.delete(i, idx(op, "len").unwrap_or(1))
                            .or_fail(Code::Invalid, "list delete failed")
                    }
                    Some(Container::Tree(t)) => {
                        let n =
                            TreeID::try_from(key.as_str()).or_fail(Code::Invalid, "tree node id");
                        t.delete(n).or_fail(Code::Invalid, "tree delete failed")
                    }
                    _ => self
                        .map_parent(parent)
                        .delete(key)
                        .or_fail(Code::Invalid, "map delete failed"),
                }
            }
            "clear" => match self.lookup(&self.segments(req(op, "path"))) {
                Some(Container::Map(m)) => m.clear().or_fail(Code::Invalid, "clear failed"),
                Some(Container::List(l)) => l.clear().or_fail(Code::Invalid, "clear failed"),
                Some(Container::MovableList(l)) => l.clear().or_fail(Code::Invalid, "clear failed"),
                Some(Container::Text(t)) => {
                    let n = t.len_unicode();
                    t.delete(0, n).or_fail(Code::Invalid, "clear failed")
                }
                _ => {}
            },
            "insert" | "push" => {
                let c = self.list_like(req(op, "path"));
                let at = if name == "push" {
                    None
                } else {
                    idx(op, "index")
                };
                if let Some(k) = s(op, "container") {
                    let v = op.get("value").cloned().unwrap_or(Value::Null);
                    let child = match (&c, Kind::parse(k)) {
                        (Container::List(l), Kind::Map) => l
                            .insert_container(at.unwrap_or(l.len()), LoroMap::new())
                            .map(Container::Map),
                        (Container::List(l), Kind::Text) => l
                            .insert_container(at.unwrap_or(l.len()), LoroText::new())
                            .map(Container::Text),
                        (Container::List(l), Kind::List) => l
                            .insert_container(at.unwrap_or(l.len()), LoroList::new())
                            .map(Container::List),
                        (Container::MovableList(l), Kind::Map) => l
                            .insert_container(at.unwrap_or(l.len()), LoroMap::new())
                            .map(Container::Map),
                        (Container::MovableList(l), Kind::Text) => l
                            .insert_container(at.unwrap_or(l.len()), LoroText::new())
                            .map(Container::Text),
                        (Container::MovableList(l), Kind::List) => l
                            .insert_container(at.unwrap_or(l.len()), LoroList::new())
                            .map(Container::List),
                        _ => fail(Code::Invalid, "unsupported nested container in list"),
                    }
                    .or_fail(Code::Invalid, "list insert failed");
                    self.fill(&child, &v);
                } else {
                    self.insert_list(&c, at, op.get("value").cloned().unwrap_or(Value::Null));
                }
            }
            "move" => match self.list_like(req(op, "path")) {
                Container::MovableList(l) => l
                    .mov(
                        idx(op, "from").or_fail(Code::Invalid, "move needs from"),
                        idx(op, "to").or_fail(Code::Invalid, "move needs to"),
                    )
                    .or_fail(Code::Invalid, "list move failed"),
                _ => fail(Code::Invalid, "move needs a movable_list"),
            },
            "text_insert" => self
                .text(req(op, "path"))
                .insert(idx(op, "index").unwrap_or(0), req(op, "text"))
                .or_fail(Code::Invalid, "text insert failed"),
            "text_append" => self
                .text(req(op, "path"))
                .push_str(req(op, "text"))
                .or_fail(Code::Invalid, "text append failed"),
            "text_delete" => self
                .text(req(op, "path"))
                .delete(
                    idx(op, "index").unwrap_or(0),
                    idx(op, "len").or_fail(Code::Invalid, "text_delete needs len"),
                )
                .or_fail(Code::Invalid, "text delete failed"),
            "text_splice" => {
                self.text(req(op, "path"))
                    .splice(
                        idx(op, "index").unwrap_or(0),
                        idx(op, "len").unwrap_or(0),
                        s(op, "text").unwrap_or(""),
                    )
                    .or_fail(Code::Invalid, "text splice failed");
            }
            "text_set" => {
                // Minimal diff against the current text: concurrent edits elsewhere survive.
                let t = self.text(req(op, "path"));
                let text = req(op, "text");
                let opts = UpdateOptions {
                    timeout_ms: Some(2_000.0),
                    use_refined_diff: true,
                };
                let r = if op
                    .get("by_line")
                    .and_then(Value::as_bool)
                    .unwrap_or(text.len() > 64 * 1024)
                {
                    t.update_by_line(text, opts)
                } else {
                    t.update(text, opts)
                };
                r.or_fail(Code::Limit, "text diff timed out");
            }
            "mark" | "unmark" => {
                let t = self.text(req(op, "path"));
                let start = idx(op, "start").unwrap_or(0);
                let end = idx(op, "end").unwrap_or(t.len_unicode());
                let key = req(op, "key");
                if name == "mark" {
                    let v = op.get("value").cloned().unwrap_or(Value::Bool(true));
                    t.mark(start..end, key, LoroValue::from(v))
                        .or_fail(Code::Invalid, "mark failed");
                } else {
                    t.unmark(start..end, key)
                        .or_fail(Code::Invalid, "unmark failed");
                }
            }
            "tree_create" => {
                let t = self.tree(op);
                let parent = self.parent(op);
                let id = match idx(op, "index") {
                    Some(i) => t.create_at(parent, i),
                    None => t.create(parent),
                }
                .or_fail(Code::Invalid, "tree create failed");
                if let Some(Value::Object(meta)) = op.get("meta") {
                    let m = t.get_meta(id).or_fail(Code::Internal, "node meta");
                    for (k, v) in meta {
                        self.set_in_map(&m, k, &serde_json::json!({ "value": v }));
                    }
                }
                if let Some(Value::Object(cs)) = op.get("containers") {
                    // e.g. {"body": {"kind": "text", "value": "Draft"}}
                    let m = t.get_meta(id).or_fail(Code::Internal, "node meta");
                    for (k, spec) in cs {
                        let kind = spec.get("kind").and_then(Value::as_str).unwrap_or("text");
                        let v = spec.get("value").cloned().unwrap_or(Value::Null);
                        self.set_in_map(
                            &m,
                            k,
                            &serde_json::json!({ "container": kind, "value": v }),
                        );
                    }
                }
                if let Some(a) = s(op, "as") {
                    self.aliases.insert(a.to_string(), id);
                    self.created
                        .insert(a.to_string(), Value::String(id.to_string()));
                }
            }
            "tree_move" => {
                let t = self.tree(op);
                let node = self.node(op, "node");
                let r = if op.get("after").is_some() {
                    t.mov_after(node, self.node(op, "after"))
                } else if op.get("before").is_some() {
                    t.mov_before(node, self.node(op, "before"))
                } else {
                    let p = self.parent(op);
                    match idx(op, "index") {
                        Some(i) => t.mov_to(node, p, i),
                        None => t.mov(node, p),
                    }
                };
                r.or_fail(Code::Invalid, "tree move failed");
            }
            "tree_delete" => {
                let t = self.tree(op);
                t.delete(self.node(op, "node"))
                    .or_fail(Code::Invalid, "tree delete failed");
            }
            other => fail(Code::Invalid, &format!("unknown patch op '{other}'")),
        }
        add(M::PatchOps, 1);
    }
}

/// Apply ops as one Loro change authored by `actor`.
pub fn run(d: &mut Doc, ops: &Value, actor: &str, message: Option<&str>) -> Map<String, Value> {
    let list: Vec<&Value> = match ops {
        Value::Array(a) => a.iter().collect(),
        Value::Object(_) => vec![ops],
        _ => fail(Code::Invalid, "ops must be a JSON object or array"),
    };
    if list.len() > 10_000 {
        fail(Code::Limit, "more than 10000 ops in one patch");
    }
    let t = crate::metrics::Timer::start();
    d.bind_actor(actor);
    let created = {
        let mut p = Patcher::new(&d.doc);
        for op in list {
            p.apply(op);
        }
        p.created
    };
    let mut msg = serde_json::json!({ "actor": actor });
    if let Some(m) = message {
        msg["message"] = Value::String(m.to_string());
    }
    d.doc.set_next_commit_message(&msg.to_string());
    d.doc.set_next_commit_origin("pg_loro");
    d.doc.commit();
    add(M::Patches, 1);
    t.done(crate::metrics::Phase::Patch, list_len_bytes(ops));
    created
}

fn list_len_bytes(ops: &Value) -> usize {
    serde_json::to_vec(ops).map(|v| v.len()).unwrap_or(0)
}
