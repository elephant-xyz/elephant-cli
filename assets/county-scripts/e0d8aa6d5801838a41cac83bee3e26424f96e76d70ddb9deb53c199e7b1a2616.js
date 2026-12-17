/** @import {CliListInput, CliBrowserTools} from '../../../types.js' */
// An elephant-cli `prepare` workflow (CLI 2.6.0+) that needs an attached browser (--cdp-url).
// Polk County Clerk Official Records on BrowserView. The server resets non-browser connections
// and the page encrypts the search fields itself, so this runs only in the operator's own Chrome
// (operatorBrowser: true) through page.evaluate, using the page's own documentService.Encrypt.
// The answer is the plain party-row list, grouped by doc_id into one record per document.
const root = 'https://apps.polkcountyclerk.net/browserviewor'
const codes = ['MTG', 'MTG ETC', 'MTGNT', 'MTGCU']

/** @typedef {{doc_id?:string|number;file_num?:string|number;rec_date?:string;book?:string|number;page?:string|number;doc_type?:string;doc_status?:string;party_code?:string;party_name?:string;legal_1?:string;_total_rows?:string|number}} PartyRow */

const challenge = /g-recaptcha|h-captcha|cf-turnstile|verify you are human|access denied/i

// Runs in the page. It waits for the Angular app, encrypts the fields as the search button does,
// and posts the search from the operator's session.
const search = `async (arg) => {
  const { url, DocTypes, FromDate, ToDate } = JSON.parse(arg)
  const text = document.body ? document.body.innerText : ''
  if (${challenge}.test(text)) return { hold: true }
  let ds
  for (let i = 0; i < 60 && !ds; i++) {
    try {
      ds = angular.element(document.body).injector().get('documentService')
    } catch {
      await new Promise((r) => setTimeout(r, 500))
    }
  }
  if (!ds) return { status: 0, text: 'BrowserView app did not load' }
  const r = await fetch(url, {
    method: 'POST',
    credentials: 'include',
    headers: { accept: 'application/json', 'content-type': 'application/json;charset=UTF-8' },
    body: JSON.stringify({
      Party: '',
      DocTypes: ds.Encrypt(DocTypes),
      FromDate: ds.Encrypt(FromDate),
      ToDate: ds.Encrypt(ToDate),
      MaxRows: 0,
      RowsPerPage: 0,
      StartRow: 0,
    }),
  })
  return { status: r.status, text: await r.text() }
}`

// The node pauses the site for a person when an error names the operator.
/** @returns {never} */
function hold() {
  throw new Error('Needs operator review: Polk BrowserView shows a challenge')
}

/** @param {string} iso */
const compact = (iso) => iso.replaceAll('-', '')

/** @param {PartyRow[]} rows @param {string} capturedAt */
export function documentRow(rows, capturedAt) {
  const first = rows[0]
  /** @param {string} code */
  const names = (code) => [
    ...new Set(
      rows
        .filter((r) => r.party_code === code)
        .map((r) => String(r.party_name ?? '').trim())
        .filter(Boolean),
    ),
  ]
  const instrumentNumber = String(first.file_num ?? '').trim()
  if (!instrumentNumber) throw new Error('BrowserView row without an instrument number')
  return {
    schemaVersion: 'elephant.mortgage-index.v1',
    state: 'FL',
    county: 'polk-fl',
    instrumentNumber,
    requestIdentifier: `polk-fl-or:${instrumentNumber}`,
    request_identifier: `polk-fl-or:${instrumentNumber}`,
    recordDate: String(first.rec_date).slice(0, 10),
    book: first.book == null ? null : String(first.book),
    page: first.page == null ? null : String(first.page),
    bookType: null,
    pageCount: null,
    docType: first.doc_type ?? null,
    grantors: names('D'),
    grantees: names('R'),
    legalDescriptions: [
      ...new Set(rows.map((r) => String(r.legal_1 ?? '').trim()).filter(Boolean)),
    ],
    consideration: null,
    source: {
      vendor: 'browserview',
      docId: first.doc_id ?? null,
      docStatus: first.doc_status ?? null,
      capturedAt,
    },
  }
}

/** @param {unknown} partyRows @param {{from:string;to:string}} window @param {string[]} wanted */
export function groupRows(partyRows, window, wanted) {
  const incomplete = { rows: [], portalTotal: null, truncated: true }
  if (!Array.isArray(partyRows)) return incomplete
  if (!partyRows.length) return { rows: [], portalTotal: 0, truncated: false }
  const total = Number(partyRows[0]._total_rows)
  // _total_rows counts party rows. Every one must be here, or the window is incomplete.
  if (!Number.isSafeInteger(total) || partyRows.length < total) return incomplete
  /** @type {Map<unknown, PartyRow[]>} */
  const byDoc = new Map()
  for (const row of /** @type {PartyRow[]} */ (partyRows)) {
    const day = String(row.rec_date ?? '').slice(0, 10)
    if (day < window.from || day > window.to || !wanted.includes(String(row.doc_type)))
      return incomplete
    byDoc.set(row.doc_id, [...(byDoc.get(row.doc_id) ?? []), row])
  }
  const capturedAt = new Date().toISOString()
  const rows = [...byDoc.values()].map((list) => documentRow(list, capturedAt))
  return { rows, portalTotal: rows.length, truncated: false }
}

/** @param {CliListInput} input */
export async function list({ from, to, params, tools: cli }) {
  const window = { from, to }
  const docTypes = params?.docTypes
  const wanted = docTypes?.length ? docTypes : codes
  if (wanted.some((code) => !codes.includes(code))) throw new Error('Unknown Polk document type')
  const { page } = /** @type {CliBrowserTools} */ (cli)
  if (!page) throw new Error('Polk needs a browser: pass --cdp-url')
  const landing = await page.goto(root + '/')
  if (landing?.status !== 200 || challenge.test(await page.content())) return hold()
  const arg = {
    url: root + '/api/search',
    DocTypes: wanted.join(','),
    FromDate: compact(window.from),
    ToDate: compact(window.to),
  }
  const reply = /** @type {{hold?:boolean;status?:number;text?:string}} */ (
    await page.evaluate(search, JSON.stringify(arg))
  )
  if (reply?.hold || challenge.test(reply?.text ?? '')) return hold()
  if (reply?.status !== 200) throw new Error(`BrowserView HTTP ${reply?.status}`)
  return groupRows(JSON.parse(reply.text ?? ''), window, wanted)
}

/** Document retrieval is not built yet; the row stays pending. */
export async function fetch() {
  throw new Error('Polk document retrieval is not implemented yet')
}
