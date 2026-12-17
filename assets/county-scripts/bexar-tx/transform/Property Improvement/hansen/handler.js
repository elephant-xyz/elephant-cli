// Bexar County, TX — City of San Antonio Legacy Permit Data Portal (Hansen, 1998-01-01..2020-11-29)
// Transform v2 handler for Elephant CLI 2 (data group "Property Improvement").
//
// Input (one prepared ZIP per BCAD property, built by ../scripts/build-prepared.py):
//   parcel.json / address.json   exact Seed entities of the published TX/bexar county property
//   captures/property.json       exact published County `property` record of that BCAD account
//   captures/permits.json        Legacy export rows (XLSX "Export" of an issued-date window) linked
//                                to this property, verbatim header->value, plus capture receipt refs
//   captures/detail_<apno>.html  optional detail-view container (all tabs) for a permit
//
// Output: property + one property_improvement per permit, linked by
// property_has_property_improvement — the shape of the published TX/bexar/property_improvement group.
// Every source field without a lexicon home is listed in ../field-map.json as a gap; nothing is invented.
import * as cheerio from 'cheerio';

export const config = { timeoutMs: 120000 };

// The portal is Blazor Server: results arrive over the SignalR circuit and Export is a base64
// data: URL, so no per-record HTTP request exists. Provenance is the portal page the user
// loads (the lexicon URL pattern forbids a bare trailing slash); the UI actions and file hash
// are in the capture receipt referenced from permits.json.
export const PORTAL_REQUEST = { method: 'GET', url: 'https://legacypermitdataportal.sanantonio.gov' };

// Hansen A/P Type -> lexicon improvement_type. Unmapped codes stay null (never throw).
export const AP_TYPE = {
  RESBLDGGEN: 'ResidentialConstruction',
  COMBLDGGEN: 'CommercialConstruction',
  PLUMBPERM: 'Plumbing',
  ELECPERM: 'Electrical',
  MECHPERM: 'MechanicalHVAC',
  FIRESYSTMS: 'FireProtectionSystem',
  TREEPERM: 'VegetationRemoval',
  DEMO: 'Demolition',
  MISCREV: 'GeneralBuilding',
  MISCNOREV: 'GeneralBuilding',
  // COO (certificate of occupancy) and STORTANKS (storage tanks) have no lexicon value.
};

// Misc permits name their real work in the type tab "Permit type"; refine only on exact phrases.
const MISC_REFINE = [
  [/\bROOF\b/, 'Roofing'],
  [/\bFENCE\b/, 'Fencing'],
  [/\bROW\b.*\bAPPROA|\bDRIVE ?WAY\b/, 'DrivewayPermit'],
  [/\bDEMOLI/, 'Demolition'],
];

// Every source field and its lexicon target or gap class: ../field-map.json (read by
// ../scripts/coverage.py, not by this handler).

const ISO = (mdy) => {
  const m = /^(\d{2})\/(\d{2})\/(\d{4})/.exec((mdy || '').trim());
  return m ? `${m[3]}-${m[1]}-${m[2]}` : null;
};
const clean = (v) => (v == null ? '' : String(v).trim());

// Parse one detail capture once; share the result with every mapper.
export function parseDetail(html) {
  const $ = cheerio.load(html, { xml: { xmlMode: false, decodeEntities: true } });
  const fields = {};
  $('textarea[id], input[id]').each((_, el) => {
    const id = $(el).attr('id');
    const v = clean(el.tagName === 'textarea' ? $(el).text() : $(el).attr('value'));
    if (v && !(id in fields)) fields[id] = v;
  });
  const grids = {};
  $('table[id$="_header_table"]').each((_, el) => {
    const gid = $(el).attr('id').replace(/_header_table$/, '');
    const section = $(el).closest('section').attr('data-tab') || '';
    const cols = $(el).find('th.e-headercell').map((__, th) => clean($(th).text())).get();
    const content = $(el).closest('section').find(`table[id="${gid}_content_table"]`).first();
    const rows = content.find('tr.e-row').map((__, tr) => {
      const cells = $(tr).find('td.e-rowcell').map((___, td) => clean($(td).text())).get();
      const row = {}; cols.forEach((c, i) => { if (c) row[c] = cells[i] ?? ''; }); return row;
    }).get();
    (grids[`${section}:${gid}`] ||= []).push(...rows);
  });
  const typeTab = $('section[data-tab]').last().attr('data-tab') || '';
  return { fields, grids, typeTab };
}

