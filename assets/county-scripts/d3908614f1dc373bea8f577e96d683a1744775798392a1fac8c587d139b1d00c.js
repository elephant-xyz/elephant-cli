/** @import {MaricopaRecord, CliListInput, CliFetchInput, CliBrowserTools, CliPage, CliTools} from '../../../types.js' */
// An elephant-cli `prepare` workflow (CLI 2.6.0+): `list` pages through the recorder's public
// API over plain HTTP, `fetch` downloads one listed deed of trust's unofficial PDF as the capture
// "document" in an attached browser (--cdp-url).
const api = 'https://publicapi.recorder.maricopa.gov/documents/'
const challenge = /g-recaptcha|h-captcha|cf-turnstile|verify you are human/i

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

/** @param {MaricopaRecord} item @param {string} capturedAt */
function indexRow(item, capturedAt) {
  const match = /^(\d{1,2})-(\d{1,2})-(\d{4})$/.exec(item.recordingDate)
  if (!match || !item.recordingNumber) throw new Error('Invalid Maricopa record')
  const [, month, day, year] = match
  const instrumentNumber = String(item.recordingNumber) + (item.recordingSuffix ?? '')
  return {
    schemaVersion: 'elephant.mortgage-index.v1',
    state: 'AZ',
    county: 'maricopa',
    instrumentNumber,
    requestIdentifier: `maricopa-or:${instrumentNumber}`,
    request_identifier: `maricopa-or:${instrumentNumber}`,
    recordDate: [year, month.padStart(2, '0'), day.padStart(2, '0')].join('-'),
    book: item.docketBook ? String(item.docketBook) : null,
    page: item.pageMap ? String(item.pageMap) : null,
    docTypeCode: 'DT',
    docType: item.documentCode ?? null,
    names: [],
    grantors: [],
    grantees: [],
    legalDescriptions: [],
    source: {
      vendor: 'maricopa-recorder-api',
      detailUrl: api + encodeURIComponent(item.recordingNumber),
      namesFetched: false,
      capturedAt,
    },
  }
}

/** @param {CliTools} tools @param {{from:string;to:string}} window @param {number} pageNumber @param {number} pageSize */
async function search(tools, window, pageNumber, pageSize) {
  const query = formBody({
    documentCode: 'DT',
    beginDate: window.from,
    endDate: window.to,
    pageNumber: String(pageNumber),
    pageSize: String(pageSize),
  })
  const { status, body } = await tools.http.request({
    url: api + 'search?' + query,
    headers: { accept: 'application/json' },
  })
  if (status === 500) return null
  if (status !== 200) throw new Error(`Maricopa search HTTP ${status}`)
  /** @type {{searchResults:MaricopaRecord[]}} */
  const { searchResults } = JSON.parse(body.toString())
  if (!Array.isArray(searchResults)) throw new Error('Invalid Maricopa search results')
  return searchResults
}

/** @param {CliListInput} input */
export async function list({ from, to, params, tools }) {
  const window = { from, to }
  if (params?.docTypes?.some((code) => code !== 'DT')) throw new Error('Maricopa requires DT')
  const size = params?.pageSize ?? 50
  if (!Number.isInteger(size) || size < 1 || size > 200)
    throw new Error('Invalid Maricopa pageSize')
  const rows = []
  const gaps = []
  const seenPages = new Set()
  let consecutiveFailures = 0
  const capturedAt = new Date().toISOString()
  // totalResults is unreliable. Keep paging until the recorder returns a short page.
  for (let n = 1; ; n++) {
    const page = await search(tools, window, n, size)
    if (page) {
      consecutiveFailures = 0
      const batch = page.map((item) => indexRow(item, capturedAt))
      const key = JSON.stringify(batch.map((row) => row.instrumentNumber))
      if (seenPages.has(key)) throw new Error('Maricopa returned a repeated page')
      seenPages.add(key)
      rows.push(...batch)
      if (page.length < size) break
      continue
    }
    // A single bad record can break its whole page. Probe just that range.
    for (let position = (n - 1) * size + 1; position <= n * size; position++) {
      const single = await search(tools, window, position, 1)
      if (!single) {
        if (++consecutiveFailures >= 3)
          throw new Error('Maricopa returned HTTP 500 at three consecutive positions')
        gaps.push(`Maricopa DT position ${position} returned HTTP 500`)
      } else if (!single.length) {
        return { rows, portalTotal: null, truncated: false, gaps }
      } else {
        consecutiveFailures = 0
        rows.push(indexRow(single[0], capturedAt))
      }
    }
  }
  return { rows, portalTotal: null, truncated: false, gaps }
}

