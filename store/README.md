# store (`board-store`)

The agent team board store: model and validation, the SQLite and PostgreSQL engines, the
"Copy data" path between them and the sync core. Barycenter (`server/`) uses its PostgreSQL
engine; the desktop app BBARIT Terminal uses all of it.

Imported from BBARIT Terminal `6c75301` (`origin/main`, `src-tauri/crates/board-store`,
PR #91; the first import was `b884f35a954cfeebb94501b03eddcf2cddc9a99e`, PR #90). The desktop app keeps its own copy for now; keep the
two in step by hand until the app depends on this repository.

Differences from the source, on purpose:

- `Cargo.toml` allows the clippy lints the imported code triggers (`[lints.clippy]`;
  `too_many_arguments` added with this import), so the
  workspace can deny all other warnings without rewriting the store.
- The source files are not rustfmt-formatted in BBARIT Terminal; CI checks formatting of the
  other crates only, so this copy stays byte-identical to the source.

New in this import (PR #91), what Barycenter builds on (see `src/lib.rs`, "Embedding the store
in a server"):

- `pg::PgOps`: every board operation as a method on a caller's `&mut PgConnection` (usually a
  transaction); none begins or commits. `PgStore`'s methods are thin wrappers over it.
- `board_store::atomically!`: one `PgOps` call under a savepoint (`pg::savepoint` /
  `pg::settle`), so a refusal leaves nothing of the call in the caller's transaction.
- `PgStore::from_pool`: a `PgStore` on the caller's pool (no second pool).
- `pg::steps_in_schema` / `pg::migrate_on` / `pg::schema_version_on`: the migration without
  `CREATE SCHEMA`, run in the caller's transaction (a role that owns only its schema can), and
  `pg::OWNED_TABLES` / `OWNED_SEQUENCES` / `OWNED_FUNCTIONS`: what the store owns there.
- `StoreError` (`not_found`, `conflict`, `lease_lost`, `forbidden`, `invalid`, `busy`,
  `unavailable`, `internal`) from `PgOps`, with `Display` = the message the app shows.
- `pg::db_now_ms`: the database clock on the caller's connection.

Features: `sqlite` (bundled SQLite) and `pg` (sqlx PostgreSQL), both on by default.

Tests (192): `cargo test -p board-store --locked`. The PostgreSQL half runs only when
`BBARIT_TEST_PG_URL` points at a throwaway server (each fixture makes its own schema and removes
it); `BBARIT_TEST_PG_REQUIRED=1` turns a missing URL into a failure instead of a skip. The
variable names are kept from the source for now.