function typeTabValue(d, re) {
  for (const [id, v] of Object.entries(d.fields)) if (re.test(id)) return v;
  return '';
}

export function mapPermit(row, detail) {
  const code = clean(row['A/P Type']);
  let improvement_type = AP_TYPE[code] ?? null;
  let improvement_action = clean(row['New/Existg']) === 'NEW' ? 'New' : null;
  let improvement_status = ISO(row['Fin. Date']) ? 'Completed' : 'Permitted';
  let final_inspection_date = null;
  if (detail) {
    const permitType = typeTabValue(detail, /^(miscrev1|miscnorev1|treeperm1|resbldggen1|comblggen1)$/).toUpperCase();
    if (code === 'MISCREV' || code === 'MISCNOREV') {
      for (const [re, t] of MISC_REFINE) if (re.test(permitType)) { improvement_type = t; break; }
      if (!improvement_action && /\bREPAIR/.test(permitType)) improvement_action = 'Repair';
    }
    // Hansen New/Existg describes the structure; a tree permit that removes trees is a removal.
    if (code === 'TREEPERM' && /REMOVED/.test(permitType)) improvement_action = 'Remove';
    else if (!improvement_action) {
      if (/^Y$/.test(typeTabValue(detail, /^(resbldggen10|comblggen9)$/))) improvement_action = 'Addition';
      else if (/^Y$/.test(typeTabValue(detail, /^(resbldggen8|comblggen8)$/))) improvement_action = 'Alteration';
    }
    const status = clean(detail.fields.batadded20);
    const reason = clean(detail.fields.batadded24).toUpperCase();
    if (improvement_status !== 'Completed') {
      if (status === 'Stop Work') improvement_status = 'OnHold';
      else if (/EXPIRED/.test(reason) || status === 'Closed') improvement_status = null;
      else if (status === 'Open') improvement_status = 'Permitted';
    }
    const insp = Object.entries(detail.grids).filter(([k]) => k.endsWith(':inpectionsgrid')).flatMap(([, r]) => r);
    const finals = insp
      .filter((r) => /FINAL/.test(r['Insp Type'] || '') && r.Status === 'Passed' && clean(r['A/P #']) === clean(row['A/P #']))
      .map((r) => ISO(r['Comp Date/Time'])).filter(Boolean).sort();
    final_inspection_date = finals.length ? finals[finals.length - 1] : null;
  }
  if (code === 'DEMO' && !improvement_action) improvement_action = 'Remove';
  const out = {
    permit_number: clean(row['A/P #']),
    improvement_type,
    improvement_status,
    improvement_action,
    application_received_date: ISO(row['Proc. Date']),
    permit_issue_date: ISO(row['Iss. Date']),
    permit_close_date: ISO(row['Fin. Date']),
    completion_date: ISO(row['COO Iss. Date']),
    final_inspection_date,
    contractor_type: null,
    permit_required: true,
    source_http_request: PORTAL_REQUEST,
  };
  return out;
}

export async function handler({ input, readCapture, writeJson, writeRelationship }) {
  const property = JSON.parse(await readCapture('property'));
  const permits = JSON.parse(await readCapture('permits'));
  await writeJson('property', property);
  const rows = [...permits.rows].sort((a, b) => clean(a['A/P #']).localeCompare(clean(b['A/P #'])));
  for (let i = 0; i < rows.length; i++) {
    const row = rows[i];
    let detail = null;
    const cap = `detail_${clean(row['A/P #']).toLowerCase()}`;
    if ((permits.details || []).includes(cap)) detail = parseDetail(await readCapture(cap));
    const name = `property_improvement_${i + 1}`;
    await writeJson(name, mapPermit(row, detail));
    await writeRelationship({ type: 'property_has_property_improvement', name: `relationship_property_${name}`, from: 'property', to: name });
  }
}
