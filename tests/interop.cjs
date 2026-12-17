// Cross-runtime test: Loro JS (WASM, what Orion and agents' clients run) <-> pg_loro (native Rust).
//   node tests/interop.cjs [image]     (needs Docker; DOCKER may point at the docker binary)
// Every byte exchanged is checked from both sides. Content is synthetic.
const { LoroDoc, LoroText, VersionVector } = require("loro-crdt");
const { execFileSync } = require("node:child_process");
const assert = require("node:assert/strict");

const docker = process.env.DOCKER || "docker";
const image = process.argv[2] || "pg-loro:pg19";
const name = `pg-loro-interop-${process.pid}`;
const hex = (b) => "decode('" + Buffer.from(b).toString("hex") + "','hex')";
const unhex = (s) => new Uint8Array(Buffer.from(s.trim(), "hex"));

execFileSync(docker, ["run", "-d", "--rm", "--name", name, "--network", "none", "--entrypoint", "sh", image, "-c",
  "initdb -D /tmp/db -U postgres -A trust >/dev/null && " +
  "pg_ctl -D /tmp/db -o \"-k /tmp -c listen_addresses='' -c shared_preload_libraries=pg_loro\" -l /tmp/log -w start >/dev/null && sleep infinity"]);
const sql = (q, quiet = false) =>
  execFileSync(docker, ["exec", "-i", name, "psql", "-h", "/tmp", "-U", "postgres", "-XqAt", "-v", "ON_ERROR_STOP=1"], {
    input: q,
    encoding: "utf8",
    stdio: ["pipe", "pipe", quiet ? "ignore" : "inherit"],
  });
const one = (q) => sql(q).trim();
function open(bytes) {
  const d = new LoroDoc();
  d.import(bytes);
  return d;
}
function update(d, edit) {
  const from = d.version();
  edit(d);
  d.commit();
  return d.export({ mode: "update", from });
}
let passed = 0;
function check(label, fn) {
  fn();
  passed++;
  console.log("  ok  " + label);
}

