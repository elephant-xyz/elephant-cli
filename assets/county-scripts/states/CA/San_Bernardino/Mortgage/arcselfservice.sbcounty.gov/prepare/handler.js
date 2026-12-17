/** @import { CliListInput, CliFetchInput, CliBrowserTools, CliParams, CliReply, CliPage } from '../../../types.js' */
/** @typedef {{state:string,county:string,docType:string,instrumentNumber:string,requestIdentifier:string,source:{docId?:string,key?:string,vendor:string}}} TylerRow */
/** @typedef {(CliParams & {browserFetch?:boolean}) | undefined} TylerParams */
/** @typedef {(url:string)=>Promise<CliReply|null>} Get */
/** @typedef {[string,string][]} Fields */
// An elephant-cli `prepare` workflow (CLI 2.6.0+, a browser passed with --cdp-url).
// San Bernardino County Assessor-Recorder on Tyler Self-Service. The site shows a reCAPTCHA before its disclaimer,
// so this runs only in the operator's own Chrome. The operator ticks the box and accepts the
// disclaimer. This handler never touches the check. `list` searches a date range, `fetch` saves
// one listed record's free PDF as the capture "document". Each CLI call is its own session.
const name = 'San Bernardino'
const county = 'san-bernardino'
const state = 'CA'
const root = 'https://arcselfservice.sbcounty.gov'
const search = 'DOCSEARCH516S3'
// Read 2026-12-15 from the site's own document-type list.
const types = new Map([
  ['0232', 'MORTGAGE'],
  ['0005', 'DEED OF TRUST'],
  ['0919', 'SUBORDINATED DEED OF TRUST'],
])
const documentId = /^DOC(?:\d+S\d+|C\d+)$/

// The human check and disclaimer are operator-gated. Never submit or refresh them. The message
// names the operator so the caller pauses the site instead of retrying.
/** @returns {never} */
function stop() {
  throw Error(name + ' requires operator review')
}

/** @param {TylerParams} params */
function begin(params) {
  if (params?.disclaimerApproved !== true) throw Error(name + ' requires disclaimerApproved')
  if (params?.browserFetch !== true)
    throw Error(name + ' requires browserFetch in the operator browser')
}

