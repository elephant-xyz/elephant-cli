/** @import { CliListInput, CliFetchInput, CliBrowserTools, CliParams, CliReply, CliPage } from '../../../types.js' */
/** @typedef {{state:string,county:string,docType:string,instrumentNumber:string,requestIdentifier:string,source:{docId?:string,key?:string,vendor:string}}} WakeRow */
/** @typedef {(CliParams & {browserFetch?:boolean}) | undefined} WakeParams */
/** @typedef {(url:string)=>Promise<CliReply|null>} Get */
/** @typedef {[string,string][]} Fields */
// An elephant-cli `prepare` workflow (CLI 2.5.0+ over HTTP; 2.6.0+ and a browser passed with
// --cdp-url when params.browserFetch is true). Wake County Register of Deeds on Tyler
// Self-Service. `list` searches a date range, `fetch` saves one listed record's free PDF as the
// capture "document". Each CLI call is its own session.
const root = 'https://rodrecords.wake.gov'
const search = 'DOCSEARCH341S2'
const types = new Map([
  ['DT', 'DEED OF TRUST'],
  ['MTG', 'MORTGAGE'],
])
const documentId = /^DOC(?:\d+S\d+|C\d+)$/

// The Wake disclaimer is human-gated. Never submit or attempt to refresh it. The message names
// the operator so the caller pauses the site instead of retrying.
/** @returns {never} */
function stop() {
  throw Error('Wake requires operator review')
}

/** @param {WakeParams} params */
function open(params) {
  if (params?.disclaimerApproved !== true) throw Error('Wake requires disclaimerApproved')
}

/** @param {CliBrowserTools} tools @returns {CliPage} */
function browser(tools) {
  if (!tools.page) throw Error('Wake needs a browser: pass --cdp-url')
  return tools.page
}

/** Decode bytes one per character; the CLI's Buffer has no latin1. @param {Uint8Array} bytes */
export function latin1(bytes) {
  let text = ''
  for (let i = 0; i < bytes.length; i += 8192)
    text += String.fromCharCode(...bytes.subarray(i, i + 8192))
  return text
}

