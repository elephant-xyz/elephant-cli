// Bexar County, TX — City of San Antonio BuildSA (Accela Citizen Access, aca-prod.accela.com/COSA)
// Transform v2 handler for Elephant CLI 2 (data group "Property Improvement").
//
// Input (one prepared ZIP per BCAD property, built by ../build):
//   parcel.json / address.json   exact Seed entities of the published TX/bexar county property
//   captures/property.json       exact published County `property` record of that BCAD account
//   captures/permits.json        BuildSA search-export CSV rows linked to this property, verbatim
//                                header->value, each with `_source` (window file, sha256, CSV row,
//                                and the window receipt's request)
//
// Output: property + one property_improvement per permit, linked by property_has_property_improvement,
// in the shape of the published open-data records of TX/bexar/property_improvement (the City's own
// extract of BuildSA): improvement_type/action per Record Type as the published records map it,
// permit_issue_date from the export Date, improvement_status/completion_date/contractor_type null,
// permit_required true. The export has no application, close, fee or contractor columns.

export const config = { timeoutMs: 120000 };

// Record Type -> [improvement_type, improvement_action]. Types with published open-data records use
// the mapping of those records (the dominant pair for the same Record Type in the published group).
// The build reads the keys of this table as the scope: Record Types not listed are not built.
export const RECORD_TYPE = {
  'Mechanical Permit': ['MechanicalHVAC', null],
  'Plumbing General Permit': ['Plumbing', null],
  'Electrical General Permit': ['Electrical', null],
  'Residential New Building Permit': ['ResidentialConstruction', 'New'],
  'Plumbing Irrigation Permit': ['LandscapeIrrigation', null],
  'Re-Roof Permit': ['Roofing', 'Replacement'],
  'Solar - Photovoltaic  Permit': ['Solar', null],
  'Residential Repair Permit': ['ResidentialConstruction', 'Repair'],
  'Foundation Repair Permit': ['ResidentialConstruction', 'Repair'],
  'LSR Plumbing Permit': ['Plumbing', null],
  'Plumbing Gas Permit': ['GasInstallation', null],
  'Plumbing Sewer Permit': ['Plumbing', null],
  'LSR Mechanical Permit': ['MechanicalHVAC', null],
  'Residential Fence Permit': ['Fencing', null],
  'Electrical TOPS Permit': ['Electrical', null],
  'Plumbing Backflow Permit': ['Plumbing', null],
  'Demolition Permit': ['Demolition', 'Remove'],
  'Home Addition Permit': ['BuildingAddition', 'Addition'],
  'Swimming Pool or Spa Permit': ['PoolSpaInstallation', null],
  'Minor Commercial Repair Permit': ['CommercialConstruction', 'Repair'],
  'Electrical TML Permit 143013': ['Electrical', null],
  'Annual Maintenance Permit': ['GeneralBuilding', 'Repair'],
  'Covered Patio or Porch Permit': ['GeneralBuilding', null],
  'Commercial Communication Equipment Permit': ['CommercialConstruction', 'New'],
  'Carport Permit': ['GeneralBuilding', null],
  'Electrical Reconnect Permit': ['Electrical', null],
  'Commercial Sitework Permit': ['SiteDevelopment', 'New'],
  'Commercial New Building Permit': ['CommercialConstruction', 'New'],
  'Accessory Building Permit': ['GeneralBuilding', 'New'],
  'Deck Permit': ['GeneralBuilding', null],
  'LSR Electrical Permit': ['Electrical', null],
  'Electrical Completion Permit': ['Electrical', null],
  'Manufactured Home Permit': ['MobileHomeRV', null],
  'Commercial Fence Permit': ['Fencing', null],
  'Commercial Shade Structure Permit': ['CommercialConstruction', 'New'],
  'Plumbing Completion Permit': ['Plumbing', null],
  'Commercial Remodel Permit': ['CommercialConstruction', 'Alteration'],
  'Residential Accessory and Additions Permit': ['BuildingAddition', 'Addition'],
  'Commercial Retaining Wall Permit': ['SiteDevelopment', 'New'],
  'Mechanical Completion Permit': ['MechanicalHVAC', null],
  'Residential Accessory Dwelling Permit': ['ResidentialConstruction', 'New'],
  'Commercial Ice-Teller Machine  Permit': ['CommercialConstruction', 'New'],
  'Commercial Shell Permit': ['CommercialConstruction', 'New'],
  'Commercial Foundation Permit': ['CommercialConstruction', 'New'],
  'Commercial Swimming Pool Permit': ['PoolSpaInstallation', 'New'],
  'Plumbing Medical Gas Permit': ['Plumbing', null],
  'Plumbing Reclaim Water Permit': ['Plumbing', null],
  'Commercial Addition Permit': ['BuildingAddition', 'Addition'],
  'Commercial Finish Out Permit': ['CommercialConstruction', 'Alteration'],
  'Commercial Drive-Thru/Aisles Permit': ['SiteDevelopment', null],
  'Commercial Monument Permit': [null, 'New'],
  'Plumbing MRFPSS Permit': ['Plumbing', null],
  'Commercial Pad Site Permit': ['SiteDevelopment', 'New'],
  'Building Move Permit': ['StructureMove', null],
  'Residential Foundation Permit': ['ResidentialConstruction', 'New'],
  // No published open-data record of these types (the City extract covers building and trade
  // permits only); mapped to the lexicon value for the installed or removed work.
  'Commercial Street Improvement Permit': ['RightOfWayPermit', null],
  'Sidewalk-Curb Permit': ['RightOfWayPermit', null],
  'Fire Alarm Permit': ['FireProtectionSystem', null],
  'Fire Sprinkler Permit': ['FireProtectionSystem', null],
  'Fire Underground Fire Line Permit': ['FireProtectionSystem', null],
  'Fire Fixed Extinguishing System Permit': ['FireProtectionSystem', null],
  'Fire Standpipes Permit': ['FireProtectionSystem', null],
  'Fire Gaseous Suppression Ext Permit': ['FireProtectionSystem', null],
  'Tree Permit': ['VegetationRemoval', null],
  'Billboard Demolition': ['Demolition', 'Remove'],
};

