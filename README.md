# Coldseek

**A search engine that keeps all of its data in object storage.** Servers hold only a
cache, so any of them can be killed at any moment without losing a write.

<p align="center">
  <a href="https://cdn.jsdelivr.net/gh/MohitSAGAR11/coldseek@b587946daa6b09793e7c3b0fe76982c50fbb5ab4/docs/demo.mp4">
    <img src="docs/demo.gif" alt="Animated demo. The search page runs on a server that stands on object storage. The command docker kill stops the server, and the index stays in storage. A new, empty server starts, and the same search returns the same ten papers after three round trips to storage and 4.3 MB read out of 2.14 GB. Then: 100,000 simulated runs, 896,337 server crashes, 2,181,524 saved writes, none lost." width="800">
  </a>
  <br>
  <sub><a href="https://cdn.jsdelivr.net/gh/MohitSAGAR11/coldseek@b587946daa6b09793e7c3b0fe76982c50fbb5ab4/docs/demo.mp4"><b>Watch it with sound</b></a> (22 seconds)</sub>
</p>

It combines keyword search (BM25) with vector search, filters by attributes, and shows
for every query which storage requests it made. The demo searches 1,096,692 computer
science papers from arXiv.

<!-- live: add the demo link once it is deployed -->

## What it can do

- Search by keyword, by meaning, or by both together, which is the default.
- Find a document by its title. It comes first, except when searching by meaning only.
- Filter by attributes: a value, one of several values, or a range of whole numbers,
  combined with "and", "or" and "not".
- Add, replace and delete documents over HTTP. The server computes the vectors, unless you
  send your own.
- See what each search cost: its round trips, what it read from storage and how long that
  took. A search can skip the cache, to show what a cold one needs.
- Use a search page that draws those reads as a timeline.
- Search from an AI assistant, through a read-only MCP tool.
- Build the index of a large collection on your own computer, then copy it to object
  storage.
- Stay within a free plan. Storage reads and outgoing traffic have daily and monthly caps,
  every visitor has limits, and Prometheus metrics show what is left.

## How it works

```mermaid
flowchart LR
    client([Client]) -->|"write or search"| server["<b>Server</b><br/>holds only a cache"]
    subgraph storage["Object storage: all of the data"]
        log["<b>Log</b><br/>new writes, in batches"]
        manifest["<b>Manifest</b><br/>says which files count"]
        index["<b>Index files</b><br/>never change once written"]
    end
    server -->|"stores a write before it replies"| log
    server -->|"checks for news"| manifest
    server -->|"reads in at most 3 rounds"| index
    log -.->|"compaction"| index
```

- **Writes** go to a log in object storage. They are acknowledged once stored, and can
  be found by the next search.
- **Searches** take at most three rounds of storage requests once an index is open.
  A search that finds a new write starts again on the newer version, so it can take more.
- **Compaction** turns the log into immutable index files and publishes them with one
  atomic swap. A server starts it by itself once 32 batches or 4,000 documents are waiting.
  Several servers may do it at once.

### Why build it this way

Search engines usually keep their index on local disks or in memory, which costs money
even when nobody searches, and needs replicas so that a dead server loses nothing.
Object storage is cheap and already replicated. It is also slow, and has no append, no
locks and no transactions. This project is about getting correct and reasonably fast
search out of that.

[docs/WALKTHROUGH.md](docs/WALKTHROUGH.md) explains how each part works and why, with a
question after each section. [docs/DESIGN.md](docs/DESIGN.md) lists the invariants, the
API, the limits and every setting.

### Where the code is

| Folder | What is in it |
|---|---|
| `crates/core` | what the others share: documents, filters and file formats |
| `crates/storage` | the log, the manifest, the cache and the connection to S3 |
| `crates/vector` | the vector index: clusters, short codes and reranking |
| `crates/text` | keyword search, filters, titles, and combining the two result lists |
| `crates/embed` | turns text into vectors |
| `crates/engine` | puts these together: writes, searches and compaction |
| `crates/server` | the HTTP API, the MCP tool, limits and metrics |
| `crates/sim` | the crash simulator |
| `crates/bench` | prepares the arXiv data, builds the index and measures it |
| `web` | the search page |

## Results

Measured on a Windows laptop with the index on its local disk, unless noted otherwise.

### The kill test

The video shows a real run with the full index and a local MinIO as the storage. In six
kills out of six, a new server with an empty disk returned the same ten papers in the
same order. Once the index was open, the first search made 3 round trips and read 4.3 MB
of 2.14 GB. Opening the index took 8 to 24 seconds, which the video skips.

### Accuracy

How many of the true ten nearest papers a vector search finds, over 1,000 titles of
papers that aren't in the index:

| Filter keeps | Clusters probed (default) | Recall@10 |
|---|---|---|
| everything | 32 | 0.952 |
| 9.2% | 106 | 0.974 |
| 1.0% | 128 | 0.952 |
| 0.1% | 128 | 0.969 |

Quality of the results on two public test collections (nDCG@10), all test queries:

| | SciFact | SCIDOCS |
|---|---|---|
| Vector | 0.656 | 0.166 |
| Keywords | 0.685 | 0.172 |
| Both combined | **0.721** | **0.187** |

SCIDOCS counts citations as relevant, and isn't judged by people.

### Crash safety

A simulator runs several servers against a fake object store that delays, fails and
loses replies, and crashes servers at random. A checker then asks whether any order of
the operations explains every answer the clients got.

In 100,000 random runs with 896,337 crashes, none of 2,181,524 acknowledged writes was
lost and no search gave a wrong answer. The fake store keeps the promises listed below.

`python crates/sim/bugs.py` puts known bugs into a copy of the code to check that the
simulator notices them, and explains the few it can't. It builds offline, so run
`cargo fetch` once before it.

### What the storage has to promise

Everything above needs four guarantees from the storage. `crates/storage/tests/s3.rs`
checks them against a real service, and says at the top how to run it:

| | MinIO | Hugging Face Storage Buckets |
|---|---|---|
| A read returns the newest version | yes | yes |
| A new object is visible at once | yes | yes |
| Ranges are exact | yes | yes |
| Only one of several simultaneous conditional writes succeeds | yes | **no** |

On Hugging Face two simultaneous writers were both told they had won in 24 of 40 rounds
(December 2026). On MinIO it was none of 40, with the same script.
With `S3_ATOMIC_WRITES=false` the server sends such writes one at a time, which is
correct as long as **one server does all the writing**. The demo runs that way. On
storage that passes all four, several servers may write.

## Run it