try {
  for (let i = 0; i < 50 && !/^1$/.test(safe(() => sql("SELECT 1", true).trim())); i++) execFileSync("sleep", ["0.2"]);
  sql("SET client_min_messages = warning; CREATE EXTENSION pg_loro; CREATE TABLE ws (id int PRIMARY KEY, doc bytea, data jsonb); SELECT loro.attach('ws','doc','data');");

  // A canvas + notes workspace created in JS (the Orion client).
  const base = new LoroDoc();
  base.setPeerId(1n);
  const tree = base.getTree("blocks");
  tree.enableFractionalIndex(0);
  const frame = tree.createNode();
  const note = tree.createNode();
  note.data.setContainer("body", new LoroText()).insert(0, "Draft");
  base.getMap("observations").set("baseline", 1);
  base.getText("reason").insert(0, "ac");
  base.commit();
  sql(`INSERT INTO ws VALUES (1, ${hex(base.export({ mode: "snapshot" }))}, NULL);`);

  check("raw JS snapshot is normalized by the binding and projected", () => {
    assert.equal(one("SELECT loro.is_document(doc) FROM ws"), "t");
    assert.equal(one("SELECT data #>> '{observations,baseline}' FROM ws"), "1");
    assert.equal(one("SELECT count(*) FROM loro.tree((SELECT doc FROM ws), 'blocks')"), "2");
  });

  // Concurrent JS edits: a human moves the block while an agent edits it; out-of-order delivery.
  const peer = open(base.export({ mode: "snapshot" }));
  const first = update(peer, (d) => d.getText("reason").insert(1, "b"));
  const second = update(peer, (d) => d.getText("reason").insert(2, "!"));
  const move = update(open(base.export({ mode: "snapshot" })), (d) => d.getTree("blocks").move(note.id, frame.id));
  const agent = update(open(base.export({ mode: "snapshot" })), (d) => {
    d.getTree("blocks").getNodeByID(note.id).data.get("body").insert(5, " 🧭");
    d.getMap("observations").set("cpu", 85);
  });
  const v0 = one("SELECT encode(loro.version(doc),'hex') FROM ws");
  for (const u of [second, move, agent, agent, first]) sql(`UPDATE ws SET doc = loro.apply(doc, ${hex(u)});`);

  check("out-of-order, duplicate and concurrent JS updates converge in PG", () => {
    assert.equal(one("SELECT loro.text(doc, 'reason') FROM ws"), "ab!c");
    assert.equal(one("SELECT loro.pending(doc) IS NULL FROM ws"), "t");
    assert.equal(one("SELECT data #>> '{observations,cpu}' FROM ws"), "85");
    assert.equal(one(`SELECT parent FROM loro.tree((SELECT doc FROM ws), 'blocks') WHERE id = '${note.id}'`), frame.id);
    assert.equal(one(`SELECT loro.text(doc, 'blocks/${note.id}/body') FROM ws`), "Draft 🧭");
  });

  // PG-side agent patch (mergeable containers, rich text marks, tree ops) read back in JS.
  sql(`UPDATE ws SET doc = loro.patch(doc, '[
     {"op":"set","path":"blocks/${note.id}/status","value":"reviewed"},
     {"op":"set","path":"findings/latency/p99","value":412},
     {"op":"text_insert","path":"summary","text":"root cause: lock"},
     {"op":"mark","path":"summary","start":0,"end":10,"key":"bold"},
     {"op":"tree_create","tree":"blocks","parent":"${frame.id}","as":"h","meta":{"kind":"hypothesis"}}
   ]', 'agent:investigator', 'first pass');`);
  const pgDoc = open(unhex(one("SELECT encode(loro.export_snapshot(doc),'hex') FROM ws")));

  check("PG patch is readable by Loro JS (maps, mergeable children, marks, tree)", () => {
    const j = pgDoc.toJSON();
    assert.equal(j.findings.latency.p99, 412);
    assert.equal(pgDoc.getTree("blocks").getNodeByID(note.id).data.get("status"), "reviewed");
    const delta = pgDoc.getText("summary").toDelta();
    assert.equal(delta[0].insert, "root cause");
    assert.equal(delta[0].attributes.bold, true);
    const kids = pgDoc.getTree("blocks").getNodeByID(frame.id).children().map((n) => n.data.get("kind"));
    assert.ok(kids.includes("hypothesis"));
    assert.deepEqual(JSON.parse(one("SELECT data::text FROM ws")), JSON.parse(JSON.stringify(pgDoc.getDeepValue ? pgDoc.toJSON() : j)));
  });

  check("concurrent creation of the same nested path converges (mergeable containers)", () => {
    const a = open(unhex(one("SELECT encode(loro.export_snapshot(doc),'hex') FROM ws")));
    // JS and PG both create findings/cpu without seeing each other: one map, both keys.
    const ua = update(a, (d) => d.getMap("findings").ensureMergeableMap("cpu").set("max", 99));
    sql(`UPDATE ws SET doc = loro.patch(doc, '{"op":"set","path":"findings/cpu/min","value":1}', 'agent:2');`);
    sql(`UPDATE ws SET doc = loro.apply(doc, ${hex(ua)});`);
    const f = JSON.parse(one("SELECT (data -> 'findings')::text FROM ws"));
    assert.deepEqual(f.cpu, { min: 1, max: 99 });
  });

  check("incremental sync: PG diff since a JS version reproduces PG state in JS", () => {
    const client = open(base.export({ mode: "snapshot" }));
    const r = one(`SELECT encode(update,'hex') || ':' || encode(server_version,'hex') FROM loro.sync((SELECT doc FROM ws), ${hex(client.version().encode())})`);
    const [upd, sv] = r.split(":");
    client.import(unhex(upd));
    assert.deepEqual(client.toJSON(), JSON.parse(one("SELECT data::text FROM ws")));
    assert.deepEqual(VersionVector.decode(unhex(sv)).toJSON(), client.version().toJSON());
    assert.equal(one(`SELECT loro.version_cmp(${hex(client.version().encode())}, loro.version(doc)) FROM ws`), "0");
  });

  check("journal deltas replay in JS to the same document", () => {
    const rows = sql("SELECT encode(update,'hex') FROM loro.journal ORDER BY seq").trim().split("\n");
    const replay = new LoroDoc();
    for (const r of rows) replay.import(unhex(r));
    assert.deepEqual(replay.toJSON(), JSON.parse(one("SELECT data::text FROM ws")));
  });

  check("stale JS update is refused when the client declares its read version", () => {
    const stale = open(base.export({ mode: "snapshot" }));
    const u = update(stale, (d) => d.getText("reason").insert(0, "X"));
    const out = sql(`DO $$ BEGIN
        UPDATE ws SET doc = loro.apply(doc, ${hex(u)}, decode('${v0}','hex'), 'error');
        RAISE EXCEPTION 'accepted';
      EXCEPTION WHEN serialization_failure THEN RAISE NOTICE 'refused'; END $$;`);
    assert.equal(out, "");
  });

  check("history: PG change log attributes JS and PG authors", () => {
    const rows = sql("SELECT coalesce(actor,'-') || '|' || coalesce(message,'-') FROM loro.changes((SELECT doc FROM ws))").trim().split("\n");
    assert.ok(rows.includes("agent:investigator|first pass"), rows.join(","));
  });

  check("compacted (shallow) PG document loads in JS and keeps syncing", () => {
    const shallow = unhex(one("SELECT encode(loro.export_shallow(doc),'hex') FROM ws"));
    const s = open(shallow);
    assert.ok(s.isShallow());
    assert.deepEqual(s.toJSON(), JSON.parse(one("SELECT data::text FROM ws")));
    const u = update(s, (d) => d.getMap("observations").set("after", true));
    sql(`UPDATE ws SET doc = loro.apply(loro.compact(doc), ${hex(u)});`);
    assert.equal(one("SELECT data #>> '{observations,after}' FROM ws"), "true");
  });

  check("fork in PG, edit in JS, merge proposal back", () => {
    const fork = unhex(one("SELECT encode(loro.export_snapshot(loro.fork(doc)),'hex') FROM ws"));
    const f = open(fork);
    const u = update(f, (d) => d.getMap("plan").set("alt", "rollback"));
    sql(`CREATE TABLE br AS SELECT loro.apply(loro.fork(doc), ${hex(u)}) AS doc FROM ws;`);
    assert.equal(one("SELECT string_agg(p, ',') FROM loro.branch_paths((SELECT doc FROM ws), (SELECT doc FROM br)) p"), "plan");
    sql("UPDATE ws SET doc = loro.apply(doc, loro.branch_diff(doc, (SELECT doc FROM br)));");
    assert.equal(one("SELECT data #>> '{plan,alt}' FROM ws"), "rollback");
  });

  console.log(`PASS: ${passed} interop checks between loro-crdt (JS/WASM) and pg_loro (PG19, native)`);
} finally {
  try {
    execFileSync(docker, ["stop", "-t", "0", name], { stdio: "ignore" });
  } catch {}
}

function safe(fn) {
  try {
    return fn();
  } catch {
    return "";
  }
}
