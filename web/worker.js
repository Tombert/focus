// Dedicated worker: hosts the Rust/WASM core + SQLite (OPFS).
// Protocol: in {id, op, args}  →  out {id, r} where r is a JSON string.
import init, { open, call, sync_now, attach_put, attach_get } from "./pkg/of_worker.js";

const queue = [];
let ready = false;

async function boot() {
  try {
    await init({ module_or_path: new URL("./pkg/of_worker_bg.wasm", import.meta.url) });
    const seed = crypto.getRandomValues(new Uint32Array(2));
    const r = await open(seed[0], seed[1]);
    ready = true;
    postMessage({ id: 0, r });
    for (const m of queue.splice(0)) handle(m);
  } catch (e) {
    postMessage({ id: 0, r: JSON.stringify({ err: "Failed to start: " + (e && e.message || e) }) });
  }
}

async function handle({ id, op, args }) {
  // Attachment bytes travel as ArrayBuffers (transferred, not copied), never through JSON.
  if (op === "attach.put") {
    postMessage({ id, r: attach_put(JSON.stringify(args.meta), new Uint8Array(args.bytes)) });
    return;
  }
  if (op === "attach.get") {
    const b = attach_get(args.id);
    postMessage({ id, r: JSON.stringify({ ok: { found: b.length > 0 } }), bytes: b.buffer }, [b.buffer]);
    return;
  }
  if (op === "sync") {
    postMessage({ id, r: await sync_now(!!args?.compact) });
    return;
  }
  postMessage({ id, r: call(op, args === undefined ? "" : JSON.stringify(args)) });
}

onmessage = (e) => (ready ? handle(e.data) : queue.push(e.data));
boot();
