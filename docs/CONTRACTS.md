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

## Monthly budget

The demo must cost nothing. Cloudflare R2 gives 10 million reads a month for free. Render
gives 5 GB of outgoing traffic a month, shared by everything in the account, and that
includes the requests this server makes to R2. So there are two caps, and guests are
refused when either is reached:

| | Month | Day (an eighth) | A new search on a million papers |
|---|---|---|---|
| Reads from storage | 8 million | 1 million | 49 on average, 131 for the dearest filter |
| Bytes sent | 3 GB | 375 MB | 61 to 80 KB, of which the reply is 16 KB |

Bytes run out first, after about 40,000 new searches. @GZIP@

**The ledger.** `usage/YYYY-MM.json` in the bucket holds what the month and the day have
used so far, and nothing about visitors. Before the server uses anything, it adds the next
portion to the ledger with a compare-and-swap. Then it spends that from memory. So the caps
hold through any number of restarts and with several servers, and it doesn't matter how
fast the budget is used. Days and months are in UTC.

- **Everything counts**, whoever caused it: the store counts its reads, and
  `/proc/net/dev` has every byte the container sent, with handshakes, acknowledgements,
  health checks and refused requests. Where that file is missing or stands still, bytes are
  estimated from reads and replies.
- **Only guests are refused**, with 429 `budget_used_up`. `Retry-After` runs to the end of
  the day or month. The owner, `/healthz` and the refusals themselves still work, and are
  still counted.
- **Searches that are already running finish.** At most 8 run at once, so a cap can be
  passed by their cost. That is written down with the next portion.
- **If the ledger can't be read or written**, guests get 503 `budget_unknown`, and the
  server tries again after 5 seconds. The S3 token has to allow writing.
- **Portions** start at 500 reads and 500 KB, and grow with use to 20,000 reads and 20 MB.
  A clean stop returns the rest. A crash loses it: one every 15 minutes, all month, would
  waste 1.5 million reads and 1.5 GB at most, but never pass a cap.

**What this can't stop.** Every answer costs bytes, also a refusal: about 0.5 KB. A flood of
3 refused requests a second, all month, sends more than Render's 5 GB. It would show in the
ledger and in `/metrics`, but only something in front of the server could stop it. The
budget also doesn't see retries inside the S3 client, other programs that use the bucket,
such as the bulk loader, or other services in the same Render account. That is what the
2 million reads and 2 GB between the caps and the free limits are for. Deleting the ledger
sets the month back to zero.

## Limits for guests

Whoever sends no `Authorization` header is a guest. A wrong token is a 401, not a guest.

- Only `COLDSEEK_NAMESPACE` exists for guests. For any other name, search and `stats`
  answer 404 without reading anything.
- `k` is at most 20 and a filter has at most 32 conditions, where each value of an `in`
  list counts as one. With the token it is 100 and 128 nodes.
- Each address has an allowance of its own: 3 MB sent at once, refilled at 60 KB a minute.
  That is about 30 new searches, then two in three minutes. A repeated search costs less.
  People behind one address share it.
- A search runs to its end even if the caller leaves, holds its place meanwhile, and is
  paid for in full.
- Headers have 10 seconds to arrive and 32 KB of room. A connection that never asked for
  anything closes after 10 seconds too, and one between two requests after 125. At most 256
  are open at once, and more wait until one closes.

## HTTP API

| Method and path | Auth | Body and reply |
|---|---|---|
| `GET /healthz` | none | `{"status":"ok"}` |
| `GET /v1/ns/{ns}/stats` | optional | `NamespaceStats` |
| `POST /v1/ns/{ns}/search` | optional | `{"query":"...","mode":"hybrid","k":10,"filter":null,"probes":null,"fresh":false}` -> `{"hits":[..],"trace":{..},"embed_us":123}` |
| `POST /v1/ns/{ns}/documents` | bearer | `{"documents":[{"id","title","text","attrs","vector"?}]}` -> `{"seq":7}` |
| `DELETE /v1/ns/{ns}/documents` | bearer | `{"ids":["..."]}` -> `{"seq":8}` |
| `POST /v1/admin/cache/drop` | bearer | `204` |
| `GET /metrics` | bearer | Prometheus text |
| `POST /mcp` | none | MCP streamable HTTP, one read-only tool: `search_papers` |

With `Authorization: Bearer <token>`, search and `stats` go beyond the limits for guests.

Errors are `{"error":{"code":"invalid_input","message":"..."}}`. Internal errors are
logged in full and returned as a generic message.

arXiv attributes: `year` (int), `month` (int), `categories` (list), `primary` (string).
The document id is the arXiv id. The page links to `https://arxiv.org/abs/{id}`.

## Environment

`COLDSEEK_STORE` (`s3`, `memory`, `local:<path>`), `S3_ENDPOINT`, `S3_BUCKET`,
`S3_REGION` (default `auto`), `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY`,
`S3_ALLOW_HTTP` (tests only), `COLDSEEK_ADMIN_TOKEN` (writes and `/metrics` are disabled when unset),
`COLDSEEK_MODEL_DIR`, `COLDSEEK_DIM` (default 256), `COLDSEEK_CACHE_MB` (default 128),
`COLDSEEK_CORS_ORIGIN`, `COLDSEEK_NAMESPACE` (opened at startup, searched by the MCP tool, and the only one
guests can see, default `arxiv`),
`COLDSEEK_STORAGE_READS_PER_MONTH` (default 8000000) and
`COLDSEEK_BYTES_SENT_PER_MONTH` (default 3000000000), see above, `PORT` (default 8080).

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
