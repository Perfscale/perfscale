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

- **Local test editor**: `perfscale serve` now includes a Tests workspace with
  local scenario CRUD, synchronized Code/Visual editing, load settings, and
  local execution for native YAML, k6, JMeter, and Locust tests. Scenarios and
  run artifacts persist under `--data-dir`; completed runs open in the local
  history with full reports and logs.
