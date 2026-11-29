import { ApiError, EXHAUSTED, MAX_BYTES, type Metadata, type SerializedNode } from "./input.js";

type Value = string | number | null;

// The subset of the D1 binding API that this Worker uses.
interface Statement {
  bind(...values: Value[]): Statement;
  first<T>(): Promise<T | null>;
  all<T>(): Promise<{ results: T[] }>;
  run(): Promise<unknown>;
}

export interface Database {
  prepare(sql: string): Statement;
  batch<T>(statements: Statement[]): Promise<{ results: T[] }[]>;
}

export type Access = "publisher" | "admin" | "view" | "edit";
export type Actor = { kind: "publisher" | "admin" | "invite"; key: string };

type Network = {
  id: string;
  title: string;
  metadata: string;
  metadata_revision: number;
  next_node_id: number;
};
type SnapshotRow = (Network & { kind: 0; access: Access })
  | { kind: 1; node_id: number; revision: number; profile: string };

const grant = `CASE ?2
  WHEN 'publisher' THEN 'publisher'
  WHEN 'admin' THEN CASE WHEN admin_digest = ?3 THEN 'admin' END
  WHEN 'invite' THEN (
    SELECT access FROM invites
    WHERE network_id = networks.id AND digest = ?3 AND expires_at > unixepoch()
  ) END`;
const managedNetwork = `SELECT id FROM networks WHERE id = ?1
  AND (?2 = 'publisher' OR (?2 = 'admin' AND admin_digest = ?3))`;
const bytes = new TextEncoder();

export async function accessTo(db: Database, id: string, actor: Actor): Promise<Access> {
  const row = await db.prepare(`SELECT ${grant} AS access FROM networks WHERE id = ?1`)
    .bind(id, actor.kind, actor.key).first<{ access: Access | null }>();
  if (!row?.access) throw new ApiError(401, "access_denied");
  return row.access;
}

export async function snapshot(db: Database, id: string, actor: Actor, epoch: string) {
  const { results } = await db.prepare(`
    WITH allowed AS MATERIALIZED (
      SELECT id, title, metadata, metadata_revision, next_node_id, ${grant} AS access
      FROM networks WHERE id = ?1
    )
    SELECT 0 AS kind, allowed.*, NULL AS node_id, NULL AS revision, NULL AS profile
    FROM allowed WHERE access IS NOT NULL
    UNION ALL
    SELECT 1, NULL, NULL, NULL, NULL, NULL, NULL, nodes.id, nodes.revision, nodes.profile
    FROM allowed JOIN nodes ON nodes.network_id = allowed.id
    WHERE allowed.access IS NOT NULL
    ORDER BY kind, node_id
  `).bind(id, actor.kind, actor.key).all<SnapshotRow>();
  const [row, ...nodes] = results;
  if (!row || row.kind !== 0) throw new ApiError(401, "access_denied");
  const profiles = nodes.filter((record) => record.kind === 1);
  const metadata: Metadata = JSON.parse(row.metadata);
  return {
    id, title: row.title, access: row.access, epoch,
    metadata_revision: row.metadata_revision, next_node_id: row.next_node_id,
    data: { ...metadata, nodes: profiles.map(({ profile }) => JSON.parse(profile)) },
    revisions: profiles.map(({ node_id, revision }) => ({ id: node_id, revision })),
  };
}

export async function version(db: Database, id: string, actor: Actor, epoch: string) {
  type VersionRow = { metadata_revision: number } & (
    { node_id: number; revision: number } | { node_id: null; revision: null }
  );
  // Authorization and revisions come from one read, including for an empty network.
  const { results } = await db.prepare(`
    SELECT networks.metadata_revision, nodes.id AS node_id, nodes.revision
    FROM networks LEFT JOIN nodes ON nodes.network_id = networks.id
    WHERE networks.id = ?1 AND (${grant}) IS NOT NULL
    ORDER BY nodes.id
  `).bind(id, actor.kind, actor.key).all<VersionRow>();
  const [row] = results;
  if (!row) throw new ApiError(401, "access_denied");
  return {
    epoch,
    metadata_revision: row.metadata_revision,
    revisions: results.flatMap(({ node_id, revision }) => node_id === null ? [] : [{ id: node_id, revision }]),
  };
}

