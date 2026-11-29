import * as database from "./database.js";
import { ADMIN_SECRET, ApiError, SECRET, UUID, parseCreate, parseInvite, parsePublish, parseSave, readJson } from "./input.js";

interface Env {
  DB: database.Database;
  RATE_LIMITER?: { limit(options: { key: string }): Promise<{ success: boolean }> };
  RIDGECAST_PUBLIC_ORIGIN?: string;
  RIDGECAST_MAINTENANCE?: string;
  RIDGECAST_PUBLISHER_TOKEN_SHA256?: string;
  RIDGECAST_INVITE_HMAC_KEY?: string;
}

const networkPath = new RegExp(`^/v1/networks/(${UUID})(?:/(save|invites|version)(?:/(${UUID}))?)?$`);
const bytes = new TextEncoder();
const readyDatabases = new WeakSet<database.Database>();
const privateHeaders = {
  "Cache-Control": "no-store",
  "Referrer-Policy": "no-referrer",
  "X-Content-Type-Options": "nosniff",
};
// Match the RidgeCast website palette and typography without fetching any assets.
const invitationStyles = `
:root {
  color-scheme: dark;
  --background: #11151b;
  --surface: #191f28;
  --text: #eef2f6;
  --muted: #b7c2d0;
  --border: #2a3340;
  --accent: #58bfff;
}
@media (prefers-color-scheme: light) {
  :root {
    color-scheme: light;
    --background: #ffffff;
    --surface: #f6f8fa;
    --text: #1b222c;
    --muted: #4b5563;
    --border: #d0d7de;
    --accent: #005fa3;
  }
}
* { box-sizing: border-box; }
body {
  margin: 0;
  background: var(--background);
  color: var(--text);
  font: 1rem/1.6 system-ui, -apple-system, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
}
.shell {
  width: min(100% - 2rem, 70rem);
  margin-inline: auto;
}
header {
  background: var(--surface);
  border-bottom: 1px solid var(--border);
}
.brand {
  display: flex;
  align-items: center;
  gap: .55rem;
  padding-block: .8rem;
  font-weight: 700;
}
main { padding-block: clamp(2rem, 7vw, 4.5rem); }
h1 {
  max-width: 20ch;
  margin: 0 0 .7rem;
  font-size: clamp(1.8rem, 5vw, 3rem);
  line-height: 1.12;
  letter-spacing: -.025em;
  text-wrap: balance;
}
.intro { margin: 0 0 1.5rem; color: var(--muted); }
.card {
  max-width: 43rem;
  padding: clamp(1.15rem, 4vw, 1.6rem);
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: .6rem;
}
.card > p:first-child { margin-block-start: 0; }
.actions { display: flex; flex-wrap: wrap; gap: .5rem; }
.actions > * {
  padding: .35rem .65rem;
  border: 1px solid var(--accent);
  border-radius: .35rem;
  background: var(--surface);
  color: var(--accent);
  font: inherit;
  font-weight: 600;
  cursor: pointer;
}
.actions > :focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
#clipboard-status:empty { display: none; }
.manual { margin-block: 1rem .5rem; }
ol { margin: 0; padding-inline-start: 1.55rem; }
li { padding-inline-start: .35rem; }
li + li { margin-block-start: .85rem; }
li::marker { color: var(--accent); font-weight: 700; }
.note {
  margin: 1.2rem 0 0;
  padding-block-start: 1rem;
  border-top: 1px solid var(--border);
  color: var(--muted);
}
`;
const invitationScript = `
(() => {
  const copy = document.getElementById("copy-invitation");
  const status = document.getElementById("clipboard-status");
  if (!navigator.clipboard?.writeText) return;
  copy.hidden = false;
  copy.addEventListener("click", async () => {
    const { href, origin, pathname, hash } = location;
    const isInvite = /^\\/v1\\/networks\\/${UUID}$/.test(pathname) && /^#[0-9a-f]{64}$/.test(hash);
    if (!isInvite || href !== origin + pathname + hash) {
      status.textContent = "Copy the full link from the original invitation.";
      return;
    }
    try {
      await navigator.clipboard.writeText(href);
      status.textContent = "Invitation copied. Paste it into RidgeCast and check the host.";
    } catch {
      status.textContent = "Clipboard access was unavailable. Copy the link manually.";
    }
  });
})();
`;
const invitationHelpPage = `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Open a shared RidgeCast network</title>
<style>${invitationStyles}</style>
</head>
<body>
<header>
<div class="shell brand">
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128" width="28" height="28" aria-hidden="true">
<path d="M36 16h56l24 48-24 48H36L12 64z" fill="#10151c" stroke="#2d3748" stroke-width="3" stroke-linejoin="round"/>
<path d="M36 16h56l24 48-24 48H36L12 64l24-48v96M92 16 64 64l28 48" fill="none" stroke="#7c8796" stroke-width="6" stroke-linecap="round" stroke-linejoin="round"/>
<g fill="#0098ff" stroke="#0f141b" stroke-width="3">
<circle cx="36" cy="16" r="10"/><circle cx="92" cy="16" r="10"/><circle cx="116" cy="64" r="10"/>
<circle cx="92" cy="112" r="10"/><circle cx="36" cy="112" r="10"/><circle cx="12" cy="64" r="10"/>
<circle cx="64" cy="64" r="11"/>
</g>
</svg>
RidgeCast
</div>
</header>
<main class="shell">
<h1>Open a shared RidgeCast network</h1>
<p class="intro">This invitation opens in the RidgeCast desktop app.</p>
<div class="card">
<p>If you used the Windows installer, copy the invitation link before opening RidgeCast.</p>
<div class="actions">
<button type="button" id="copy-invitation" hidden>Copy invitation link</button>
<a href="ridgecast://open-shared-network" rel="noreferrer">Open in RidgeCast</a>
</div>
<p id="clipboard-status" role="status"></p>
<p class="manual">You can open the invitation manually on any platform.</p>
<ol>
<li>Copy the full link from the original invitation or the address bar, including everything after <b>#</b>.</li>
<li>In RidgeCast, choose <strong>File → Open Shared Network…</strong></li>
<li>Paste the link, check that the host is the one you expected, and select <strong>Open Network</strong>.</li>
</ol>
<p class="note">Anyone with this link can use it. Share it only with people you want to have access.</p>
</div>
</main>
<script>${invitationScript}</script>
</body>
</html>`;

