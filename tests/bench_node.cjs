// Baseline for docs/BENCHMARKS.md: the same synthetic workspaces and operations in
// loro-crdt (JS/WASM, same Rust core as pg_loro) under Node. Two modes:
//   stateless: bytes in -> decode -> op -> encode -> bytes out (what each pg_loro call does)
//   stateful:  the document stays decoded in memory (a Node sync server holding it)
//   node tests/bench_node.cjs [runs]
const { LoroDoc, LoroText } = require("loro-crdt");
const crypto = require("node:crypto");
const md5 = (s) => crypto.createHash("md5").update(s).digest("hex");
const RUNS = Number(process.argv[2] || 200);

// Mirrors mkdoc() in tests/10_bench.sh: one commit per block by one of five actors.
function mkdoc(blocks) {
  const d = new LoroDoc();
  const peers = [1n, 2n, 3n, 4n, 5n];
  for (let i = 1; i <= blocks; i++) {
    d.setPeerId(peers[i % 5]);
    const node = d.getTree("blocks").createNode();
    node.data.set("kind", "note");
    node.data.set("n", i);
    const body = [1, 2, 3, 4].map((g) => md5(String(i * 1000 + g))).join(" ");
    node.data.setContainer("body", new LoroText()).insert(0, `Observation ${i}: ${body}`);
    d.getMap("findings").set("k" + i, i);
    d.getList("events").push({ i, at: "agent:" + (i % 5) });
    d.commit();
  }
  d.setPeerId(9n);
  return d;
}

function time(fn, runs) {
  fn();
  const xs = [];
  for (let i = 0; i < runs; i++) {
    const t = process.hrtime.bigint();
    fn();
    xs.push(Number(process.hrtime.bigint() - t) / 1000);
  }
  xs.sort((a, b) => a - b);
  return `${Math.round(xs[Math.floor(xs.length / 2)])} / ${Math.round(xs[Math.floor(xs.length * 0.95)])}`;
}

const sizes = [["small", 10], ["medium", 300], ["large", 3000]];
const rows = {};
const add = (k, v) => (rows[k] ||= []).push(v);
for (const [name, n] of sizes) {
  const base = mkdoc(n);
  const behind = base.version();
  base.getMap("findings").set("last", 1);
  base.commit();
  const snap = base.export({ mode: "snapshot" });
  const client = LoroDoc.fromSnapshot(snap);
  client.setPeerId(77n);
  const v0 = client.version();
  client.getMap("client").set("x", 1);
  client.commit();
  const upd = client.export({ mode: "update", from: v0 });
  const r = (fn, runs = RUNS) => time(fn, runs);
  const open = () => LoroDoc.fromSnapshot(snap);
  add("bytes", snap.length);
  add("stateless: decode + toJSON", r(() => open().toJSON()));
  add("stateless: decode + set 1 field + export snapshot", r(() => { const d = open(); d.getMap("findings").set("hot", 1); d.commit(); d.export({ mode: "snapshot" }); }));
  add("stateless: decode + import 1 client update + export", r(() => { const d = open(); d.import(upd); d.export({ mode: "snapshot" }); }, 50));
  add("stateless: decode + diff for client 1 change behind", r(() => open().export({ mode: "update", from: behind }), 50));
  add("stateless: decode + compact (shallow snapshot)", r(() => { const d = open(); d.export({ mode: "shallow-snapshot", frontiers: d.oplogFrontiers() }); }, 20));
  const live = open();
  add("stateful: toJSON", r(() => live.toJSON()));
  add("stateful: set 1 field + commit", r(() => { live.getMap("findings").set("hot", Math.random()); live.commit(); }));
  add("stateful: set 1 field + export the update", r(() => { const v = live.version(); live.getMap("findings").set("hot", Math.random()); live.commit(); live.export({ mode: "update", from: v }); }));
  add("stateful: diff for client 1 change behind", r(() => live.export({ mode: "update", from: behind }), 50));
}
console.log(`loro-crdt ${require("loro-crdt/package.json").version}, node ${process.version}, µs median / p95, ${RUNS} runs\n`);
console.log("| Operation | small | medium | large |\n| --- | ---: | ---: | ---: |");
for (const [k, v] of Object.entries(rows)) console.log(`| ${k} | ${v.join(" | ")} |`);
