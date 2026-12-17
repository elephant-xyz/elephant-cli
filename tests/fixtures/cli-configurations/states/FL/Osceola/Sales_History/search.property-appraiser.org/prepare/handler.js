function parcelId(row) {
  const raw = row.parcel_id ?? row.parcel?.parcel_identifier ?? row.request_identifier?.split(':')[0]
  if (typeof raw !== 'string') throw Error('Osceola parcel ID must be text')
  const id = raw.trim().toUpperCase().replace(/-/g, '')
  if (!/^\d{6}[A-Z0-9]{12}$/.test(id)) throw Error('Invalid Osceola parcel ID')
  return id
}

async function sales(tools, id, saleId) {
  let filter = "strap eq '" + id + "'"
  if (saleId != null) {
    if (!/^\d+$/.test(String(saleId))) throw Error('Invalid sale_id')
    filter += ' and sale_id eq ' + saleId
  }
  const response = await tools.http.request({
    method: 'GET',
    url: 'https://search.property-appraiser.org/api/v1/sales',
    multiValueQueryString: { $filter: [filter] },
  })
  if (response.status !== 200) throw Error('Sales HTTP ' + response.status)
  const result = response.json()
  if (result['@odata.nextLink']) throw Error('Incomplete sales history')
  if (!Array.isArray(result.value) || result.value.some(r => r.strap.trim() !== id || !r.dos)) {
    throw Error('Invalid sale date or inconsistent parcel IDs')
  }
  if (saleId != null && (result.value.length !== 1 || String(result.value[0].sale_id) !== String(saleId))) {
    throw Error('Expected one matching sale')
  }
  return { response, rows: result.value }
}

// The group has a single property_has_sales_history edge. List one fetch input per sale.
export async function list({ params, from, to, tools }) {
  const seeds = params.rows ?? params.parcel_ids?.map(parcel_id => ({ parcel_id }))
  if (!Array.isArray(seeds) || !seeds.length) throw Error('Supply params.rows or params.parcel_ids')
  const rows = []
  for (const seed of seeds) {
    const id = parcelId(seed)
    for (const sale of (await sales(tools, id)).rows) {
      const date = sale.dos.slice(0, 10)
      if (date >= from && date <= to) {
        rows.push({ parcel_id: id, sale_id: String(sale.sale_id), request_identifier: id + ':' + sale.sale_id })
      }
    }
  }
  return rows
}

export async function fetch({ input, tools }) {
  const id = parcelId(input)
  const saleId = input.sale_id ?? input.request_identifier?.split(':')[1]
  const history = await sales(tools, id, saleId)
  if (!history.rows.length) throw Error('No sales for this parcel')
  await tools.capture.save('history', history.response)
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
