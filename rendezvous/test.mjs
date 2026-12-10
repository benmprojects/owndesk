// Checks a running rendezvous server end to end. Start one first:
//
//     npx wrangler dev --port 8787        (with OWNDESK_KEY=dev-key-0123456789abcdef in .dev.vars)
//     node test.mjs
//
// Or point it at a deployed one: OWNDESK_RV=https://… OWNDESK_KEY=… node test.mjs
import assert from "node:assert/strict";
import http from "node:http";
import https from "node:https";
import { randomBytes } from "node:crypto";

const base = (process.env.OWNDESK_RV || "http://127.0.0.1:8787").replace(/\/$/, "");
const key = process.env.OWNDESK_KEY || "dev-key-0123456789abcdef";
const ws = base.replace(/^http/, "ws");
const host = "TestHost_" + Math.random().toString(36).slice(2).padEnd(20, "x");
const auth = { authorization: `Bearer ${key}` };

const get = (path, headers = auth) => fetch(base + path, { headers });
const socket = (path, headers = auth) => new Promise((resolve, reject) => {
  const s = new WebSocket(ws + path, { headers });
  s.binaryType = "arraybuffer";
  s.inbox = [];
  s.waiting = [];
  s.addEventListener("message", e => (s.waiting.length ? s.waiting.shift()(e.data) : s.inbox.push(e.data)));
  s.addEventListener("open", () => resolve(s));
  s.addEventListener("error", () => reject(new Error(`could not open ${path}`)));
  s.next = (ms = 5000) => new Promise((yes, no) => {
    if (s.inbox.length) return yes(s.inbox.shift());
    const timer = setTimeout(() => no(new Error(`nothing arrived on ${path}`)), ms);
    s.waiting.push(data => { clearTimeout(timer); yes(data); });
  });
  s.closed = new Promise(yes => s.addEventListener("close", e => yes(e.code)));
});
// A WebSocket that never answers a close, like a host whose network vanished.
const silent = path => new Promise((resolve, reject) => {
  const to = new URL(base + path);
  const request = (to.protocol === "https:" ? https : http).request(to, {
    headers: { ...auth, connection: "Upgrade", upgrade: "websocket", "sec-websocket-version": "13", "sec-websocket-key": randomBytes(16).toString("base64") },
  });
  request.on("upgrade", (_, raw) => { raw.on("error", () => {}); raw.resume(); resolve(raw); });
  request.on("response", reply => { reply.resume(); reject(new Error(`${path} answered ${reply.statusCode}`)); });
  request.on("error", reject);
  request.end();
});
const step = async (name, run) => { await run(); console.log(`ok  ${name}`); };

await step("the front page needs no key and says nothing else", async () => {
  const r = await get("/", {});
  assert.equal(r.status, 200);
  assert.match(await r.text(), /^OwnDesk rendezvous server\s*$/);
});

await step("everything else needs the server key", async () => {
  assert.equal((await get(`/v1/status/${host}`, {})).status, 401);
  assert.equal((await get(`/v1/status/${host}`, { authorization: "Bearer wrong" })).status, 401);
  assert.equal((await get("/v1/ice", {})).status, 401);
  await assert.rejects(socket(`/v1/host/${host}`, {}));
  await assert.rejects(socket(`/v1/connect/${host}`, { authorization: "Bearer wrong" }));
});

await step("a host that is not connected is offline, and can't be reached", async () => {
  assert.deepEqual(await (await get(`/v1/status/${host}`)).json(), { online: false });
  await assert.rejects(socket(`/v1/connect/${host}`));
  assert.equal((await get(`/v1/connect/${host}`)).status, 426);
  assert.equal((await get("/v1/status/short")).status, 404);
});

await step("ICE servers include STUN", async () => {
  const ice = await (await get("/v1/ice")).json();
  assert.ok(ice.iceServers.some(s => s.urls.some(u => u.startsWith("stun:"))));
  console.log(`    relay configured: ${ice.relay}${ice.problem ? ` (${ice.problem})` : ""}`);
});

const control = await socket(`/v1/host/${host}`);

