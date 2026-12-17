/** @import {Tools, CliListInput} from '../../../types.js' */
// An elephant-cli `prepare` workflow (CLI 2.5.0+). Only `list` is implemented so far.
// Pasco County Clerk official records (in-house classic ASP). There is no date search and no
// total. The Instrument list returns 100 documents in instrument order from any start number,
// and Pasco numbers every recorded document in one yearly sequence (2026190000, 2026190001, ...).
// A window is read by finding its first instrument and walking forward. It is complete only when
// the walk saw the day before and the day after and the instrument numbers in between run
// without a gap. Mortgages are then kept by document type. Rows carry the first party pair only.
const root = 'https://app.pascoclerk.com'
const listPath = '/appdot-public-sup-svcs-results-or-instrument-list-v2.asp'
const codes = ['MORTGAGE']

/** @typedef {{instrument:number;name:string;crossName:string;recordDate:string;time:string;book:string;page:string;docType:string;legal:string}} PascoRow */

/** @param {string} s */
const text = (s) =>
  s
    .replace(/<[^>]+>/g, ' ')
    .replace(/&amp;/g, '&')
    .replace(/&nbsp;/g, ' ')
    .replace(/&#39;/g, "'")
    .replace(/\s+/g, ' ')
    .trim()

/** @param {string} html @returns {PascoRow[]} */
export function parseList(html) {
  /** @type {PascoRow[]} */
  const rows = []
  for (const tr of html.split(/<tr>/i).slice(1)) {
    const cells = [...tr.split(/<\/tr>/i)[0].matchAll(/<td[^>]*>([\s\S]*?)<\/td>/gi)].map((m) =>
      text(m[1]),
    )
    if (cells.length < 10) continue
    const [name, crossName, , instr, date, time, book, page, docType, legal] = cells
    const d = /^(\d{1,2})\/(\d{1,2})\/(\d{4})$/.exec(date)
    if (!/^\d{6,}$/.test(instr) || !d) continue
    rows.push({
      instrument: Number(instr),
      name,
      crossName,
      recordDate: `${d[3]}-${d[1].padStart(2, '0')}-${d[2].padStart(2, '0')}`,
      time,
      book,
      page,
      docType,
      legal,
    })
  }
  return rows
}

/** @param {Tools} tools @param {Map<number, PascoRow[]>} cache @param {number} start */
async function page(tools, cache, start) {
  const hit = cache.get(start)
  if (hit) return hit
  // The CLI's engine has no URLSearchParams; these values need no escaping.
  const form = `instrStart=${start}&sort=instrument&dir=asc`
  const { status, body } = await tools.http.request({
    url: root + listPath + '?' + form,
    method: 'POST',
    headers: { 'content-type': 'application/x-www-form-urlencoded' },
    body: form,
  })
  const html = body.toString()
  if (/g-recaptcha|h-captcha|cf-turnstile|verify you are human/i.test(html))
    throw new Error('Pasco requires operator intervention')
  if (status !== 200) throw new Error(`Pasco instrument list HTTP ${status}`)
  const rows = parseList(html)
  cache.set(start, rows)
  return rows
}

/** First instrument recorded on or after `day`, by bisection on instrument numbers. @param {Tools} tools @param {Map<number, PascoRow[]>} cache @param {string} day */
async function firstOnOrAfter(tools, cache, day) {
  const year = Number(day.slice(0, 4))
  let lo = year * 1_000_000
  let hi = (year + 1) * 1_000_000
  while (hi - lo > 100) {
    const mid = Math.floor((lo + hi) / 2)
    const rows = await page(tools, cache, mid)
    if (!rows.length || rows[0].recordDate >= day) hi = mid
    else if (rows[rows.length - 1].recordDate < day) lo = rows[rows.length - 1].instrument
    else return rows.find((r) => r.recordDate >= day)?.instrument ?? mid
  }
  const rows = await page(tools, cache, lo)
  return rows.find((r) => r.recordDate >= day)?.instrument ?? hi
}

/** @param {CliListInput} input */
export async function list({ from, to, params, tools: cli }) {
  const tools = /** @type {Tools} */ (/** @type {unknown} */ (cli))
  const window = { from, to }
  const docTypes = params?.docTypes
  const wanted = docTypes?.length ? docTypes : codes
  if (wanted.some((code) => !codes.includes(code))) throw new Error('Unknown Pasco document type')
  if (window.from.slice(0, 4) !== window.to.slice(0, 4))
    throw new Error('Pasco windows must stay inside one calendar year')
  /** @type {Map<number, PascoRow[]>} */
  const cache = new Map()
  const start = await firstOnOrAfter(tools, cache, window.from)
  // The document before the first one must be from an earlier day.
  const before = (await page(tools, cache, start - 1)).find((r) => r.instrument === start - 1)
  const sawBefore = !before || before.recordDate < window.from
  /** @type {PascoRow[]} */
  const day = []
  let cursor = start
  let sawAfter = false
  for (let guard = 0; guard < 2000 && !sawAfter; guard++) {
    const rows = await page(tools, cache, cursor)
    if (!rows.length) break
    for (const r of rows) {
      if (r.recordDate > window.to) {
        sawAfter = true
        break
      }
      if (r.recordDate >= window.from) day.push(r)
    }
    const next = rows[rows.length - 1].instrument + 1
    if (next <= cursor) break
    cursor = next
  }
  const numbers = [...new Set(day.map((r) => r.instrument))].sort((a, b) => a - b)
  // No total exists. A missing instrument number means a missing document.
  const contiguous = numbers.every((n, i) => i === 0 || n === numbers[i - 1] + 1)
  if (!sawBefore || !sawAfter || !contiguous)
    return { rows: [], portalTotal: null, truncated: true }
  const capturedAt = new Date().toISOString()
  const rows = day
    .filter((r) => wanted.includes(r.docType.toUpperCase()))
    .map((r) => ({
      schemaVersion: 'elephant.mortgage-index.v1',
      state: 'FL',
      county: 'pasco-fl',
      instrumentNumber: String(r.instrument),
      requestIdentifier: `pasco-fl-or:${r.instrument}`,
      request_identifier: `pasco-fl-or:${r.instrument}`,
      recordDate: r.recordDate,
      book: r.book || null,
      page: r.page || null,
      bookType: 'OR',
      pageCount: null,
      docType: r.docType,
      grantors: r.name ? [r.name] : [],
      grantees: r.crossName ? [r.crossName] : [],
      legalDescriptions: r.legal ? [r.legal] : [],
      consideration: null,
      source: {
        vendor: 'pasco-clerk',
        detailUrl: `${root}/appdot-public-sup-svcs-results-or-instr-detail-v2.asp?tbqs=${r.instrument}`,
        recordTime: r.time,
        firstPartyPairOnly: true,
        dayInstrumentRange: [numbers[0], numbers[numbers.length - 1]],
        capturedAt,
      },
    }))
  return { rows, portalTotal: null, truncated: false }
}

export async function fetch() {
  throw new Error('Pasco document retrieval is not implemented yet')
}
