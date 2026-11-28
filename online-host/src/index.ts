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

const networkPath = new RegExp(`^/v1/networks/(${UUID})(?:/(save|invites)(?:/(${UUID}))?)?$`);
const bytes = new TextEncoder();
const readyDatabases = new WeakSet<database.Database>();
const privateHeaders = {
  "Cache-Control": "no-store",
  "Referrer-Policy": "no-referrer",
  "X-Content-Type-Options": "nosniff",
};
const invitationHelpPage = `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Open a shared RidgeCast network</title>
</head>
<body>
<main>
<h1>Open a shared RidgeCast network</h1>
<ol>
<li>Copy the complete invitation link from the address bar.</li>
<li>In RidgeCast, choose <strong>File → Open Shared Network…</strong>.</li>
<li>Paste the link and select <strong>Open Network</strong>.</li>
</ol>
<p>Share the link only with people you want to give access.</p>
</main>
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
      "Content-Security-Policy": "default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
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
