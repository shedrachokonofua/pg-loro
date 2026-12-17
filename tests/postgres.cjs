// Native Rust ↔ WASM test. All document content is synthetic.
const { LoroDoc, LoroText } = require("loro-crdt");
const { execFileSync } = require("node:child_process");
const assert = require("node:assert/strict");
const base = new LoroDoc();
const frame = base.getTree("blocks").createNode();
const note = base.getTree("blocks").createNode();
note.data.setContainer("body", new LoroText()).insert(0, "Draft");
base.getMap("observations").set("baseline", 1);
base.commit();
const snapshot = base.export({ mode: "snapshot" });
function open(bytes = snapshot) {
  const doc = new LoroDoc();
  doc.import(bytes);
  return doc;
}
function update(d, edit) {
  const from = d.version();
  edit(d);
  d.commit();
  return d.export({ mode: "update", from });
}
const peer = open();
const first = update(peer, (d) => d.getText("reason").insert(0, "a"));
const second = update(peer, (d) => d.getText("reason").insert(1, "b"));
const move = update(open(), (d) => d.getTree("blocks").move(note.id, frame.id));
const agent = update(open(), (d) => {
  d.getTree("blocks").getNodeByID(note.id).data.get("body").insert(5, " 🧭");
  d.getMap("observations").set("cpu", 85);
});
const sql = (b) => "decode('" + Buffer.from(b).toString("hex") + "','hex')";
const apply = (b) =>
  "UPDATE doc SET (s,p,v,j)=(SELECT * FROM loro.apply_update(s,p," +
  sql(b) +
  "));";
const script =
  [
    "set -eu",
    "export PGHOST=/tmp PGDATA=/tmp/pgdata PGDATABASE=postgres PGUSER=postgres",
    "initdb -A trust >/dev/null",
    "echo \"listen_addresses = ''\" >> $PGDATA/postgresql.conf",
    "echo \"unix_socket_directories = '/tmp'\" >> $PGDATA/postgresql.conf",
    "pg_ctl -l /tmp/log -w start >/dev/null",
    "psql -XqAt -v ON_ERROR_STOP=1 <<'SQL'",
    "CREATE EXTENSION pg_loro;",
    "CREATE TABLE doc(s bytea NOT NULL,p bytea NOT NULL,v bytea NOT NULL,j jsonb NOT NULL);",
    "INSERT INTO doc SELECT * FROM loro.apply_update(" +
      sql(snapshot) +
      ",''::bytea," +
      sql(second) +
      ");",
    "DO $$ BEGIN ASSERT (SELECT length(p)>0 FROM doc); END $$;",
    "SQL",
    "pg_ctl -m fast -l /tmp/log -w restart >/dev/null",
    "psql -XqAt -v ON_ERROR_STOP=1 <<'SQL'",
    "BEGIN;",
    apply(first),
    "ROLLBACK;",
    "DO $$ BEGIN ASSERT (SELECT length(p)>0 FROM doc); END $$;",
    apply(first),
    apply(move),
    apply(agent),
    apply(agent),
    "DO $$ BEGIN ASSERT (SELECT length(p)=0 AND j=loro.to_jsonb(s) AND j->>'reason'='ab' AND j#>>'{observations,cpu}'='85' FROM doc); END $$;",
    "SELECT encode(s,'hex'), encode(loro.diff(s,loro.version_vector(" +
      sql(snapshot) +
      ")),'hex'),encode(v,'hex') FROM doc;",
    "SQL",
  ].join("\n") + "\n";
const output = execFileSync(
  "docker",
  [
    "run",
    "--rm",
    "--network",
    "none",
    "-i",
    process.argv[2] || "aep-loro:lab",
    "sh",
  ],
  { input: script, encoding: "utf8" },
);
const [full, delta, version] = output
  .trim()
  .split("|")
  .map((s) => Buffer.from(s, "hex"));
const fromDelta = open();
fromDelta.import(delta);
for (const d of [open(full), fromDelta]) {
  const n = d.getTree("blocks").getNodeByID(note.id);
  assert.equal(n.parent().id, frame.id);
  assert.equal(n.data.get("body").toString(), "Draft 🧭");
  assert.equal(d.getText("reason").toString(), "ab");
  assert.equal(d.getMap("observations").get("cpu"), 85);
  assert.deepEqual(
    d.version().toJSON(),
    require("loro-crdt").VersionVector.decode(version).toJSON(),
  );
}
console.log(
  "PASS: PG19 and JS agree on snapshot, diff, vector, moved block, Unicode edit, observation, duplicate delivery, rollback and pending updates across restart",
);
