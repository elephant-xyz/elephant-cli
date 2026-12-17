/** @import {Context, ListInput, DuvalRecord, Tools, RequestSpec, CliListInput, CliFetchInput, CliTools, CliReply} from '../../../types.js' */
// An elephant-cli `prepare` workflow (CLI 2.5.0+): `list` searches a date range, `fetch`
// downloads one listed record's PDF as the capture "document". Each CLI call is its own
// session, so both accept the disclaimer first.
const root = 'https://or.duvalclerk.com'
/** @type {Record<string,number>} */
const typeIds = { MTG: 110, MTGTF: 114, MTGCU: 111, EMTG: 93, MTGG: 112, MTGND: 155, MTGNI: 113 }
const approvalRequired = 'Duval requires operator approval (params.disclaimerApproved === true)'

/** @param {Context} input */
async function open({ params, tools }) {
  if (params?.disclaimerApproved !== true) throw new Error(approvalRequired)
  if (tools.session.duvalAccepted) return
  await post(tools, '/search/Disclaimer?st=/search/SearchTypeDocType', 'disclaimer=true')
  tools.session.duvalAccepted = true
}

/** @param {Tools} tools @param {string} path @param {string} body */
async function post(tools, path, body) {
  const response = await request(tools, root + path, {
    method: 'POST',
    body,
    headers: {
      'content-type': 'application/x-www-form-urlencoded; charset=UTF-8',
      'x-requested-with': 'XMLHttpRequest',
    },
  })
  return response.toString()
}

/** @param {Tools} tools @param {string} url @param {Omit<RequestSpec,'url'>} [options] */
async function request(tools, url, options) {
  return (await reply(tools, url, options)).body
}

