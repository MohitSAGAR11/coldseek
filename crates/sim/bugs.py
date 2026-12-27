"""Shows that the simulator finds bugs, by putting some in.

    python crates/sim/bugs.py [--seeds N] [--threads T] [name ...]

Copies the workspace to target/bugs, and for each bug below changes the copy,
builds the simulator, and runs seeds until one fails. Then does the same with
--clients-only, which ignores the checks on the protocol between servers, to see
if the bug can hurt a client. The real sources are never touched.

A bug marked HARMLESS is expected to survive, for the reason given.
"""

import argparse
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
WORK = ROOT / "target" / "bugs"
COPY = WORK / "src"

COMMIT = "crates/storage/src/wal/commit.rs"
READER = "crates/storage/src/wal/reader.rs"
MANIFEST = "crates/storage/src/manifest_store.rs"
COMPACT = "crates/engine/src/compact.rs"
NAMESPACE = "crates/engine/src/namespace.rs"
SNAPSHOT = "crates/engine/src/snapshot.rs"
SEARCH = "crates/engine/src/search.rs"
CORE = "crates/core/src/manifest.rs"

NO_REFERENCE_CHECK = (COMPACT, "filter(|key| !in_use.contains(key))", "filter(|_| in_use.len() < usize::MAX)")
NO_SWAP_SAFEGUARD = (MANIFEST, "ambiguous |= !is_refusal(&failure.error);", "ambiguous &= !is_refusal(&failure.error);")
NO_REPEAT_CHECK = (SNAPSHOT, "is_some_and(|w| w.batch >= entry.id.batch)", "is_some_and(|_| false)")

