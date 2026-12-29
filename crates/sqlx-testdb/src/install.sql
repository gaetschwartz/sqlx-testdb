CREATE SCHEMA _testdb;
CREATE TABLE _testdb.tainted (at timestamptz DEFAULT now());
CREATE TABLE _testdb.seeded (rel text PRIMARY KEY, columns text NOT NULL, n int NOT NULL);
CREATE TABLE _testdb.sequences AS
    SELECT s.seqrelid AS id, pg_sequence_last_value(s.seqrelid) AS last_value, s.seqstart AS start_value
    FROM pg_sequence s;
CREATE TABLE _testdb.tables AS
    SELECT c.oid AS id, format('%I.%I', n.nspname, c.relname) AS name
    FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE c.relkind = 'r' AND n.nspname NOT IN ('information_schema', '_testdb') AND n.nspname !~ '^pg_';
DO $$
DECLARE t record; filled bool; i int := 0;
BEGIN
    FOR t IN SELECT id, name FROM _testdb.tables LOOP
        EXECUTE format('SELECT EXISTS (SELECT 1 FROM %s)', t.name) INTO filled;
        IF filled THEN
            i := i + 1;
            EXECUTE format('CREATE TABLE _testdb.seed_%s AS SELECT * FROM %s', i, t.name);
            INSERT INTO _testdb.seeded
                SELECT t.name, string_agg(quote_ident(attname), ', ' ORDER BY attnum), i
                FROM pg_attribute WHERE attrelid = t.id AND attnum > 0 AND NOT attisdropped AND attgenerated = '';
        END IF;
    END LOOP;
END $$;
-- Empties what tests filled and returns the tables that have grown enough to be worth a VACUUM.
CREATE FUNCTION _testdb.reset(kept int[]) RETURNS text[] LANGUAGE plpgsql AS $$
DECLARE t record; s record; grown text[] := '{}';
BEGIN
    PERFORM pg_terminate_backend(a.pid, 2000) FROM pg_stat_activity a
        WHERE a.datname = current_database() AND a.backend_type = 'client backend' AND a.pid <> ALL (kept);
    IF EXISTS (SELECT 1 FROM _testdb.tainted) THEN
        RAISE EXCEPTION 'a test changed its schema';
    END IF;
    SET LOCAL session_replication_role = replica;
    FOR t IN SELECT name, pg_relation_size(id) AS size FROM _testdb.tables WHERE pg_relation_size(id) > 0 LOOP
        EXECUTE 'DELETE FROM ' || t.name;
        IF t.size > 131072 THEN
            grown := grown || t.name;
        END IF;
    END LOOP;
    FOR s IN SELECT * FROM _testdb.seeded LOOP
        EXECUTE format('INSERT INTO %s (%s) OVERRIDING SYSTEM VALUE SELECT %s FROM _testdb.seed_%s',
                       s.rel, s.columns, s.columns, s.n);
    END LOOP;
    PERFORM setval(q.id::regclass, coalesce(q.last_value, q.start_value), q.last_value IS NOT NULL)
        FROM _testdb.sequences q WHERE pg_sequence_last_value(q.id::regclass) IS DISTINCT FROM q.last_value;
    RETURN grown;
END $$;
CREATE FUNCTION _testdb.changed() RETURNS event_trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_event_trigger_ddl_commands()
               WHERE schema_name IS DISTINCT FROM 'pg_temp' AND object_identity !~ ' on pg_temp[._]') THEN
        INSERT INTO _testdb.tainted DEFAULT VALUES;
    END IF;
END $$;
CREATE FUNCTION _testdb.dropped() RETURNS event_trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_event_trigger_dropped_objects() WHERE NOT is_temporary) THEN
        INSERT INTO _testdb.tainted DEFAULT VALUES;
    END IF;
END $$;
CREATE EVENT TRIGGER testdb_changed ON ddl_command_end EXECUTE FUNCTION _testdb.changed();
CREATE EVENT TRIGGER testdb_dropped ON sql_drop EXECUTE FUNCTION _testdb.dropped();
