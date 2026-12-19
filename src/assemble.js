(async (module, call, _limit, builtin) => {
  const { dataset, inputs, params } = call('context');
  const sources = Object.create(null);
  for (const id of dataset.sources) sources[id] = [];
  for (const input of inputs) {
    sources[input.source_id].push(input);
  }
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
  const encodeBytes = (value) => {
    if (!(value instanceof Uint8Array)) {
      throw new TypeError('bytes payload must be a Buffer or Uint8Array');
    }
    return globalThis.__host.base64Encode(value);
  };
  const makeLineReader = (handle) => {
    let closed = false;
    let buffer = [];
    let pos = 0;
    let done = false;
    const nextBatch = (maxLines = 256) => {
      if (closed) return { lines: [], done: true };
      const res = call('readLines', handle, maxLines);
      if (res.done) closed = true;
      return res;
    };
    const next = () => {
      if (pos < buffer.length) return buffer[pos++];
      if (done || closed) return null;
      const res = nextBatch(256);
      buffer = res.lines;
      pos = 0;
      done = res.done;
      return pos < buffer.length ? buffer[pos++] : null;
    };
    const close = () => {
      if (!closed) {
        closed = true;
        call('closeStream', handle);
      }
    };
    return {
      nextBatch,
      next,
      close,
      [Symbol.iterator]() {
        return {
          next: () => {
            const value = next();
            return value === null ? { value: undefined, done: true } : { value, done: false };
          },
          return: () => {
            close();
            return { value: undefined, done: true };
          },
        };
      },
      [Symbol.asyncIterator]() {
        return {
          next: async () => {
            const value = next();
            return value === null ? { value: undefined, done: true } : { value, done: false };
          },
          return: async () => {
            close();
            return { value: undefined, done: true };
          },
        };
      },
    };
  };
  const makeChunkReader = (handle) => {
    let closed = false;
    const next = () => {
      if (closed) return null;
      const res = call('readChunk', handle);
      if (res.done && !res.bytes_base64) {
        closed = true;
        return null;
      }
      if (res.done) closed = true;
      return { offset: res.offset, bytes: Buffer.from(res.bytes_base64, 'base64') };
    };
    const close = () => {
      if (!closed) {
        closed = true;
        call('closeChunkStream', handle);
      }
    };
    return {
      next,
      close,
      [Symbol.iterator]() {
        return {
          next: () => {
            const value = next();
            return value === null ? { value: undefined, done: true } : { value, done: false };
          },
          return: () => {
            close();
            return { value: undefined, done: true };
          },
        };
      },
      [Symbol.asyncIterator]() {
        return {
          next: async () => {
            const value = next();
            return value === null ? { value: undefined, done: true } : { value, done: false };
          },
          return: async () => {
            close();
            return { value: undefined, done: true };
          },
        };
      },
    };
  };
  const makeSpillStore = (handle, bucketCount) => {
    let closed = false;
    const ensureOpen = () => {
      if (closed) throw new Error('Spill store is closed');
    };
    return {
      bucketCount,
      put(key, value) {
        ensureOpen();
        if (typeof key !== 'string' || !key) throw new TypeError('Spill store key must be a non-empty string');
        call('spillPut', handle, key, value === undefined ? null : value);
      },
      putBatch(entries) {
        ensureOpen();
        if (!Array.isArray(entries)) throw new TypeError('putBatch requires an array of [key, value] pairs');
        call('spillPutBatch', handle, entries);
      },
      readBucket(bucket) {
        ensureOpen();
        const cursor = call('spillOpenBucket', handle, bucket);
        let buf = [];
        let pos = 0;
        let done = false;
        const closeCursor = () => {
          if (!done) {
            done = true;
            call('spillCloseBucket', cursor);
          }
        };
        const nextItem = () => {
          if (pos < buf.length) return buf[pos++];
          if (done) return null;
          const res = call('spillReadBucket', cursor, 256);
          buf = res.items;
          pos = 0;
          done = res.done;
          return pos < buf.length ? buf[pos++] : null;
        };
        return {
          close: closeCursor,
          [Symbol.iterator]() {
            return {
              next: () => {
                const value = nextItem();
                return value === null ? { value: undefined, done: true } : { value, done: false };
              },
              return: () => {
                closeCursor();
                return { value: undefined, done: true };
              },
            };
          },
          [Symbol.asyncIterator]() {
            return {
              next: async () => {
                const value = nextItem();
                return value === null ? { value: undefined, done: true } : { value, done: false };
              },
              return: async () => {
                closeCursor();
                return { value: undefined, done: true };
              },
            };
          },
        };
      },
      close() {
        if (!closed) {
          closed = true;
          call('spillClose', handle);
        }
      },
    };
  };
  const tools = {
    readText: (target, options = {}) => call('readText', targetOf(target), options || {}),
    readBytes: (target, options = {}) => Buffer.from(call('readBytes', targetOf(target), options || {}), 'base64'),
    listZipMembers: (capture) => call('listZipMembers', captureIdOf(capture)),
    openLines: (target, options = {}) => makeLineReader(call('openLines', targetOf(target), options || {})),
    openChunks: (target, options = {}) => makeChunkReader(call('openChunks', targetOf(target), options || {})),
    createSpillStore: (options = {}) => {
      const created = call('spillCreate', options || {});
      return makeSpillStore(created.handle, created.buckets);
    },
    logger: Object.fromEntries(
      ['info', 'warn', 'error', 'debug', 'log'].map((level) => [level, (...args) => console.error(...args)]),
    ),
    get cheerio() {
      return builtin('cheerio');
    },
    sha256: (data) => builtin('crypto').createHash('sha256').update(data).digest('hex'),
  };
  const ALLOWED_RECORD_KEYS = new Set(['record_key', 'parcel', 'address', 'source_http_request', 'captures']);
  const ALLOWED_FORWARD_KEYS = new Set(['from', 'name']);
  const ALLOWED_EXTRACT_KEYS = new Set(['name', 'type', 'json', 'text', 'bytes', 'provenance']);
  const rejectUnknownKeys = (obj, allowed, context) => {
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
    const payloadCount = Number(hasJson) + Number(hasText) + Number(hasBytes);
    if (hasFrom) {
      if (payloadCount > 0 || entry.provenance !== undefined) {
        throw new TypeError('Forwarded capture { from } cannot also specify json/text/bytes or provenance');
      }
      rejectUnknownKeys(entry, ALLOWED_FORWARD_KEYS, 'forwarded capture');
      return { kind: 'capture', from: captureIdOf(entry.from), name: entry.name ?? null };
    }
    if (payloadCount !== 1) {
      throw new TypeError('Extracted capture requires exactly one of json, text, or bytes');
    }
    rejectUnknownKeys(entry, ALLOWED_EXTRACT_KEYS, 'extracted capture');
    if (!entry.provenance || typeof entry.provenance !== 'object' || Array.isArray(entry.provenance)) {
      throw new TypeError('Extracted capture requires a provenance object with a source capture "from"');
    }
    const { from, ...restProv } = entry.provenance;
    const spec = {
      kind: 'extract',
      name: entry.name ?? null,
      type: entry.type ?? null,
      provenance: { from: captureIdOf(from), ...restProv },
    };
    if (hasJson) spec.json = entry.json;
    else if (hasText) {
      if (typeof entry.text !== 'string') throw new TypeError('text payload must be a string');
      spec.text = entry.text;
    } else {
      spec.bytes_base64 = encodeBytes(entry.bytes);
    }
    return spec;
  };
  const emit = async (record) => {
    if (!record || typeof record !== 'object' || Array.isArray(record)) {
      throw new TypeError('emit() requires a record object');
    }
    rejectUnknownKeys(record, ALLOWED_RECORD_KEYS, 'emit() record');
    if (typeof record.record_key !== 'string') {
      throw new TypeError('emit() requires a string record_key');
    }
    if (!Array.isArray(record.captures) || record.captures.length === 0) {
      throw new TypeError('emit() requires a non-empty captures array');
    }
    const normalized = {
      record_key: record.record_key,
      parcel: record.parcel ?? null,
      address: record.address ?? null,
      source_http_request: record.source_http_request ?? null,
      captures: record.captures.map(normalizeCapture),
    };
    call('emit', normalized);
  };
  const handler = module.assemble ?? module.default?.assemble;
  if (typeof handler !== 'function') {
    throw new Error('Assembler handler.js must export assemble');
  }
  const returned = await handler({ dataset, inputs, sources, params, emit, tools });
  if (returned !== undefined && returned !== null) {
    throw new Error('assemble() must emit records with emit() and return undefined');
  }
  call('finish', {});
})
