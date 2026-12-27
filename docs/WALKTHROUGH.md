# How Coldseek works

This follows one paper from the moment it is written until a search returns it, then
covers how the hard parts were tested. Each section ends with a question. Answer it
before you open the answer.

## 1. The one rule

All data lives in object storage, in any service that speaks the S3 protocol. A server holds copies in
memory and nothing else, so any server can be killed at any moment.

Object storage makes that hard. It has no append, no locks and no transactions, and
each request takes tens of milliseconds. It offers two useful things:

- **Create if absent.** If two servers write the same key, exactly one succeeds.
- **Compare and swap.** Replace an object only if it is still the version you read.

Everything below is built from those two.

A collection of documents is called a *namespace*. This is all it consists of:

```
ns/arxiv/manifest.json                the only object that is ever replaced
ns/arxiv/wal/00000000000000000042     one batch of writes
ns/arxiv/segments/<random id>/        files that never change once written:
                                      vectors, text, filters, docs
```

**Question.** Why does a segment get a random id, and not the next number?

<details><summary>Answer</summary>

Two servers may compact at the same time. With numbers, both would write to the same
keys and the loser could damage the winner's files. With random ids they can't meet,
and the manifest decides which one counts.
</details>

## 2. A write

Code: `crates/storage/src/wal/commit.rs`

1. Writes that arrive close together are joined into one batch.
2. The server stores the batch at the next log position with create-if-absent.
3. If another server took that position, it tries a later one.
4. It reads the manifest to check that the position is still live (see section 4).
5. Only then does the client get its answer.

The interesting case is a request that times out. The object may or may not exist.
Repeating the write at another position could store it twice, and reporting a failure
could be wrong. So every batch carries the writer's id and a batch number, and the
server reads the position back. If its own id is there, the write had succeeded.

Sometimes even that stays unclear, for example when storage is down for minutes. Then
the client gets `Uncertain`, which means "this may or may not have been saved". That is
unpleasant, but it's true, and "failed" might not be.

**Question.** The next free position is found by reading, not by listing keys. Why?

<details><summary>Answer</summary>

Listing is slower, and services count it as an expensive operation: Cloudflare R2 gives
away ten million reads a month, but only a million lists. Positions have no gaps, so the
first missing one marks the end.
</details>

## 3. A search

Code: `crates/engine/src/search.rs`, `crates/engine/src/namespace.rs`

What matters for a cold search is how many requests must wait for each other. Thirty
requests at the same time take about as long as one. Three in a row take three times
as long. So the index is laid out to need at most three steps:

| Step | Reads |
|---|---|
| 1 | codes of the nearest clusters, and posting lists of the query's words |
| 2 | precise vectors of the best candidates |
| 3 | titles and abstracts of the results |

Small tables that say where everything is, such as the cluster centres, stay in memory.
Loading them when a namespace is first opened takes at least four more steps.

A search must also see every write that was acknowledged before it began. So beside the
search, the server reads the manifest and the next log positions. If nothing changed,
the result stands. If something did, it searches again with the new view. Entries that
aren't in a segment yet are searched directly.

Searches that arrive together share this check, with one condition: they may only join
a check that *started* after they arrived.

**Question.** What goes wrong if a search joins a check that is already running?

<details><summary>Answer</summary>

That check may have read the log before a write that finished in between. The client
would be told "saved", then search, and not find it. The crash simulator catches this
bug when it is put in on purpose.
</details>

## 4. Compaction

Code: `crates/engine/src/compact.rs`

The log can't grow for ever, because every search scans what isn't indexed. Compaction
turns the end of the log, together with small segments, into one new segment:

1. Build the new files and upload them. Nobody can see them yet.
2. Swap the manifest. It now names the new segment, lists the old ones as *retired*,
   and says up to where the log is indexed.
3. On a later run, delete what has been retired for long enough, so that searches still
   reading the old files can finish.

If two servers compact at once, one swap fails, and that server deletes its own uploads.

Deleting log entries brings a danger. Suppose a writer stalls for minutes while trying
to store position 42. Meanwhile 42 was used by someone else, indexed and deleted. The
key is free again, so the stalled write *succeeds*, at a place no reader will ever look.
That is why the manifest carries a floor, which is raised before anything is deleted,
and why a writer reads the manifest after storing. Below the floor, it must write again.

Writing again raises the next problem: the first attempt may have been seen after all.
So the manifest also remembers the last batch indexed from each writer, and readers
skip repeats.

**Question.** Why does the writer check the floor *after* storing, and not before?

<details><summary>Answer</summary>

It could stall between the check and the write, and the floor could move in that time.
Checked afterwards, a position at or above the floor is certain to be seen, because
entries are deleted only after the floor has been raised past them.
</details>

## 5. Finding similar vectors

Code: `crates/vector`

Comparing a query with every vector would mean downloading them all. Instead:

- **Clusters.** k-means groups the vectors, and a search reads only the nearest groups.
- **Second homes.** A vector near the edge of its cluster is easily missed, so its code
  is also stored in a second one. Choosing one in a *different direction* helps more
  than choosing the next nearest (SOAR, NeurIPS 2023).