/** Form-encode fields in order as a browser does; the CLI has no URLSearchParams. @param {Fields} fields */
function formBody(fields) {
  /** @param {string} s */
  const encode = (s) =>
    encodeURIComponent(s)
      .replace(/%20/g, '+')
      .replace(/[!'()~]/g, (c) => '%' + c.charCodeAt(0).toString(16).toUpperCase())
  return fields.map(([k, v]) => encode(k) + '=' + encode(v)).join('&')
}

/** @param {Fields} fields @param {string} key */
function drop(fields, key) {
  return fields.filter(([k]) => k !== key)
}

/** @param {string} url */
function allowed(url) {
  const target = new URL(url)
  return !(
    target.origin !== root ||
    target.username ||
    target.password ||
    target.hash ||
    !target.pathname.startsWith('/web/') ||
    /^\/web\/user\//i.test(target.pathname)
  )
}

/** @param {string} url @param {Get} send @returns {Promise<CliReply>} */
async function request(url, send) {
  if (!allowed(url)) stop()
  // tools.page.fetch fails on any redirect (Chrome: "Failed to fetch"), which on Tyler means the
  // disclaimer or session is gone. Treat it as the old redirect stop rather than retrying.
  const reply = await send(url).catch((error) => {
    if (
      error instanceof Error &&
      /challenge|restricted access|redirect|failed to fetch|networkerror/i.test(error.message)
    )
      stop()
    throw error
  })
  if (!reply) throw Error('Wake request failed')
  // A navigation follows redirects, so check where it ended.
  if (reply.url && !allowed(reply.url)) stop()
  if (
    (reply.status >= 300 && reply.status < 400) ||
    [401, 402, 403, 407].includes(reply.status) ||
    reply.headers?.['cf-mitigated'] === 'challenge' ||
    /submitDisclaimerAccept|captcha|cf-turnstile|verify (?:that )?you are (?:a )?human|access\s+denied|(?:payment|purchase|subscription|sign in|login) required|pay to (?:view|download)|purchase (?:this |the )?document|type=["']password/i.test(
      reply.body.subarray(0, 65536).toString(),
    )
  )
    stop()
  if (reply.status !== 200) throw Error('Wake request failed')
  return reply
}

/** @param {Buffer} bytes */
function isPdf(bytes) {
  return (
    bytes.subarray(0, 5).toString() === '%PDF-' &&
    latin1(bytes.subarray(-1024)).trimEnd().endsWith('%%EOF')
  )
}

/**
 * Saves the free public PDF as the capture "document". Throws on any failure: "missing: ..."
 * for a row that cannot name a document, "operator" when a human gate appears, anything else
 * is worth retrying.
 * @param {CliFetchInput<WakeRow> & {tools: CliBrowserTools, params?: WakeParams}} input
 */
export async function fetch({ input: row, params, tools }) {
  open(params)
  if (!tools.capture) throw Error('fetch needs the CLI capture tools')
  const idOnFile = row.source?.docId
  if (
    row.county !== 'wake' ||
    row.state !== 'NC' ||
    !row.instrumentNumber ||
    row.requestIdentifier !== 'wake-or:' + row.instrumentNumber ||
    ![...types.values()].includes(row.docType) ||
    !idOnFile ||
    !documentId.test(idOnFile) ||
    row.source.vendor !== 'tyler-selfservice' ||
    (row.source.key !== undefined && row.source.key !== 'doc:' + idOnFile)
  )
    throw Error('missing: Invalid Wake identity')
  const sourceUrl = root + '/web/document/' + idOnFile + '?search=' + search
  /** @type {Get} */
  const get = (url) => tools.http.request({ url })
  let pdf
  if (params?.browserFetch === true) {
    const page = browser(tools)
    pdf = await download(
      tools,
      sourceUrl,
      (url) => page.goto(url),
      (url) => page.fetch(url),
    )
  } else pdf = await download(tools, sourceUrl, get, get)
  if (!pdf || !isPdf(pdf.body)) throw Error('Expected Wake PDF')
  await tools.capture.save('document', pdf)
}

/** @param {CliBrowserTools} tools @param {string} sourceUrl @param {Get} navigate @param {Get} get */
async function download(tools, sourceUrl, navigate, get) {
  const $ = tools.cheerio.load((await request(sourceUrl, navigate)).body.toString())
  const detail = $('[data-pdf-base-url][data-image-name]')
  const base = detail.attr('data-pdf-base-url')
  const name = detail.attr('data-image-name')
  const id = detail.attr('data-query-id')
  const index = detail.attr('data-index') ?? ''
  if (!base || !name || detail.length !== 1 || detail.attr('data-allow-download') !== 'true') stop()
  const viewer = new URL(
    base +
      (id ? '/' + encodeURIComponent(id) : '') +
      '/' +
      encodeURIComponent(name) +
      '.pdf?' +
      formBody([
        ['allowDownload', 'true'],
        ['index', index],
      ]),
    root,
  )
  let html = 'Processing'
  for (let i = 0; i < 6 && html.trim() === 'Processing'; i++)
    html = (await request(viewer.href, get)).body.toString()
  const view = tools.cheerio.load(html)
  const tag = view('object[data], iframe[src], embed[src], a[href*=".pdf"], [file]').first()
  const path = tag.attr('data') ?? tag.attr('src') ?? tag.attr('href') ?? tag.attr('file')
  if (!path) return
  const href = new URL(path, viewer)
  const pdf = new URL(href.searchParams.get('file') ?? href.href, viewer)
  if (href.origin !== root || !pdf.pathname.toLowerCase().endsWith('.pdf')) stop()
  return request(pdf.href, get)
}

/** @param {string} iso */
function usDate(iso) {
  const [year, month, day] = iso.split('-')
  return [month, day, year].join('/')
}

/** @param {CliListInput & {tools: CliBrowserTools, params?: WakeParams}} input */
export async function list({ from, to, params, tools }) {
  open(params)
  const docTypes = params?.docTypes
  const codes = docTypes?.length ? docTypes : [...types.keys()]
  if (codes.some((code) => !types.has(code))) throw Error('Invalid Wake document type')
  const window = { from, to }
  if (params?.browserFetch) return searchWindow(tools, window, codes, browser(tools))
  return searchWindow(tools, window, codes)
}

/** @param {CliBrowserTools} tools @param {{from:string,to:string}} window @param {string[]} codes @param {CliPage} [page] */
async function searchWindow(tools, window, codes, page) {
  const base = root + '/web/search'
  const formUrl = base + '/' + search
  const postUrl = base + 'Post/' + search
  const $ = tools.cheerio.load(
    (
      await request(formUrl, (url) => (page ? page.goto(url) : tools.http.request({ url })))
    ).body.toString(),
  )
  const form = $('form[action]').filter(
    (_, el) => new URL($(el).attr('action') ?? '', formUrl).href === postUrl,
  )
  /** @type {Fields} */
  let data = form.serializeArray().map(({ name, value }) => [name, value])
  const start = data.map(([k]) => k).find((k) => /Rec\w*Date\w*_DOT_StartDate$/i.test(k))
  const end = start?.replace(/StartDate$/i, 'EndDate')
  const field = form
    .find('input[id]')
    .toArray()
    .map((el) => $(el).attr('id'))
    .find((id) => id && /doc\w*type|instrumentType/i.test(id) && !id.includes('-'))
  if (form.length !== 1 || !start || !end || !data.some(([k]) => k === end) || !field)
    throw Error('Unrecognized Wake form')
  // Tyler serializes the ordinary fields before the dates and selected types.
  data = drop(drop(data, start), end)
  data.push([start, usDate(window.from)], [end, usDate(window.to)])
  data = drop(drop(data, field + '-holderInput'), field + '-holderValue')
  for (const code of codes)
    data.push([field + '-holderInput', code], [field + '-holderValue', types.get(code) ?? ''])
  const contains = data.findIndex(([k]) => k === field + '-containsInput')
  if (contains >= 0) {
    data = data.filter(([k], i) => i <= contains || k !== field + '-containsInput')
    data[contains] = [field + '-containsInput', 'Contains Any']
  }
  const body = formBody(data)
  const headers = { 'x-requested-with': 'XMLHttpRequest' }
  const result = JSON.parse(
    (
      await request(postUrl, (url) =>
        page
          ? page.fetch(url, { method: 'POST', body, headers })
          : tools.http.request({
              url,
              method: 'POST',
              body,
              headers: {
                ...headers,
                'content-type': 'application/x-www-form-urlencoded; charset=UTF-8',
              },
            }),
      )
    ).body.toString(),
  )
  const messages = Object.values(result.validationMessages ?? {}).flat()
  if (
    messages.length &&
    [undefined, 0, '0'].includes(result.totalPages) &&
    messages.every(
      (m) =>
        typeof m === 'string' && /^no (results|records|documents)(?: found)?[.]?$/i.test(m.trim()),
    )
  )
    return { rows: [], portalTotal: 0, truncated: false }
  const pages = Number(result.totalPages)
  if (
    !['number', 'string'].includes(typeof result.totalPages) ||
    String(pages) !== String(result.totalPages) ||
    !Number.isSafeInteger(pages) ||
    pages < 0 ||
    pages > 1000 ||
    (pages > 0 && Number(result.currentPage ?? 1) !== 1) ||
    Object.keys(result.validationMessages ?? {}).length
  )
    throw Error('Invalid Wake search')
  const rows = []
  const seen = new Set()
  let capped = false
  let portalTotal = 0
  for (let n = 1; n <= pages; n++) {
    const html = (
      await request(base + 'Results/' + search + '?page=' + n, (url) =>
        page ? page.fetch(url) : tools.http.request({ url, headers }),
      )
    ).body.toString()
    const pageDom = tools.cheerio.load(html)
    const total = /Showing page (\d+) of (\d+) for ([\d,]+) Total Results/i.exec(
      pageDom.root().text().replace(/\s+/g, ' '),
    )
    if (!total || Number(total[1]) !== n || Number(total[2]) !== pages)
      throw Error('Invalid Wake result count')
    const count = Number(total[3].replaceAll(',', ''))
    if (!Number.isSafeInteger(count) || count < 1 || (n > 1 && count !== portalTotal))
      throw Error('Inconsistent Wake results')
    portalTotal = count
    if (
      /(?:more than|first|limited to|maximum of|exceeds?)\s+[\d,]+\s+(?:results|records|documents)/i.test(
        pageDom.root().text(),
      )
    )
      capped = true
    for (const el of pageDom('li.ss-search-row')) {
      const item = pageDom(el)
      const docId = item.attr('data-documentid')
      const heading = item.find('h1').text()
      const fields = heading.split(/[•\u0095]/).map((s) => s.trim())
      const bp = /B:\s*(\S+)\s+P:\s*(\S+)/i.exec(heading)
      const date = /(\d{1,2})\/(\d{1,2})\/(\d{4})/.exec(heading)
      const instrumentNumber =
        fields.find((s) => /^\d[\d-]{3,}$/.test(s)) ?? (bp ? bp[1] + '-' + bp[2] : docId)
      /** @param {RegExp} label */
      function column(label) {
        return item
          .find('ul.selfServiceSearchResultColumn')
          .filter((_, ul) => label.test(pageDom(ul).children('li').first().text()))
          .children('li')
          .slice(1)
          .toArray()
          .map((li) => pageDom(li).text().trim())
          .filter(Boolean)
      }
      const docType = column(/document\s*type/i)[0]?.toUpperCase()
      const docTypeCode = codes.find((code) => types.get(code) === docType)
      if (!docId || !documentId.test(docId) || !date || !instrumentNumber || !docTypeCode)
        throw Error('Invalid Wake result')
      if (seen.has('doc:' + docId) || seen.has(instrumentNumber))
        throw Error('Duplicate Wake result')
      seen.add('doc:' + docId)
      seen.add(instrumentNumber)
      const recordDate = date[3] + '-' + date[1].padStart(2, '0') + '-' + date[2].padStart(2, '0')
      if (recordDate < window.from || recordDate > window.to) throw Error('Stale Wake result')
      rows.push({
        schemaVersion: 'elephant.mortgage-index.v1',
        state: 'NC',
        county: 'wake',
        recordDate,
        instrumentNumber,
        requestIdentifier: 'wake-or:' + instrumentNumber,
        request_identifier: 'wake-or:' + instrumentNumber,
        book: bp?.[1] ?? null,
        page: bp?.[2] ?? null,
        docType,
        docTypeCode,
        grantors: column(/grantor|party\s*1/i),
        grantees: column(/grantee|party\s*2/i),
        legalDescriptions: column(/legal/i),
        source: {
          vendor: 'tyler-selfservice',
          key: 'doc:' + docId,
          docId,
          capturedAt: new Date().toISOString(),
        },
      })
    }
  }
  return { rows, portalTotal, truncated: capped || portalTotal !== rows.length }
}
