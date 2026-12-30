import assert from "node:assert/strict";
import { createHash, randomBytes, randomUUID } from "node:crypto";
import { readdir, readFile } from "node:fs/promises";
import { after, before, test } from "node:test";
import { runInNewContext } from "node:vm";
import { Miniflare, convertV4MiniflareOptions } from "miniflare";
import * as database from "../dist/database.js";
import { parseSave } from "../dist/input.js";

const origin = "https://networks.example.test";
const publisher = "a".repeat(64);
const env = {
  RIDGECAST_PUBLIC_ORIGIN: origin,
  RIDGECAST_MAINTENANCE: "false",
  RIDGECAST_PUBLISHER_TOKEN_SHA256: createHash("sha256").update(publisher).digest("hex"),
  RIDGECAST_INVITE_HMAC_KEY: "b".repeat(64),
};

const workerOptions = (bindings = env) => convertV4MiniflareOptions({
  modules: ["index", "database", "input"].map((module) => ({
    type: "ESModule",
    path: `dist/${module}.js`,
  })),
  compatibilityDate: "2026-11-23",
  d1Databases: { DB: "online-test" },
  bindings,
});
const worker = new Miniflare(workerOptions());

async function migrate(db, include = () => true) {
  // Keep complete statements and the trigger body intact for D1.
  const directory = new URL("../migrations/", import.meta.url);
  const migrations = (await readdir(directory)).filter((file) => file.endsWith(".sql") && include(file)).sort();
  for (const file of migrations) {
    const sql = await readFile(new URL(file, directory), "utf8");
    for (const statement of sql.trim().split(/\r?\n\r?\n+/).filter(Boolean)) {
      await db.prepare(statement).run();
    }
  }
}
before(async () => migrate(await worker.getD1Database("DB")));
after(() => worker.dispose());

function call(path, { method = "GET", token, body, raw, base = origin, accept, signal } = {}) {
  const headers = new Headers();
  if (token) headers.set("Authorization", `Bearer ${token}`);
  if (accept) headers.set("Accept", accept);
  if (body !== undefined || raw !== undefined) headers.set("Content-Type", "application/json");
  return worker.dispatchFetch(base + path, {
    method,
    headers,
    signal,
    body: raw ?? (body === undefined ? undefined : JSON.stringify(body)),
  });
}

async function result(response, status) {
  const received = await response;
  const body = await received.text();
  assert.equal(received.status, status, body.slice(0, 500));
  return body.length ? JSON.parse(body) : undefined;
}

function node(id, name = `Node ${id}`, extra = {}) {
  return { id, name, lat: 45, lon: -122, ...extra };
}

function publish(nodes = [node(1), node(2)], metadata = {}) {
  return result(call("/v1/networks", {
    method: "POST",
    token: publisher,
    body: { title: "Test network", data: { frequency_mhz: 915, systems: {}, groups: {}, nodes, ...metadata } },
  }), 200);
}

function invite(network, access) {
  return result(call(`/v1/networks/${network.id}/invites`, {
    method: "POST", token: publisher, body: { label: `${access} guest`, access, days: 1 },
  }), 200);
}

function requestId(seconds = Math.floor(Date.now() / 1000)) {
  return `${seconds}-${randomBytes(16).toString("hex")}`;
}

function fetchNetwork(network, token = publisher) {
  return call(`/v1/networks/${network.id}`, { token });
}

function save(network, token, body, signal) {
  return call(`/v1/networks/${network.id}/save`, {
    method: "POST",
    token,
    signal,
    body: { epoch: network.epoch, request_id: requestId(), ...body },
  });
}

function ownerDetails() {
  return { id: randomUUID(), title: "New online network", admin_token: `rcadm_${randomBytes(32).toString("hex")}` };
}

function createOwner(details, token = publisher) {
  return call("/v1/networks/create", { method: "POST", token, body: details });
}

test("health and data routes require the configured origin", async () => {
  assert.deepEqual(await result(call("/v1/health"), 200), { api_version: 1, ready: true });
  await result(call("/v1/health", { base: "https://wrong.example.test" }), 401);
  await result(call("/v1/health", { base: "http://networks.example.test" }), 401);
});

test("readiness caches a successful schema check for its database only", async () => {
  await result(call("/v1/health"), 200);
  const isolated = new Miniflare(workerOptions());
  try {
    const health = () => result(isolated.dispatchFetch(`${origin}/v1/health`), 200);
    assert.deepEqual(await health(), { api_version: 1, ready: false });
    const db = await isolated.getD1Database("DB");
    await migrate(db);
    assert.deepEqual(await health(), { api_version: 1, ready: true });
    await db.prepare("DROP TABLE save_receipts").run();
    assert.deepEqual(await health(), { api_version: 1, ready: true });
  } finally {
    await isolated.dispose();
  }
});

test("an existing publication keeps working after applying the owned-network migration", async () => {
  const isolated = new Miniflare(workerOptions());
  try {
    const db = await isolated.getD1Database("DB");
    const legacy = (file) => file.startsWith("0001_");
    await migrate(db, legacy);
    const id = randomUUID();
    const metadata = { frequency_mhz: 868, systems: {}, groups: {} };
    await database.publish(db, id, "Legacy publication", metadata, []);
    assert.deepEqual(await result(isolated.dispatchFetch(`${origin}/v1/health`), 200), { api_version: 1, ready: false });
    await migrate(db, (file) => !legacy(file));
    const snapshot = await result(isolated.dispatchFetch(`${origin}/v1/networks/${id}`, {
      headers: { Authorization: `Bearer ${publisher}` },
    }), 200);
    assert.equal(snapshot.title, "Legacy publication");
    assert.equal(snapshot.access, "publisher");
    assert.deepEqual(snapshot.data, { ...metadata, nodes: [] });
  } finally {
    await isolated.dispose();
  }
});