You need [Rust](https://rustup.rs) and a C++ compiler, which the tokenizer library needs.
The Rust version in `rust-toolchain.toml` is installed by itself. The commands are for a
Unix shell. On Windows, use Git Bash.

```sh
sh scripts/fetch-model.sh         # the embedding model, 31 MB
export COLDSEEK_MODEL_DIR=model COLDSEEK_STORE=local:data/store COLDSEEK_ADMIN_TOKEN=change-me-please
export COLDSEEK_NAMESPACE=notes   # the only one that can be searched without the token
cargo run --release -p coldseek-server
```

Then write a document and search for it:

```sh
curl localhost:8080/v1/ns/notes/documents -H "authorization: Bearer $COLDSEEK_ADMIN_TOKEN" \
  -H 'content-type: application/json' \
  -d '{"documents":[{"id":"1","title":"Hello","text":"A first note","attrs":{"year":2026}}]}'

curl localhost:8080/v1/ns/notes/search -H 'content-type: application/json' -d '{"query":"first note"}'

# only keywords, at most 5 results, nothing older than 2020
curl localhost:8080/v1/ns/notes/search -H 'content-type: application/json' \
  -d '{"query":"first note","mode":"text","k":5,"filter":{"range":{"attr":"year","gte":2020}}}'
```

For real object storage, copy `.env.example` to `.env` and fill it in. The server reads the
environment and not that file, so load it into the shell first:

```sh
set -a; . ./.env; set +a
cargo run --release -p coldseek-server
```

A local MinIO at an `http://` address also needs `S3_ALLOW_HTTP=true`.

### With Docker

The build fetches the model and the Rust compiler itself, so this needs only Docker:

```sh
docker build -t coldseek .
docker run --rm -p 8080:8080 -e COLDSEEK_STORE=memory -e COLDSEEK_NAMESPACE=notes \
  -e COLDSEEK_ADMIN_TOKEN=change-me-please coldseek
```

`memory` forgets everything when the container stops. To use the settings in `.env`, replace
the three `-e` options with `--env-file .env -e COLDSEEK_MODEL_DIR=/model`, because that is
where the image has the model.

`render.yaml` describes the server for Render's free plan, and
`.github/workflows/pages.yml` puts the search page on GitHub Pages. Set the address of your
server in `web/config.js` before you publish the page.

### The search page

`web/` is plain HTML, CSS and JavaScript without a build step. It is made for the arXiv
index, which [Repeat the measurements](#repeat-the-measurements) builds. Start the server
with `COLDSEEK_NAMESPACE=arxiv` and `COLDSEEK_CORS_ORIGIN=http://localhost:8000`, then serve
the page and open http://localhost:8000:

```sh
python -m http.server 8000 --directory web
```

`web/config.js` holds the address of the server. To see the page without an index, run
`node web/test/mock.mjs` and open the address it prints. The papers there are real, but the
numbers in the timeline are made up.

### The API

| Request | What it does | Token |
|---|---|---|
| `POST /v1/ns/{ns}/search` | Searches. `query` is required. `mode` (`hybrid`, `vector` or `text`), `k`, `filter`, `probes` and `fresh` are optional | optional |
| `GET /v1/ns/{ns}/stats` | Counts documents, index segments and log entries | optional |
| `POST /v1/ns/{ns}/documents` | Adds or replaces up to 1,000 documents | required |
| `DELETE /v1/ns/{ns}/documents` | Deletes documents by id: `{"ids":["1"]}` | required |
| `POST /v1/admin/cache/drop` | Empties the cache | required |
| `GET /metrics` | Prometheus metrics | required |
| `GET /healthz` | Says whether the server is ready | not used |
| `POST /mcp` | MCP over streamable HTTP, with one tool: `search_papers` | not used |

Filters are `eq`, `in`, `range`, `and`, `or` and `not`. On a list, `eq` means "contains".
This one keeps database papers since 2020:

```json
{"and": [{"eq": {"attr": "categories", "value": "cs.DB"}}, {"range": {"attr": "year", "gte": 2020}}]}
```

Without the token, callers see only the namespace in `COLDSEEK_NAMESPACE`, get at most 20
results at a time, and can run a limited number of searches. If `COLDSEEK_ADMIN_TOKEN` isn't
set, nobody can write.

## Test it

```sh
cargo test --workspace                       # needs no storage service and no model
(cd web && node --test "test/*.test.js")     # the search page, with Node 24
```

CI runs both, and fails if the Rust tests reach less than 80% of the lines. It also checks
the formatting, runs Clippy, and starts the container with 512 MB of memory. Tests that need
a real S3 service, Docker, the arXiv data or a lot of time are skipped by default.

`web/test/browser.mjs` tries the page in an installed Chrome:
`cd web/test && npm install && npm run browser`.

## Repeat the measurements

Download the [arXiv metadata](https://www.kaggle.com/datasets/Cornell-University/arxiv)
as `data/raw/arxiv.zip`. Loading all computer science papers needs about 6 GB of memory.
Add `--limit 100000` to `prepare` for a smaller set. For the two test collections, download
`scifact.zip` and `scidocs.zip` of [BEIR](https://github.com/beir-cellar/beir) into `data/raw`.

The commands use `COLDSEEK_MODEL_DIR` and `COLDSEEK_STORE` from above. Stop the server
first, because a `local:` store is for one process at a time.

```sh
bench() { cargo run --release -p coldseek-bench -- "$@"; }
p=data/prepared/papers-cs
bench prepare --input data/raw/arxiv.zip --out data/prepared --category cs,stat.ML --name papers-cs
bench embed --input $p.jsonl --output $p.f32
bench embed --kind queries --input $p.queries.jsonl --output $p.queries.f32
bench load --docs $p.jsonl --vectors $p.f32 --namespace arxiv
bench recall --docs $p.jsonl --vectors $p.f32 --queries $p.queries.jsonl \
  --query-vectors $p.queries.f32 --namespace arxiv --probes 32,106,128
bench judged --data data/raw/scifact.zip data/raw/scidocs.zip

cargo run --release -p coldseek-sim -- --start 0 --seeds 10000     # --threads 4 uses more cores
```

Each measurement writes a JSON file to `bench/results`, with the machine, the commit and all
parameters. `bench --help` lists the other commands: `latency` measures how fast a running
server answers, `quality` looks for papers by a sentence from their abstract, and `compare`
runs the same queries in Qdrant and pgvector, using Docker. `scripts/measure-container.py`
measures the container with the memory and CPU of a free plan.

To put a finished index on real object storage, load the settings in `.env` and copy it:

```sh
bench publish --from data/store --namespace arxiv
```

## Limits

- It is made for many reads and few writes. Every write waits for object storage.
- The embedding model is tiny, so that it fits a small free server. Everyday wording and
  queries with several typos give poor results.
- Keyword search is made for English. It folds English plurals, and text in scripts without
  spaces isn't split into words.
- Every server opens the whole index of a namespace. There is no sharding.
- One token covers all writes. There are no users or rights, and no request to delete a
  namespace.
- Files left by a compaction that crashed are not cleaned up.

## Related work

- [turbopuffer](https://turbopuffer.com/docs/architecture) made this architecture known,
  and [Sana](https://github.com/djakish/sana) is another open-source take on it.
- Vector codes: RaBitQ (Gao and Long, SIGMOD 2024) and its extension to several bits
  (SIGMOD 2025). Second clusters: SOAR (Sun et al., NeurIPS 2023).
- Embeddings: [blink-8M](https://huggingface.co/minishlab/blink-8M) (MIT).
- arXiv metadata is CC0. Thank you to arXiv for use of its open access interoperability.
  This project is not endorsed by arXiv.

## License

[MIT](LICENSE)