/** @param {Tools} tools @param {string} url @param {Omit<RequestSpec,'url'>} [options] @returns {Promise<CliReply>} */
async function reply(tools, url, options) {
  const response = await tools.http.request({ url, ...options })
  const location = response.headers.location ?? response.headers.Location ?? ''
  const prefix = response.body.subarray(0, 65536).toString()
  if (/disclaimer/i.test(location) || /<form\b[^>]*action=["'][^"']*\/Disclaimer\b/i.test(prefix)) {
    tools.session.duvalAccepted = false
    throw new Error('Acclaim disclaimer session expired')
  }
  if (/g-recaptcha|h-captcha|cf-turnstile|verify you are human/i.test(prefix)) {
    throw new Error('Acclaim requires operator intervention')
  }
  const { status } = response
  if (status !== 200 && !(status === 302 && !url.includes('/DocumentPdfAllPages/'))) {
    throw Object.assign(new Error(`Acclaim HTTP ${status}`), { status })
  }
  return response
}

/** @param {string} iso */
function usDate(iso) {
  const [year, month, day] = iso.split('-')
  return [month, day, year].join('/')
}

/** @param {string} instrument */
function detailUrl(instrument) {
  return root + '/Details/GetDocumentByInstrumentNumber/OR/' + instrument
}

/** @param {DuvalRecord} item @param {string} capturedAt */
function indexRow(item, capturedAt) {
  const instrumentNumber = String(item.InstrumentNumber ?? '').trim()
  if (!/^\d+$/.test(instrumentNumber)) throw new Error('Invalid Acclaim instrument')
  const [book, page] = String(item.BookPage ?? '').split('/')
  const amount = String(item.Consideration ?? '').replace(/[$,\s]/g, '')
  return {
    schemaVersion: 'elephant.mortgage-index.v1',
    state: 'FL',
    county: 'duval',
    instrumentNumber,
    requestIdentifier: `duval-or:${instrumentNumber}`,
    request_identifier: `duval-or:${instrumentNumber}`,
    recordDate: item.RecordDate.slice(0, 10).replaceAll('/', '-'),
    book: book?.trim() || null,
    page: page?.trim() || null,
    bookType: item.BookType ?? null,
    pageCount: Number.isInteger(item.NumberOfPages) ? item.NumberOfPages : null,
    docType: item.DocTypeDescription ?? null,
    grantors: item.DirectName ? [item.DirectName] : [],
    grantees: item.IndirectName ? [item.IndirectName] : [],
    legalDescriptions: item.DocLegalDescription ? [item.DocLegalDescription] : [],
    consideration: /^\d+(\.\d+)?$/.test(amount) ? Number(amount) : null,
    source: {
      vendor: 'acclaim',
      transactionItemId: item.TransactionItemId ?? null,
      detailUrl: detailUrl(instrumentNumber),
      capturedAt,
    },
  }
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

/** A fresh node-style session over the CLI's tools. @param {CliTools} tools @returns {Tools} */
function session(tools) {
  return /** @type {Tools} */ (/** @type {unknown} */ ({ ...tools, session: {} }))
}

/** @param {CliListInput} input */
export async function list({ from, to, params, tools }) {
  return search({ params, tools: session(tools), window: { from, to }, docTypes: params?.docTypes })
}

/** @param {ListInput} input */
async function search({ params, tools, window, docTypes }) {
  const codes = docTypes?.length ? docTypes : Object.keys(typeIds)
  const ids = codes.map((code) => {
    if (!Object.hasOwn(typeIds, code)) throw new Error('Unknown Duval document type')
    return typeIds[code]
  })
  await open({ params, tools })
  const form = formBody({
    DocTypes: ids.join(','),
    DocTypesDisplay_input: '',
    DocTypesDisplay: '',
    DateRangeList: ' ',
    RecordDateFrom: usDate(window.from),
    RecordDateTo: usDate(window.to),
    'X-Requested-With': 'XMLHttpRequest',
  })
  const html = await post(tools, '/search/SearchTypeDocType?Length=6', form)
  const incomplete = { rows: [], portalTotal: null, truncated: true }
  if (/exceeded the maximum limit/i.test(html)) return incomplete
  /** @type {{Data:DuvalRecord[];Total?:number}} */
  const grid = JSON.parse(
    await post(tools, '/Search/GridResults', 'page=1&pageSize=5000&sort=&group=&filter='),
  )
  if (!Array.isArray(grid.Data)) throw new Error('Invalid Acclaim grid')
  const portalTotal = grid.Total == null ? null : Number(grid.Total)
  if (portalTotal !== null && !Number.isSafeInteger(portalTotal))
    throw new Error('Invalid Acclaim total')
  const capturedAt = new Date().toISOString()
  const rows = grid.Data.map((item) => indexRow(item, capturedAt))
  // An over-limit request may leave the previous search in the session.
  if (rows.some((row) => row.recordDate < window.from || row.recordDate > window.to))
    return incomplete
  if (portalTotal !== null && rows.length !== portalTotal)
    return { ...incomplete, portalTotal, rows }
  return { rows, portalTotal, truncated: false }
}

/**
 * Saves the document PDF as the capture "document". Throws on any failure: "missing: ..."
 * when the portal says the document is gone, anything else is worth retrying.
 * @param {CliFetchInput<{instrumentNumber:string}>} input
 */
export async function fetch({ input: row, params, tools: cli }) {
  if (params?.disclaimerApproved !== true) throw new Error(approvalRequired)
  if (!cli.capture) throw new Error('fetch needs the CLI capture tools')
  const instrument = String(row.instrumentNumber)
  if (!/^\d+$/.test(instrument)) throw new Error('missing: Invalid Acclaim instrument')
  const tools = session(cli)
  const sourceUrl = detailUrl(instrument)
  let pdf
  try {
    await open({ params, tools })
    pdf = await download(tools, sourceUrl, instrument)
  } catch (error) {
    if (
      tools.session.duvalAccepted &&
      error instanceof Error &&
      'status' in error &&
      (error.status === 404 || error.status === 410)
    ) {
      throw new Error(`missing: Acclaim document HTTP ${error.status}`)
    }
    throw new Error('Acclaim document request failed', { cause: error })
  }
  if (pdf.body.subarray(0, 5).toString() !== '%PDF-') throw new Error('Expected an Acclaim PDF')
  await cli.capture.save('document', pdf)
}

/** @param {Tools} tools @param {string} sourceUrl @param {string} instrument */
async function download(tools, sourceUrl, instrument) {
  await request(tools, sourceUrl)
  const html = await request(tools, root + '/details/JumpToInstrumentNumber/2/' + instrument)
  const $ = tools.cheerio.load(html.toString())
  const token = $('#hdnTransactionItemId').val()
  if (typeof token !== 'string' || !token || $('#hdnInstrumentNumber').val() !== instrument) {
    throw new Error('Stale or missing Acclaim detail')
  }
  const id = encodeURIComponent(token)
  await request(tools, root + '/Image/StartImageRetrieval/' + id + '/0')
  return reply(tools, root + '/Image/DocumentPdfAllPages/' + id)
}