# name: (what it does, expected to survive because, [(file, old text, new text)])
BUGS = {
    "none": ("no bug at all", "nothing is wrong", []),
    "ack-before-put": ("a write is acknowledged before it is stored", None, [
        (COMMIT, """            let outcome = self.commit(ops).await.map_err(Arc::new);
            for (reply, _room) in waiting {
                // A caller that has gone away just doesn't hear the answer.
                let _ = reply.send(outcome.as_ref().map(|seq| *seq).map_err(share));
            }
""", """            for (reply, _room) in waiting {
                let _ = reply.send(Ok(self.next_seq));
            }
            let _ = self.commit(ops).await.map_err(|e| share(&Arc::new(e)));
"""),
    ]),
    "no-floor-check": ("a writer doesn't notice that it wrote to a deleted position", None, [
        (COMMIT, "if entry.seq >= manifest.wal_floor {", "if entry.seq >= manifest.wal_floor || entry.seq > 0 {"),
    ]),
    "floor-check-before-put": ("the floor is read before the PUT instead of after it", None, [
        (COMMIT, "            let first_put = self.place(&mut entry).await?;\n", ""),
        (COMMIT, "            if entry.seq >= manifest.wal_floor {",
         "            let first_put = self.place(&mut entry).await?;\n            if entry.seq >= manifest.wal_floor {"),
    ]),
    "no-reader-floor-check": ("a reader takes a deleted position for the end of the log", None, [
        (READER, "if first < manifest.wal_floor {", "if first < manifest.wal_floor && first == 0 {"),
    ]),
    "no-repeat-check": ("a batch that was stored twice is applied twice", None, [NO_REPEAT_CHECK]),
    "one-writer-remembered": ("the manifest remembers the progress of only one writer", None, [
        (CORE, "MAX_WRITERS: usize = 128", "MAX_WRITERS: usize = 1"),
    ]),
    "no-time-limit": (
        "a writer stores a batch again however long ago it first tried",
        "it only matters once 128 newer writers are indexed", [
            (COMMIT, "if first_put.elapsed() >= WAL_RETENTION / 2 {",
             "if first_put.elapsed() >= WAL_RETENTION / 2 && entry.seq == 0 {"),
        ]),
    "lost-reply-is-failure": ("after a PUT fails, the writer moves on without looking", None, [
        (COMMIT, "            match self.retry.try_read(self.store.as_ref(), &key).await {",
         "            if attempt == 0 {\n                return Ok(Claim::Taken);\n            }\n"
         "            match self.retry.try_read(self.store.as_ref(), &key).await {"),
    ]),
    # The repeat check hides the copies from clients. But the log grows so fast that
    # an entry landing late can be further below the floor than cleanup looks.
    "own-entry-not-recognised": ("a writer that finds its own entry stores it again", None, [
        (COMMIT, "if WalEntry::decode(&object.bytes)?.id == entry.id =>",
         "if WalEntry::decode(&object.bytes)?.id == entry.id && entry.seq == 0 =>"),
    ]),
    "own-entry-not-recognised-and-no-repeat-check": ("the same, without the repeat check", None, [
        (COMMIT, "if WalEntry::decode(&object.bytes)?.id == entry.id =>",
         "if WalEntry::decode(&object.bytes)?.id == entry.id && entry.seq == 0 =>"),
        NO_REPEAT_CHECK,
    ]),
    "delete-log-before-floor": ("log entries are deleted before the new floor is published", None, [
        (COMPACT, "    match state.manifests.swap(&next, &snap.version).await {",
         "    let early = (snap.manifest.wal_floor..next.wal_floor).map(|seq| state.ns.wal(seq));\n"
         "    objects::delete_all(&state.store, early).await;\n"
         "    match state.manifests.swap(&next, &snap.version).await {"),
    ]),
    "delete-merged-before-swap": ("merged segments are deleted before the manifest stops naming them", None, [
        (COMPACT, "    let now = state.env.now_ms();\n",
         "    let now = state.env.now_ms();\n    objects::delete_all(&state.store, retired.clone()).await;\n"),
    ]),
    "no-reference-check": (
        "files are deleted on Conflict without checking that nobody uses them",
        "swap() reports Conflict only if our manifest was never live", [NO_REFERENCE_CHECK]),
    "no-swap-safeguard": (
        "swap() reports Conflict although our manifest may have been live",
        "the reference check spares files in use", [NO_SWAP_SAFEGUARD]),
    "no-swap-safeguard-and-no-reference-check": ("both of these", None, [NO_SWAP_SAFEGUARD, NO_REFERENCE_CHECK]),
    "retired-files-kept": ("replaced segment files are never deleted", None, [
        (COMPACT, "    objects::delete_all(&state.store, due.into_iter().map(|r| r.key)).await;\n",
         "    drop(due);\n"),
    ]),
    "old-log-kept": ("log entries below the floor are never deleted", None, [
        (COMPACT, "    objects::delete_all(&state.store, (from..next.wal_floor).map(|seq| state.ns.wal(seq))).await;\n",
         "    let _ = from;\n"),
    ]),
    "loser-keeps-uploads": ("a compaction that loses the race leaves its files behind", None, [
        (COMPACT, "            discard_unreferenced(state, uploaded).await;\n",
         "            if uploaded.is_empty() {\n                discard_unreferenced(state, uploaded).await;\n            }\n"),
    ]),
    "share-old-refresh": ("a caller shares a refresh that began before it arrived", None, [
        (NAMESPACE, "        let started = self.ticket();\n        let latest = self.load(self.cached(), trace).await?;\n",
         "        let latest = self.load(self.cached(), trace).await?;\n        let started = self.ticket();\n"),
    ]),
    "stale-search": ("a search returns the speculative result although something changed", None, [
        (SEARCH, "if Arc::ptr_eq(&known, &latest.snapshot) {",
         "if Arc::ptr_eq(&known, &latest.snapshot) || known.last_seq() > 0 {"),
    ]),
    "log-not-read-again": (
        "a refresh whose manifest is ahead of the log it read doesn't read the log again",
        "the log did end there when it was read, so nothing acknowledged earlier is missing", [
            (NAMESPACE, "if p.last_seq() + new.len() as u64 >= manifest.wal_indexed =>",
             "if p.last_seq() + new.len() as u64 >= manifest.wal_indexed.min(1) =>"),
        ]),
    "refresh-skips-an-entry": ("a refresh continues one position too far", None, [
        (NAMESPACE, "self.wal.tail(p.last_seq())", "self.wal.tail(p.last_seq() + 1)"),
    ]),
    "merge-revives-dead-rows": ("merging copies replaced and deleted rows too", None, [
        (COMPACT, "(rows - &s.dead).into_iter()", "(rows - &RoaringBitmap::new()).into_iter()"),
    ]),
    "tombstones-not-saved": ("rows that died since the last compaction are forgotten", None, [
        (COMPACT, "if s.dead == *s.tombstones {", "if s.dead.len() >= s.tombstones.len() {"),
    ]),
    "blind-swap": ("the manifest is overwritten whatever its version", None, [
        (MANIFEST, "payload.clone(), mode.clone().into())",
         "payload.clone(), if matches!(mode, PutMode::Create) { mode.clone() } else { PutMode::Overwrite }.into())"),
    ]),
    "file-gone-is-not-found": ("a replaced file is reported as 'not found'", None, [
        (NAMESPACE, "        let Error::NotFound(key) = e else { return e };\n",
         "        let Error::NotFound(key) = &e else { return e };\n        if epoch > 0 {\n            return e;\n        }\n"),
    ]),
    "file-gone-is-damage": ("a replaced file is reported as lost", None, [
        (NAMESPACE, "Ok(Some((now, _))) if now.epoch == epoch =>", "Ok(Some((now, _))) if now.epoch >= epoch =>"),
    ]),
    "place-in-log-kept": ("a server that fell behind the trimmed log never starts over", None, [
        (NAMESPACE, "                    continue_log = false;\n", "                    continue_log = prev.is_some();\n"),
    ]),
}