function encodeHex(buffer: ArrayBuffer | Uint8Array): string {
  return Array.from(new Uint8Array(buffer), (byte) => byte.toString(16).padStart(2, "0")).join("");
}

function decodeHex(value: string): Uint8Array<ArrayBuffer> {
  const result = new Uint8Array(value.length / 2);
  for (let index = 0; index < result.length; index += 1) {
    result[index] = Number.parseInt(value.slice(index * 2, index * 2 + 2), 16);
  }
  return result;
}

function json(body: unknown, status = 200) {
  return Response.json(body, { status, headers: privateHeaders });
}

function acceptsHtml(request: Request): boolean {
  const accept = request.headers.get("Accept");
  if (!accept) return false;
  // Split at media-range delimiters, preserving commas in quoted parameters.
  const ranges = accept.match(/(?:[^",]|"(?:[^"\\]|\\.)*")+/g) ?? [];
  return ranges.some((range) => {
    const [media, ...parameters] = range.match(/(?:[^";]|"(?:[^"\\]|\\.)*")+/g) ?? [];
    if (media?.trim().toLowerCase() !== "text/html") return false;
    const quality = parameters.find((parameter) => /^\s*q\s*=/i.test(parameter));
    if (quality === undefined) return true;
    const weight = /^\s*q\s*=\s*(0(?:\.\d{0,3})?|1(?:\.0{0,3})?)\s*$/i.exec(quality);
    return weight !== null && Number(weight[1]) > 0;
  });
}

function invitationHelp() {
  return new Response(invitationHelpPage, {
    headers: {
      ...privateHeaders,
      "Content-Type": "text/html; charset=utf-8",
      "Content-Security-Policy": "default-src 'none'; style-src 'sha256-C0NmrUBytQZ0E2Esd0ShhQJwn/LQlavoJnoTCItvDmM='; script-src 'sha256-PHyT50rqL0RKvVw2MhkwsMFg8fmzVAWIR8Gi0j6IZEw='; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
      "Permissions-Policy": "clipboard-read=(), clipboard-write=(self)",
      "Vary": "Accept, Authorization",
      "X-Frame-Options": "DENY",
    },
  });
}

function configuredOrigin(value: string | undefined): string | null {
  if (!value) return null;
  try {
    const url = new URL(value);
    const loopback = url.protocol === "http:" && ["127.0.0.1", "localhost", "[::1]"].includes(url.hostname);
    return url.origin === value && (url.protocol === "https:" || loopback) ? value : null;
  } catch {
    return null;
  }
}

type ReadyEnv = Env & Required<Pick<Env, "RIDGECAST_PUBLISHER_TOKEN_SHA256" | "RIDGECAST_INVITE_HMAC_KEY">>;

function usable(env: Env): env is ReadyEnv {
  return env.RIDGECAST_MAINTENANCE === "false" && env.DB &&
    SECRET.test(env.RIDGECAST_PUBLISHER_TOKEN_SHA256 ?? "") &&
    SECRET.test(env.RIDGECAST_INVITE_HMAC_KEY ?? "");
}

async function ready(env: Env) {
  const db = env.DB;
  if (readyDatabases.has(db)) return true;
  try {
    const row = await db.prepare(`
      SELECT count(*) AS total FROM sqlite_schema
      WHERE name IN ('networks', 'nodes', 'invites', 'save_receipts', 'apply_save',
                     'reserved_owned_network_ids', 'networks_admin_digest', 'reject_reserved_network_id',
                     'reserve_owned_network_id', 'admin_save_request', 'apply_admin_save')
    `).first<{ total: number }>();
    if (row?.total === 11) {
      readyDatabases.add(db);
      return true;
    }
  } catch {
    // Retry an unavailable or incomplete database on the next probe.
  }
  return false;
}

function hmac(key: string) {
  return crypto.subtle.importKey("raw", decodeHex(key), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
}

async function sign(key: CryptoKey, message: string) {
  return encodeHex(await crypto.subtle.sign("HMAC", key, bytes.encode(message)));
}

function inviteDigest(key: CryptoKey, id: string, token: string) {
  return sign(key, `ridgecast-invite-v1\0${id}\0${token}`);
}

function networkEpoch(key: CryptoKey, id: string) {
  return sign(key, `ridgecast-epoch-v1\0${id}`);
}

async function authorize(request: Request, digest: string, key: CryptoKey, id?: string): Promise<database.Actor> {
  const token = /^Bearer (\S+)$/i.exec(request.headers.get("Authorization") ?? "")?.[1] ?? "";
  if (ADMIN_SECRET.test(token) && id) {
    const hash = await crypto.subtle.digest("SHA-256", bytes.encode(token));
    return { kind: "admin", key: encodeHex(hash) };
  }
  if (!SECRET.test(token)) throw new ApiError(401, "access_denied");
  const hash = await crypto.subtle.digest("SHA-256", bytes.encode(token));
  const subtle = crypto.subtle as SubtleCrypto & {
    timingSafeEqual(left: BufferSource, right: BufferSource): boolean;
  };
  if (subtle.timingSafeEqual(hash, decodeHex(digest))) return { kind: "publisher", key: `p:${digest}` };
  if (!id) throw new ApiError(401, "access_denied");
  return { kind: "invite", key: await inviteDigest(key, id, token) };
}

async function route(request: Request, env: Env): Promise<Response> {
  const url = new URL(request.url);
  const origin = configuredOrigin(env.RIDGECAST_PUBLIC_ORIGIN);
  if (origin && url.origin !== origin) throw new ApiError(401, "access_denied");
  if (url.search) throw new ApiError(400, "invalid_route");
  const enabled = origin && usable(env);
  if (enabled && env.RATE_LIMITER) {
    const key = request.headers.get("CF-Connecting-IP") ?? "unknown";
    if (!(await env.RATE_LIMITER.limit({ key })).success) throw new ApiError(429, "rate_limited");
  }
  if (request.method === "GET" && url.pathname === "/v1/health") {
    return json({ api_version: 1, ready: Boolean(enabled && await ready(env)) });
  }
  if (!enabled) throw new ApiError(503, "maintenance");
  const onCollection = url.pathname === "/v1/networks";
  const onCreate = url.pathname === "/v1/networks/create";
  const match = networkPath.exec(url.pathname);
  if (!onCollection && !onCreate && !match) throw new ApiError(404, "not_found");
  const [, id, resource, inviteId] = match ?? [];
  if (inviteId && resource !== "invites") throw new ApiError(404, "not_found");
  if (id && !resource && request.method === "GET" && !request.headers.has("Authorization")
      && url.href === `${origin}${url.pathname}` && acceptsHtml(request)) {
    return invitationHelp();
  }
  const key = await hmac(env.RIDGECAST_INVITE_HMAC_KEY);
  const actor = await authorize(request, env.RIDGECAST_PUBLISHER_TOKEN_SHA256, key, id);
  const db = env.DB;
  if (onCreate) {
    if (request.method === "POST") {
      const { id, title, adminToken } = parseCreate((await readJson(request)).value);
      const digest = encodeHex(await crypto.subtle.digest("SHA-256", bytes.encode(adminToken)));
      await database.createOwned(db, id, title, digest);
      return json({});
    }
  } else if (onCollection) {
    if (request.method === "GET") return json(await database.listNetworks(db));
    if (request.method === "POST") {
      const publication = parsePublish((await readJson(request)).value);
      const newId = crypto.randomUUID();
      await database.publish(db, newId, publication.title, publication.meta, publication.nodes);
      return json(await database.snapshot(db, newId, actor, await networkEpoch(key, newId)));
    }
  } else if (!resource && request.method === "GET") {
    return json(await database.snapshot(db, id, actor, await networkEpoch(key, id)));
  } else if (resource === "version") {
    if (request.method !== "GET") throw new ApiError(405, "method_not_allowed");
    return json(await database.version(db, id, actor, await networkEpoch(key, id)));
  } else if (resource === "save" && request.method === "POST") {
    // Reject unauthorized requests before reading their bodies. The D1
    // trigger checks grant freshness again with the save and receipt.
    if (await database.accessTo(db, id, actor) === "view") throw new ApiError(403, "forbidden");
    const { value, raw } = await readJson(request);
    const parsed = parseSave(value);
    const bodyHash = encodeHex(await crypto.subtle.digest("SHA-256", raw));
    return json(await database.save(db, id, actor, {
      ...parsed,
      bodyHash,
      epochValid: parsed.epoch === await networkEpoch(key, id),
    }));
  } else {
    const access = await database.accessTo(db, id, actor);
    if (access !== "publisher" && access !== "admin") {
      throw new ApiError(403, "forbidden");
    }
    if (!resource && request.method === "DELETE") {
      await database.deleteNetwork(db, id, actor);
      return json({});
    }
    if (resource === "invites" && !inviteId && request.method === "GET") {
      return json(await database.listInvites(db, id, actor, await networkEpoch(key, id)));
    }
    if (resource === "invites" && !inviteId && request.method === "POST") {
      const invite = parseInvite((await readJson(request)).value);
      const newInviteId = crypto.randomUUID();
      const token = encodeHex(crypto.getRandomValues(new Uint8Array(32)));
      const role = invite.access === "view" ? "View" : "Edit";
      await database.createInvite(
        db, id, actor, newInviteId, await inviteDigest(key, id, token), await networkEpoch(key, id),
        { ...invite, label: invite.label ?? `${role} invitation (${newInviteId})` },
      );
      return json({ id: newInviteId, token });
    }
    if (resource === "invites" && inviteId && request.method === "DELETE") {
      await database.deleteInvite(db, id, actor, inviteId);
      return json({});
    }
  }
  throw new ApiError(405, "method_not_allowed");
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    try {
      return await route(request, env);
    } catch (error) {
      if (error instanceof ApiError) return json({ error: error.code }, error.status);
      // D1 and request errors can contain bound data or HTTP context.
      console.error("RidgeCast online network request failed");
      return json({ error: "unavailable" }, 503);
    }
  },
  async scheduled(_event: unknown, env: Env) {
    if (env.RIDGECAST_MAINTENANCE !== "false") return;
    try {
      await database.cleanupReceipts(env.DB);
    } catch {
      console.error("RidgeCast online network receipt cleanup failed");
    }
  },
};
