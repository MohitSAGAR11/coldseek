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
  atomic swap. Several servers may do it at once.

### Why build it this way

Search engines usually keep their index on local disks or in memory, which costs money
even when nobody searches, and needs replicas so that a dead server loses nothing.
Object storage is cheap and already replicated. It is also slow, and has no append, no
locks and no transactions. This project is about getting correct and reasonably fast
search out of that.

[docs/WALKTHROUGH.md](docs/WALKTHROUGH.md) explains how each part works and why, with a
question after each section. [docs/DESIGN.md](docs/DESIGN.md) lists the invariants, the
API and the limits.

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

`python crates/sim/bugs.py` puts known bugs into the code to check that the simulator
notices them, and explains the few it can't.

### What the storage has to promise

Everything above needs four guarantees from the storage. `crates/storage/tests/s3.rs`
checks them against a real service:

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

You need Rust. The version in `rust-toolchain.toml` is installed by itself.

```sh
scripts/fetch-model.sh            # the embedding model, 31 MB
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
```

For real object storage, copy `.env.example` to `.env` and fill it in.

## Repeat the measurements

Download the [arXiv metadata](https://www.kaggle.com/datasets/Cornell-University/arxiv)
as `data/raw/arxiv.zip`. Loading all computer science papers needs about 6 GB of memory.
Add `--limit 100000` to `prepare` for a smaller set.

```sh
bench="cargo run --release -p coldseek-bench --"
p=data/prepared/papers-cs
$bench prepare --input data/raw/arxiv.zip --out data/prepared --category cs,stat.ML --name papers-cs
$bench embed --input $p.jsonl --output $p.f32
$bench embed --kind queries --input $p.queries.jsonl --output $p.queries.f32
$bench load --docs $p.jsonl --vectors $p.f32 --namespace arxiv
$bench recall --docs $p.jsonl --vectors $p.f32 --queries $p.queries.jsonl \
  --query-vectors $p.queries.f32 --namespace arxiv --probes 32,64,128

cargo run --release -p coldseek-sim -- --start 0 --seeds 10000
```

## Limits

- It is made for many reads and few writes. Every write waits for object storage.
- The embedding model is tiny, so that it fits a small free server. Everyday wording and
  queries with several typos give poor results.
- One namespace is one index on one server. There is no sharding.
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
