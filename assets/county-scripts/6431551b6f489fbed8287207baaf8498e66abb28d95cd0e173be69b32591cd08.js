/** @import {CliListInput, CliBrowserTools} from '../../../types.js' */
// An elephant-cli `prepare` workflow (CLI 2.6.0+) that needs an attached browser (--cdp-url).
// Sacramento County Clerk/Recorder on Avenu Clearview. An F5 bot script guards the site, and the
// Angular app adds session key headers to every search call. So this runs only in the operator's
// own Chrome (operatorBrowser: true): each search goes through the page's own $http via
// page.evaluate. The operator accepts the plain no-liability disclaimer in that browser.
// One search per filing code. A window is complete only when, for every code, the rows read
// equal that code's ResultCount and every row's date is inside the window.
const root = 'https://recordersdocumentindex.saccounty.gov'
/** @type {Record<string,string>} */
const filingCodes = { 'DEED OF TRUST': '230', 'CONSTRUCTION DEED OF TRUST': '229', MORTGAGE: '236' }
const pageSize = 500
const challenge = /g-recaptcha|h-captcha|cf-turnstile|verify you are human|access denied/i

// Every key the page itself sends, in its order. Only a few carry values.
const keys =
  'APN Acres AddressLineOne AddressLineTwo AreaCode Block BookNo BookType Building BuildingHigh BuildingLow ChildDocumentGlobalID City CityArea CityPhase CityVillageCode Code CornerLetter CornerNumber CountryCode County CountyCode Division DocNumberFrom DocNumberTo DocumentClass EventDateFrom EventDateTo FilingCode FilingCodeGroupID FilingCodeRefiners FirstName FirstQtrSect FrameNumberFrom FrameNumberThrough GarageHigh GarageLow GovernmentUnit HighLot Info IsBasicSearch IsExactMatch LastName LegalDescription LotTract LotType LowLot MaxRecordedDate MiddleName MinRecordedDate Name NameRefiners NameTypeID NotInSidwellFl NumAcres OneHalfCode PageNo PageNumberFrom PageNumberThrough ParentDocumentGlobalID PartOneCode PartTwoCode Pin PlatName PrimaryFirstName PrimaryLastName PrimaryMiddleName ProfileID PropertyID PropertyPhase PropertyUnit Range RangeDirection RefinementTokens RollNumber RollType Rows SearchText SecDocNumberFrom SecDocNumberTo SecondQtrSect SecondaryFirstName SecondaryLastName SecondaryMiddleName Section SectionHalf SectionLot SectionQuarters SheetNumberFrom SheetNumberThrough SortFields SortOrders SplitUnit StartRow State Suffix TertiaryFirstName TertiaryLastName TertiaryMiddleName ThirdQtrSect TownCode TownDirection TownhomeID Township UnderPin YearRefiners ZipCode ZipCodeFour'.split(
    ' ',
  )

/** @typedef {{ID:string|number;PrimaryDocNumber:string|number;DocumentDate:string;BookNumber?:string;BookType?:string;NumberOfPages?:string|number;FilingCode?:string;Names?:string}} ClearviewRow */

/** @param {string} iso */
function usDate(iso) {
  const [year, month, day] = iso.split('-')
  return [month, day, year].join('/')
}

