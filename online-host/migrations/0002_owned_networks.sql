ALTER TABLE networks ADD COLUMN admin_digest TEXT;

CREATE UNIQUE INDEX networks_admin_digest ON networks(admin_digest) WHERE admin_digest IS NOT NULL;

-- Keep only the ID after unpublishing. Neither the title nor the credential
-- digest is needed to tell a delayed create request that the ID is closed.
CREATE TABLE reserved_owned_network_ids (
    id TEXT PRIMARY KEY NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TRIGGER reject_reserved_network_id BEFORE INSERT ON networks
WHEN EXISTS (SELECT 1 FROM reserved_owned_network_ids WHERE id = NEW.id) BEGIN
    SELECT RAISE(ABORT, 'rc_network_unpublished');
END;

CREATE TRIGGER reserve_owned_network_id AFTER INSERT ON networks
WHEN NEW.admin_digest IS NOT NULL BEGIN
    INSERT INTO reserved_owned_network_ids (id) VALUES (NEW.id);
END;

CREATE VIEW admin_save_request AS
    SELECT '' AS network_id, '' AS admin_digest, '' AS request_id, '' AS body_hash,
           0 AS issued_at, 0 AS epoch_valid, '' AS changes, NULL AS metadata_revision,
           NULL AS metadata
    WHERE 0;

CREATE TRIGGER apply_admin_save INSTEAD OF INSERT ON admin_save_request BEGIN
    SELECT RAISE(ABORT, 'rc_access_denied')
    WHERE NOT EXISTS (
        SELECT 1 FROM networks WHERE id = NEW.network_id AND admin_digest = NEW.admin_digest
    );
    -- Reuse the elevated save path after the scoped check. Keep the admin's
    -- receipt namespace independent of the host publisher's and guests'.
    INSERT INTO save_request
        (network_id, actor, publisher, request_id, body_hash, issued_at, epoch_valid,
         changes, metadata_revision, metadata)
    VALUES (NEW.network_id, 'p:admin:' || NEW.admin_digest, 1, NEW.request_id, NEW.body_hash,
            NEW.issued_at, NEW.epoch_valid, NEW.changes, NEW.metadata_revision, NEW.metadata);
END;
