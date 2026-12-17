(async (module, call, _limit, builtin) => {
  const { action, input, params, browser } = call('context');
  const http = {
    get: url => http.request({ url }),
    async request(spec) {
      const response = call('http', spec);
      const body = Buffer.from(response.encoded, 'base64');
      return { ...response, body, text: () => body.toString(), json: () => JSON.parse(body.toString()) };
    },
  };
  const page = browser ? {
    goto: async url => call('goto', url),
    evaluate: async (fn, ...args) => call('evaluate', typeof fn === 'function'
      ? `(${fn})(...${JSON.stringify(args)})` : fn),
    content: async () => call('evaluate', 'document.documentElement.outerHTML'),
    url: () => call('evaluate', 'location.href'),
    click: async selector => page.evaluate(s => document.querySelector(s).click(), selector),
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
      const { encoded, type, request, url, status } = response;
      if (status < 200 || status >= 300) throw Error(`HTTP ${status}`);
      call('save', name, { encoded, type, request, url });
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
