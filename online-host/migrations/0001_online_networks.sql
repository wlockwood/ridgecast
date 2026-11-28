CREATE TABLE networks (
    id TEXT PRIMARY KEY NOT NULL,
    title TEXT NOT NULL,
    metadata TEXT NOT NULL CHECK (json_valid(metadata)),
    metadata_revision INTEGER NOT NULL CHECK (metadata_revision BETWEEN 1 AND 9007199254740991),
    next_node_id INTEGER NOT NULL CHECK (next_node_id BETWEEN 0 AND 4294967295),
    node_count INTEGER NOT NULL CHECK (node_count >= 0),
    node_bytes INTEGER NOT NULL CHECK (node_bytes >= 0)
) STRICT;

CREATE TABLE nodes (
    network_id TEXT NOT NULL REFERENCES networks(id) ON DELETE CASCADE,
    id INTEGER NOT NULL CHECK (id BETWEEN 0 AND 4294967295),
    revision INTEGER NOT NULL CHECK (revision BETWEEN 1 AND 9007199254740991),
    profile TEXT NOT NULL CHECK (json_valid(profile)),
    PRIMARY KEY (network_id, id)
) STRICT, WITHOUT ROWID;

CREATE TABLE invites (
    network_id TEXT NOT NULL REFERENCES networks(id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    digest TEXT NOT NULL,
    epoch TEXT NOT NULL,
    label TEXT NOT NULL,
    access TEXT NOT NULL CHECK (access IN ('view', 'edit')),
    expires_at INTEGER NOT NULL,
    PRIMARY KEY (network_id, id),
    UNIQUE (network_id, digest)
) STRICT, WITHOUT ROWID;

CREATE TABLE save_receipts (
    network_id TEXT NOT NULL REFERENCES networks(id) ON DELETE CASCADE,
    actor TEXT NOT NULL,
    request_id TEXT NOT NULL,
    body_hash TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    response TEXT NOT NULL CHECK (json_valid(response)),
    PRIMARY KEY (network_id, actor, request_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX save_receipts_expiry ON save_receipts(expires_at);

-- Workers insert into this view rather than persisting a copy of the save.
-- Its trigger guards and applies changes in one SQLite statement. Wrangler's
-- D1 batch also makes the receipt read part of the same transaction.
CREATE VIEW save_request AS
    SELECT '' AS network_id, '' AS actor, 0 AS publisher, '' AS request_id,
           '' AS body_hash, 0 AS issued_at, 0 AS epoch_valid, '' AS changes,
           NULL AS metadata_revision, NULL AS metadata
    WHERE 0;

CREATE TRIGGER apply_save INSTEAD OF INSERT ON save_request BEGIN
    SELECT RAISE(ABORT, 'rc_access_denied')
    WHERE NOT EXISTS (SELECT 1 FROM networks WHERE id = NEW.network_id)
       OR (NOT NEW.publisher AND NOT EXISTS (
           SELECT 1 FROM invites
           WHERE network_id = NEW.network_id AND digest = NEW.actor AND expires_at > unixepoch()
       ));
    SELECT RAISE(ABORT, 'rc_forbidden')
    WHERE NOT NEW.publisher AND (
        NEW.metadata IS NOT NULL OR EXISTS (
            SELECT 1 FROM invites
            WHERE network_id = NEW.network_id AND digest = NEW.actor AND access = 'view'
        )
    );
    SELECT RAISE(ABORT, 'rc_expired_request')
    WHERE NEW.issued_at < unixepoch() - 86400 OR NEW.issued_at > unixepoch() + 300;
    SELECT RAISE(ABORT, 'rc_stale_epoch') WHERE NOT NEW.epoch_valid;
    -- Ignore the request insert on an identical retry. The next D1 batch
    -- statement reads the original acknowledgement.
    SELECT CASE
        WHEN body_hash <> NEW.body_hash THEN RAISE(ABORT, 'rc_request_conflict')
        ELSE RAISE(IGNORE)
    END
    FROM save_receipts
    WHERE network_id = NEW.network_id AND actor = NEW.actor AND request_id = NEW.request_id;
    DELETE FROM save_receipts WHERE network_id = NEW.network_id AND expires_at < unixepoch();
    SELECT RAISE(ABORT, 'rc_receipt_limit')
    WHERE (SELECT count(*) FROM save_receipts WHERE network_id = NEW.network_id) >= 4096
       OR (NOT NEW.publisher AND (
           (SELECT count(*) FROM save_receipts WHERE network_id = NEW.network_id AND actor = NEW.actor) >= 256
           OR (SELECT count(*) FROM save_receipts WHERE network_id = NEW.network_id AND actor NOT LIKE 'p:%') >= 3584
       ));
    SELECT RAISE(ABORT, 'rc_metadata_conflict')
    WHERE NEW.metadata IS NOT NULL AND EXISTS (
        SELECT 1 FROM networks WHERE id = NEW.network_id AND (
            metadata_revision <> NEW.metadata_revision OR metadata_revision >= 9007199254740991
        )
    );
    -- Validate every create against the allocator at the start of this save.
    SELECT RAISE(ABORT, 'rc_node_id_conflict')
    WHERE EXISTS (
        SELECT 1 FROM json_each(NEW.changes) AS change
        JOIN networks ON networks.id = NEW.network_id
        LEFT JOIN nodes ON nodes.network_id = NEW.network_id AND nodes.id = change.value ->> '$.id'
        WHERE change.value ->> '$.kind' = 'create'
          AND (nodes.id IS NOT NULL OR change.value ->> '$.id' < networks.next_node_id
               OR change.value ->> '$.id' > networks.next_node_id + 4096
               OR change.value ->> '$.id' >= 4294967295)
    );
    SELECT RAISE(ABORT, 'rc_node_conflict')
    WHERE EXISTS (
        SELECT 1 FROM json_each(NEW.changes) AS change
        LEFT JOIN nodes ON nodes.network_id = NEW.network_id AND nodes.id = change.value ->> '$.id'
        WHERE change.value ->> '$.kind' <> 'create'
          AND (nodes.id IS NULL OR nodes.revision <> change.value ->> '$.revision'
               OR (change.value ->> '$.kind' = 'update' AND nodes.revision >= 9007199254740991))
    );
    -- Check newly assigned targets against the post-save node IDs. An
    -- unchanged dangling target keeps RidgeCast's existing azimuth fallback.
    SELECT RAISE(ABORT, 'rc_invalid_reference')
    WHERE EXISTS (
        SELECT 1 FROM json_each(NEW.changes) AS change
        LEFT JOIN nodes AS old ON old.network_id = NEW.network_id AND old.id = change.value ->> '$.id'
        WHERE change.value ->> '$.node.antenna_azimuth_target_id' IS NOT NULL
          AND (change.value ->> '$.node.antenna_azimuth_target_id')
              IS NOT (old.profile ->> '$.antenna_azimuth_target_id')
          AND NOT EXISTS (
              SELECT 1 FROM json_each(NEW.changes) AS target
              WHERE target.value ->> '$.kind' = 'create'
                AND target.value ->> '$.id' = change.value ->> '$.node.antenna_azimuth_target_id'
          )
          AND (
              NOT EXISTS (
                  SELECT 1 FROM nodes AS target WHERE target.network_id = NEW.network_id
                    AND target.id = change.value ->> '$.node.antenna_azimuth_target_id'
              ) OR EXISTS (
                  SELECT 1 FROM json_each(NEW.changes) AS target
                  WHERE target.value ->> '$.kind' = 'delete'
                    AND target.value ->> '$.id' = change.value ->> '$.node.antenna_azimuth_target_id'
              )
          )
    );
    -- Maintain totals from just the affected rows. The snapshot byte ceiling
    -- must hold even when the network is grown through many small saves.
    UPDATE networks
    SET (node_count, node_bytes) = (
        SELECT networks.node_count + coalesce(sum(CASE change.value ->> '$.kind'
                   WHEN 'create' THEN 1 WHEN 'delete' THEN -1 ELSE 0 END), 0),
               networks.node_bytes + coalesce(sum(
                   coalesce(length(CAST(change.value -> '$.node' AS BLOB)), 0)
                   - coalesce(length(CAST(old.profile AS BLOB)), 0)
               ), 0)
        FROM json_each(NEW.changes) AS change
        LEFT JOIN nodes AS old ON old.network_id = NEW.network_id AND old.id = change.value ->> '$.id'
    )
    WHERE id = NEW.network_id;
    UPDATE nodes
    SET revision = revision + 1, profile = change.value -> '$.node'
    FROM json_each(NEW.changes) AS change
    WHERE nodes.network_id = NEW.network_id AND nodes.id = change.value ->> '$.id'
      AND change.value ->> '$.kind' = 'update';
    DELETE FROM nodes WHERE network_id = NEW.network_id AND id IN (
        SELECT value ->> '$.id' FROM json_each(NEW.changes) WHERE value ->> '$.kind' = 'delete'
    );
    INSERT INTO nodes (network_id, id, revision, profile)
    SELECT NEW.network_id, value ->> '$.id', 1, value -> '$.node' FROM json_each(NEW.changes)
    WHERE value ->> '$.kind' = 'create';
    -- Node writes are still tentative here. RAISE(ABORT) rolls back any change
    -- the statement has made, including a node delete.
    SELECT RAISE(ABORT, 'rc_invalid_reference')
    WHERE NEW.metadata IS NOT NULL AND EXISTS (
        SELECT 1 FROM json_each(NEW.metadata, '$.systems') AS system
        JOIN networks ON networks.id = NEW.network_id
        LEFT JOIN json_each(networks.metadata, '$.systems') AS old ON old.key = system.key
        WHERE system.value ->> '$.antenna_azimuth_target_id' IS NOT NULL
          AND (system.value ->> '$.antenna_azimuth_target_id')
              IS NOT (old.value ->> '$.antenna_azimuth_target_id')
          AND NOT EXISTS (
              SELECT 1 FROM nodes WHERE network_id = NEW.network_id
                AND id = system.value ->> '$.antenna_azimuth_target_id'
          )
    );
    UPDATE networks
    SET metadata = coalesce(NEW.metadata, metadata),
        metadata_revision = metadata_revision + (NEW.metadata IS NOT NULL),
        next_node_id = max(next_node_id, coalesce((
            SELECT max(value ->> '$.id') + 1 FROM json_each(NEW.changes)
            WHERE value ->> '$.kind' = 'create'
        ), next_node_id))
    WHERE id = NEW.network_id;
    SELECT RAISE(ABORT, 'rc_invalid_reference')
    WHERE EXISTS (
        SELECT 1 FROM nodes
        JOIN networks ON networks.id = nodes.network_id
        WHERE nodes.network_id = NEW.network_id
          AND (NEW.metadata IS NOT NULL OR nodes.id IN (
              SELECT value ->> '$.id' FROM json_each(NEW.changes) WHERE value ->> '$.kind' <> 'delete'
          ))
          AND (
              ((nodes.profile ->> '$.system_id') IS NOT NULL AND NOT EXISTS (
                  SELECT 1 FROM json_each(networks.metadata, '$.systems')
                  WHERE key = nodes.profile ->> '$.system_id'
              ))
              OR EXISTS (
                  SELECT 1 FROM json_each(nodes.profile, '$.groups') AS membership
                  WHERE NOT EXISTS (
                      SELECT 1 FROM json_each(networks.metadata, '$.groups')
                      WHERE key = membership.value
                  )
              )
          )
    );
    SELECT RAISE(ABORT, 'rc_network_size')
    WHERE EXISTS (
        SELECT 1 FROM networks WHERE id = NEW.network_id
          AND (node_count > 1000 OR node_bytes + length(CAST(metadata AS BLOB)) > 1048576)
    );
    INSERT INTO save_receipts (network_id, actor, request_id, body_hash, expires_at, response)
    SELECT NEW.network_id, NEW.actor, NEW.request_id, NEW.body_hash, NEW.issued_at + 86400,
           json_object(
               'rows', (SELECT json_group_array(
                   json_object('id', nodes.id, 'revision', nodes.revision) ORDER BY CAST(change.key AS INTEGER)
               ) FROM json_each(NEW.changes) AS change
               JOIN nodes ON nodes.network_id = NEW.network_id AND nodes.id = change.value ->> '$.id'
               WHERE change.value ->> '$.kind' <> 'delete'),
               'metadata_revision', metadata_revision,
               'next_node_id', next_node_id
           )
    FROM networks WHERE id = NEW.network_id;
END;