- **Short codes.** Each vector is stored with 2 bits per number (RaBitQ, SIGMOD 2024 and
  2025). Codes give an estimate of the similarity and a bound on its error.
- **Reranking.** The 40 most promising candidates, or 120 if keywords are used too, are
  compared again with 8 bits per number.
- **File order.** Similar clusters, and similar vectors inside a cluster, are stored
  side by side. One request can then fetch several.

**Question.** Codes with 1 bit are half the size. Why does using 2 need *fewer* requests?

<details><summary>Answer</summary>

Estimates from 1 bit are rougher, so more candidates have to be reranked to keep the
right ones. Those are scattered over the file, and each may cost a request. On 100,000
papers, 1 bit needed 200 candidates and 37 requests to reach the same accuracy as 2
bits with 40 candidates and 22 requests.
</details>

## 6. Finding words, and combining the two

Code: `crates/text`

Keyword search uses BM25: rare words count more, repeated words count less each time,
and a word in the title counts as three. Posting lists are cut into blocks that each
know their highest possible score, so blocks that can't reach the top ten are skipped.

The two result lists are then combined. The usual way, reciprocal rank fusion, looks
only at positions in the lists. It did badly here: a document in the middle of both
lists beat one that matched the query word for word. Coldseek scales the scores of each
list to 0 to 1 and adds them, with 60% for the words.

**Question.** When is rank fusion the better choice?

<details><summary>Answer</summary>

When scores can't be compared at all, or when their scale changes from query to query in
ways you can't see, such as results from search engines you don't control. The 60% was
measured for one embedding model, so a new model needs a new measurement.
</details>

## 7. How the crash safety was tested

Code: `crates/sim`

Ordinary tests check the cases someone thought of. The simulator runs several servers
against a fake object store that delays, fails and loses replies, and crashes servers at
random. Everything random comes from one seed, so a failure can be replayed exactly.

After each run, a checker asks whether *some* order of the operations explains every
answer that clients got. An acknowledged write that is missing has no explanation, and
neither has a deleted document that comes back.

A test that never fails proves little, so bugs were put into the code on purpose to see
whether the simulator notices. `python crates/sim/bugs.py` repeats this. A few aren't
caught, and the script says which and why.

These are real mistakes that testing and review found during development:

| Mistake | Found by |
|---|---|
| Searches said "not found" for a document whose file had just been replaced | simulator |
| A bulk load that lost a race left its files behind for ever | simulator |
| A slow first load started again whenever the visitor gave up | review |
| A server set to the wrong vector size accepted writes that broke every later search | review |
| The query trace showed 7 requests where storage had served 16 | a test that counts at the store |
| A cleanup test passed although nothing was cleaned up | planting a bug |
| A test for simultaneous writers raced them once, which a broken service can pass by luck | running it against one |

**Question.** The simulator uses a single thread. Which bugs can it never find?

<details><summary>Answer</summary>

Real data races and lock problems between threads, anything that depends on a large
amount of data, and any way in which the real service behaves differently from the fake.
Rust's compiler rules out most of the first kind. For the last, the storage tests also
run against real services, which is how the next section came about.
</details>

## 8. When the storage breaks its promise

Code: `crates/storage/src/conditional.rs`, `crates/storage/tests/s3.rs`

Step 2 of a write relies on create-if-absent: if two servers want the same position,
exactly one gets it. MinIO keeps that promise. The demo's data is in a Hugging Face
Storage Bucket, which accepts the same conditions. One after another, they work.

At the same moment, they don't. In December 2026 two simultaneous writers were *both*
told that they had created the object in 24 of 40 rounds. For replacing an object only
if it hasn't changed, it was 16 of 25. One of the two writes is then gone, although its
writer was told it is safe. It looks as if the service checks first and writes later.

The other promises held: a read always returned the newest version, and a new object was
visible at once.

No protocol on top of such a store is safe with several writers. So
`S3_ATOMIC_WRITES=false` makes the server send conditional writes one at a time. That
is correct for one server and wrong for two, which is why it prints a warning.

**Question.** The server waits for each conditional write to end, even if the caller has
given up on it. Why isn't it enough to wait until the caller is gone?

<details><summary>Answer</summary>

Giving up on a request doesn't stop it. The service may still be between its check and
its write. If the next write started now, the two would overlap again.
</details>

## 9. Known limits

- On storage without atomic conditional writes, only one server may write. During a
  deployment the old and the new server overlap for a moment, so nothing should be
  written then.
- Files uploaded by a compaction that crashed are never removed. They cost space, not
  correctness.
- Each server indexes the unindexed end of the log for itself.
- Everything acknowledged costs at least one storage request, so single small writes
  are slow and comparatively expensive. This is made for many reads and few writes.
- Deletion by id relies on a 64-bit hash of the id.
- Everyday wording and queries with several typos give poor results, because the
  embedding model is very small.
