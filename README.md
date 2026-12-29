# sqlx-testdb

Throwaway per-test databases cloned from a shared template, for sqlx.

## One database for the tests of a process

By default each test gets a database of its own, which suits a runner that starts a process for each test. Where one
process runs many tests one after another (`cargo test -- --test-threads=1`), set `SQLX_TESTDB_REUSE=1` and they share
one Postgres database and its open connections:

- After a test that passed, the rows it wrote are deleted, and the rows, sequences and session settings the schema
  starts with are restored. The next test, and later the next process, takes over the emptied database.
- A test that failed, timed out or changed the schema leaves its database to be dropped, and the next test gets a new one.
- A test that opened connections of its own, or closed its pool, keeps the database but not the pool.

A pool lent this way already has open connections, so an `after_connect` hook never sees them. `before_acquire(&pool,
hook)` runs a hook on each connection the pool lends for the rest of the test, and returns `false` for the pool of a
database that is not shared, where the test builds its own pool as before.
