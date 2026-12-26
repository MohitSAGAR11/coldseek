// Made-up data for tests. Never published as a recording or a result.

export function hit(overrides = {}) {
  return {
    id: "0000.00001",
    score: 0.03,
    title: "Fixture paper",
    text: "Fixture abstract with $x_1 < y$.",
    attrs: { year: 2024, month: 1, primary: "cs.DB", categories: ["cs.DB", "cs.IR"] },
    vector_rank: 1,
    text_rank: null,
    ...overrides,
  };
}

export function read(overrides = {}) {
  return {
    trip: 1, stage: "codes", key: "ns/test/segments/0/vectors", requests: 1,
    bytes: 1000, cache_hits: 0, start_us: 0, took_us: 100, ...overrides,
  };
}

export function reply(overrides = {}) {
  const trace = {
    total_us: 1000, round_trips: 1, bytes_fetched: 1000, reads: [read()], vectors_scanned: 10, wal_docs_scanned: 0,
  };
  return { hits: [hit()], trace, embed_us: 50, ...overrides };
}

export function recording(overrides = {}) {
  return {
    schema: 1,
    recorded_at: "2000-01-01T00:00:00Z",
    setup: "test fixture",
    request: { query: "fixture query", mode: "hybrid", filter: null },
    runs: [{ fresh: true, client_ms: 5, response: reply() }],
    ...overrides,
  };
}