/** @param {string} code @param {{from:string;to:string}} window @param {number} startRow */
export function searchUrl(code, window, startRow) {
  /** @type {Record<string,string>} */
  const set = {
    DocumentClass: 'OfficialRecords',
    FilingCode: code,
    IsBasicSearch: 'false',
    MaxRecordedDate: usDate(window.to),
    MinRecordedDate: usDate(window.from),
    NameTypeID: '0',
    ProfileID: 'Public',
    Rows: String(pageSize),
    StartRow: String(startRow),
  }
  // Encoded as URLSearchParams would; the CLI's engine has none.
  /** @param {string} s */
  const encode = (s) =>
    encodeURIComponent(s)
      .replace(/%20/g, '+')
      .replace(/[!'()~]/g, (c) => '%' + c.charCodeAt(0).toString(16).toUpperCase())
  const query = keys.map((key) => encode(key) + '=' + encode(set[key] ?? '')).join('&')
  return root + '/SearchService/api/Search/GetSearchResults?' + query
}

// Runs in the page: the app's own $http adds the session key headers.
const get = `async (url) => {
  const text = document.body ? document.body.innerText : ''
  if (${challenge}.test(text)) return { hold: true }
  let http
  for (let i = 0; i < 60 && !http; i++) {
    try {
      http = angular.element(document.body).injector().get('$http')
    } catch {
      await new Promise((r) => setTimeout(r, 500))
    }
  }
  if (!http) return { error: 'Clearview app did not load' }
  try {
    const res = await http.get(url)
    return { data: res.data }
  } catch (e) {
    return { error: 'Clearview HTTP ' + (e && e.status) }
  }
}`

// The node pauses the site for a person when an error names the operator.
/** @returns {never} */
function hold() {
  throw new Error('Needs operator review: Sacramento Clearview shows a challenge')
}

/** @param {string} names e.g. "(R) DOE JANE<br/>(E) LENDER INC" */
function splitNames(names) {
  const parts = String(names ?? '')
    .split(/<br\s*\/?>/i)
    .map((s) => s.trim())
  /** @param {string} tag */
  const pick = (tag) =>
    parts
      .filter((p) => p.startsWith(`(${tag})`))
      .map((p) => p.slice(3).trim())
      .filter(Boolean)
  return { grantors: pick('R'), grantees: pick('E') }
}

/** @param {ClearviewRow & {filingCodeId:string}} row @param {string} capturedAt */
function indexRow(row, capturedAt) {
  const d = /^(\d{1,2})\/(\d{1,2})\/(\d{4})$/.exec(String(row.DocumentDate ?? ''))
  const instrumentNumber = String(row.PrimaryDocNumber ?? '').trim()
  if (!d || !instrumentNumber) throw new Error('Invalid Clearview row')
  const allCodes = String(row.FilingCode ?? '')
    .split(/<br\s*\/?>/i)
    .map((s) => s.trim())
    .filter(Boolean)
  return {
    schemaVersion: 'elephant.mortgage-index.v1',
    state: 'CA',
    county: 'sacramento-ca',
    instrumentNumber,
    requestIdentifier: `sacramento-ca-or:${instrumentNumber}`,
    request_identifier: `sacramento-ca-or:${instrumentNumber}`,
    recordDate: `${d[3]}-${d[1].padStart(2, '0')}-${d[2].padStart(2, '0')}`,
    book: row.BookNumber || null,
    page: null,
    bookType: row.BookType || null,
    pageCount: Number(row.NumberOfPages) || null,
    docType: allCodes[0] ?? null,
    ...splitNames(row.Names ?? ''),
    legalDescriptions: [],
    consideration: null,
    source: {
      vendor: 'avenu-clearview',
      internalId: String(row.ID),
      filingCodeId: row.filingCodeId,
      allFilingCodes: allCodes,
      firstPartiesOnly: true,
      capturedAt,
    },
  }
}

/** @param {CliListInput} input */
export async function list({ from, to, params, tools: cli }) {
  const window = { from, to }
  const docTypes = params?.docTypes
  const wanted = docTypes?.length ? docTypes : Object.keys(filingCodes)
  if (wanted.some((code) => !Object.hasOwn(filingCodes, code)))
    throw new Error('Unknown Sacramento document type')
  const { page } = /** @type {CliBrowserTools} */ (cli)
  if (!page) throw new Error('Sacramento needs a browser: pass --cdp-url')
  const landing = await page.goto(root + '/')
  if (landing?.status !== 200 || challenge.test(await page.content())) return hold()
  const incomplete = { rows: [], portalTotal: null, truncated: true }
  /** @type {Map<string, ClearviewRow & {filingCodeId:string}>} */
  const byId = new Map()
  let expected = 0
  for (const name of wanted) {
    const code = filingCodes[name]
    /** @type {number|null} */
    let count = null
    let read = 0
    for (let start = 0; count === null || start < count; start += pageSize) {
      const reply =
        /** @type {{hold?:boolean;error?:string;data?:{ResultCount?:unknown;SearchResults?:ClearviewRow[]}}} */ (
          await page.evaluate(get, searchUrl(code, window, start))
        )
      if (reply?.hold) return hold()
      if (!reply || reply.error) throw new Error(reply?.error ?? 'Clearview search failed')
      count = Number(reply.data?.ResultCount)
      if (!Number.isSafeInteger(count)) return incomplete
      // No matches: the site sends ResultCount 0 and leaves the list out.
      if (count === 0) break
      const results = reply.data?.SearchResults
      if (!Array.isArray(results)) return incomplete
      if (!results.length) break
      read += results.length
      for (const row of results) byId.set(String(row.ID), { ...row, filingCodeId: code })
    }
    if (read !== count) return incomplete
    expected += count
  }
  const capturedAt = new Date().toISOString()
  const rows = [...byId.values()].map((row) => indexRow(row, capturedAt))
  if (rows.some((row) => row.recordDate < window.from || row.recordDate > window.to))
    return incomplete
  // One document can carry two searched codes; it is counted once.
  if (rows.length > expected) return incomplete
  return { rows, portalTotal: expected, truncated: false }
}

/** Sacramento shows no document images online; the row stays pending. */
export async function fetch() {
  throw new Error('Sacramento has no online document images')
}
