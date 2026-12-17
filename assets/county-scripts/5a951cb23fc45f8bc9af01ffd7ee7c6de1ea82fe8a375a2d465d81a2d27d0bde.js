// @ts-nocheck -- moved untyped from elephant-xyz/Counties-trasform-scripts; types to come
// City of San Antonio BuildSA (Accela Citizen Access, aca-prod.accela.com/COSA): prepare workflow for
// Elephant CLI 2 (`prepare list` / `prepare fetch`, data group "Property Improvement"). HTTP only.
//
// BuildSA's record search is an ASP.NET form on Cap/CapHome.aspx. One export is three requests in one
// cookie session: GET the form, POST the search (date window in txtGSStartDate/txtGSEndDate, sent with
// Referer and Origin or the portal refuses it as cross-site), POST the grid's export button, then GET
// Export2CSV.ashx, which returns the result as CSV ("Download results" in the browser).
//
// One record is one permit: a Property Improvement group holds one property_improvement and its one
// address. The portal has no per-permit CSV (a search that matches one record redirects to its detail
// page), so `fetch` exports the permit's own day and saves that CSV; the transform handler reads the row
// whose Record Number is the record's request_identifier, and `fetch` checks the row is there.
//
//   list  -> one row per in-scope permit filed in [from, to]: { request_identifier, module, date, ... }
//   fetch -> capture `permits`: the module's export for the permit's date (text/csv)
//
// params (all optional): { "modules": ["Building"] }

const HOST = 'https://aca-prod.accela.com'
const ROOT = `${HOST}/COSA`
const FORM = 'ctl00$PlaceHolderMain$generalSearchForm$'
const SEARCH = 'ctl00$PlaceHolderMain$btnNewSearch'
const EXPORT = 'ctl00$PlaceHolderMain$dgvPermitList$gdvPermitList$gdvPermitListtop4btnExport'

// The Record Types the transform maps (keys of ../transform/handler.js RECORD_TYPE): other records are
// not listed, as the build left them out.
const TYPES = new Set([
  'Mechanical Permit',
  'Plumbing General Permit',
  'Electrical General Permit',
  'Residential New Building Permit',
  'Plumbing Irrigation Permit',
  'Re-Roof Permit',
  'Solar - Photovoltaic  Permit',
  'Residential Repair Permit',
  'Foundation Repair Permit',
  'LSR Plumbing Permit',
  'Plumbing Gas Permit',
  'Plumbing Sewer Permit',
  'LSR Mechanical Permit',
  'Residential Fence Permit',
  'Electrical TOPS Permit',
  'Plumbing Backflow Permit',
  'Demolition Permit',
  'Home Addition Permit',
  'Swimming Pool or Spa Permit',
  'Minor Commercial Repair Permit',
  'Electrical TML Permit 143013',
  'Annual Maintenance Permit',
  'Covered Patio or Porch Permit',
  'Commercial Communication Equipment Permit',
  'Carport Permit',
  'Electrical Reconnect Permit',
  'Commercial Sitework Permit',
  'Commercial New Building Permit',
  'Accessory Building Permit',
  'Deck Permit',
  'LSR Electrical Permit',
  'Electrical Completion Permit',
  'Manufactured Home Permit',
  'Commercial Fence Permit',
  'Commercial Shade Structure Permit',
  'Plumbing Completion Permit',
  'Commercial Remodel Permit',
  'Residential Accessory and Additions Permit',
  'Commercial Retaining Wall Permit',
  'Mechanical Completion Permit',
  'Residential Accessory Dwelling Permit',
  'Commercial Ice-Teller Machine  Permit',
  'Commercial Shell Permit',
  'Commercial Foundation Permit',
  'Commercial Swimming Pool Permit',
  'Plumbing Medical Gas Permit',
  'Plumbing Reclaim Water Permit',
  'Commercial Addition Permit',
  'Commercial Finish Out Permit',
  'Commercial Drive-Thru/Aisles Permit',
  'Commercial Monument Permit',
  'Plumbing MRFPSS Permit',
  'Commercial Pad Site Permit',
  'Building Move Permit',
  'Residential Foundation Permit',
  'Commercial Street Improvement Permit',
  'Sidewalk-Curb Permit',
  'Fire Alarm Permit',
  'Fire Sprinkler Permit',
  'Fire Underground Fire Line Permit',
  'Fire Fixed Extinguishing System Permit',
  'Fire Standpipes Permit',
  'Fire Gaseous Suppression Ext Permit',
  'Tree Permit',
  'Billboard Demolition',
])
// Records never issued (withdrawn, or still in review or payment), Hansen copies ("123-456") and
// temporary records are not permits; a record without an Address has no place to link to.
const NOT_ISSUED = new Set([
  'Withdrawn',
  'Under Review',
  'Fees Due',
  'Fees Past Due',
  'Additional Info Required',
  'Denied',
  'Void',
  'Renewal In Process',
  '',
])