// The export Date is the record's file date. It equals the published permit_issue_date on 95-99% of
// already-published records of every status except "COO Issued" (40%: building permits filed weeks
// before issuance), so it is used as permit_issue_date except for that status.
const DATE_NOT_ISSUE = new Set(['COO Issued']);

const ISO = (mdy) => {
  const m = /^(\d{2})\/(\d{2})\/(\d{4})$/.exec((mdy || '').trim());
  return m ? `${m[3]}-${m[1]}-${m[2]}` : null;
};
const clean = (v) => (v == null ? '' : String(v).trim());

// The search is an ASP.NET postback on CapHome.aspx (module and tab in the query string, the window
// dates in the form). The receipt records it as GET + POSTBACK; the record keeps the postback.
// (The CLI transform runtime has no URL / URLSearchParams.)
export function sourceRequest(req) {
  const m = /^(https:\/\/[^/?#]+\/[^?#]*)\?([^#]*)$/.exec(req.url);
  if (!m) throw new Error(`unexpected receipt url: ${req.url}`);
  const q = {};
  for (const kv of m[2].split('&')) {
    const [k, v = ''] = kv.split('=').map(decodeURIComponent);
    (q[k] ||= []).push(v);
  }
  const form = { txtGSStartDate: req.form.txtGSStartDate, txtGSEndDate: req.form.txtGSEndDate };
  return {
    method: 'POST',
    url: m[1],
    multiValueQueryString: q,
    headers: { 'content-type': 'application/x-www-form-urlencoded' },
    body: Object.entries(form).map(([k, v]) => `${encodeURIComponent(k)}=${encodeURIComponent(v)}`).join('&'),
  };
}

export function mapPermit(row) {
  const type = clean(row['Record Type']);
  if (!(type in RECORD_TYPE)) throw new Error(`Record Type not in scope: ${type}`);
  const [improvement_type, improvement_action] = RECORD_TYPE[type];
  const out = {
    permit_number: clean(row['Record Number']),
    improvement_type,
    improvement_status: null,
    completion_date: null,
    contractor_type: null,
    permit_required: true,
    source_http_request: sourceRequest(row._source.request),
  };
  if (improvement_action) out.improvement_action = improvement_action;
  const date = DATE_NOT_ISSUE.has(clean(row.Status)) ? null : ISO(row.Date);
  if (date) out.permit_issue_date = date;
  return out;
}

export async function handler({ readCapture, writeJson, writeRelationship }) {
  const property = JSON.parse(await readCapture('property'));
  const permits = JSON.parse(await readCapture('permits'));
  await writeJson('property', property);
  const rows = [...permits.rows].sort((a, b) => clean(a['Record Number']).localeCompare(clean(b['Record Number'])));
  for (let i = 0; i < rows.length; i++) {
    const name = `property_improvement_${i + 1}`;
    await writeJson(name, mapPermit(rows[i]));
    await writeRelationship({ type: 'property_has_property_improvement', name: `relationship_property_${name}`, from: 'property', to: name });
  }
}
