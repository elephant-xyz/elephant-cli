(async (module, call) => {
  const { dataset, inputs, params } = call('context');
  const sources = Object.create(null);
  for (const id of dataset.sources) sources[id] = [];
  for (const input of inputs) sources[input.source_id].push(input);

  const captureIdOf = (target) => {
    if (typeof target === 'string') return target;
    if (target && typeof target === 'object' && typeof target.id === 'string') return target.id;
    throw new TypeError('Expected a capture object or capture id');
  };
  const targetOf = (target) => {
    if (target && typeof target === 'object' && 'capture' in target && 'member' in target) {
      if (typeof target.member !== 'string' || !target.member) {
        throw new TypeError('Zip member target requires a non-empty string member name');
      }
      return { capture: captureIdOf(target.capture), member: target.member };
    }
    return { capture: captureIdOf(target), member: null };
  };
  const closer = (handle) => {
    let closed = false;
    return {
      isClosed: () => closed,
      markClosed: () => { closed = true; },
      close: () => {
        if (!closed) {
          closed = true;
          call('close', handle);
        }
      },
    };
  };
  const iterable = (next, close) => ({
    next,
    close,
    *[Symbol.iterator]() {
      try {
        for (let value; (value = next()) !== null; ) yield value;
      } finally {
        close();
      }
    },
  });
  const makeBatched = (handle, method, field) => {
    const state = closer(handle);
    let buf = [];
    let pos = 0;
    let done = false;
    const next = () => {
      if (pos < buf.length) return buf[pos++];
      if (done || state.isClosed()) return null;
      const res = call(method, handle);
      buf = res[field];
      pos = 0;
      done = res.done;
      if (done) state.markClosed();
      return pos < buf.length ? buf[pos++] : null;
    };
    return iterable(next, state.close);
  };
  const makeChunkReader = (handle) => {
    const state = closer(handle);
    const next = () => {
      if (state.isClosed()) return null;
      const res = call('readChunk', handle);
      if (res.done) state.markClosed();
      if (!res.bytes_base64) return null;
      return { offset: res.offset, bytes: Buffer.from(res.bytes_base64, 'base64') };
    };
    return iterable(next, state.close);
  };
  const makeSpillStore = (handle, bucketCount) => {
    const state = closer(handle);
    const ensureOpen = () => {
      if (state.isClosed()) throw new Error('Spill store is closed');
    };
    return {
      bucketCount,
      put(key, value) {
        ensureOpen();
        if (typeof key !== 'string' || !key) throw new TypeError('Spill store key must be a non-empty string');
        call('spillPut', handle, key, value === undefined ? null : value);
      },
      readBucket(bucket) {
        ensureOpen();
        return makeBatched(call('spillOpenBucket', handle, bucket), 'spillReadBucket', 'items');
      },
      close: state.close,
    };
  };
  const tools = {
    readText: (target, options = {}) => call('readText', targetOf(target), options || {}),
    readBytes: (target, options = {}) => Buffer.from(call('readBytes', targetOf(target), options || {}), 'base64'),
    listZipMembers: (capture) => call('listZipMembers', captureIdOf(capture)),
    openLines: (target, options = {}) => makeBatched(call('openLines', targetOf(target), options || {}), 'readLines', 'lines'),
    openChunks: (target, options = {}) => makeChunkReader(call('openChunks', targetOf(target), options || {})),
    createSpillStore: (options = {}) => {
      const created = call('spillCreate', options || {});
      return makeSpillStore(created.handle, created.buckets);
    },
  };

  const ALLOWED_RECORD = new Set(['record_key', 'parcel', 'address', 'source_http_request', 'captures']);
  const ALLOWED_FORWARD = new Set(['from', 'name']);
  const ALLOWED_EXTRACT = new Set(['name', 'type', 'json', 'text', 'bytes', 'provenance']);
  const rejectUnknown = (obj, allowed, context) => {
    for (const key of Object.keys(obj)) {
      if (!allowed.has(key)) throw new TypeError(`unknown field "${key}" in ${context}`);
    }
  };
  const normalizeCapture = (entry) => {
    if (!entry || typeof entry !== 'object' || Array.isArray(entry)) {
      throw new TypeError('Each capture entry must be an object');
    }
    const hasFrom = entry.from !== undefined && entry.from !== null;
    const hasJson = Object.prototype.hasOwnProperty.call(entry, 'json') && entry.json !== undefined;
    const hasText = Object.prototype.hasOwnProperty.call(entry, 'text') && entry.text !== undefined;
    const hasBytes = Object.prototype.hasOwnProperty.call(entry, 'bytes') && entry.bytes !== undefined;
    const payloads = Number(hasJson) + Number(hasText) + Number(hasBytes);
    if (hasFrom) {
      if (payloads > 0 || entry.provenance !== undefined) {
        throw new TypeError('Forwarded capture { from } cannot also specify json/text/bytes or provenance');
      }
      rejectUnknown(entry, ALLOWED_FORWARD, 'forwarded capture');
      return { kind: 'capture', from: captureIdOf(entry.from), name: entry.name ?? null };
    }
    if (payloads !== 1) throw new TypeError('Extracted capture requires exactly one of json, text, or bytes');
    rejectUnknown(entry, ALLOWED_EXTRACT, 'extracted capture');
    if (!entry.provenance || typeof entry.provenance !== 'object' || Array.isArray(entry.provenance)) {
      throw new TypeError('Extracted capture requires a provenance object with a source capture "from"');
    }
    const { from, ...rest } = entry.provenance;
    const spec = {
      kind: 'extract',
      from: captureIdOf(from),
      name: entry.name ?? null,
      type: entry.type ?? null,
      provenance: rest,
    };
    if (hasJson) spec.json = entry.json;
    else if (hasText) {
      if (typeof entry.text !== 'string') throw new TypeError('text payload must be a string');
      spec.text = entry.text;
    } else {
      if (!(entry.bytes instanceof Uint8Array)) throw new TypeError('bytes payload must be a Buffer or Uint8Array');
      spec.bytes_base64 = globalThis.__host.base64Encode(entry.bytes);
    }
    return spec;
  };
  let emitFailure = null;
  const emit = async (record) => {
    try {
      if (!record || typeof record !== 'object' || Array.isArray(record)) {
        throw new TypeError('emit() requires a record object');
      }
      rejectUnknown(record, ALLOWED_RECORD, 'emit() record');
      if (!Array.isArray(record.captures)) throw new TypeError('emit() requires a non-empty captures array');
      call('emit', {
        record_key: record.record_key,
        parcel: record.parcel ?? null,
        address: record.address ?? null,
        source_http_request: record.source_http_request ?? null,
        captures: record.captures.map(normalizeCapture),
      });
    } catch (error) {
      emitFailure ??= error;
      throw error;
    }
  };

  const handler = module.assemble ?? module.default?.assemble;
  if (typeof handler !== 'function') throw new Error('Assembler handler.js must export assemble');
  const returned = await handler({ dataset, inputs, sources, params, emit, tools });
  if (emitFailure) throw emitFailure;
  if (returned !== undefined && returned !== null) {
    throw new Error('assemble() must emit records with emit() and return undefined');
  }
  call('finish', {});
})
