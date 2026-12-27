# Contracts

The signatures in each crate's `src/` are the contract. Fill in the bodies. Private
modules, helpers and extra public items are yours to add. If a signature is wrong,
say so in your report and explain why, because other people are coding against it.

## Invariants

1. **Acknowledged means durable.** `append` returns only after the object exists.
2. **One object per WAL position.** Positions are claimed with create-if-absent.
3. **No gaps.** A writer never moves past position `n` until it knows `n` exists.
4. **A lost reply is not a failure.** Read the key back and compare the `BatchId`.
5. **Deleted positions can't be reused.** After a successful PUT at `n`, load the
   manifest. If `n < wal_floor`, that key may have been deleted earlier, readers
   will never see the entry, and it must be appended again at a live position.
6. **Segment files are immutable.** The manifest is the only object ever replaced.
7. **Checksums on everything.** Each independently read block carries a CRC, and
   corrupt bytes return `Error::Corrupt`. They never cause a panic or a wrong answer.
8. **A batch is applied once.** A stalled writer may append the same `BatchId` twice.
   The manifest records each writer's last indexed batch, and repeats are skipped.
9. **`wal_floor` never decreases**, a namespace name is never deleted and reused, and
   the bucket has no lifecycle rule that expires objects under `wal/`.
10. **Same rows in every file.** Row `r` is the same document across a segment.

## Memory budget: 1M documents, 256 dims, 512 MB server

| Part | Budget |
|---|---|
| Embedding model | 135 MB |
| Text dictionary | 40 MB |
| Filter bitmaps | 20 MB |
| Document offsets and id lookup | 25 MB |
| Centroids and cluster table | 3 MB |
| Block cache | 128 MB, configurable |

## Round trips

Opening a namespace takes 4 steps, more if the log is long: the manifest, the log, the
manifest again (to prove nothing was trimmed meanwhile), then all hot regions at once.

After that a cold query takes at most 3: codes + postings, then rerank vectors, then
documents. The freshness check runs beside it and takes 2 (manifest and log together,
then the manifest again), so a query answered from the cache still waits for 2 steps and
costs 4 requests. If something changed, the search runs again after the check.

## Storage budget

The demo must cost nothing, and Cloudflare R2 gives 10 million reads a month for free.
The server lets anonymous callers use 8 million of them, through searches, the MCP tool
and `stats`. That is a budget in storage requests, not searches: on 100,000 papers a
repeated search makes 4, a typical cold one about 64, and the most expensive that the
limits allow made 196.

- It refills at 179 requests a minute (8 million over 31 days) and holds at most 1,792,
  which is 10 minutes' worth.
- A finished search is charged what its trace says. `stats`, opening `COLDSEEK_NAMESPACE`
  at startup, and searches for a namespace that doesn't exist have no trace, so they are
  charged what the store saw being read meanwhile. A call that fails, times out or loses
  its caller is charged that or 200, whichever is more.
- A running call holds 200 until its cost is known. One that costs more puts the budget
  in debt, and the next caller waits until that is earned back.
- When fewer than 200 are left the reply is 429 `budget_used_up` with `Retry-After`.
- It is kept in memory, so a restart fills it up. The free plan restarts the server only
  after 15 minutes without a request, which is longer than a full budget takes to earn,
  so sleeping and waking never adds to the total.

**Worst case for a 31-day month: 8 million, plus 1,792 for every deploy, crash or other
restart that isn't caused by sleeping.** The 2 million left over cover about 1,100 of
those. They also have to cover what the budget doesn't see: the owner's writes and
compaction, retries inside the S3 client, and other programs that use the bucket, such as
the bulk loader. A second server would have a second budget.

`/metrics` shows `coldseek_storage_budget_available`, and `coldseek_storage_reads_total`
counts every read the process made, to compare with Cloudflare's own number.

## HTTP API

| Method and path | Auth | Body and reply |
|---|---|---|
| `GET /healthz` | none | `{"status":"ok"}` |
| `GET /v1/ns/{ns}/stats` | none | `NamespaceStats` |
| `POST /v1/ns/{ns}/search` | none | `{"query":"...","mode":"hybrid","k":10,"filter":null,"probes":null,"fresh":false}` -> `{"hits":[..],"trace":{..},"embed_us":123}` |
| `POST /v1/ns/{ns}/documents` | bearer | `{"documents":[{"id","title","text","attrs","vector"?}]}` -> `{"seq":7}` |
| `DELETE /v1/ns/{ns}/documents` | bearer | `{"ids":["..."]}` -> `{"seq":8}` |
| `POST /v1/admin/cache/drop` | bearer | `204` |
| `GET /metrics` | none | Prometheus text |
| `POST /mcp` | none | MCP streamable HTTP, one read-only tool: `search_papers` |

Errors are `{"error":{"code":"invalid_input","message":"..."}}`. Internal errors are
logged in full and returned as a generic message.

arXiv attributes: `year` (int), `month` (int), `categories` (list), `primary` (string).
The document id is the arXiv id. The page links to `https://arxiv.org/abs/{id}`.

## Environment

`COLDSEEK_STORE` (`s3`, `memory`, `local:<path>`), `S3_ENDPOINT`, `S3_BUCKET`,
`S3_REGION` (default `auto`), `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY`,
`S3_ALLOW_HTTP` (tests only), `COLDSEEK_ADMIN_TOKEN` (writes are disabled when unset),
`COLDSEEK_MODEL_DIR`, `COLDSEEK_DIM` (default 256), `COLDSEEK_CACHE_MB` (default 128),
`COLDSEEK_CORS_ORIGIN`, `COLDSEEK_NAMESPACE` (opened at startup and searched by the MCP tool, default `arxiv`),
`COLDSEEK_STORAGE_READS_PER_MONTH` (default 8000000, see above), `PORT` (default 8080).

## Working rules

- Edit only the paths you own. Add dependencies in your own crate's `Cargo.toml`,
  not the workspace root.
- Write the test first, and watch it fail.
- Build and test only your crate: `cargo test -p <crate>`, with `CARGO_BUILD_JOBS=2`.
  Five people share one machine with about 8 GB of free RAM.
- A normal test run finishes within a minute. Mark anything slower `#[ignore]`, run it
  yourself, and report the result.
- `cargo fmt` and `cargo clippy -p <crate> --all-targets -- -D warnings` must pass.
- No `unwrap` or `expect` on anything that can fail at runtime outside tests.
- Files stay under 800 lines and functions under about 50.
- Comments explain why, not what. No unmeasured performance claims anywhere.
- Commit to your branch with conventional messages and no co-author or tool credits.
  Don't push, and don't touch other branches.