export async function publish(db: Database, id: string, title: string, metadata: Metadata, nodes: SerializedNode[]) {
  const nextId = nodes.reduce((next, { profile }) => Math.max(next, Math.min(profile.id + 1, EXHAUSTED)), 1);
  const nodeBytes = nodes.reduce((total, { byteLength }) => total + byteLength, 0);
  const encodedMetadata = JSON.stringify(metadata);
  if (nodeBytes + bytes.encode(encodedMetadata).byteLength > MAX_BYTES) {
    throw new ApiError(413, "network_too_large");
  }
  const profiles = `[${nodes.map(({ json }) => json).join(",")}]`;
  const [created] = await db.batch<{ id: string }>([
    db.prepare(`
      INSERT INTO networks (id, title, metadata, metadata_revision, next_node_id, node_count, node_bytes)
      SELECT ?1, ?2, ?3, 1, ?4, ?5,
        (SELECT coalesce(sum(length(CAST(value AS BLOB))), 0) FROM json_each(?6))
      WHERE (SELECT count(*) FROM networks) < 128 RETURNING id
    `).bind(id, title, encodedMetadata, nextId, nodes.length, profiles),
    db.prepare(`
      INSERT INTO nodes (network_id, id, revision, profile)
      SELECT ?1, value ->> '$.id', 1, value FROM json_each(?2)
      WHERE EXISTS (SELECT 1 FROM networks WHERE id = ?1)
    `).bind(id, profiles),
  ]);
  if (!created?.results.length) throw new ApiError(413, "network_limit");
}

export async function listNetworks(db: Database) {
  const { results } = await db.prepare("SELECT id, title FROM networks ORDER BY title COLLATE NOCASE, id")
    .all<{ id: string; title: string }>();
  return results;
}

export async function createOwned(db: Database, id: string, title: string, adminDigest: string) {
  type Outcome = "created" | "create_conflict" | "network_unpublished" | "network_limit";
  const emptyMetadata: Metadata = { frequency_mhz: 915, systems: {}, groups: {} };
  const [, status] = await db.batch<{ outcome: Outcome }>([
    db.prepare(`
      INSERT INTO networks (id, title, admin_digest, metadata, metadata_revision, next_node_id, node_count, node_bytes)
      SELECT ?1, ?2, ?3, ?4, 1, 1, 0, 0
      WHERE NOT EXISTS (SELECT 1 FROM reserved_owned_network_ids WHERE id = ?1)
        AND NOT EXISTS (SELECT 1 FROM networks WHERE id = ?1 OR admin_digest = ?3)
        AND (SELECT count(*) FROM networks) < 128
    `).bind(id, title, adminDigest, JSON.stringify(emptyMetadata)),
    db.prepare(`
      SELECT CASE
        WHEN EXISTS (SELECT 1 FROM networks WHERE id = ?1 AND title = ?2 AND admin_digest = ?3) THEN 'created'
        WHEN EXISTS (SELECT 1 FROM networks WHERE id = ?1) THEN 'create_conflict'
        WHEN EXISTS (SELECT 1 FROM reserved_owned_network_ids WHERE id = ?1) THEN 'network_unpublished'
        WHEN EXISTS (SELECT 1 FROM networks WHERE admin_digest = ?3) THEN 'create_conflict'
        ELSE 'network_limit'
      END AS outcome
    `).bind(id, title, adminDigest),
  ]);
  const outcome = status?.results[0]?.outcome;
  if (!outcome) throw new Error("Missing creation result");
  if (outcome === "network_limit") throw new ApiError(413, outcome);
  if (outcome !== "created") throw new ApiError(409, outcome);
}

export async function deleteNetwork(db: Database, id: string, actor: Actor) {
  const row = await db.prepare(`DELETE FROM networks WHERE id = (${managedNetwork}) RETURNING id`)
    .bind(id, actor.kind, actor.key).first<{ id: string }>();
  if (!row) throw new ApiError(401, "access_denied");
}

type InviteRow = { id: string; label: string; access: "view" | "edit"; expires_at: number };

export async function listInvites(db: Database, networkId: string, actor: Actor, epoch: string) {
  const { results } = await db.prepare(`
    SELECT invites.id, label, access, expires_at FROM (${managedNetwork}) AS network
    LEFT JOIN invites ON network_id = network.id AND epoch = ?4 AND expires_at > unixepoch()
    ORDER BY expires_at, invites.id
  `).bind(networkId, actor.kind, actor.key, epoch).all<InviteRow | { id: null }>();
  if (!results.length) throw new ApiError(401, "access_denied");
  return results.filter((entry) => entry.id !== null);
}