const legacy = 'https://legacy.recorder.maricopa.gov/recdocdata/'
const pdfFrom = '/recdocdata/unofficialpdfdocs.aspx'
const pdfDirectory = '/UnOfficialDocs/pdf/'

/** @param {string} instrumentNumber */
export function pdfUrl(instrumentNumber) {
  const query = formBody({
    rec: instrumentNumber,
    suf: '',
    pg: '1',
    isAffidavit: 'false',
    cls: 'RecorderDocuments',
  })
  return legacy + 'unofficialpdfdocs.aspx?' + query
}

// Runs in the page. The viewer can answer with a redirect to the generated PDF, and the CLI's
// page.fetch refuses redirects. So this asks once with the browser's own fetch, which follows
// it, notes where it ended and drops the body unread.
/** @param {string} url */
async function locate(url) {
  const controller = new AbortController()
  const res = await globalThis.fetch(url, { credentials: 'same-origin', signal: controller.signal })
  controller.abort()
  return { status: res.status, url: res.url, redirected: res.redirected }
}

/**
 * The URL to download with page.fetch: the viewer itself when it answered directly, or the PDF it
 * redirected to, which must be a plain same-origin file in the PDF directory (the node's rule).
 * @param {string} sourceUrl @param {{url?:unknown;redirected?:unknown}} probe
 */
export function pdfTarget(sourceUrl, probe) {
  if (!probe?.redirected) return sourceUrl
  const source = new URL(sourceUrl)
  const target = new URL(String(probe.url ?? ''), source)
  if (
    source.pathname !== pdfFrom ||
    target.origin !== source.origin ||
    !target.pathname.startsWith(pdfDirectory) ||
    !/^[\w.-]+\.pdf$/i.test(target.pathname.slice(pdfDirectory.length)) ||
    target.search ||
    target.hash
  )
    throw new Error('Recorder redirect blocked')
  return target.href
}

/** @param {CliPage} page @param {string} sourceUrl */
async function download(page, sourceUrl) {
  const landing = await page.goto(legacy)
  if (landing?.status !== 200) throw new Error('Recorder landing page unavailable')
  if (challenge.test(await page.content())) {
    throw Object.assign(new Error('Needs operator review: Maricopa recorder shows a challenge'), {
      operator: true,
    })
  }
  const probe = /** @type {{url?:unknown;redirected?:unknown}} */ (
    await page.evaluate(locate, sourceUrl)
  )
  return page.fetch(pdfTarget(sourceUrl, probe))
}

/**
 * Saves the unofficial PDF as the capture "document". Throws on any failure: "missing: ..." when
 * the recorder says the PDF is gone, anything else is worth retrying.
 * @param {CliFetchInput<{instrumentNumber:string}>} input
 */
export async function fetch({ input: row, tools: cli }) {
  const tools = /** @type {CliBrowserTools} */ (cli)
  if (!tools.capture) throw new Error('fetch needs the CLI capture tools')
  if (!tools.page) throw new Error('Maricopa needs a browser: pass --cdp-url')
  const instrument = String(row?.instrumentNumber ?? '')
  if (!instrument) throw new Error('missing: Maricopa row without an instrument number')
  let response
  try {
    response = await download(tools.page, pdfUrl(instrument))
  } catch (error) {
    if (error instanceof Error && 'operator' in error) throw error
    throw new Error('Recorder browser request failed', { cause: error })
  }
  const { status, body } = response
  if (status === 404 || status === 410) throw new Error(`missing: Recorder PDF HTTP ${status}`)
  if (status !== 200 || body.subarray(0, 5).toString() !== '%PDF-') {
    throw new Error(`Expected recorder PDF, got HTTP ${status}`)
  }
  await tools.capture.save('document', response)
}
