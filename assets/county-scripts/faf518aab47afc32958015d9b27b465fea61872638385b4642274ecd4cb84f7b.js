/** @import {CliListInput, CliFetchInput, CliBrowserTools, CliPage, CliReply} from '../../../types.js' */
/** @typedef {{InstrumentNumber?:unknown;RecordDate?:unknown;BookPage?:unknown;BookType?:string;Consideration?:unknown;NumberOfPages?:unknown;TransactionItemId?:unknown;TransactionId?:unknown;DocTypeDescription?:string;DocType?:string;DirectName?:string;IndirectName?:string;DocLegalDescription?:string}} AcclaimRecord */
// San Diego Assessor/Recorder/County Clerk, CA: Acclaim at the host root behind Akamai. Plain HTTP gets 403, so
// this elephant-cli `prepare` workflow (CLI 2.6.0+) runs every request in the operator's own
// Chrome, attached with --cdp-url. A person opens the site there, completes any verification and
// accepts the approved disclaimer. This handler never solves, clicks or retries through a check:
// it stops with an error that names the operator instead. `list` searches a date range; `fetch`
// saves one listed record's PDF as the capture "document". Nothing carries over between calls.
const root = 'https://arcc-acclaim.sdcounty.ca.gov'
const county = 'san-diego-ca'
const state = 'CA'
const timeZone = 'America/Los_Angeles'
const bookType = 'OR'
// Codes are the portal's own: 007 DEED OF TRUST, 002 DEED OF TRUST WITH ASSIGNMENT OF RENTS, 014 MORTGAGE.
/** Acclaim doc-type ids read 2026-12-15 from the doc-type form in the operator Chrome. @type {Record<string,number>} */
const typeIds = { '007': 519, '002': 989, '014': 526 }
const searchUrl = root + '/search/SearchTypeDocType?Length=6'
const gridUrl = root + '/Search/GridResults'
const approvalRequired = 'San Diego requires operator approval (params.disclaimerApproved === true)'
const needsBrowser = 'San Diego needs a browser: pass --cdp-url'

/** @param {CliBrowserTools} tools */
function browserPage(tools) {
  if (!tools.page) throw new Error(needsBrowser)
  return tools.page
}

/** @param {CliReply} reply */
function check(reply) {
  const location = reply.headers.location ?? reply.headers.Location ?? ''
  const prefix = reply.body.subarray(0, 65536).toString()
  // goto follows redirects in the tab, so its final URL shows a lost disclaimer.
  if (
    /disclaimer/i.test(location) ||
    /disclaimer/i.test(reply.url ?? '') ||
    /<form\b[^>]*action=["'][^"']*\/Disclaimer\b/i.test(prefix)
  )
    throw new Error('Acclaim disclaimer needs the operator')
  if (/g-recaptcha|h-captcha|cf-turnstile|cf-chl|verify you are human|access denied/i.test(prefix))
    throw new Error('Acclaim requires operator intervention')
  const { status } = reply
  if (status === 401 || status === 403 || status === 429)
    throw new Error(`Acclaim HTTP ${status} needs operator review`)
  // The CLI never hands a handler a redirect: page.fetch fails on one and goto follows it.
  if (status !== 200) throw Object.assign(new Error(`Acclaim HTTP ${status}`), { status })
  return reply
}

/**
 * A same-origin POST from the operator's tab with its cookies. The CLI's page.fetch fails on any
 * redirect and the browser reports that exactly like a network error, so a redirected search
 * (on Acclaim, a lost disclaimer) cannot be told from a dropped connection: stop for the operator.
 * @param {CliPage} page @param {string} url @param {string} body
 */
async function post(page, url, body) {
  let reply
  try {
    reply = await page.fetch(url, {
      method: 'POST',
      headers: {
        'content-type': 'application/x-www-form-urlencoded; charset=UTF-8',
        'x-requested-with': 'XMLHttpRequest',
      },
      body,
    })
  } catch (error) {
    throw new Error(
      `Needs operator review: Acclaim ${new URL(url).pathname} POST failed in the browser (a redirect, usually to the disclaimer, or a network error)`,
      { cause: error },
    )
  }
  return check(reply)
}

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
 * The America/Los_Angeles calendar date of an instant, as YYYY-MM-DD. The CLI's engine has no
 * Intl, so this follows the US rules since 2007: daylight time from 2:00 PST on the second
 * Sunday of March to 2:00 PDT on the first Sunday of November.
 * @param {number} ms
 */
export function zoneDate(ms) {
  const year = new Date(ms).getUTCFullYear()
  if (!Number.isFinite(ms) || year < 2007) throw new RangeError('Unsupported date for ' + timeZone)
  const start = sunday(year, 2, 2) + 10 * HOUR
  const end = sunday(year, 10, 1) + 9 * HOUR
  return new Date(ms + (ms >= start && ms < end ? -7 : -8) * HOUR).toISOString().slice(0, 10)
}

/** Read YYYY/MM/DD or /Date(ms)/ as an ISO calendar date in the county's zone. @param {unknown} value */
export function gridDate(value) {
  const text = String(value ?? '')
  const plain = /^(\d{4})[/-](\d{2})[/-](\d{2})/.exec(text)
  if (plain) return `${plain[1]}-${plain[2]}-${plain[3]}`
  const epoch = /^\/Date\((-?\d+)\)\/$/.exec(text)
  if (!epoch) return null
  return zoneDate(Number(epoch[1]))
}

/** @param {string} type @param {string} instrument */
function detailUrl(type, instrument) {
  return root + '/Details/GetDocumentByInstrumentNumber/' + type + '/' + instrument
}

/** @param {AcclaimRecord} item @param {string} capturedAt */
function indexRow(item, capturedAt) {
  const instrumentNumber = String(item.InstrumentNumber ?? '').trim()
  if (!/^\d+$/.test(instrumentNumber)) throw new Error('Invalid Acclaim instrument')
  const recordDate = gridDate(item.RecordDate)
  if (!recordDate) throw new Error('Invalid Acclaim record date')
  const [book, page] = String(item.BookPage ?? '').split('/')
  const amount = String(item.Consideration ?? '').replace(/[$,\s]/g, '')
  const type = item.BookType || bookType
  return {
    schemaVersion: 'elephant.mortgage-index.v1',
    state,
    county,
    instrumentNumber,
    requestIdentifier: `${county}-or:${instrumentNumber}`,
    request_identifier: `${county}-or:${instrumentNumber}`,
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
      detailUrl: detailUrl(type, instrumentNumber),
      capturedAt,
    },
  }
}

