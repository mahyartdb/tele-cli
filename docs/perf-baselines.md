# Performance baselines and budgets-as-protocol

No numeric SLOs are set here. Per the budgets-as-protocol decision, every
optimisation ships before/after numbers on the named curves below with a
no-regression gate against the recorded baseline; numeric SLOs get proposed
only after the first measured baselines exist.

## Measured offline floor

Measured 2026-09-19 on the maintainer Windows box, debug profile, deps-cached:

- `tele --help`: ~72 ms (process start + clap parse, no config, no network).
- `tele doctor` on an empty isolated `TELE_APP_DIR`: ~85 ms (start + app-dir
  resolve + local checks, no network).
- Together these bound the fixed per-invocation floor: short-command wall
  time above ~0.1 s is handshake + RPC, not startup.
- Debug binary `target/debug/tele.exe`: 44,486,144 bytes (~42.4 MiB).
- Single-crate incremental rebuild (`cargo build`, deps cached): ~45 s.

## Curve protocols + no-regression gates

1. Pagination time-vs-limit (100/1k/10k dialogs, deep history), limiter
   disabled vs enabled. Live spot-check. Gate: no curve point regresses vs
   the recorded baseline at the same limit.
2. Fan-out `--parallel` 1/4/16/32 on dry-run workloads. Offline-capable
   (dry-run returns before connect). Gate: semaphore/limiter overhead within
   noise vs baseline sweep.
3. Cache bulk-insert across batch sizes; FTS5 query latency at 10k/100k rows.
   Design fact: sync writes are already a single transaction per batch
   (`BEGIN IMMEDIATE`/`COMMIT` in `cache_db.rs`), page size 100. Gate: batch
   trial records time-vs-size before any batch-size change lands.
4. 10k-row table vs JSON render with `--fields` cost broken out. Gate:
   render time recorded before any output-path change lands.
5. Per-target binary sizes across the 13-target matrix + single npm bundle.
   Local debug size above is the developer proxy; release sizes are
   CI-measured per `docs/release.md`. Gate: size table before/after any
   feature-trim or codegen proposal.
6. `cargo build --timings` for `codegen-units`/feature proposals. Local
   single-crate rebuild (~45 s, deps cached) is the developer proxy;
   full-fresh timing is CI-measured. Gate: timings before/after.
7. Connect/handshake share of short commands: floor above vs live wall time
   (manual spot check). Gate: any session-reuse proposal argues against this
   floor with measured handshake numbers.
8. Stream backpressure past the 1000-update queue (`update_queue_limit`
   + `catch_up` in `client.rs`): live-flood spot check. Gate: behaviour
   documented before any queue/lane change lands.

## Landed optimisations (2026-11)

Recorded here so the next curve run has a before/after reference. RPC
and scan counts are offline-verifiable; the wall-clock numbers still
need a live account, and the live spot-checks are named per row.

| Change | Curve | Before | After |
|---|---|---|---|
| `msg search` client-side-filter scan bound (`src/commands/msg/mod.rs`) | 1 | unbounded: the scan only ended at `--limit` matches or history exhaustion, so `--from` over a chat where that sender rarely wrote walked the whole history (100-message pages, one RPC per page) | bounded at `search_scan_budget` = 10x `--limit` (floor 100) rows examined; `truncated` reports the cut, and human mode warns |
| `msg get --watch` poll tick (`src/commands/msg/mod.rs`) | 1 | ~4 RPCs per tick (peer resolve x2 - a real `contacts.ResolveUsername` for `@username` targets - plus one fetch per probe) and 2 session-DB peer lookups | 1 RPC per tick for a recent target (one bounded page carries both the newest message and the watched one), 2 for an older target; the peer is resolved once before the loop |
| `serve` resync dispatch (`src/commands/serve.rs`) | 2, 8 | `tx.send(()).await` on a 1-slot channel whose receiver is only polled inside the account event loop: a second resync while an account reconnects or waits out a flood stalled the sequential dispatcher | `try_send`: a full slot already means a resync is pending, so the duplicate is dropped instead of blocking the dispatcher |
| `serve` catch-up flag consumption (`src/commands/serve.rs`) | 8 | the flag was consumed after `stream_updates` built the stream, so a resync/error rebuild ran live-only and the outage window was lost | the flag is taken before the stream is built, so the rebuild replays from the persisted pts |
| `listen` album flush on stop (`src/commands/listen.rs`) | 8 | pending album members were dropped on every `--count`/`--until`/broken-pipe stop (neither an `Album` row nor `NewMessage` rows) | flushed before the stop returns, on every stop site |
| `chat participants` limiter cadence (`src/commands/chat/participants.rs`, `src/commands/chat/mod.rs`) | 1 | one limiter token per participant ROW, while grammers fetches participants 100 per page — a 500-member group spent 500 tokens (~8 min of limiter wait at 60 rpc/min) for ~5 round trips | one token per PAGE, via `acquire_for_items` |
| `dialog list` folder filter (`src/commands/dialog.rs`) | 1 | the default listing walked the server's ordering of ALL folders and dropped non-main rows locally, so archived dialogs consumed page slots and a listing could return 0 rows while main-folder dialogs existed | folder 0 is requested from the server (`messages.getDialogs` with `folder_id`), same rows, no wasted slots |
| `chat admin-log` window (`src/commands/chat/admin_log.rs`) | 1 | with only `--until` given, the scan walks back through newer events until it fills the limit or runs out — that is the semantics of the window (events arrive newest-first, so the window is always further back), and the repo's own test locks it | unchanged |
| serve account-to-main event hop (`src/commands/serve.rs`) | 8 | the hop is bounded (256 slots) but the wait was unbounded: a stalled consumer parked the account task while grammers' UNBOUNDED update channel kept filling — the only unbounded-memory path in the long-running lanes | the wait is capped at 30s; a dropped event is counted and reported as a `Gap` row (`consumer_stalled`), so memory stays bounded and the loss is visible |
| cache FTS page cache (`src/cache_db.rs`) | 3 | a chat-scoped FTS query over 100k rows took 40.4 ms raw / 48.8 ms end to end: the plan is `SCAN f VIRTUAL TABLE INDEX 0:M3` + `SEARCH m USING INTEGER PRIMARY KEY (rowid=?)` + `USE TEMP B-TREE FOR ORDER BY`, so the rowid lookups dominate (the FTS intersection itself is only 2.3 ms) | `PRAGMA cache_size = -16384` (16 MiB): 30.6 ms raw / 37.2 ms end to end, −24 %, with the plan byte-for-byte identical and the result set and `ORDER BY m.date DESC` untouched |
| cache batch write (`src/cache_db.rs`) | 3 | every row prepared its own `INSERT OR REPLACE` statement and cloned three strings, and a re-sync of an unchanged chat paid delete-plus-insert per row, firing both FTS triggers each time. Release profile, 50-byte messages: 1k fresh 224 ms, 1k re-sync 97–125 ms, 10k fresh 638 ms, 10k re-sync 770 ms | one prepared statement per batch with borrowed binds, and an upsert whose `DO UPDATE` runs only when a stored column differs. Same data: 1k fresh 41–62 ms, 1k re-sync 4.1 ms, 10k fresh 333–543 ms, 10k re-sync 35 ms. Re-sync is 22–28x faster; fresh inserts stay 1.2–5x faster. `synced` is unchanged. The wide fresh-insert spread is disk noise on a new file (5 rounds per point; an in-process A/B of plain insert vs. upsert on fresh tables differed by under 10 %) |

