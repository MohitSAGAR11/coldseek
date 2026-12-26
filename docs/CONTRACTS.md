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
`COLDSEEK_CORS_ORIGIN`, `PORT` (default 8080).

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
