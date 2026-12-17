/** @import {CliListInput, CliFetchInput, CliBrowserTools, CliPage, DuvalRecord} from '../../../types.js' */
// Pinellas Clerk Official Records on Acclaim behind a Cloudflare challenge: an elephant-cli
// `prepare` workflow (CLI 2.6.0+) that runs only in the operator's own Chrome, attached with
// --cdp-url. The operator clears any check and accepts the plain no-warranty disclaimer in that
// browser; this handler never submits either and stops with an error naming the operator instead.
// Each request is sent from the tab with page.fetch, so cookies stay in the browser.
// Search by document type, then read the Kendo grid. A window is complete only when the grid
// total is readable, every row arrived, and every row is inside the window.
const root = 'https://officialrecords.mypinellasclerk.gov'
const timeZone = 'America/New_York'
/** @type {Record<string,string>} */
const typeIds = { MTG: '875', MTGET: '876', MTGNIT: '877' }
const challenge = /g-recaptcha|h-captcha|cf-turnstile|verify you are human|access denied/i
const intervention = 'Pinellas requires operator intervention'
const lostDisclaimer = 'Acclaim disclaimer not accepted in the operator browser'

/** Form-encode fields as a browser does; the CLI's engine has no URLSearchParams. @param {Record<string,string>} fields */
function formBody(fields) {
  /** @param {string} s */
  const encode = (s) =>
    encodeURIComponent(s)
      .replace(/%20/g, '+')
      .replace(/[!'()~]/g, (c) => '%' + c.charCodeAt(0).toString(16).toUpperCase())
  return Object.entries(fields)
    .map(([k, v]) => encode(k) + '=' + encode(v))
    .join('&')
}

/** @param {string} iso */
function usDate(iso) {
  const [year, month, day] = iso.split('-')
  return [month, day, year].join('/')
}

const HOUR = 3600000
/** Midnight UTC of the nth Sunday of a month. @param {number} year @param {number} month @param {number} nth */
function sunday(year, month, nth) {
  const first = new Date(Date.UTC(year, month, 1)).getUTCDay()
  return Date.UTC(year, month, 1 + ((7 - first) % 7) + 7 * (nth - 1))
}

/**
 * The America/New_York calendar date of an instant, as YYYY-MM-DD. The CLI's engine has no
 * Intl, so this follows the US rules since 2007: daylight time from 2:00 EST on the second
 * Sunday of March to 2:00 EDT on the first Sunday of November.
 * @param {number} ms
 */
export function zoneDate(ms) {
  const year = new Date(ms).getUTCFullYear()
  if (!Number.isFinite(ms) || year < 2007) throw new RangeError('Unsupported date for ' + timeZone)
  const start = sunday(year, 2, 2) + 7 * HOUR
  const end = sunday(year, 10, 1) + 6 * HOUR
  return new Date(ms + (ms >= start && ms < end ? -4 : -5) * HOUR).toISOString().slice(0, 10)
}

/** Newer builds send "YYYY/MM/DD hh:mm:ss", classic builds "/Date(ms)/". @param {unknown} value */
export function gridDate(value) {
  const text = String(value ?? '')
  const plain = /^(\d{4})\/(\d{2})\/(\d{2})/.exec(text)
  if (plain) return `${plain[1]}-${plain[2]}-${plain[3]}`
  const epoch = /^\/Date\((-?\d+)\)\/$/.exec(text)
  if (!epoch) return null
  return zoneDate(Number(epoch[1]))
}

/** @param {DuvalRecord & {DocType?:string;TransactionId?:string|number}} item @param {string} recordDate @param {string} capturedAt */
function indexRow(item, recordDate, capturedAt) {
  const instrumentNumber = String(item.InstrumentNumber ?? '').trim()
  if (!/^\d+$/.test(instrumentNumber)) throw new Error('Invalid Acclaim instrument')
  const [book, page] = String(item.BookPage ?? '').split('/')
  const amount = String(item.Consideration ?? '').replace(/[$,\s]/g, '')
  return {
    schemaVersion: 'elephant.mortgage-index.v1',
    state: 'FL',
    county: 'pinellas-fl',
    instrumentNumber,
    requestIdentifier: `pinellas-fl-or:${instrumentNumber}`,
    request_identifier: `pinellas-fl-or:${instrumentNumber}`,
    recordDate,
    book: book?.trim() || null,
    page: page?.trim() || null,
    bookType: item.BookType ?? null,
    pageCount: Number.isInteger(item.NumberOfPages) ? item.NumberOfPages : null,
    docType: item.DocTypeDescription ?? item.DocType ?? null,
    grantors: item.DirectName ? [item.DirectName] : [],
    grantees: item.IndirectName ? [item.IndirectName] : [],
    legalDescriptions: item.DocLegalDescription ? [item.DocLegalDescription] : [],
    consideration: /^\d+(\.\d+)?$/.test(amount) ? Number(amount) : null,
    source: {
      vendor: 'acclaim',
      transactionItemId: item.TransactionItemId ?? null,
      transactionId: item.TransactionId ?? null,
      detailUrl: `${root}/Details/GetDocumentByInstrumentNumber/${item.BookType ?? 'OR'}/${instrumentNumber}`,
      capturedAt,
    },
  }
}

/**
 * A same-origin POST from the operator's tab. The CLI's page.fetch fails on any redirect and the
 * browser reports that exactly like a network error; on Acclaim a redirected POST means the
 * disclaimer was lost, so stop for the operator rather than guess.
 * @param {CliPage} page @param {string} path @param {string} body
 */
async function post(page, path, body) {
  let reply
  try {
    reply = await page.fetch(root + path, {
      method: 'POST',
      headers: {
        'content-type': 'application/x-www-form-urlencoded; charset=UTF-8',
        'x-requested-with': 'XMLHttpRequest',
      },
      body,
    })
  } catch (error) {
    throw new Error(
      `Needs operator review: Acclaim ${path} POST failed in the browser (a redirect, usually to the disclaimer, or a network error)`,
      { cause: error },
    )
  }
  const text = reply.body.toString()
  if (challenge.test(text)) throw new Error(intervention)
  if (
    /disclaimer/i.test(reply.url ?? '') ||
    /<form\b[^>]*action=["'][^"']*\/Disclaimer\b/i.test(text)
  )
    throw new Error(lostDisclaimer)
  if (reply.status !== 200) throw new Error(`Acclaim HTTP ${reply.status}`)
  return text
}

/** @param {CliListInput & {tools: CliBrowserTools}} input */
export async function list({ from, to, params, tools }) {
  const docTypes = params?.docTypes
  const codes = docTypes?.length ? docTypes : Object.keys(typeIds)
  const ids = codes.map((code) => {
    if (!Object.hasOwn(typeIds, code)) throw new Error('Unknown Pinellas document type')
    return typeIds[code]
  })
  const { page } = tools
  if (!page) throw new Error('Pinellas needs a browser: pass --cdp-url')
  const landing = await page.goto(root + '/search/SearchTypeDocType')
  if (!landing || landing.status !== 200 || challenge.test(landing.body.toString()))
    throw new Error(intervention)
  // goto follows redirects, so a lost disclaimer shows in the final URL.
  if (/disclaimer/i.test(landing.url ?? '')) throw new Error(lostDisclaimer)
  const form = formBody({
    DocTypes: ids.join(','),
    DocTypesDisplay_input: '',
    DocTypesDisplay: '',
    DateRangeList: ' ',
    RecordDateFrom: usDate(from),
    RecordDateTo: usDate(to),
    'X-Requested-With': 'XMLHttpRequest',
  })
  const html = await post(page, '/search/SearchTypeDocType?Length=6', form)
  const incomplete = { rows: [], portalTotal: null, truncated: true }
  if (/exceeded the maximum limit/i.test(html)) return incomplete
  /** @type {{Data?:unknown;data?:unknown;Total?:unknown;total?:unknown}} */
  const grid = JSON.parse(
    await post(page, '/Search/GridResults', 'page=1&pageSize=5000&sort=&group=&filter='),
  )
  const data = grid.Data ?? grid.data
  const total = Number(grid.Total ?? grid.total)
  // No readable total: never report the window complete.
  if (!Array.isArray(data) || !Number.isSafeInteger(total)) return incomplete
  const capturedAt = new Date().toISOString()
  const rows = []
  for (const item of data) {
    const day = gridDate(item.RecordDate)
    // A row outside the window means the grid still holds an earlier search.
    if (!day || day < from || day > to) return incomplete
    rows.push(indexRow(item, day, capturedAt))
  }
  if (rows.length !== total) return { ...incomplete, portalTotal: total, rows }
  return { rows, portalTotal: total, truncated: false }
}

/** Document retrieval is not built yet: every fetch is a retry-later failure. @param {CliFetchInput} _input */
export async function fetch(_input) {
  throw new Error('Pinellas document retrieval is not implemented yet')
}
