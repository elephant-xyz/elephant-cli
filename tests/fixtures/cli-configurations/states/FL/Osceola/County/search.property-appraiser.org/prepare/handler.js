function parcelId(row) {
  const raw = row.parcel_id ?? row.parcel?.parcel_identifier ?? row.request_identifier
  if (typeof raw !== 'string') throw Error('Osceola parcel ID must be text')
  const id = raw.trim().toUpperCase().replace(/-/g, '')
  if (!/^\d{6}[A-Z0-9]{12}$/.test(id)) throw Error('Invalid Osceola parcel ID')
  return id
}

// Parcel snapshots are selected by seed, independent of the date window.
export function list({ params }) {
  const rows = params.rows ?? params.parcel_ids?.map(parcel_id => ({ parcel_id }))
  if (!Array.isArray(rows) || !rows.length) throw Error('Supply params.rows or params.parcel_ids')
  return rows.map(row => ({ ...row, request_identifier: parcelId(row) }))
}

export async function fetch({ input, tools }) {
  const id = parcelId(input)
  const response = await tools.http.request({
    method: 'GET',
    url: 'https://search.property-appraiser.org/api/v1/ParcelMarket',
    multiValueQueryString: { $filter: ["strap eq '" + id + "'"] },
  })
  if (response.status !== 200) throw Error('ParcelMarket HTTP ' + response.status)
  const rows = response.json().value
  if (rows?.length !== 1 || rows[0].strap.trim() !== id) throw Error('Expected one matching parcel')
  await tools.capture.save('parcel', response)
}