def copy_sources():
    COPY.mkdir(parents=True, exist_ok=True)
    for name in ["Cargo.toml", "Cargo.lock"]:
        write(COPY / name, (ROOT / name).read_bytes())
    fresh = set()
    for source in (ROOT / "crates").rglob("*"):
        if source.is_file():
            target = COPY / source.relative_to(ROOT)
            fresh.add(target)
            write(target, source.read_bytes())
    for old in (COPY / "crates").rglob("*"):
        if old.is_file() and old not in fresh:
            old.unlink()


def write(path, data):
    """Leaves identical files alone, so that cargo rebuilds only what changed."""
    if not path.exists() or path.read_bytes() != data:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)


def read(path):
    return path.read_bytes().decode("utf-8").replace("\r\n", "\n")


def check_patterns():
    """Before the first build, since each one takes a while."""
    stale = [f"{name}: {file} has this {n} times, not once:\n{old}"
             for name, (_, _, changes) in BUGS.items() for file, old, _ in changes
             if (n := read(ROOT / file).count(old)) != 1]
    if stale:
        sys.exit("\n".join(stale))


def put_in(changes):
    for file, old, new in changes:
        path = COPY / file
        path.write_bytes(read(path).replace(old, new).encode("utf-8"))


def build():
    command = ["cargo", "build", "--offline", "--quiet", "-p", "coldseek-sim", "--target-dir", str(WORK / "build")]
    done = subprocess.run(command, cwd=COPY, capture_output=True, text=True, encoding="utf-8")
    if done.returncode != 0:
        sys.exit(done.stderr)
    return next(p for p in [WORK / "build/debug/coldseek-sim.exe", WORK / "build/debug/coldseek-sim"] if p.exists())


def first_failure(program, args, extra):
    """The first failing seed and its reason, or None."""
    command = [str(program), "--start", "0", "--seeds", str(args.seeds), "--threads", str(args.threads), *extra]
    done = subprocess.run(command, capture_output=True, text=True, encoding="utf-8")
    if done.returncode == 0:
        return None
    if done.returncode != 1:
        sys.exit(done.stdout + done.stderr)
    lines = done.stdout.splitlines()
    return int(re.search(r"seed (\d+)", lines[0]).group(1)), lines[1]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--seeds", type=int, default=3000)
    parser.add_argument("--threads", type=int, default=2)
    parser.add_argument("names", nargs="*")
    args = parser.parse_args()
    unknown = [n for n in args.names if n not in BUGS]
    if unknown:
        sys.exit(f"no such bug: {unknown}. There are: {', '.join(BUGS)}")
    check_patterns()
    surprises = 0
    for name in args.names or BUGS:
        what, harmless, changes = BUGS[name]
        started = time.time()
        copy_sources()
        put_in(changes)
        program = build()
        built = time.time()
        found = first_failure(program, args, [])
        by_clients = first_failure(program, args, ["--clients-only"])
        surprises += (found is None) != (harmless is not None)
        print(f"{name}: {what}")
        print(f"    any check:    {describe(found, args.seeds)}")
        print(f"    clients only: {describe(by_clients, args.seeds)}")
        if harmless:
            print(f"    expected to survive: {harmless}")
        print(f"    built in {built - started:.0f} s, ran for {time.time() - built:.0f} s", flush=True)
    copy_sources()
    sys.exit(f"{surprises} not as expected" if surprises else 0)


def describe(found, seeds):
    return f"SURVIVED {seeds} seeds" if found is None else f"seed {found[0]}: {found[1][:150]}"


if __name__ == "__main__":
    main()
