// Checks replies before anything is drawn, so that a broken one leads to one
// clear message instead of a half-filled page.

const isCount = (v) => Number.isFinite(v) && v >= 0;
const isText = (v) => typeof v === "string";
const isRank = (v) => v === null || v === undefined || (Number.isInteger(v) && v > 0);

function isHit(hit) {
  return Boolean(hit) && isText(hit.id) && hit.id !== "" && isText(hit.title) && isText(hit.text)
    && typeof hit.attrs === "object" && hit.attrs !== null && isRank(hit.vector_rank) && isRank(hit.text_rank);
}

function isRead(read) {
  return Boolean(read) && isText(read.stage) && isText(read.key)
    && ["trip", "requests", "bytes", "cache_hits", "start_us", "took_us"].every((f) => isCount(read[f]));
}

function isTrace(trace) {
  return Boolean(trace) && Array.isArray(trace.reads) && trace.reads.every(isRead)
    && ["total_us", "round_trips", "bytes_fetched", "vectors_scanned", "wal_docs_scanned"].every((f) => isCount(trace[f]));
}

export function isSearchReply(reply) {
  return Boolean(reply) && Array.isArray(reply.hits) && reply.hits.every(isHit) && isTrace(reply.trace) && isCount(reply.embed_us);
}

/** See recorded.schema.json. */
export function isRecording(file) {
  return Boolean(file) && file.schema === 1
    && isText(file.recorded_at) && !Number.isNaN(Date.parse(file.recorded_at))
    && isText(file.setup) && isText(file.request?.query) && isText(file.request?.mode)
    && Array.isArray(file.runs) && file.runs.length > 0
    && file.runs.every((r) => typeof r?.fresh === "boolean" && isCount(r.client_ms) && isSearchReply(r.response));
}

/** arXiv ids can contain a slash (hep-th/9901001), which has to stay one. */
export function paperUrl(id) {
  return `https://arxiv.org/abs/${id.split("/").map(encodeURIComponent).join("/")}`;
}
