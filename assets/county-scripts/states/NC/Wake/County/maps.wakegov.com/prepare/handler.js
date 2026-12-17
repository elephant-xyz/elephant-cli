// @ts-nocheck -- moved untyped from elephant-xyz/Counties-trasform-scripts; types to come
// Wake County, NC (wake-nc): County prepare workflow for `elephant-cli prepare list|fetch` (no Seed).
// Source: the public Wake County Parcels layer (ArcGIS MapServer layer 0), one feature per parcel with every
// attribute the County handler (../handler.js) reads: PIN, owner, mailing lines, deed, sale, values, situs parts,
// land class, type-and-use, style, acres, and the parcel boundary.
//
//   list   parcels whose SALE_DATE or DEED_DATE falls in the inclusive --from/--to window (UTC days)
//          row: { request_identifier: PIN_NUM, parcel_identifier: PIN_NUM }
//   fetch  one parcel's feature (esri JSON, WGS84) saved as the capture `parcel`
//
// The QuickJS runtime has no URL/URLSearchParams: queries go through multiValueQueryString.
export const config = { timeoutMs: 120000 }

const LAYER = 'https://maps.wakegov.com/arcgis/rest/services/Property/Parcels/MapServer/0/query'
const PAGE = 2000
const PIN = /^\d{10}$/

const query = (fields) => ({
  url: LAYER,
  method: 'GET',
  multiValueQueryString: Object.fromEntries(
    Object.entries(fields).map(([k, v]) => [k, [String(v)]]),
  ),
})

const nextDay = (day) =>
  new Date(Date.parse(`${day}T00:00:00Z`) + 86400000).toISOString().slice(0, 10)

async function layer(tools, fields) {
  const res = await tools.http.request(query({ ...fields, f: 'json' }))
  if (res.status !== 200) throw new Error(`Wake parcels layer answered ${res.status}`)
  const body = res.json()
  if (body.error) throw new Error(`Wake parcels layer: ${JSON.stringify(body.error)}`)
  return { res, body }
}

export async function list({ from, to, tools }) {
  const end = nextDay(to)
  const where = ['SALE_DATE', 'DEED_DATE']
    .map((f) => `(${f} >= DATE '${from}' AND ${f} < DATE '${end}')`)
    .join(' OR ')
  const { body: counted } = await layer(tools, { where, returnCountOnly: 'true' })
  const total = counted.count
  const pins = new Set()
  const read = async (offset) => {
    const { body } = await layer(tools, {
      where,
      outFields: 'PIN_NUM',
      returnGeometry: 'false',
      orderByFields: 'OBJECTID',
      resultOffset: offset,
      resultRecordCount: PAGE,
    })
    for (const f of body.features ?? [])
      if (PIN.test(f.attributes?.PIN_NUM ?? '')) pins.add(f.attributes.PIN_NUM)
    const got = (body.features ?? []).length
    return got === PAGE || body.exceededTransferLimit ? read(offset + got) : offset + got
  }
  const listed = await read(0)
  tools.logger.info(
    `Wake parcels with a sale or deed ${from}..${to}: ${total} features, ${pins.size} parcels`,
  )
  const rows = [...pins].sort().map((pin) => ({ request_identifier: pin, parcel_identifier: pin }))
  return { rows, portal_total: total, listed_count: listed, truncated: listed < total, gaps: [] }
}

export async function fetch({ input, tools }) {
  const pin = String(input.request_identifier ?? input.parcel_identifier ?? '').trim()
  if (!PIN.test(pin))
    throw new Error(
      `Expected a 10-digit Wake PIN as request_identifier, got ${JSON.stringify(pin)}`,
    )
  const { res, body } = await layer(tools, {
    where: `PIN_NUM='${pin}'`,
    outFields: '*',
    outSR: '4326',
    returnGeometry: 'true',
  })
  if (!(body.features ?? []).length) throw new Error(`No Wake parcel with PIN ${pin}`)
  await tools.capture.save('parcel', res)
}