const clean = (v) => (v == null ? '' : String(v).trim())
const page = (module) =>
  `${ROOT}/Cap/CapHome.aspx?module=${encodeURIComponent(module)}&TabName=${encodeURIComponent(module)}`
const us = (iso) => {
  const m = /^(\d{4})-(\d{2})-(\d{2})$/.exec(clean(iso))
  if (!m) throw Error(`expected a YYYY-MM-DD date, got ${JSON.stringify(iso)}`)
  return `${m[2]}/${m[3]}/${m[1]}`
}
const iso = (mdy) => {
  const m = /^(\d{2})\/(\d{2})\/(\d{4})$/.exec(clean(mdy))
  return m ? `${m[3]}-${m[1]}-${m[2]}` : null
}

function days(from, to) {
  const start = Date.parse(`${from}T00:00:00Z`)
  const end = Date.parse(`${to}T00:00:00Z`)
  if (!(start <= end)) throw Error(`empty date range ${from}..${to}`)
  const out = []
  for (let t = start; t <= end; t += 86400000) out.push(new Date(t).toISOString().slice(0, 10))
  return out
}

// RFC 4180 CSV (quoted fields, "" escapes, line breaks inside quotes) -> objects by header; the export's
// header ends with a comma, so its empty column is dropped.
export function parseCsv(text) {
  const src = String(text).replace(/^﻿/, '')
  const rows = []
  let row = []
  let field = ''
  let quoted = false
  for (let i = 0; i < src.length; i++) {
    const c = src[i]
    if (quoted) {
      if (c !== '"') {
        field += c
        continue
      }
      if (src[i + 1] === '"') {
        field += '"'
        i++
        continue
      }
      quoted = false
      continue
    }
    if (c === '"') {
      quoted = true
      continue
    }
    if (c === ',') {
      row.push(field)
      field = ''
      continue
    }
    if (c === '\r') continue
    if (c !== '\n') {
      field += c
      continue
    }
    row.push(field)
    rows.push(row)
    row = []
    field = ''
  }
  if (field !== '' || row.length) {
    row.push(field)
    rows.push(row)
  }
  const [head = [], ...body] = rows.filter((r) => r.some((v) => v !== ''))
  return body.map((r) =>
    Object.fromEntries(head.map((k, i) => [clean(k), r[i] ?? '']).filter(([k]) => k)),
  )
}

// The successful-postback fields of an ASP.NET form, as a browser would send them.
function fields(tools, html) {
  const $ = tools.cheerio.load(html)
  const out = {}
  $('#aspnetForm input[name]').each((_, el) => {
    const type = clean($(el).attr('type')).toLowerCase() || 'text'
    if (['submit', 'button', 'image', 'file', 'reset'].includes(type)) return
    if ((type === 'checkbox' || type === 'radio') && $(el).attr('checked') == null) return
    out[$(el).attr('name')] = $(el).attr('value') ?? ''
  })
  $('#aspnetForm select[name]').each((_, el) => {
    const chosen = $(el).find('option[selected]').first()
    const option = chosen.length ? chosen : $(el).find('option').first()
    out[$(el).attr('name')] = option.length ? (option.attr('value') ?? option.text()) : ''
  })
  return out
}

