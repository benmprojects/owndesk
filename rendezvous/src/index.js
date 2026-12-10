// OwnDesk rendezvous server: a Cloudflare Worker you deploy to your own
// account. It lets your devices reach your hosts when they are not on the same
// network and not on Tailscale.
//
// What it does:
//   * Each host keeps one WebSocket open to it ("I am here").
//   * A device asks to be connected to a host. The server tells the host,
//     the host opens a second WebSocket, and the server passes bytes between
//     the two. Those bytes are the same TLS connection the device would make
//     on the local network, pinned to the host's certificate, so this server
//     sees only ciphertext: it cannot read, change or impersonate anything.
//   * It hands out the STUN and (if you set one up) TURN relay addresses the
//     video connection uses.
//
// Everything needs the server key (the OWNDESK_KEY secret), so only your own
// devices and hosts can use your Cloudflare account. See README.md.

import { DurableObject } from "cloudflare:workers";

const HOST_ID = /^[A-Za-z0-9_-]{20,64}$/;
const MAX_TUNNELS = 32; // per host, open at once
const TURN_TTL = 86400; // seconds a relay credential lasts
const OPEN = 1; // a WebSocket's readyState while it can still send

const text = (body, status = 200) => new Response(body, { status, headers: { "content-type": "text/plain; charset=utf-8" } });
const json = (body, status = 200) => Response.json(body, { status, headers: { "cache-control": "no-store" } });

// Compares in constant time (both are hashed first, so lengths don't leak).
async function same(a, b) {
  const enc = new TextEncoder();
  const [x, y] = await Promise.all([crypto.subtle.digest("SHA-256", enc.encode(a)), crypto.subtle.digest("SHA-256", enc.encode(b))]);
  const [u, v] = [new Uint8Array(x), new Uint8Array(y)];
  let diff = 0;
  for (let i = 0; i < u.length; i++) diff |= u[i] ^ v[i];
  return diff === 0;
}

async function allowed(request, env) {
  const given = (request.headers.get("authorization") || "").replace(/^Bearer\s+/i, "");
  return Boolean(env.OWNDESK_KEY) && given.length > 0 && (await same(given, env.OWNDESK_KEY));
}

// STUN always; TURN relay addresses too when a TURN key is set.
async function iceServers(env) {
  const stun = { urls: ["stun:stun.cloudflare.com:3478"] };
  if (!env.TURN_KEY_ID || !env.TURN_KEY_API_TOKEN) return { iceServers: [stun], relay: false };
  try {
    const reply = await fetch(`https://rtc.live.cloudflare.com/v1/turn/keys/${env.TURN_KEY_ID}/credentials/generate-ice-servers`, {
      method: "POST",
      headers: { authorization: `Bearer ${env.TURN_KEY_API_TOKEN}`, "content-type": "application/json" },
      body: JSON.stringify({ ttl: TURN_TTL }),
    });
    if (!reply.ok) return { iceServers: [stun], relay: false, problem: `the TURN key was refused (${reply.status})` };
    const data = await reply.json();
    const servers = Array.isArray(data.iceServers) ? data.iceServers : [data.iceServers];
    const usable = servers.filter(s => s && s.urls);
    return { iceServers: usable.length ? usable : [stun], relay: usable.some(s => s.credential) };
  } catch (e) {
    return { iceServers: [stun], relay: false, problem: "could not reach the TURN service" };
  }
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    if (url.pathname === "/") return text("OwnDesk rendezvous server\n");
    if (!env.OWNDESK_KEY) return text("This server has no key yet. Set the OWNDESK_KEY secret (see README.md).\n", 503);
    if (!(await allowed(request, env))) return text("Wrong or missing server key.\n", 401);

    const parts = url.pathname.split("/").filter(Boolean); // ["v1", what, host, ...]
    if (parts[0] !== "v1") return text("Not found.\n", 404);
    if (parts[1] === "ice" && parts.length === 2) return json(await iceServers(env));

    const host = parts[2] || "";
    if (!["status", "host", "connect"].includes(parts[1]) || !HOST_ID.test(host)) return text("Not found.\n", 404);
    // One object per host holds its sockets, wherever in the world they connect.
    return env.HOSTS.get(env.HOSTS.idFromName(host)).fetch(request);
  },
};

