/** @import {Tools, ListInput, CliListInput} from '../../../types.js' */
// An elephant-cli `prepare` workflow (CLI 2.5.0+). Only `list` is implemented so far.
// Osceola County Clerk Official Records on BrowserView (NewVision). Anonymous JSON search,
// no field encryption, no CAPTCHA. The search returns one row per party; rows are grouped by
// doc_id into one record per document.
const root = 'https://officialrecords.osceolaclerk.org/BrowserView'
const codes = ['MTG', 'MTG1', 'MTG2', 'MTG3']

/** @typedef {{doc_id?:string|number;file_num?:string|number;rec_date?:string;book?:string|number;page?:string|number;doc_type?:string;doc_status?:string;party_code?:string;party_name?:string;legal_1?:string;_total_rows?:string|number}} PartyRow */

/** @param {Tools} tools @param {import('../../../types.js').RequestSpec} spec */
async function json(tools, spec) {
  const { status, body } = await tools.http.request({
    ...spec,
    headers: { accept: 'application/json', ...spec.headers },
  })
  const text = body.toString()
  if (/g-recaptcha|h-captcha|cf-turnstile|verify you are human/i.test(text))
    throw new Error('BrowserView requires operator intervention')
  if (status !== 200) throw Object.assign(new Error(`BrowserView HTTP ${status}`), { status })
  return JSON.parse(text)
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
    county: 'osceola-fl',
    instrumentNumber,
    requestIdentifier: `osceola-fl-or:${instrumentNumber}`,
    request_identifier: `osceola-fl-or:${instrumentNumber}`,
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

/** @param {unknown} partyRows @param {ListInput['window']} window @param {string[]} wanted */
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
  const tools = /** @type {Tools} */ (/** @type {unknown} */ (cli))
  const window = { from, to }
  const docTypes = params?.docTypes
  const wanted = docTypes?.length ? docTypes : codes
  if (wanted.some((code) => !codes.includes(code))) throw new Error('Unknown Osceola document type')
  const info = await json(tools, { url: root + '/api/search/clientinfo' })
  if (Number(info?.encryptData) === 1 || info?.encryptData === true)
    throw new Error('Osceola now encrypts search fields; review the handler')
  const partyRows = await json(tools, {
    url: root + '/api/search',
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      DocTypes: wanted.join(','),
      FromDate: compact(window.from),
      ToDate: compact(window.to),
      MaxRows: 0,
      RowsPerPage: 0,
      StartRow: 0,
    }),
  })
  return groupRows(partyRows, window, wanted)
}

export async function fetch() {
  throw new Error('Osceola document retrieval is not implemented yet')
}