Live spot-checks still owed: curve 1 (pagination/search time-vs-limit on
a live account), curve 2 (fan-out `--parallel` sweep, to confirm the
dispatcher change costs nothing), curve 8 (resync replay after a
simulated outage).

## Known limits with no curve yet

- **Bulk media download is strictly sequential** (`src/commands/msg/download.rs`):
  one file at a time, and grammers keeps exactly one `upload.getFile` in
  flight, so a 100 MB file is ~200 serialized 512 KB chunks. Pipelining
  would need raw `upload.getFile` calls (offset-parallel), which is a
  grammers-level change. No curve covers download throughput yet: add
  one and record the baseline before attempting it.
- **Album uploads bypass the per-account token bucket**
  (`src/commands/msg/send.rs`): `send_core` takes one token and the
  `SaveBigFilePart`/`SaveFilePart` RPCs that follow are invisible to the
  limiter, so a large upload spends far more server calls than its
  budget allows. Documented here rather than changed, because counting
  upload RPCs would change the limiter's meaning (ADR-008).

### Trap: do not add `idx_messages_chat_date`

Measured on the curve-3 dataset (100k rows, chat-scoped FTS query):
adding an index on `messages(chat_id, date DESC)` flips SQLite's planner
to an index-driven plan for the unchanged query, and a SPARSE term then
takes **2.39 s** instead of ~200 µs — the planner starts walking the
index instead of the FTS match list. No such index exists, and a test
now pins that premise (`open_db_sets_the_page_cache_budget_fts_scans_need`
reads `PRAGMA cache_size` back; the search test pins the ordering).
Query rewrites that were measured and rejected on the same dataset:
`ORDER BY m.rowid` (26.3 ms but changes the public order), a narrow
projection (34.0 ms), `rowid IN (subquery)` (33.8 ms), a two-step join
(34.7 ms), `CROSS JOIN` (38.9 ms), an FTS `chat_key` column (55 ms),
`temp_store=MEMORY` (47.6 ms) and a 64 MiB page cache (no better than
16 MiB). Each of those was slower on sparse terms than the shipped
plan.

## First-cut scope notes

- FTS5: the `messages_au` update trigger closed the open "no update trigger"
  question from the baseline audit. Before: a raw UPDATE bypassed the FTS
  index and left stale docs; after: the trigger deletes + reinserts the
  index row (proven by `update_keeps_fts_index_in_sync`). Sync writes now
  go through the upsert above, so a changed message fires `messages_au`
  (kept in sync, proven by `restating_an_unchanged_row_skips_the_write`)
  and an unchanged one fires no trigger at all.
- Output streaming vs buffering: buffered envelopes stay. Fan-out must join
  all accounts before printing one envelope (contract), so streaming would
  break the machine shape; accepted as designed pending curve-4 numbers.
- Feature-trim/build: no trim shipped. The `Cargo.toml` features-audit
  comment records that further trimming risks build breaks for unmeasured
  gain; `cargo deny check` is green. Trimming stays out until curve 5/6
  numbers justify it.