export async function createInvite(
  db: Database, networkId: string, actor: Actor, id: string, digest: string, epoch: string,
  invite: { label: string; access: string; days: number },
) {
  const [allowed, , inserted] = await db.batch<{ id: string }>([
    db.prepare(managedNetwork).bind(networkId, actor.kind, actor.key),
    db.prepare(`
      DELETE FROM invites WHERE network_id = (${managedNetwork}) AND (expires_at <= unixepoch() OR epoch <> ?4)
    `).bind(networkId, actor.kind, actor.key, epoch),
    db.prepare(`
      INSERT INTO invites (network_id, id, digest, epoch, label, access, expires_at)
      SELECT ?1, ?4, ?5, ?6, ?7, ?8, unixepoch() + ?9
      WHERE EXISTS (${managedNetwork})
        AND (SELECT count(*) FROM invites WHERE network_id = ?1) < 128
      RETURNING id
    `).bind(networkId, actor.kind, actor.key, id, digest, epoch, invite.label, invite.access, invite.days * 86_400),
  ]);
  if (!allowed?.results.length) throw new ApiError(401, "access_denied");
  if (!inserted?.results.length) throw new ApiError(413, "invite_limit");
}

export async function deleteInvite(db: Database, networkId: string, actor: Actor, inviteId: string) {
  const [allowed] = await db.batch<{ id: string }>([
    db.prepare(managedNetwork).bind(networkId, actor.kind, actor.key),
    db.prepare(`DELETE FROM invites WHERE network_id = (${managedNetwork}) AND id = ?4`)
      .bind(networkId, actor.kind, actor.key, inviteId),
  ]);
  if (!allowed?.results.length) throw new ApiError(401, "access_denied");
}

const saveErrors: Record<string, [number, string]> = {
  rc_access_denied: [401, "access_denied"],
  rc_forbidden: [403, "forbidden"],
  rc_expired_request: [400, "expired_request"],
  rc_stale_epoch: [409, "stale_epoch"],
  rc_request_conflict: [409, "request_conflict"],
  rc_metadata_conflict: [409, "metadata_conflict"],
  rc_node_id_conflict: [409, "node_id_conflict"],
  rc_node_conflict: [409, "node_conflict"],
  rc_invalid_reference: [409, "invalid_reference"],
  rc_network_size: [413, "network_too_large"],
  rc_receipt_limit: [429, "receipt_limit"],
};

type SaveAttempt = {
  requestId: string;
  bodyHash: string;
  issuedAt: number;
  epochValid: boolean;
  changesJson: string;
  metadataRevision: number | null;
  metadataJson: string | null;
};

export async function save(db: Database, id: string, actor: Actor, attempt: SaveAttempt): Promise<unknown> {
  const argumentsAfterActor = [
    attempt.requestId, attempt.bodyHash, attempt.issuedAt, Number(attempt.epochValid),
    attempt.changesJson, attempt.metadataRevision, attempt.metadataJson,
  ];
  const insert = actor.kind === "admin"
    ? db.prepare(`
        INSERT INTO admin_save_request
          (network_id, admin_digest, request_id, body_hash, issued_at, epoch_valid,
           changes, metadata_revision, metadata)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
      `).bind(id, actor.key, ...argumentsAfterActor)
    : db.prepare(`
        INSERT INTO save_request
          (network_id, actor, publisher, request_id, body_hash, issued_at, epoch_valid,
           changes, metadata_revision, metadata)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
      `).bind(id, actor.key, Number(actor.kind === "publisher"), ...argumentsAfterActor);
  const receiptActor = actor.kind === "admin" ? `p:admin:${actor.key}` : actor.key;
  try {
    const [, receipt] = await db.batch<{ response: string }>([
      insert,
      db.prepare(`
        SELECT response FROM save_receipts WHERE network_id = ?1 AND actor = ?4 AND request_id = ?5
          AND (?2 <> 'admin' OR EXISTS (${managedNetwork}))
      `).bind(id, actor.kind, actor.key, receiptActor, attempt.requestId),
    ]);
    const response = receipt?.results[0];
    if (!response) throw new Error("Missing save acknowledgement");
    return JSON.parse(response.response);
  } catch (error) {
    if (error instanceof Error) {
      const marker = /\brc_[a-z_]+\b/.exec(error.message)?.[0];
      const issue = marker && saveErrors[marker];
      if (issue) throw new ApiError(...issue);
    }
    throw error;
  }
}

export async function cleanupReceipts(db: Database) {
  await db.prepare(`
    DELETE FROM save_receipts WHERE (network_id, actor, request_id) IN (
      SELECT network_id, actor, request_id FROM save_receipts
      WHERE expires_at < unixepoch() ORDER BY expires_at LIMIT 1000
    )
  `).run();
}