/** @param {CliListInput & {tools: CliBrowserTools}} input */
export async function list({ from, to, params, tools }) {
  const docTypes = params?.docTypes
  const codes = docTypes?.length ? docTypes : Object.keys(typeIds)
  const ids = codes.map((code) => {
    if (!Object.hasOwn(typeIds, code)) throw new Error('Unknown San Diego document type')
    return typeIds[code]
  })
  // The operator accepts the disclaimer in the browser; the handler only checks approval.
  if (params?.disclaimerApproved !== true) throw new Error(approvalRequired)
  return search(browserPage(tools), { from, to }, ids)
}

/** @param {CliPage} page @param {{from:string;to:string}} window @param {number[]} ids */
async function search(page, window, ids) {
  const form = formBody({
    DocTypes: ids.join(','),
    DocTypesDisplay_input: '',
    DocTypesDisplay: '',
    DateRangeList: ' ',
    RecordDateFrom: usDate(window.from),
    RecordDateTo: usDate(window.to),
    'X-Requested-With': 'XMLHttpRequest',
  })
  const html = (await post(page, searchUrl, form)).body.toString()
  const incomplete = { rows: [], portalTotal: null, truncated: true }
  if (/exceeded the maximum limit/i.test(html)) return incomplete
  const body = 'page=1&pageSize=5000&sort=&group=&filter='
  /** @type {{data?:unknown;Data?:unknown;total?:unknown;Total?:unknown}} */
  const grid = JSON.parse((await post(page, gridUrl, body)).body.toString())
  const data = grid.Data ?? grid.data
  if (!Array.isArray(data)) throw new Error('Invalid Acclaim grid')
  const rawTotal = grid.Total ?? grid.total
  const portalTotal = rawTotal == null ? null : Number(rawTotal)
  if (portalTotal !== null && !Number.isSafeInteger(portalTotal))
    throw new Error('Invalid Acclaim total')
  const capturedAt = new Date().toISOString()
  const rows = data.map((item) => indexRow(item, capturedAt))
  // An over-limit request may leave the previous search in the session.
  if (rows.some((row) => row.recordDate < window.from || row.recordDate > window.to))
    return incomplete
  // A grid without a readable total is never reported complete.
  if (portalTotal === null || rows.length !== portalTotal)
    return { ...incomplete, portalTotal, rows }
  return { rows, portalTotal, truncated: false }
}

/**
 * Saves the document PDF as the capture "document". Throws on any failure: "missing: ..." when
 * the portal says the document is gone, a message naming the operator when the site needs a
 * person, anything else is worth retrying.
 * @param {CliFetchInput<{instrumentNumber:string;bookType?:string|null}> & {tools: CliBrowserTools}} input
 */
export async function fetch({ input: row, params, tools }) {
  if (params?.disclaimerApproved !== true) throw new Error(approvalRequired)
  if (!tools.capture) throw new Error('fetch needs the CLI capture tools')
  const instrument = String(row.instrumentNumber)
  if (!/^\d+$/.test(instrument)) throw new Error('missing: Invalid Acclaim instrument')
  const page = browserPage(tools)
  const sourceUrl = detailUrl(row.bookType || bookType, instrument)
  let pdf
  try {
    pdf = await download(tools, page, sourceUrl, instrument)
  } catch (error) {
    if (error instanceof Error && /operator/i.test(error.message)) throw error
    if (
      error instanceof Error &&
      'status' in error &&
      (error.status === 404 || error.status === 410)
    ) {
      throw new Error(`missing: Acclaim document HTTP ${error.status}`)
    }
    throw new Error('Acclaim document request failed', { cause: error })
  }
  if (pdf.body.subarray(0, 5).toString() !== '%PDF-') throw new Error('Expected an Acclaim PDF')
  await tools.capture.save('document', pdf)
}

/** @param {CliBrowserTools} tools @param {CliPage} page @param {string} sourceUrl @param {string} instrument */
async function download(tools, page, sourceUrl, instrument) {
  /** @param {string} url */
  const get = async (url) => check(await page.fetch(url))
  // The detail URL answers with a redirect, which page.fetch refuses; a navigation follows it.
  const landing = await page.goto(sourceUrl)
  if (!landing) throw new Error('No Acclaim detail page')
  check(landing)
  const html = (await get(root + '/details/JumpToInstrumentNumber/2/' + instrument)).body
  const $ = tools.cheerio.load(html.toString())
  const token = $('#hdnTransactionItemId').val()
  if (typeof token !== 'string' || !token || $('#hdnInstrumentNumber').val() !== instrument) {
    throw new Error('Stale or missing Acclaim detail')
  }
  const id = encodeURIComponent(token)
  await get(root + '/Image/StartImageRetrieval/' + id + '/0')
  return get(root + '/Image/DocumentPdfAllPages/' + id)
}