await step("a connected host is online and its pings are answered", async () => {
  assert.deepEqual(await (await get(`/v1/status/${host}`)).json(), { online: true });
  control.send("ping");
  assert.equal(await control.next(), "pong");
});

await step("the host can ask for ICE servers on its standing connection", async () => {
  control.send(JSON.stringify({ t: "ice", n: 7 }));
  const reply = JSON.parse(await control.next());
  assert.equal(reply.t, "ice");
  assert.equal(reply.n, 7);
  assert.ok(reply.iceServers.length >= 1);
});

await step("a device and the host are joined, and bytes pass both ways unchanged", async () => {
  const device = await socket(`/v1/connect/${host}`);
  const open = JSON.parse(await control.next());
  assert.equal(open.t, "open");
  assert.match(open.id, /^[0-9a-f]{32}$/);
  // Nobody else can take the host's end, and a made-up id leads nowhere.
  await assert.rejects(socket(`/v1/host/${host}/tunnel/${"0".repeat(32)}`));
  const end = await socket(`/v1/host/${host}/tunnel/${open.id}`);
  await assert.rejects(socket(`/v1/host/${host}/tunnel/${open.id}`));
  assert.equal(await device.next(), "ready");

  const big = new Uint8Array(60000).map((_, i) => (i * 31 + 7) & 255);
  for (let i = 0; i < 5; i++) device.send(big);
  for (let i = 0; i < 5; i++) assert.deepEqual(new Uint8Array(await end.next()), big);
  end.send(new Uint8Array([1, 2, 3]));
  assert.deepEqual(new Uint8Array(await device.next()), new Uint8Array([1, 2, 3]));

  // Closing one end closes the other.
  device.close(1000);
  assert.ok([1000, 1005].includes(await end.closed));
});

await step("two devices at once get separate tunnels", async () => {
  const [a, b] = await Promise.all([socket(`/v1/connect/${host}`), socket(`/v1/connect/${host}`)]);
  const ids = [JSON.parse(await control.next()).id, JSON.parse(await control.next()).id];
  assert.notEqual(ids[0], ids[1]);
  const ends = await Promise.all(ids.map(id => socket(`/v1/host/${host}/tunnel/${id}`)));
  assert.equal(await a.next(), "ready");
  assert.equal(await b.next(), "ready");
  ends[0].send(new Uint8Array([10]));
  ends[1].send(new Uint8Array([20]));
  const got = [new Uint8Array(await a.next())[0], new Uint8Array(await b.next())[0]].sort();
  assert.deepEqual(got, [10, 20]);
  for (const s of [a, b, ...ends]) s.close(1000);
});

await step("a newer host connection replaces the old one", async () => {
  const newer = await socket(`/v1/host/${host}`);
  assert.equal(await control.closed, 4000);
  assert.deepEqual(await (await get(`/v1/status/${host}`)).json(), { online: true });
  newer.close(1000);
  await newer.closed;
  await new Promise(r => setTimeout(r, 300));
  assert.deepEqual(await (await get(`/v1/status/${host}`)).json(), { online: false });
});

await step("a host connection that vanished without closing doesn't stand in for the live one", async () => {
  const roaming = "TestHost_" + Math.random().toString(36).slice(2).padEnd(20, "y");
  const gone = await silent(`/v1/host/${roaming}`);
  const live = await socket(`/v1/host/${roaming}`); // replaces it; the old end never answers
  assert.deepEqual(await (await get(`/v1/status/${roaming}`)).json(), { online: true });
  const device = await socket(`/v1/connect/${roaming}`);
  const open = JSON.parse(await live.next());
  assert.equal(open.t, "open");
  const end = await socket(`/v1/host/${roaming}/tunnel/${open.id}`);
  assert.equal(await device.next(), "ready");
  for (const s of [device, end, live]) s.close(1000);
  await live.closed;
  await new Promise(r => setTimeout(r, 300));
  // Only the dead connection is left: the host is offline, not an error.
  assert.deepEqual(await (await get(`/v1/status/${roaming}`)).json(), { online: false });
  await assert.rejects(silent(`/v1/connect/${roaming}`), /answered 503/);
  gone.destroy();
});

console.log("all passed");
process.exit(0);