/** @param {CliBrowserTools} tools @returns {CliPage} */
function browser(tools) {
  if (!tools.page) throw Error(name + ' needs a browser: pass --cdp-url')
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

// Every Tyler page names ".g-recaptcha" in an aria helper, so only a real widget or script counts.
const gate =
  /submitDisclaimerAccept|class=["'][^"']*\b(?:g-recaptcha|h-captcha)\b|src=["'][^"']*(?:recaptcha\/api|hcaptcha\.com|awswaf\.com)|<title>\s*Human Verification|cf-turnstile|verify (?:that )?you are (?:a )?human|access\s+denied|(?:payment|purchase|subscription|sign in|login) required|pay to (?:view|download)|purchase (?:this |the )?document|type=["']password/i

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
  if (!reply) throw Error(name + ' request failed')
  // A navigation follows redirects, so check where it ended.
  if (reply.url && !allowed(reply.url)) stop()
  if (
    (reply.status >= 300 && reply.status < 400) ||
    [401, 402, 403, 407].includes(reply.status) ||
    reply.headers?.['cf-mitigated'] === 'challenge' ||
    gate.test(reply.body.subarray(0, 65536).toString())
  )
    stop()
  if (reply.status !== 200) throw Error(name + ' request failed')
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
 * @param {CliFetchInput<TylerRow> & {tools: CliBrowserTools, params?: TylerParams}} input
 */
export async function fetch({ input: row, params, tools }) {
  begin(params)
  if (!tools.capture) throw Error('fetch needs the CLI capture tools')
  const idOnFile = row.source?.docId
  if (
    row.county !== county ||
    row.state !== state ||
    !row.instrumentNumber ||
    row.requestIdentifier !== county + '-or:' + row.instrumentNumber ||
    ![...types.values()].includes(row.docType) ||
    !idOnFile ||
    !documentId.test(idOnFile) ||
    row.source.vendor !== 'tyler-selfservice' ||
    (row.source.key !== undefined && row.source.key !== 'doc:' + idOnFile)
  )
    throw Error('missing: Invalid ' + name + ' identity')
  const page = browser(tools)
  const sourceUrl = root + '/web/document/' + idOnFile + '?search=' + search
  const pdf = await download(
    tools,
    sourceUrl,
    (url) => page.goto(url),
    (url) => page.fetch(url),
  )
  if (!pdf || !isPdf(pdf.body)) throw Error('Expected ' + name + ' PDF')
  await tools.capture.save('document', pdf)
}

/** @param {CliBrowserTools} tools @param {string} sourceUrl @param {Get} navigate @param {Get} get */
async function download(tools, sourceUrl, navigate, get) {
  const $ = tools.cheerio.load((await request(sourceUrl, navigate)).body.toString())
  const detail = $('[data-pdf-base-url][data-image-name]')
  const base = detail.attr('data-pdf-base-url')
  const image = detail.attr('data-image-name')
  const id = detail.attr('data-query-id')
  const index = detail.attr('data-index') ?? ''
  // Only free, explicitly downloadable copies. Anything else goes to the operator.
  if (!base || !image || detail.length !== 1 || detail.attr('data-allow-download') !== 'true')
    stop()
  const viewer = new URL(
    base +
      (id ? '/' + encodeURIComponent(id) : '') +
      '/' +
      encodeURIComponent(image) +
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

/** @param {CliListInput & {tools: CliBrowserTools, params?: TylerParams}} input */
export async function list({ from, to, params, tools }) {
  begin(params)
  const docTypes = params?.docTypes
  const codes = docTypes?.length ? docTypes : [...types.keys()]
  if (codes.some((code) => !types.has(code))) throw Error('Invalid ' + name + ' document type')
  return searchWindow(tools, { from, to }, codes, browser(tools))
}

/** @param {CliBrowserTools} tools @param {{from:string,to:string}} window @param {string[]} codes @param {CliPage} page */
async function searchWindow(tools, window, codes, page) {
  const base = root + '/web/search'
  const formUrl = base + '/' + search
  const postUrl = base + 'Post/' + search
  const $ = tools.cheerio.load((await request(formUrl, (url) => page.goto(url))).body.toString())
  const form = $('form[action]').filter(
    (_, el) => new URL($(el).attr('action') ?? '', formUrl).href === postUrl,
  )
  /** @type {Fields} */
  let data = form.serializeArray().map(({ name: key, value }) => [key, value])
  const start = data.map(([k]) => k).find((k) => /Rec\w*Date\w*_DOT_StartDate$/i.test(k))
  const end = start?.replace(/StartDate$/i, 'EndDate')
  const field = form
    .find('input[id]')
    .toArray()
    .map((el) => $(el).attr('id'))
    .find((id) => id && /doc\w*type|instrumentType/i.test(id) && !id.includes('-'))
  if (form.length !== 1 || !start || !end || !data.some(([k]) => k === end) || !field)
    throw Error('Unrecognized ' + name + ' form')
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
      await request(postUrl, (url) => page.fetch(url, { method: 'POST', body, headers }))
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
    throw Error('Invalid ' + name + ' search')
  const rows = []
  const seen = new Set()
  let capped = false
  let portalTotal = 0
  for (let n = 1; n <= pages; n++) {
    const html = (
      await request(base + 'Results/' + search + '?page=' + n, (url) => page.fetch(url))
    ).body.toString()
    const pageDom = tools.cheerio.load(html)
    const text = pageDom.root().text().replace(/\s+/g, ' ')
    const total = /Showing page (\d+) of (\d+) for ([\d,]+) Total Results/i.exec(text)
    if (!total || Number(total[1]) !== n || Number(total[2]) !== pages)
      throw Error('Invalid ' + name + ' result count')
    const count = Number(total[3].replaceAll(',', ''))
    if (!Number.isSafeInteger(count) || count < 1 || (n > 1 && count !== portalTotal))
      throw Error('Inconsistent ' + name + ' results')
    portalTotal = count
    if (
      /(?:more than|first|limited to|maximum of|exceeds?)\s+[\d,]+\s+(?:results|records|documents)/i.test(
        text,
      )
    )
      capped = true
    for (const el of pageDom('li.ss-search-row')) {
      const item = pageDom(el)
      const docId = item.attr('data-documentid')
      /** @param {RegExp} label */
      function column(label) {
        return item
          .find('ul')
          .filter((_, ul) => label.test(pageDom(ul).children('li').first().text().trim()))
          .first()
          .children('li')
          .slice(1)
          .toArray()
          .map((li) => pageDom(li).text().replace(/\s+/g, ' ').trim())
          .filter(Boolean)
      }
      // The heading is "number • type" here, with the date in a Recording Date column.
      const fields = item
        .find('h1')
        .text()
        .split(/[•\u0095]/)
        .map((s) => s.replace(/\s+/g, ' ').trim())
      const isDate = (/** @type {string} */ s) => /^\d{1,2}\/\d{1,2}\/\d{4}/.test(s)
      const isBook = (/** @type {string} */ s) => /^(?:BT:|B:|Book\b|Bk\b)/i.test(s)
      const instrumentNumber = /^[\dA-Z][\dA-Z-]{3,}$/i.test(fields[0] ?? '') ? fields[0] : ''
      const heading = fields.slice(1).filter((s) => s && !isDate(s) && !isBook(s))
      const docType = (heading.join(' ') || column(/^document\s*type/i)[0] || '').toUpperCase()
      const docTypeCode = codes.find((code) => types.get(code) === docType)
      const date = /^(\d{1,2})\/(\d{1,2})\/(\d{4})/.exec(
        column(/^recording(?:\s*date)?$|^rec(?:orded|\.)?\s*date$/i)[0] ??
          fields.find(isDate) ??
          '',
      )
      if (!docId || !documentId.test(docId) || !date || !instrumentNumber || !docTypeCode)
        throw Error('Invalid ' + name + ' result')
      if (seen.has('doc:' + docId) || seen.has(instrumentNumber))
        throw Error('Duplicate ' + name + ' result')
      seen.add('doc:' + docId)
      seen.add(instrumentNumber)
      const recordDate = date[3] + '-' + date[1].padStart(2, '0') + '-' + date[2].padStart(2, '0')
      if (recordDate < window.from || recordDate > window.to)
        throw Error('Stale ' + name + ' result')
      rows.push({
        schemaVersion: 'elephant.mortgage-index.v1',
        state,
        county,
        recordDate,
        instrumentNumber,
        requestIdentifier: county + '-or:' + instrumentNumber,
        request_identifier: county + '-or:' + instrumentNumber,
        book: null,
        page: null,
        docType,
        docTypeCode,
        grantors: column(/^grantor|^party\s*1/i),
        grantees: column(/^grantee|^party\s*2/i),
        legalDescriptions: column(/^legal/i),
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
