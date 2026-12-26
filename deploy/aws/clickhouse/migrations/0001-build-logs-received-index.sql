-- Drains read builds' lines by when they arrived (schema.sql's `received_idx`): the parts written
-- before the index was added get it too, once (a background mutation; build logs are small).
ALTER TABLE forkrail.build_logs MATERIALIZE INDEX received_idx;
