---
title: "Fix: the 0.2 marker compatibility test expired with the cache TTL"
tags: [sluice, fix, tests, ci, cache]
---

# Fix: the 0.2 marker compatibility test expired with the cache TTL

## What happened

The scheduled `Matrix` workflow failed on every job (all distributions, aarch64 and the
git 2.31.0 minimum) from the run of 2026-11-23 on; the run of 2026-11-16 had passed and
the code had not changed in between. One test failed, the same everywhere:

```
crates/sluice-gate/tests/scoped.rs: markers_written_by_0_2_still_hit
assertion failed: hit(&sb, "old")
```

## Cause

The test writes a marker as Sluice 0.2 would and expects `sluice run` to hit it. Its
`passed_at` was a fixed date, `2026-10-20T10:00:00Z`. `MarkerStore::lookup`
(`crates/sluice-gate-core/src/marker.rs`) discards a marker older than the cache TTL
(`cache.ttl_days`, 30 by default), measured by the older of its mtime and `passed_at`.
From 2026-11-19 the marker was expired, so the run was a miss and the gate ran. The
product behaved as designed; the test carried a time bomb.

The compatibility golden tests (`crates/sluice-gate-core/tests/compat.rs`) do not have
the problem: they call `lookup` with a TTL of a century.

## Fix

`markers_written_by_0_2_still_hit` writes `passed_at` as the current time
(`humantime::format_rfc3339_seconds(SystemTime::now())`), as `tests/mcp.rs` already
does. The marker's format, key and tree, which are what the test checks, are unchanged.

Files: `crates/sluice-gate/tests/scoped.rs`.

## Verification

The `test` gate through Sluice (`verify`) on the fixed tree, and the next CI runs.