const encode = (form) =>
  Object.entries(form)
    .map(([k, v]) => `${encodeURIComponent(k)}=${encodeURIComponent(v)}`)
    .join('&')

async function postback(tools, url, form) {
  const response = await tools.http.request({
    url,
    method: 'POST',
    headers: { 'content-type': 'application/x-www-form-urlencoded', referer: url, origin: HOST },
    body: encode(form),
  })
  if (response.status !== 200) throw Error(`BuildSA postback answered HTTP ${response.status}`)
  const html = response.text()
  if (/An error has occurred/i.test(html) && !/top4btnExport/.test(html)) {
    const text = tools.cheerio.load(html)('body').text().replace(/\s+/g, ' ')
    throw Error(
      `BuildSA refused the search: ${(/An error has occurred[^.]*\.[^.]*\./.exec(text) || [text.slice(0, 200)])[0]}`,
    )
  }
  return html
}

// The export of one module and date window: { response, rows } (response null when nothing matched).
async function exportWindow(tools, module, start, end) {
  const url = page(module)
  const home = await tools.http.get(url)
  if (home.status !== 200) throw Error(`BuildSA search page answered HTTP ${home.status}`)
  const form = fields(tools, home.text())
  if (!(`${FORM}txtGSStartDate` in form))
    throw Error('BuildSA search page has no date search (blocked or changed)')
  const found = await postback(tools, url, {
    ...form,
    [`${FORM}txtGSStartDate`]: us(start),
    [`${FORM}txtGSEndDate`]: us(end),
    __EVENTTARGET: SEARCH,
    __EVENTARGUMENT: '',
  })
  if (/No records found|returned no results/i.test(found) && !/top4btnExport/.test(found))
    return { response: null, rows: [] }
  if (!/top4btnExport/.test(found))
    throw Error(`BuildSA search ${module} ${start}..${end} gave no result list`)
  await postback(tools, url, {
    ...fields(tools, found),
    __EVENTTARGET: EXPORT,
    __EVENTARGUMENT: '',
  })
  const response = await tools.http.get(`${ROOT}/Export2CSV.ashx?flag=0`)
  const type = clean(response.headers['content-type'] || response.headers['Content-Type'])
  if (response.status !== 200 || !/csv/i.test(type))
    throw Error(`BuildSA export answered HTTP ${response.status} (${type})`)
  return { response, rows: parseCsv(response.text()) }
}

const inScope = (row) => {
  const number = clean(row['Record Number'])
  return (
    TYPES.has(clean(row['Record Type'])) &&
    !NOT_ISSUED.has(clean(row.Status)) &&
    !/^\d+-\d+$/.test(number) &&
    !number.includes('TMP') &&
    iso(row.Date) != null &&
    clean(row.Address) !== ''
  )
}

export async function list({ from, to, params, tools }) {
  const modules = (params && params.modules) || ['Building']
  const rows = []
  const seen = new Set()
  let total = 0
  for (const module of modules) {
    for (const day of days(from, to)) {
      const { rows: found } = await exportWindow(tools, module, day, day)
      total += found.length
      const kept = found.filter(inScope)
      tools.logger.info(`${module} ${day}: ${found.length} records, ${kept.length} in scope`)
      for (const row of kept) {
        const id = clean(row['Record Number'])
        if (seen.has(id)) continue
        seen.add(id)
        rows.push({
          request_identifier: id,
          module,
          date: iso(row.Date),
          record_type: clean(row['Record Type']),
          status: clean(row.Status),
          address: clean(row.Address),
        })
      }
    }
  }
  return { rows, portal_total: total, listed_count: total, truncated: false, gaps: [] }
}

export async function fetch({ input, tools }) {
  const id = clean(input.request_identifier)
  if (!id) throw Error('the record needs a request_identifier (a BuildSA Record Number)')
  const module = clean(input.module) || 'Building'
  const day = clean(input.date)
  const { response, rows } = await exportWindow(tools, module, day, day)
  if (!response || !rows.some((row) => clean(row['Record Number']) === id)) {
    throw Error(`${id} is not in the BuildSA ${module} export of ${day}`)
  }
  await tools.capture.save('permits', response)
}