test("invitation URLs show the same private browser handoff and manual instructions", async () => {
  const invitePath = "/v1/networks/00112233-4455-6677-8899-aabbccddeeff";
  const anotherPath = "/v1/networks/8899aabb-ccdd-0011-2233-445566778899";
  const tokenFragment = "e".repeat(64);
  const accept = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";
  const response = await call(`${invitePath}#${tokenFragment}`, { accept });
  assert.equal(response.status, 200);
  assert.equal(response.headers.get("content-type"), "text/html; charset=utf-8");
  assert.equal(response.headers.get("cache-control"), "no-store");
  assert.equal(response.headers.get("referrer-policy"), "no-referrer");
  assert.equal(response.headers.get("x-content-type-options"), "nosniff");
  const policy = response.headers.get("content-security-policy");
  assert.match(policy, /default-src 'none'/);
  const html = await response.text();
  assert.match(html, /File → Open Shared Network…/);
  assert.match(html, /<strong>Open Network<\/strong>/);
  assert.match(html, /address bar/);
  assert.match(html, /including everything after <b>#<\/b>/);
  assert.match(html, /<svg[^>]*aria-hidden="true"/);
  const style = html.match(/<style>([\s\S]*?)<\/style>/)?.[1];
  assert.match(style, /prefers-color-scheme: light/);
  const styleHash = createHash("sha256").update(style).digest("base64");
  assert.ok(policy.includes(`style-src 'sha256-${styleHash}'`));
  const script = html.match(/<script>([\s\S]*?)<\/script>/)?.[1];
  assert.ok(script);
  const scriptHash = createHash("sha256").update(script).digest("base64");
  assert.ok(policy.includes(`script-src 'sha256-${scriptHash}'`));
  assert.deepEqual(Array.from(html.matchAll(/href="([^"]+)"/g), (match) => match[1]), ["ridgecast://open-shared-network"]);
  assert.doesNotMatch(html, /\ssrc=|<form\b/i);
  assert.ok(!html.includes(invitePath.split("/").at(-1)) && !html.includes(tokenFragment) && !html.includes(origin));
  assert.equal(await (await call(anotherPath, { accept })).text(), html);

  // Run the isolated browser script without navigation, networking or clipboard reads.
  const writes = [];
  const location = new URL(origin + invitePath + "#" + tokenFragment);
  const button = { hidden: true, addEventListener(name, listener) { assert.equal(name, "click"); this.click = listener; } };
  const status = {};
  const document = { getElementById: (id) => ({ "copy-invitation": button, "clipboard-status": status })[id] };
  runInNewContext(script, { document, location, navigator: { clipboard: { writeText: async (value) => writes.push(value) } } });
  assert.equal(button.hidden, false);
  assert.deepEqual(writes, []);
  await button.click();
  assert.deepEqual(writes, [location.href]);
  assert.doesNotMatch(status.textContent, new RegExp(tokenFragment));
  for (const href of [`${origin}${invitePath}`, `${origin}${invitePath}?#${tokenFragment}`, `${origin}${invitePath}#bad`]) {
    location.href = href;
    await button.click();
    assert.equal(writes.length, 1);
  }
});

test("the invitation help requires an unauthenticated HTML GET to the canonical endpoint", async () => {
  const path = "/v1/networks/00112233-4455-6677-8899-aabbccddeeff";
  for (const accept of [
    "application/json",
    "*/*",
    "text/html;q=0, */*;q=0.9",
    'application/json; profile="other, text/html;q=1"',
  ]) {
    const response = await call(path, { accept });
    assert.equal(response.headers.get("referrer-policy"), "no-referrer");
    assert.deepEqual(await result(response, 401), { error: "access_denied" });
  }
  await result(call(path, { accept: "text/html", token: "invalid" }), 401);
  await result(call(path, { method: "POST", accept: "text/html" }), 401);
  await result(call(`${path}/invites`, { accept: "text/html" }), 401);
  await result(call(`${path}?next=extra`, { accept: "text/html" }), 400);
  await result(call(path, { accept: "text/html", base: "https://other.example.test" }), 401);
});

test("authenticated versions summarize current revisions without returning network data", async () => {
  const empty = await publish([]);
  const network = await publish([node(7), node(1)]);
  const view = await invite(network, "view");
  const edit = await invite(network, "edit");
  const owned = ownerDetails();
  await result(createOwner(owned), 200);
  const versionOf = (current) => ({ epoch: current.epoch, metadata_revision: current.metadata_revision, revisions: current.revisions });
  const version = (id, token) => call(`/v1/networks/${id}/version`, { token });
  assert.deepEqual(await result(version(empty.id, publisher), 200), versionOf(empty));
  for (const token of [publisher, view.token, edit.token]) {
    assert.deepEqual(await result(version(network.id, token), 200), versionOf(network));
  }
  assert.deepEqual(await result(version(owned.id, owned.admin_token), 200), versionOf(await result(fetchNetwork(owned), 200)));
  await result(version(network.id), 401);
  await result(version(network.id, owned.admin_token), 401);
  await result(version(empty.id, view.token), 401);
  await result(save(network, edit.token, { changes: [{ kind: "delete", id: 7, revision: 1 }] }), 200);
  const current = await result(fetchNetwork(network), 200);
  assert.deepEqual(current.revisions, [{ id: 1, revision: 1 }]);
  assert.deepEqual(await result(version(network.id, view.token), 200), versionOf(current));
  await result(call(`/v1/networks/${network.id}/invites/${view.id}`, { method: "DELETE", token: publisher }), 200);
  await result(version(network.id, view.token), 401);
  await result(call(`/v1/networks/${network.id}/version`, { method: "DELETE", token: publisher }), 405);
});

test("publisher, view, and edit are scoped and revocable", async () => {
  const attrs = { Rank: "0012", Notes: "Line 1\nLine 2" };
  const network = await publish([node(1, "Site", { attributes: attrs })]);
  const other = await publish();
  const path = `/v1/networks/${network.id}`;
  const view = await invite(network, "view");
  const edit = await invite(network, "edit");
  const listing = await result(call("/v1/networks", { token: publisher }), 200);
  assert.ok(listing.some(({ id, title }) => id === network.id && title === network.title));
  assert.ok(listing.every((entry) => Object.keys(entry).sort().join(",") === "id,title"));
  await result(call("/v1/networks"), 401);
  await result(call("/v1/networks", { token: view.token }), 401);
  assert.equal(network.access, "publisher");
  assert.equal(network.metadata_revision, 1);
  assert.deepEqual(network.revisions, [{ id: 1, revision: 1 }]);
  assert.equal(network.next_node_id, 2);
  await result(call(path), 401);
  await result(fetchNetwork(other, edit.token), 401);
  const fromGuest = await fetchNetwork(network, view.token);
  assert.equal(fromGuest.headers.get("cache-control"), "no-store");
  const viewed = await result(fromGuest, 200);
  assert.deepEqual(viewed.data.nodes[0].attributes, attrs);
  assert.equal(viewed.access, "view");
  await result(save(network, view.token, { changes: [] }), 403);
  await result(save(network, edit.token, {
    changes: [],
    metadata: { revision: 1, frequency_mhz: 916, systems: {}, groups: {} },
  }), 403);
  await result(call(`${path}/invites`, { token: edit.token }), 403);
  const invites = await result(call(`${path}/invites`, { token: publisher }), 200);
  const editListed = invites.find((entry) => entry.id === edit.id);
  assert.deepEqual(Object.keys(editListed).sort(), ["access", "expires_at", "id", "label"]);
  const now = Math.floor(Date.now() / 1000);
  assert.ok(editListed.expires_at > now + 86_390 && editListed.expires_at <= now + 86_400);
  assert.deepEqual(await result(call(`${path}/invites/${edit.id}`, {
    method: "DELETE", token: publisher,
  }), 200), {});
  await result(fetchNetwork(network, edit.token), 401);
  await result(fetchNetwork(network, view.token), 200);
});

test("owned creation retries keep the same credential and saved contents", async () => {
  const details = ownerDetails();
  const results = await Promise.all([createOwner(details), createOwner(details)]);
  for (const response of results) assert.deepEqual(await result(response, 200), {});
  const network = await result(fetchNetwork(details, details.admin_token), 200);
  assert.equal(network.access, "admin");
  assert.equal(network.title, details.title);
  assert.deepEqual(network.data, { frequency_mhz: 915, systems: {}, groups: {}, nodes: [] });
  const request_id = requestId();
  const body = {
    request_id,
    changes: [{ kind: "create", node: node(1) }],
    metadata: { revision: 1, frequency_mhz: 916, systems: {}, groups: {} },
  };
  const response = await result(save(network, details.admin_token, body), 200);
  assert.deepEqual(response, { rows: [{ id: 1, revision: 1 }], metadata_revision: 2, next_node_id: 2 });
  assert.deepEqual(await result(save(network, details.admin_token, body), 200), response);
  assert.equal((await result(save(network, publisher, body), 409)).error, "metadata_conflict");
  assert.deepEqual(await result(createOwner(details), 200), {});
  for (const conflicting of [
    { ...details, title: "Changed title" },
    { ...details, admin_token: ownerDetails().admin_token },
    { ...details, id: randomUUID() },
    { ...details, id: (await publish()).id },
  ]) {
    assert.deepEqual(await result(createOwner(conflicting), 409), { error: "create_conflict" });
  }
  const saved = await result(fetchNetwork(network, details.admin_token), 200);
  assert.equal(saved.title, details.title);
  assert.equal(saved.data.frequency_mhz, 916);
  assert.deepEqual(saved.data.nodes.map(({ id }) => id), [1]);
});

test("each admin can manage its own invitations and has no host or cross-network privileges", async () => {
  const owned = ownerDetails();
  const other = ownerDetails();
  await result(createOwner(owned), 200);
  await result(createOwner(other), 200);
  const token = owned.admin_token;
  const path = `/v1/networks/${owned.id}`;
  const otherPath = `/v1/networks/${other.id}`;
  const network = await result(fetchNetwork(owned, token), 200);
  const invitations = [];
  for (const body of [
    { access: "view", days: 1 }, { access: "view", days: 1, label: "\u2003 " },
    { access: "edit", days: 1, label: "Field crew" },
  ]) {
    invitations.push(await result(call(`${path}/invites`, { method: "POST", token, body }), 200));
  }
  const listed = await result(call(`${path}/invites`, { token }), 200);
  const labels = listed.map(({ label }) => label);
  assert.equal(new Set(labels).size, 3);
  assert.ok(labels.includes("Field crew"));
  assert.ok(labels.filter((label) => label.startsWith("View invitation")).length === 2);
  assert.ok(listed.every((entry) => Object.keys(entry).sort().join(",") === "access,expires_at,id,label"));
  for (const guest of invitations) await result(call(`${path}/invites`, { token: guest.token }), 403);
  await result(call(`${path}/invites/${invitations[0].id}`, { method: "DELETE", token }), 200);
  await result(fetchNetwork(network, invitations[0].token), 401);
  await result(fetchNetwork(network, invitations[1].token), 200);
  for (const [route, method] of [
    ["/v1/networks", "GET"], ["/v1/networks", "POST"], ["/v1/networks/create", "POST"],
    [otherPath, "GET"], [otherPath, "DELETE"], [`${otherPath}/save`, "POST"],
    [`${otherPath}/invites`, "GET"], [`${otherPath}/invites`, "POST"],
    [`${otherPath}/invites/${invitations[0].id}`, "DELETE"],
  ]) {
    await result(call(route, { method, token }), 401);
  }
  for (const broken of [token.toUpperCase(), token.slice(0, -1), token.slice(6)]) {
    await result(createOwner({ ...ownerDetails(), admin_token: broken }), 400);
    await result(fetchNetwork(network, broken), 401);
  }
  await result(createOwner(ownerDetails(), invitations[2].token), 401);
});

test("unpublishing cleans up owned network data and permanently closes its creation ID", async () => {
  const owned = ownerDetails();
  await result(createOwner(owned), 200);
  const network = await result(fetchNetwork(owned, owned.admin_token), 200);
  await invite(network, "edit");
  await result(save(network, owned.admin_token, { changes: [{ kind: "create", node: node(1) }] }), 200);
  const path = `/v1/networks/${network.id}`;
  assert.deepEqual(await result(call(path, { method: "DELETE", token: owned.admin_token }), 200), {});
  await result(fetchNetwork(owned, owned.admin_token), 401);
  assert.deepEqual(await result(createOwner(owned), 409), { error: "network_unpublished" });
  const db = await worker.getD1Database("DB");
  for (const table of ["nodes", "invites", "save_receipts"]) {
    assert.equal(await db.prepare(`SELECT * FROM ${table} WHERE network_id = ?`).bind(owned.id).first(), null);
  }
  assert.deepEqual(await db.prepare("SELECT * FROM reserved_owned_network_ids WHERE id = ?").bind(owned.id).first(), {
    id: owned.id,
  });
  await assert.rejects(database.publish(db, owned.id, "Reuse ID", { frequency_mhz: 915, systems: {}, groups: {} }, []),
    /rc_network_unpublished/);
});

test("D1 rejects stale admin saves, receipt reads, and invitation mutations", async () => {
  const owned = ownerDetails();
  await result(createOwner(owned), 200);
  const network = await result(fetchNetwork(owned, owned.admin_token), 200);
  const existing = await invite(network, "edit");
  const db = await worker.getD1Database("DB");
  const actor = { kind: "admin", key: createHash("sha256").update(owned.admin_token).digest("hex") };
  const issuedAt = Math.floor(Date.now() / 1000);
  const attempt = {
    requestId: requestId(issuedAt), bodyHash: "a".repeat(64), issuedAt, epochValid: true,
    changesJson: JSON.stringify([{ kind: "create", id: 1, node: node(1) }]),
    metadataRevision: null, metadataJson: null,
  };
  await database.save(db, owned.id, actor, attempt);
  await db.prepare("UPDATE networks SET admin_digest = NULL WHERE id = ?").bind(owned.id).run();
  const mismatch = { code: "access_denied", status: 401 };
  await assert.rejects(database.save(db, owned.id, actor, attempt), mismatch);
  await assert.rejects(database.save(db, owned.id, actor, { ...attempt, requestId: requestId() }), mismatch);
  await assert.rejects(database.createInvite(db, owned.id, actor, randomUUID(), "f".repeat(64), "e".repeat(64), {
    label: "New invitation", access: "view", days: 1,
  }), mismatch);
  await assert.rejects(database.deleteInvite(db, owned.id, actor, existing.id), mismatch);
  await assert.rejects(database.listInvites(db, owned.id, actor, network.epoch), mismatch);
  await assert.rejects(database.deleteNetwork(db, owned.id, actor), mismatch);
  await result(fetchNetwork(owned, existing.token), 200);
});

test("restore cleanup preserves reserved IDs and disables restored admin files", async () => {
  const isolated = new Miniflare(workerOptions());
  try {
    const db = await isolated.getD1Database("DB");
    await migrate(db);
    const recovered = ownerDetails();
    const previouslyUnpublished = ownerDetails();
    const createdAfterRestorePoint = ownerDetails();
    const dispatch = (id, token) => isolated.dispatchFetch(`${origin}/v1/networks/${id}`, {
      headers: { Authorization: `Bearer ${token}` },
    });
    for (const details of [recovered, previouslyUnpublished]) {
      await result(isolated.dispatchFetch(`${origin}/v1/networks/create`, {
        method: "POST",
        headers: { Authorization: `Bearer ${publisher}`, "Content-Type": "application/json" },
        body: JSON.stringify(details),
      }), 200);
    }
    await result(dispatch(recovered.id, recovered.admin_token), 200);
    await db.prepare("DELETE FROM networks WHERE id = ?").bind(previouslyUnpublished.id).run();
    for (const { id } of [recovered, previouslyUnpublished, createdAfterRestorePoint]) {
      await db.prepare("INSERT OR IGNORE INTO reserved_owned_network_ids (id) VALUES (?)").bind(id).run();
    }
    const { results } = await db.prepare(`
      SELECT r.id, n.id IS NULL AS unpublished FROM reserved_owned_network_ids r
      LEFT JOIN networks n ON n.id = r.id
    `).all();
    assert.deepEqual(Object.fromEntries(results.map(({ id, unpublished }) => [id, unpublished])), {
      [recovered.id]: 0,
      [previouslyUnpublished.id]: 1,
      [createdAfterRestorePoint.id]: 1,
    });
    await db.prepare("UPDATE networks SET admin_digest = NULL WHERE admin_digest IS NOT NULL").run();
    assert.equal(await db.prepare("SELECT COUNT(*) FROM networks WHERE admin_digest IS NOT NULL").first("COUNT(*)"), 0);
    await result(dispatch(recovered.id, recovered.admin_token), 401);
    await result(dispatch(recovered.id, publisher), 200);
    for (const details of [previouslyUnpublished, createdAfterRestorePoint]) {
      await result(isolated.dispatchFetch(`${origin}/v1/networks/create`, {
        method: "POST",
        headers: { Authorization: `Bearer ${publisher}`, "Content-Type": "application/json" },
        body: JSON.stringify(details),
      }), 409);
    }
  } finally {
    await isolated.dispose();
  }
});

test("one stale change aborts the whole save and a receipt is scoped to fresh access", async () => {
  const network = await publish();
  const edit = await invite(network, "edit");
  const changes = [
    { kind: "update", revision: 1, node: node(1, "Updated") },
    { kind: "update", revision: 2, node: node(2, "Conflict") },
  ];
  await result(save(network, edit.token, { changes }), 409);
  assert.deepEqual((await result(fetchNetwork(network), 200)).data, network.data);
  const request_id = requestId();
  const body = { request_id, changes: [changes[0], { kind: "create", node: node(5) }] };
  const responses = await Promise.all([
    save(network, edit.token, body), save(network, edit.token, body),
  ]);
  const expected = { rows: [{ id: 1, revision: 2 }, { id: 5, revision: 1 }], metadata_revision: 1, next_node_id: 6 };
  // Miniflare can share a response for identical, concurrent requests. Read a clone per assertion.
  for (const response of responses) assert.deepEqual(await result(response.clone(), 200), expected);
  const otherEdit = await invite(network, "edit");
  await result(save(network, otherEdit.token, body), 409);
  await result(save(network, edit.token, { ...body, changes: [changes[1]] }), 409);
  await result(call(`/v1/networks/${network.id}/invites/${edit.id}`, { method: "DELETE", token: publisher }), 200);
  await result(save(network, edit.token, body), 401);
});

test("parallel disjoint edits succeed and simultaneous edits of one row conflict", async () => {
  const network = await publish();
  const update = (id, name, revision) => save(network, publisher, {
    changes: [{ kind: "update", revision, node: node(id, name) }],
  });
  const disjoint = await Promise.all([update(1, "A", 1), update(2, "B", 1)]);
  assert.deepEqual(disjoint.map((response) => response.status), [200, 200]);
  const collision = await Promise.all([update(1, "C", 2), update(1, "D", 2)]);
  assert.deepEqual(collision.map((response) => response.status).sort(), [200, 409]);
});

test("two offline editors must refresh a reviewed row and can retry a lost reply exactly once", async () => {
  const network = await publish([node(1)]);
  const editor = async () => {
    const grant = await invite(network, "edit");
    const open = () => result(fetchNetwork(network, grant.token), 200);
    const stage = (snapshot, patch) => ({
      request_id: requestId(),
      changes: [{ kind: "update", revision: snapshot.revisions[0].revision,
        node: { ...snapshot.data.nodes[0], ...patch } }],
    });
    return { grant, open, stage, send: (body, signal) => save(network, grant.token, body, signal) };
  };
  const alice = await editor();
  const bob = await editor();
  const draft = alice.stage(await alice.open(), { name: "Summit" });
  const cancelled = alice.stage(await alice.open(), { name: "Discarded" });
  await assert.rejects(alice.send(cancelled, AbortSignal.abort()), { name: "AbortError" });
  const before = await bob.open();
  assert.deepEqual(before.data, network.data);
  await result(bob.send(bob.stage(before, { antenna_height_agl: 17 })), 200);
  assert.equal((await result(alice.send(draft), 409)).error, "node_conflict");
  const reviewed = alice.stage(await alice.open(), { name: "Summit" });
  await result(bob.send(bob.stage(await bob.open(), { antenna_height_agl: 19 })), 200);
  assert.equal((await result(alice.send(reviewed), 409)).error, "node_conflict");
  const retry = alice.stage(await alice.open(), { name: "Summit" });
  const lost = await alice.send(retry);
  await lost.body.cancel();
  const receipt = await result(alice.send(retry), 200);
  assert.deepEqual(receipt.rows, [{ id: 1, revision: 4 }]);
  const shared = await bob.open();
  assert.equal(shared.data.nodes[0].name, "Summit");
  assert.equal(shared.data.nodes[0].antenna_height_agl, 19);
  const identical = { hidden: true };
  const a = alice.stage(await alice.open(), identical);
  const b = bob.stage(shared, identical);
  await result(bob.send(b), 200);
  await result(alice.send(a), 409);
  assert.deepEqual((await alice.open()).data.nodes[0], a.changes[0].node);
  await result(call(`/v1/networks/${network.id}/invites/${alice.grant.id}`, { method: "DELETE", token: publisher }), 200);
  await result(alice.send(retry), 401);
  assert.equal((await bob.open()).revisions[0].revision, 5);
});

test("create IDs cannot be reused and old request IDs cannot replay", async () => {
  const network = await publish();
  await result(save(network, publisher, { changes: [{ kind: "create", node: node(3) }] }), 200);
  const deletion = await result(save(network, publisher, {
    changes: [{ kind: "delete", id: 3, revision: 1 }],
  }), 200);
  assert.deepEqual(deletion, { rows: [], metadata_revision: 1, next_node_id: 4 });
  await result(save(network, publisher, { changes: [{ kind: "create", node: node(3) }] }), 409);
  const now = Math.floor(Date.now() / 1000);
  for (const timestamp of [now - 86_401, now + 301]) {
    await result(save(network, publisher, {
      request_id: requestId(timestamp),
      changes: [{ kind: "create", node: node(4) }],
    }), 400);
  }
  await result(save(network, publisher, {
    epoch: "stale", changes: [{ kind: "create", node: node(4) }],
  }), 409);
});

test("a create cannot exhaust IDs by jumping beyond the allocation window", async () => {
  const network = await publish();
  const error = await result(save(network, publisher, {
    changes: [{ kind: "create", node: node(network.next_node_id + 4097) }],
  }), 409);
  assert.equal(error.error, "node_id_conflict");
  assert.deepEqual(await result(fetchNetwork(network), 200), network);
  await result(save(network, publisher, {
    changes: [{ kind: "create", node: node(network.next_node_id + 4096) }],
  }), 200);
});

test("new references must exist in the resulting graph and metadata cannot orphan a node", async () => {
  const group = { id: "g", name: "Group" };
  const network = await publish([node(1, "A", { groups: ["g"], antenna_azimuth_target_id: 2 }), node(2)], {
    groups: { g: group },
  });
  await result(save(network, publisher, {
    changes: [{ kind: "update", revision: 1, node: { ...network.data.nodes[0], name: "Must roll back" } }],
    metadata: { revision: 1, frequency_mhz: 915, systems: {}, groups: {} },
  }), 409);
  assert.deepEqual(await result(fetchNetwork(network), 200), network);
  await result(save(network, publisher, { changes: [{ kind: "delete", id: 2, revision: 1 }] }), 200);
  await result(save(network, publisher, {
    changes: [{ kind: "update", revision: 1, node: { ...network.data.nodes[0], name: "Existing aim" } }],
  }), 200);
  await result(save(network, publisher, {
    changes: [{ kind: "create", node: node(3, "Missing aim", { antenna_azimuth_target_id: 2 }) }],
  }), 409);
  await result(save(network, publisher, {
    changes: [{ kind: "create", node: node(3, "New aim", { antenna_azimuth_target_id: 4 }) },
      { kind: "create", node: node(4) }],
  }), 200);
});

test("group metadata and memberships are stable through native graph normalization", async () => {
  const groups = Object.fromEntries(["a", "z", "\uE000", "\u{10000}"].map((id) => [id, { id, name: id }]));
  const snapshot = await publish([node(1, "Sorted", { groups: ["a", "z", "\uE000", "\u{10000}"] })], { groups });
  for (const memberships of [["a", "a"], ["z", "a"], [" a"]]) {
    await result(save(snapshot, publisher, {
      changes: [{ kind: "update", revision: 1, node: node(1, "Unsorted", { groups: memberships }) }],
    }), 400);
  }
  await result(save(snapshot, publisher, {
    changes: [],
    metadata: { revision: 1, frequency_mhz: 915, systems: {}, groups: { a: { id: "a", name: " A " } } },
  }), 400);
  assert.deepEqual(await result(fetchNetwork(snapshot), 200), snapshot);
});

test("empty saves consume no receipt and guest limits preserve publisher capacity", async () => {
  const network = await publish();
  const edit = await invite(network, "edit");
  const db = await worker.getD1Database("DB");
  const emptyId = requestId();
  const error = await result(save(network, edit.token, { request_id: emptyId, changes: [] }), 400);
  assert.equal(error.error, "empty_save");
  const absent = await db.prepare("SELECT response FROM save_receipts WHERE network_id = ? AND request_id = ?")
    .bind(network.id, emptyId).first();
  assert.equal(absent, null);
  const { digest } = await db.prepare("SELECT digest FROM invites WHERE network_id = ? AND id = ?")
    .bind(network.id, edit.id).first();
  const seed = (actor, count) => db.prepare(`
    WITH RECURSIVE samples(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM samples WHERE i < ?3)
    INSERT INTO save_receipts (network_id, actor, request_id, body_hash, expires_at, response)
    SELECT ?1, ?2, 'seed-' || i, 'seed', unixepoch() + 60, '{}' FROM samples
  `).bind(network.id, actor, count).run();
  await seed(digest, 256);
  const changes = [{ kind: "update", revision: 1, node: node(1, "Capped edit") }];
  assert.equal((await result(save(network, edit.token, { changes }), 429)).error, "receipt_limit");
  const other = await invite(network, "edit");
  await seed("other-grants", 3328);
  assert.equal((await result(save(network, other.token, { changes }), 429)).error, "receipt_limit");
  await result(save(network, publisher, { changes }), 200);
});

test("unpublish closes guest access", async () => {
  const network = await publish();
  const view = await invite(network, "view");
  await result(call(`/v1/networks/${network.id}`, { method: "DELETE", token: view.token }), 403);
  assert.deepEqual(await result(call(`/v1/networks/${network.id}`, {
    method: "DELETE", token: publisher,
  }), 200), {});
  await result(fetchNetwork(network, view.token), 401);
});

test("shared RF extensions preserve valid radios and refuse malformed settings", async () => {
  const repeater = { output_hz: 145500000, input_hz: 144900000, access: { Dcs: 23 } };
  const lora = {
    spreading_factor: 10, bandwidth_hz: 125000, coding_denominator: 5, preamble_symbols: 12,
    payload_bytes: 12, transmissions_per_hour: 10, hop_limit: 3, extra_delay_ms: 200,
  };
  const radio = {
    id: "a", name: "Radio", tx_power_dbm: 20, rx_sensitivity_dbm: -100,
    antenna_height_agl: 10, antenna_gain_dbi: 2, system_loss_db: 0, calibration: -7, lora, repeater,
  };
  const nodes = [node(1, "Test", { system_id: "a", repeater })];
  const published = await publish(nodes, { systems: { a: radio } });
  const { data } = await result(fetchNetwork(published), 200);
  assert.deepEqual(data.systems.a, radio);
  assert.deepEqual(data.nodes[0].repeater, repeater);
  for (const invalid of [
    { lora: { ...lora, bandwidth_hz: 0 } }, { lora: { ...lora, hop_limit: 256 } },
    { calibration: 61 }, { repeater: { ...repeater, output_hz: 0 } },
    ...[{ Dcs: 98 }, { Dmr: 16 }, { Ctcss: 500 }, { P25: 4096 }, { Dmr: 0, P25: 1 }, {}]
      .map((access) => ({ repeater: { ...repeater, access } })),
  ]) {
    await result(call("/v1/networks", {
      method: "POST", token: publisher, body: { title: "Invalid", data: {
        frequency_mhz: 915, systems: { a: { ...radio, ...invalid } }, groups: {}, nodes,
      } },
    }), 400);
  }
});

test("invalid and oversized data is rejected before it is shared", async () => {
  const body = (nodes) => ({ title: "Invalid", data: { frequency_mhz: 915, systems: {}, groups: {}, nodes } });
  for (const profile of [
    node(1, "Coordinate", { lat: 91 }),
    node(1, "Attribute", { attributes: { Rank: 12 } }),
    node(1, "Local file", { filename: "private.json" }),
    node(1, "Planning provenance", { planning_origin: { path: "private.json" } }),
  ]) {
    await result(call("/v1/networks", { method: "POST", token: publisher, body: body([profile]) }), 400);
  }
  for (const attrs of [{ Oversized: "z".repeat(32_767) }, { Oversized: "z".repeat(1_572_864) }]) {
    await result(call("/v1/networks", {
      method: "POST", token: publisher, body: body([node(1, "Size", { attributes: attrs })]),
    }), 413);
  }
});

test("publish and save preserve escaped Unicode profiles at the exact byte limit", async () => {
  const text = 'Quoted "value" \\ and café\n';
  const profile = (value) => node(1, "Byte test", { attributes: { Data: value } });
  const remaining = 32768 - Buffer.byteLength(JSON.stringify(profile(text)));
  const boundary = text + "é".repeat(Math.floor(remaining / 2)) + "z".repeat(remaining % 2);
  assert.equal(Buffer.byteLength(JSON.stringify(profile(boundary))), 32768);
  const network = await publish([profile(boundary)]);
  assert.deepEqual(network.data.nodes, [profile(boundary)]);

  const change = (value) => ({ kind: "update", revision: 1, node: profile(value) });
  await result(save(network, publisher, { changes: [change(boundary + "z")] }), 413);
  const replacement = boundary.replace("café", "théz");
  const response = await result(save(network, publisher, { changes: [change(replacement)] }), 200);
  assert.deepEqual(response.rows, [{ id: 1, revision: 2 }]);
  assert.deepEqual((await result(fetchNetwork(network), 200)).data.nodes, [profile(replacement)]);
});

test("the 1,000-site staging fixture can publish, download, and save together", async () => {
  const attributes = { "Staging padding": "x".repeat(890) };
  const nodes = Array.from({ length: 1000 }, (_, index) => {
    const id = index + 1;
    return node(id, `Staging ${String(id).padStart(4, "0")}`, {
      lon: Number((-122 + id / 10_000).toFixed(4)), attributes, enabled: true,
    });
  });
  const published = await publish(nodes);
  const network = await result(fetchNetwork(published), 200);
  assert.deepEqual(network.data.nodes, nodes);
  assert.ok(Buffer.byteLength(JSON.stringify(network.data)) > 925 * 1024);
  const changes = network.data.nodes.map((profile) => ({
    kind: "update", revision: 1, node: { ...profile, enabled: false },
  }));
  const receipt = await result(save(network, publisher, { changes }), 200);
  assert.deepEqual(receipt.rows, nodes.map(({ id }) => ({ id, revision: 2 })));
  const latest = await result(fetchNetwork(network), 200);
  assert.deepEqual(latest.revisions, receipt.rows);
  assert.deepEqual(latest.data.nodes, changes.map(({ node }) => node));
});

test("raw JSON cannot hide duplicate keys and text validation matches Rust whitespace", async () => {
  const data = { frequency_mhz: 915, systems: {}, groups: {}, nodes: [] };
  const raw = '{"title":"Visible","\\u0074itle":"Hidden","data":' + JSON.stringify(data) + '}';
  const duplicateTitle = await result(call("/v1/networks", { method: "POST", token: publisher, raw }), 400);
  assert.equal(duplicateTitle.error, "duplicate_key");
  const network = await publish();
  const nested = '{"epoch":' + JSON.stringify(network.epoch) + ',"request_id":' + JSON.stringify(requestId())
    + ',"changes":[{"kind":"create","node":{"id":3,"lat":45,"lon":-122,"attributes":{"Rank":"1","Rank":"2"}}}]}';
  const duplicateAttribute = await result(call(`/v1/networks/${network.id}/save`, {
    method: "POST", token: publisher, raw: nested,
  }), 400);
  assert.equal(duplicateAttribute.error, "duplicate_key");
  const unicodeWhitespace = { title: "\u0085", data };
  await result(call("/v1/networks", { method: "POST", token: publisher, body: unicodeWhitespace }), 400);
  const nonWhitespace = { title: "\uFEFF", data };
  const published = await result(call("/v1/networks", { method: "POST", token: publisher, body: nonWhitespace }), 200);
  assert.equal(published.title, "\uFEFF");
});

test("a save cannot grow the stored graph past the cumulative byte limit", async () => {
  const attrs = { Data: "z".repeat(24_000) };
  const network = await publish(Array.from({ length: 40 }, (_, index) => node(index + 1, "Original", { attributes: attrs })));
  const changes = Array.from({ length: 4 }, (_, index) => ({
    kind: "create", node: node(index + network.next_node_id, "Rejected", { attributes: attrs }),
  }));
  const error = await result(save(network, publisher, { changes }), 413);
  assert.equal(error.error, "network_too_large");
  assert.deepEqual(await result(fetchNetwork(network), 200), network);
});

test("published profiles must fit after JSON number normalization", async () => {
  const raw = (padding) => JSON.stringify({
    title: "Large publication",
    data: {
      frequency_mhz: 915, systems: {}, groups: {},
      nodes: Array.from({ length: 1000 }, (_, id) => node(id, "Profile", {
        attributes: { Data: padding }, antenna_azimuth_deg: "EXPAND",
      })),
    },
  }).replaceAll('"EXPAND"', "1e20");
  const body = raw("z".repeat(Math.floor((1_048_576 - raw("").length) / 1000)));
  assert.ok(Buffer.byteLength(body) <= 1_048_576);
  const error = await result(call("/v1/networks", { method: "POST", token: publisher, raw: body }), 413);
  assert.equal(error.error, "network_too_large");
});

test("save validation rejects normalized node content that cannot fit before binding it to D1", async () => {
  const measurement = { value_dbm: "NEGATIVE", noise_equivalent_bandwidth_hz: "POSITIVE" };
  const samples = Array(350).fill(measurement);
  const publication = await publish();
  const raw = JSON.stringify({
    epoch: publication.epoch,
    request_id: requestId(),
    changes: Array.from({ length: 74 }, (_, index) => ({
      kind: "create", node: node(index + 3, "Measurement", { measured_noise_floors: samples }),
    })),
  }).replaceAll('"NEGATIVE"', "-1e20").replaceAll('"POSITIVE"', "1e20");
  assert.ok(Buffer.byteLength(raw) < 1_572_864);
  const body = JSON.parse(raw);
  assert.ok(body.changes.every(({ node }) => Buffer.byteLength(JSON.stringify(node)) <= 32_768));
  assert.throws(() => parseSave(body), { status: 413, code: "network_too_large" });
  const error = await result(call(`/v1/networks/${publication.id}/save`, { method: "POST", token: publisher, raw }), 413);
  assert.equal(error.error, "network_too_large");
  assert.deepEqual(await result(fetchNetwork(publication), 200), publication);
});

test("save validation rejects metadata that cannot fit even without nodes", () => {
  const azimuth = Array.from({ length: 1_024 }, (_, index) => ({
    angle_deg: index / 4, relative_gain_db: index === 0 ? 0 : -3,
  }));
  const systems = Object.fromEntries(Array.from({ length: 28 }, (_, index) => {
    const id = `system-${index}`;
    return [id, {
      id, name: "Synthetic system", tx_power_dbm: 20, rx_sensitivity_dbm: -100,
      antenna_height_agl: 10, antenna_gain_dbi: 2, system_loss_db: 0,
      antenna_pattern: { name: "Synthetic pattern", azimuth },
    }];
  }));
  const metadata = { frequency_mhz: 915, systems, groups: {} };
  const body = { epoch: "fixture", request_id: requestId(), changes: [], metadata: { revision: 1, ...metadata } };
  assert.ok(Buffer.byteLength(JSON.stringify(metadata)) > 1_048_576);
  assert.ok(Buffer.byteLength(JSON.stringify(body)) < 1_572_864);
  assert.throws(() => parseSave(body), { status: 413, code: "network_too_large" });
});

test("expired invitations cannot access a network or appear in its active list", async () => {
  const network = await publish();
  const expired = await invite(network, "edit");
  const db = await worker.getD1Database("DB");
  await db.prepare("UPDATE invites SET expires_at = unixepoch() - 1 WHERE network_id = ? AND id = ?")
    .bind(network.id, expired.id).run();
  await result(fetchNetwork(network, expired.token), 401);
  await result(save(network, expired.token, { changes: [] }), 401);
  assert.deepEqual(await result(call(`/v1/networks/${network.id}/invites`, { token: publisher }), 200), []);
});

test("maintenance closes all data and rotating the invitation key invalidates grants and baselines", async () => {
  const network = await publish();
  const view = await invite(network, "view");
  try {
    await worker.setOptions(workerOptions({ ...env, RIDGECAST_MAINTENANCE: "true" }));
    assert.deepEqual(await result(call("/v1/health"), 200), { api_version: 1, ready: false });
    await result(fetchNetwork(network), 503);
    await result(call("/v1/networks", { token: publisher }), 503);
    await result(save(network, publisher, { changes: [] }), 503);
    await worker.setOptions(workerOptions({ ...env, RIDGECAST_INVITE_HMAC_KEY: "c".repeat(64) }));
    await result(fetchNetwork(network, view.token), 401);
    assert.deepEqual(await result(call(`/v1/networks/${network.id}/invites`, { token: publisher }), 200), []);
    const reopened = await result(fetchNetwork(network), 200);
    assert.notEqual(reopened.epoch, network.epoch);
    const changes = [{ kind: "update", revision: 1, node: node(1, "Fresh epoch") }];
    await result(save(network, publisher, { changes }), 409);
    await result(save(reopened, publisher, { changes }), 200);
  } finally {
    await worker.setOptions(workerOptions());
  }
});