export class HostRoom extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    // A host's "ping" is answered without waking this object.
    ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
  }

  // The host's live standing connection: the newest one that is still open.
  // One that was replaced, or whose network vanished, stays in the list
  // half-closed until its far end answers, which may be never.
  control() {
    let live = null;
    for (const ws of this.ctx.getWebSockets("control")) {
      if (ws.readyState !== OPEN) continue;
      const at = ws.deserializeAttachment()?.at || 0;
      if (!live || at >= live.at) live = { ws, at };
    }
    return live ? live.ws : null;
  }

  // The other end of a tunnel: sockets tagged with the same tunnel id.
  other(ws, id) {
    return this.ctx.getWebSockets(`t:${id}`).find(s => s !== ws) || null;
  }

  accept(tags, attachment) {
    const pair = new WebSocketPair();
    this.ctx.acceptWebSocket(pair[1], tags);
    pair[1].serializeAttachment(attachment);
    return [pair[1], new Response(null, { status: 101, webSocket: pair[0] })];
  }

  async fetch(request) {
    const parts = new URL(request.url).pathname.split("/").filter(Boolean);
    const [, what, , sub, id] = parts;

    if (what === "status") return json({ online: this.control() !== null });
    if (request.headers.get("upgrade")?.toLowerCase() !== "websocket") return text("Expected a WebSocket.\n", 426);

    if (what === "host" && parts.length === 3) {
      // The host's standing connection. A new one replaces the old.
      for (const old of this.ctx.getWebSockets("control")) {
        try { old.close(4000, "replaced by a newer connection"); } catch {}
      }
      return this.accept(["control"], { role: "control", at: Date.now() })[1];
    }

    if (what === "host" && sub === "tunnel" && id && parts.length === 5) {
      const client = this.ctx.getWebSockets(`t:${id}`).find(s => s.deserializeAttachment()?.role === "client");
      if (!client) return text("That connection is gone.\n", 404);
      if (this.ctx.getWebSockets(`t:${id}`).length > 1) return text("That connection is taken.\n", 409);
      const [end, response] = this.accept(["tunnel", `t:${id}`], { role: "host", id });
      try { client.send("ready"); } catch {
        // The device gave up while the host was on its way.
        end.close(1011, "the other end went away");
      }
      return response;
    }

    if (what === "connect" && parts.length === 3) {
      const control = this.control();
      if (!control) return text("That host is not connected to the rendezvous server.\n", 503);
      const open = this.ctx.getWebSockets("tunnel").filter(s => s.deserializeAttachment()?.role === "client").length;
      if (open >= MAX_TUNNELS) return text("Too many connections to that host.\n", 429);
      const tunnel = crypto.randomUUID().replaceAll("-", "");
      // Tell the host first, so a connection that turns out to be dead costs
      // nothing. The caller's address is for the host's log and lockouts only.
      try {
        control.send(JSON.stringify({ t: "open", id: tunnel, ip: request.headers.get("cf-connecting-ip") || "" }));
      } catch {
        try { control.close(1011, "could not be reached"); } catch {}
        return text("That host is not connected to the rendezvous server.\n", 503);
      }
      return this.accept(["tunnel", `t:${tunnel}`], { role: "client", id: tunnel })[1];
    }

    return text("Not found.\n", 404);
  }

  async webSocketMessage(ws, message) {
    const who = ws.deserializeAttachment() || {};
    if (who.role === "control") {
      if (typeof message !== "string") return;
      let ask;
      try { ask = JSON.parse(message); } catch { return; }
      if (ask.t !== "ice") return;
      const reply = JSON.stringify({ t: "ice", n: ask.n, ...(await iceServers(this.env)) });
      try { ws.send(reply); } catch {} // it may have closed while we asked
      return;
    }
    const peer = this.other(ws, who.id);
    if (!peer) {
      // A device must wait for "ready" before sending.
      ws.close(4001, "the other end is not connected");
      return;
    }
    try { peer.send(message); } catch { ws.close(1011, "the other end went away"); }
  }

  async webSocketClose(ws, code) {
    const who = ws.deserializeAttachment() || {};
    if (who.role !== "control") {
      const peer = this.other(ws, who.id);
      try { peer?.close(1000, "closed"); } catch {}
    }
    // Answer the close, so the socket leaves this object's list.
    try { ws.close(code === 1005 || code === 1006 ? 1000 : code, "closed"); } catch {}
  }

  async webSocketError(ws) {
    await this.webSocketClose(ws, 1011);
  }
}
