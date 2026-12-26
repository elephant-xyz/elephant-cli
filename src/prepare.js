(async (module, call, _limit, builtin) => {
  const { action, input, params, browser } = call('context');
  function response(reply) {
    call('replied', reply.status);
    if (reply.status === 429) call('rateLimit', reply.headers['retry-after']);
    if (reply.bodyError) {
      const unavailable = () => { throw Error(reply.bodyError); };
      return { ...reply, get body() { return unavailable(); }, get encoded() { return unavailable(); },
        text: unavailable, json: unavailable };
    }
    const body = Buffer.from(reply.encoded, 'base64');
    // Some recorders serve PDFs as generic binary downloads.
    const type = body.subarray(0, 5).toString() === '%PDF-' ? 'application/pdf'
      : (reply.headers['content-type'] ?? 'application/octet-stream').split(';')[0].trim().toLowerCase();
    return { ...reply, type, body, text: () => body.toString(), json: () => JSON.parse(body.toString()) };
  }
  const http = {
    get: url => http.request({ url }),
    request: async spec => response(call('http', spec)),
  };
  // Validate before JSON serialization can drop a missing search filter.
  function fieldValue(name, value) {
    if (typeof value === 'string' || typeof value === 'boolean' || Number.isFinite(value)) return String(value);
    throw Error(`Invalid field value for ${name}`);
  }
  // Runs in the page so changes and native submission see the same live form.
  function edit(selector, { value, fields, submitter }) {
    function editable(control, name) {
      if (!control?.matches?.('input:enabled, textarea:enabled, select:enabled') || control.readOnly ||
          ['checkbox', 'radio', 'file', 'button', 'submit', 'reset', 'image'].includes(control.type)) {
        throw Error(`Cannot fill form control: ${name}`);
      }
    }
    function fill(control, name, value) {
      editable(control, name);
      control.value = value;
      verify(control, name, value);
      for (const type of ['input', 'change']) control.dispatchEvent(new Event(type, { bubbles: true }));
    }
    function verify(control, name, value) {
      editable(control, name);
      if (control.matches('select') && !control.options[control.selectedIndex]?.matches(':enabled')) {
        throw Error(`No available option for ${name}`);
      }
      // A multi-select's value reports only its first selected option.
      if (control.matches('select[multiple]') && Array.from(control.options).filter(option => option.selected).length !== 1) {
        throw Error(`Expected one selected option for ${name}`);
      }
      // Reject silently cleared dates, clamped ranges and other changed filters.
      const expected = control.matches('textarea') ? value.replace(/\r\n?/g, '\n') : value;
      if (control.value !== expected) throw Error(`Invalid value for ${name}`);
    }
    const target = document.querySelector(selector);
    if (fields === undefined) {
      fill(target, selector, value);
      return verify(document.querySelector(selector), selector, value);
    }
    if (!target || !Element.prototype.matches.call(target, 'form')) throw Error(`Expected a form: ${selector}`);
    // A form field named elements can hide the native collection.
    const controls = Reflect.get(HTMLFormElement.prototype, 'elements', target);
    function field(name) {
      const control = controls.namedItem(name);
      // namedItem also matches an id, which is never sent with the form.
      if (control?.name !== name) throw Error(`Missing form field: ${name}`);
      return control;
    }
    for (const [name, value] of fields) fill(field(name), name, value);
    // A change handler for one field can reset another.
    for (const [name, value] of fields) verify(field(name), name, value);
    const button = submitter === undefined ? null : document.querySelector(submitter);
    if (submitter !== undefined && !button?.matches(':enabled')) throw Error(`Unavailable submitter: ${submitter}`);
    HTMLFormElement.prototype.requestSubmit.call(target, button);
  }
  function deadlineAfter(timeoutMs = 120000) {
    if (!Number.isSafeInteger(timeoutMs) || timeoutMs <= 0) throw Error('Invalid timeoutMs');
    return Date.now() + timeoutMs;
  }
  async function waitForSocket(mode, deadline, since = 0) {
    while (Date.now() < deadline) {
      const { urls, frames, lastSeq } = call('frames', since, Math.max(1, deadline - Date.now()));
      if (mode === true && urls.length) return;
      for (const frame of frames) {
        if (mode === 'frame' ? frame.direction === 'received' : mode(frame)) return frame;
      }
      since = Math.max(since, lastSeq);
      await new Promise(resolve => setTimeout(resolve, Math.min(50, deadline - Date.now())));
    }
    throw Error(mode === true ? 'Timed out waiting for WebSocket creation' : 'Timed out waiting for WebSocket frame');
  }
  function evaluate(fn, ...args) {
    return call('evaluate', typeof fn === 'function' || args.length
      ? `(${fn})(...${JSON.stringify(args)})` : fn);
  }
  const page = browser ? {
    async goto(url, { timeoutMs, waitForWebSocket = false } = {}) {
      if (![false, true, 'frame'].includes(waitForWebSocket)) throw Error('Invalid waitForWebSocket');
      const deadline = deadlineAfter(timeoutMs);
      const reply = call('goto', url, timeoutMs, !!waitForWebSocket);
      const result = reply && response(reply);
      if (waitForWebSocket && !(result?.status >= 400) && ![204, 205].includes(result?.status)) {
        await waitForSocket(waitForWebSocket, deadline);
      }
      return result;
    },
    evaluate: async (fn, ...args) => evaluate(fn, ...args),
    async fetch(url, { method = 'GET', headers = {}, body } = {}) {
      if (method !== 'GET' && method !== 'POST') throw Error('Expected a GET or POST request');
      if (method === 'GET' && body != null) throw Error('GET cannot have a body');
      if (body != null && typeof body !== 'string') throw Error('Expected a string body');
      const options = { method, headers: { ...headers }, body };
      let post;
      if (method === 'POST') {
        const key = Object.keys(headers).find(k => k.toLowerCase() === 'content-type');
        if (!key) options.headers['content-type'] = 'application/x-www-form-urlencoded';
        post = call('post', options.headers[key ?? 'content-type'], body ?? '');
      }
      // Process a 429 before another request in the same Promise.all can start.
      const reply = evaluate(async (target, init) => {
        const res = await globalThis.fetch(target, { ...init, redirect: 'error' });
        const headers = Object.fromEntries(res.headers);
        if (res.status === 429) return { status: 429, headers };
        // Bound the decoded body even when Content-Length describes compressed data.
        let binary = '';
        try {
          for await (const bytes of res.body ?? []) {
            if (binary.length + bytes.length > 64 * 1024 * 1024) throw Error('Browser download exceeds 64 MiB');
            for (let i = 0; i < bytes.length; i += 32768) {
              binary += String.fromCharCode(...bytes.subarray(i, i + 32768));
            }
          }
        } catch (error) {
          return { status: res.status, headers, failed: String(error?.message ?? error) };
        }
        return { url: res.url, status: res.status, headers, encoded: btoa(binary) };
      }, url, options);
      if (reply.failed) {
        call('replied', reply.status);
        throw Error(reply.failed);
      }
      return response({ ...reply, post });
    },
    content: async () => call('evaluate', 'document.documentElement.outerHTML'),
    url: () => call('evaluate', 'location.href'),
    async screenshot() {
      const url = page.url();
      const encoded = call('screenshot');
      return Object.assign(Buffer.from(encoded, 'base64'), { encoded, url, type: 'image/png', status: 200 });
    },
    click: async selector => page.evaluate(s => document.querySelector(s).click(), selector),
    fill: async (selector, value) => evaluate(edit, selector, { value: fieldValue(selector, value) }),
    async submitForm(selector, { fields = {}, submitter } = {}) {
      if (Object.prototype.toString.call(fields) !== '[object Object]') throw Error('Expected named form fields');
      const entries = Object.entries(fields).map(([name, value]) => [name, fieldValue(name, value)]);
      return evaluate(edit, selector, { fields: entries, submitter });
    },
    websocketFrames: async ({ since = 0 } = {}) => call('frames', since),
    async waitForWebSocketFrame(predicate, { since = 0, timeoutMs = 60000 } = {}) {
      if (typeof predicate !== 'function') throw Error('Expected a WebSocket frame predicate');
      return waitForSocket(predicate, deadlineAfter(timeoutMs), since);
    },
    async waitForSelector(selector) {
      for (;;) {
        try {
          if (await page.evaluate(s => !!document.querySelector(s), selector)) return;
        } catch (error) {
          // Navigation can replace the document between polls.
          if (!/execution context|context with specified id|target navigated or closed|DiscardedBrowsingContextError/i.test(error.message)) throw error;
        }
        await new Promise(resolve => setTimeout(resolve, 50));
      }
    },
  } : undefined;
  const capture = {
    async html(name) {
      if (!page) throw Error('Browser attachment required');
      call('save', name, { html: await page.content(), url: page.url() });
    },
    async save(name, response) {
      const { encoded, type, request, post, url, status } = response;
      if (status < 200 || status >= 300) throw Error(`HTTP ${status}`);
      call('save', name, { encoded, type, request, post, url });
    },
    async download(name, spec) {
      call('download', name, spec);
    },
  };
  const handler = module[action] ?? module.default?.[action];
  if (typeof handler !== 'function') throw Error(`handler.js must export ${action}`);
  const tools = { http, logger: console, get cheerio() { return builtin('cheerio'); } };
  if (page) tools.page = page;
  if (action === 'fetch') {
    tools.capture = capture;
    await handler({ input, params, tools });
    return call('finish', {});
  }
  const result = await handler({ ...input, params, tools });
  const listing = {
    rows: Array.isArray(result) ? result : result.rows,
    portal_total: result.portal_total ?? result.portalTotal ?? null,
    listed_count: result.listed_count ?? result.listedCount ?? null,
    truncated: result.truncated ?? false,
    gaps: result.gaps ?? [],
  };
  const count = value => value === null || (Number.isSafeInteger(value) && value >= 0);
  if (!count(listing.portal_total) || !count(listing.listed_count) || typeof listing.truncated !== 'boolean'
      || !Array.isArray(listing.gaps) || !listing.gaps.every(gap => typeof gap === 'string')) {
    throw Error('Expected nonnegative counts, a boolean truncated flag and an array of string gaps');
  }
  call('finish', listing);
})
