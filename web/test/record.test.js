import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { cp, mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import { isRecording } from "../js/reply.js";
import { startMock } from "./mock.mjs";

const run = promisify(execFile);
const web = fileURLToPath(new URL("..", import.meta.url));

test("the recording tool writes what the page accepts", async () => {
  // In a copy, so that made-up numbers never end up in the published folder.
  const copy = await mkdtemp(join(tmpdir(), "coldseek-record-"));
  await Promise.all(["js", "tools"].map((dir) => cp(join(web, dir), join(copy, dir), { recursive: true })));
  const mock = await startMock();
  try {
    await run(process.execPath, [join(copy, "tools", "record.mjs"), mock.apiOrigin, "arxiv", "a mock", "graph coloring"]);
    const file = JSON.parse(await readFile(join(copy, "recorded.json"), "utf8"));
    assert.ok(isRecording(file));
    assert.deepEqual(file.runs.map((r) => r.fresh), [true, false]);
    assert.equal(file.request.query, "graph coloring");
    assert.equal("fresh" in file.request, false);
    // The first run fills the cache and isn't kept.
    assert.deepEqual(mock.searches.map((s) => s.fresh), [false, true, false]);
    await assert.rejects(run(process.execPath, [join(copy, "tools", "record.mjs"), mock.apiOrigin, "arxiv", "a mock", "none"]));
  } finally {
    mock.close();
    await rm(copy, { recursive: true });
  }
});
