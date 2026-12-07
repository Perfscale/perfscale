# Upcoming release

<!--
Release notes for the next release, written as features land.

- Append short, user-facing entries below this comment as you merge changes
  (what changed and why a user cares — not commit messages).
- On a `v*` tag, the release workflow publishes everything below the comment
  as the release body (with the auto-generated changelog appended), then
  resets this file back to the template.
- If this file has no entries at tag time, the release falls back to
  auto-generated notes and the workflow prints a warning.
-->

- Native SQL benchmarks: `std/db-tpcab-init@v1` creates and populates the
  four-table TPC-A/B schema, and `std/db-tpcab@v1` runs the atomic bank-debit
  transaction on PostgreSQL, MySQL/MariaDB, or SQLite. Configurable branch,
  account, and teller scaling, seeded selection with 85% home-branch traffic,
  and `db_tpcab_*` metrics provide a spec-shaped TPC-B workload and the
  database transaction core of TPC-A.

- **wasm packages on npm**: every release now publishes
  `@perfscale/wasm-nodejs` and `@perfscale/wasm-web` to npm (trusted
  publishing, with provenance), mirrored to GitHub Packages as
  `@perfscale/perfscale-wasm-nodejs` / `@perfscale/perfscale-wasm-web`.
  v0.33.0 is backfilled in both.
