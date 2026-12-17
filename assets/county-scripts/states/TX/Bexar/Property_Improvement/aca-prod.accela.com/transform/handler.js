// @ts-nocheck -- moved untyped from elephant-xyz/Counties-trasform-scripts; types to come
// Bexar County, TX — City of San Antonio BuildSA (Accela Citizen Access, aca-prod.accela.com/COSA)
// Transform v2 handler for Elephant CLI 2 (data group "Property Improvement").
//
// Input: the output of `elephant-cli prepare fetch` with ../prepare/handler.js, one permit per input:
//   captures/permits.csv   BuildSA "Download results" CSV of the permit's module and filing day
//   captures.json          request_identifier = the permit's Record Number; sourceUrl on aca-prod.accela.com/COSA
// No Seed, parcel or property record is needed.
//
// Output: one property_improvement (the row whose Record Number is request_identifier) and its
// normalized address, linked by property_improvement_has_address. Run with --embed-captures: the CLI
// writes the CSV as the source document of its recorded request (source_http_request_has_source_document).
// improvement_type/action per Record Type as the published open-data records of TX/bexar/property_improvement
// map it, permit_issue_date from the export Date, improvement_status/completion_date/contractor_type null,
// permit_required true. The export has no application, close, fee or contractor columns.

export const config = { timeoutMs: 120000 }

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
}

// The export Date is the record's file date. It equals the published permit_issue_date on 95-99% of
// already-published records of every status except "COO Issued" (40%: building permits filed weeks
// before issuance), so it is used as permit_issue_date except for that status.
const DATE_NOT_ISSUE = new Set(['COO Issued'])

const ISO = (mdy) => {
  const m = /^(\d{2})\/(\d{2})\/(\d{4})$/.exec((mdy || '').trim())
  return m ? `${m[3]}-${m[1]}-${m[2]}` : null
}
const clean = (v) => (v == null ? '' : String(v).trim())

export function mapPermit(row) {
  const type = clean(row['Record Type'])
  if (!(type in RECORD_TYPE)) throw new Error(`Record Type not in scope: ${type}`)
  const [improvement_type, improvement_action] = RECORD_TYPE[type]
  const out = {
    permit_number: clean(row['Record Number']),
    improvement_type,
    improvement_status: null,
    completion_date: null,
    contractor_type: null,
    permit_required: true,
  }
  if (improvement_action) out.improvement_action = improvement_action
  const date = DATE_NOT_ISSUE.has(clean(row.Status)) ? null : ISO(row.Date)
  if (date) out.permit_issue_date = date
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

// ---- Address. Accela "Address": "<number> [dir] <street> [suffix] [dir] [unit] <city>, TX <zip>".
// City names of Bexar and its ETJ, longest first; the City's own spellings mean San Antonio.
const CITIES = [
  'SAN ANTONIO',
  'CITY OF SAN ANTONIO ETJ',
  'SAN ANTONIO ETJ',
  'CITY OF SAN ANTONIO',
  'ALAMO HEIGHTS',
  'BALCONES HEIGHTS',
  'CASTLE HILLS',
  'CHINA GROVE',
  'CIBOLO',
  'CONVERSE',
  'ELMENDORF',
  'FAIR OAKS RANCH',
  'GREY FOREST',
  'HELOTES',
  'HILL COUNTRY VILLAGE',
  'HOLLYWOOD PARK',
  'KIRBY',
  'LEON VALLEY',
  'LIVE OAK',
  'LYTLE',
  'OLMOS PARK',
  'SANDY OAKS',
  'SCHERTZ',
  'SELMA',
  'SHAVANO PARK',
  'SOMERSET',
  'ST HEDWIG',
  'SAINT HEDWIG',
  'TERRELL HILLS',
  'UNIVERSAL CITY',
  'VON ORMY',
  'WINDCREST',
  'ADKINS',
  'ATASCOSA',
  'BOERNE',
  'MACDONA',
  'BULVERDE',
  'GARDEN RIDGE',
  'MARION',
  'LACKLAND AFB',
  'RANDOLPH AFB',
  'FORT SAM HOUSTON',
  'JBSA',
].sort((a, b) => b.length - a.length)
const CITY_NAME = {
  'CITY OF SAN ANTONIO ETJ': 'SAN ANTONIO',
  'SAN ANTONIO ETJ': 'SAN ANTONIO',
  'CITY OF SAN ANTONIO': 'SAN ANTONIO',
  'ST HEDWIG': 'SAINT HEDWIG',
}
const DIRECTIONS = {
  N: 'N',
  S: 'S',
  E: 'E',
  W: 'W',
  NE: 'NE',
  NW: 'NW',
  SE: 'SE',
  SW: 'SW',
  NORTH: 'N',
  SOUTH: 'S',
  EAST: 'E',
  WEST: 'W',
  NORTHEAST: 'NE',
  NORTHWEST: 'NW',
  SOUTHEAST: 'SE',
  SOUTHWEST: 'SW',
}
// USPS Publication 28 C1 suffixes and their common variants (as ../../sa-permits/lib/addr_norm.py), by the
// lexicon's street_suffix_type value.
const SUFFIX = Object.fromEntries(
  (
    'Aly:ALLEE,ALLEY,ALLY,ALY Anx:ANEX,ANNEX,ANNX,ANX Arc:ARC,ARCADE ' +
    'Ave:AV,AVE,AVEN,AVENU,AVENUE,AVN,AVNUE Bch:BCH,BEACH Bg:BG,BURG Bgs:BGS,BURGS Blf:BLF,BLUFF ' +
    'Blfs:BLFS,BLUFFS Blvd:BLVD,BOUL,BOULEVARD,BOULV Bnd:BEND,BND Br:BR,BRANCH,BRNCH Brg:BRDGE,BRG,BRIDGE ' +
    'Brk:BRK,BROOK Brks:BRKS,BROOKS Btm:BOT,BOTTM,BOTTOM,BTM Byp:BYP,BYPA,BYPAS,BYPASS,BYPS Byu:BAYOU,BYU ' +
    'Cir:CIR,CIRC,CIRCL,CIRCLE,CRCL,CRCLE Cirs:CIRCLES,CIRS Clb:CLB,CLUB Clf:CLF,CLIFF Clfs:CLFS,CLIFFS ' +
    'Cmn:CMN,COMMON Cmns:CMNS,COMMONS Cor:COR,CORNER Cors:CORNERS,CORS Cp:CAMP,CMP,CP Cpe:CAPE,CPE ' +
    'Cres:CRES,CRESCENT,CRSENT,CRSNT Crk:CREEK,CRK Crse:COURSE,CRSE Crst:CREST,CRST ' +
    'Cswy:CAUSEWAY,CAUSWA,CSWY Ct:COURT,CRT,CT Ctr:CEN,CENT,CENTER,CENTR,CENTRE,CNTER,CNTR,CTR ' +
    'Ctrs:CENTERS,CTRS Cts:COURTS,CTS Curv:CURV,CURVE Cv:COVE,CV Cvs:COVES,CVS Cyn:CANYN,CANYON,CNYN,CYN ' +
    'Dl:DALE,DL Dm:DAM,DM Dr:DR,DRIV,DRIVE,DRV Drs:DRIVES,DRS Dv:DIV,DIVIDE,DV,DVD Est:EST,ESTATE ' +
    'Ests:ESTATES,ESTS Expy:EXP,EXPR,EXPRESS,EXPRESSWAY,EXPW,EXPY Ext:EXT,EXTENSION,EXTN,EXTNSN ' +
    'Exts:EXTENSIONS,EXTS Fall:FALL Fld:FIELD,FLD Flds:FIELDS,FLDS Fls:FALLS,FLS Flt:FLAT,FLT ' +
    'Flts:FLATS,FLTS Frd:FORD,FRD Frds:FORDS,FRDS Frg:FORGE,FRG Frgs:FORGES,FRGS Frk:FORK,FRK ' +
    'Frks:FORKS,FRKS Frst:FOREST,FRST Fry:FERRY,FRY Ft:FORT,FT Fwy:FREEWAY,FREEWY,FRWAY,FRWY,FWY ' +
    'Gdn:GARDEN,GARDN,GDN,GRDEN,GRDN Gdns:GARDENS,GDNS Gln:GLEN,GLN Glns:GLENS,GLNS Grn:GREEN,GRN ' +
    'Grns:GREENS,GRNS Grv:GROV,GROVE,GRV Grvs:GROVES,GRVS Gtwy:GATEWAY,GATEWY,GATWAY,GTWAY,GTWY ' +
    'Hbr:HARB,HARBOR,HARBR,HBR,HRBOR Hbrs:HARBORS,HBRS Hl:HILL,HL Hls:HILLS,HLS ' +
    'Holw:HLLW,HOLLOW,HOLLOWS,HOLW,HOLWS Hts:HEIGHTS,HT,HTS Hvn:HAVEN,HVN ' +
    'Hwy:HIGHWAY,HIGHWY,HIWAY,HIWY,HWAY,HWY Inlt:INLET,INLT Is:IS,ISLAND,ISLND Isle:ISLE ' +
    'Iss:ISLANDS,ISLNDS,ISS Jct:JCT,JCTION,JCTN,JUNCTION,JUNCTN,JUNCTON Jcts:JCTS,JUNCTIONS ' +
    'Knl:KNL,KNOL,KNOLL Knls:KNLS,KNOLLS Ky:KEY,KY Kys:KEYS,KYS Land:LAND Lck:LCK,LOCK Lcks:LCKS,LOCKS ' +
    'Ldg:LDG,LODGE Lf:LF,LOAF Lgt:LGT,LIGHT Lgts:LGTS,LIGHTS Lk:LAKE,LK Lks:LAKES,LKS Ln:LANE,LN ' +
    'Lndg:LANDING,LNDG,LNDNG Loop:LOOP Mall:MALL Mdw:MDW,MEADOW Mdws:MDWS,MEADOWS,MEDOWS Mews:MEWS ' +
    'Ml:MILL,ML Mls:MILLS,MLS Mnr:MANOR,MNR Mnrs:MANORS,MNRS Msn:MISSION,MISSN,MSN,MSSN Mt:MNT,MOUNT,MT ' +
    'Mtn:MNTAIN,MNTN,MOUNTAIN,MOUNTIN,MTIN,MTN Mtns:MOUNTAINS,MTNS Mtwy:MOTORWAY,MTWY Nck:NCK,NECK ' +
    'Opas:OPAS,OVERPASS Orch:ORCH,ORCHARD Oval:OVAL Park:PARK,PARKS Pass:PASS Path:PATH Pike:PIKE ' +
    'Pkwy:PARKWAY,PARKWAYS,PARKWY,PKWAY,PKWY,PKWYS,PKY Pl:PL,PLACE Pln:PLAIN,PLN Plns:PLAINS,PLNS ' +
    'Plz:PLAZA,PLZ,PLZA Pne:PINE,PNE Pnes:PINES,PNES Pr:PR,PRAIRIE,PRR Prt:PORT,PRT Prts:PORTS,PRTS ' +
    'Psge:PASSAGE,PSGE Pt:POINT,PT Pts:POINTS,PTS Radl:RAD,RADIAL,RADIEL,RADL Ramp:RAMP Rd:RD,ROAD ' +
    'Rdg:RDG,RIDGE Rdgs:RDGS,RIDGES Rds:RDS,ROADS Riv:RIV,RIVER,RIVR,RVR Rnch:RANCH,RANCHES,RNCH,RNCHS ' +
    'Row:ROW Rpd:RAPID,RPD Rpds:RAPIDS,RPDS Rst:REST,RST Rte:ROUTE,RTE Rue:RUE Run:RUN Shl:SHL,SHOAL ' +
    'Shls:SHLS,SHOALS Shr:SHORE,SHR Shrs:SHORES,SHRS Skwy:SKWY,SKYWAY Smt:SMT,SUMIT,SUMITT,SUMMIT ' +
    'Spg:SPG,SPRING Spgs:SPGS,SPRINGS Spur:SPUR,SPURS Sq:SQ,SQR,SQRE,SQU,SQUARE Sqs:SQS,SQUARES ' +
    'St:ST,STR,STREET,STRT Sta:STA,STATION,STATN,STN Stra:STRA,STRAVENUE Strm:STREAM,STRM Sts:STREETS,STS ' +
    'Ter:TER,TERR,TERRACE Tpke:TPKE,TRNPK,TURNPIKE,TURNPK Trak:TRACK,TRACKS,TRAK,TRK,TRKS ' +
    'Trce:TRACE,TRACES,TRCE Trfy:TRAFFICWAY,TRFY Trl:TRAIL,TRAILS,TRL,TRLS Trlr:TRAILER,TRLR ' +
    'Trwy:THROUGHWAY,TRWY Tunl:TUNL,TUNNEL Un:UN,UNION Uns:UNIONS,UNS Upas:UNDERPASS,UPAS ' +
    'Via:VDCT,VIA,VIADCT,VIADUCT Vis:VIS,VIST,VISTA,VST,VSTA Vl:VILLE,VL ' +
    'Vlg:VILL,VILLAG,VILLAGE,VILLG,VILLIAGE,VLG Vlgs:VILLAGES,VLGS Vly:VALLEY,VALLY,VLLY,VLY ' +
    'Vlys:VALLEYS,VLYS Vw:VIEW,VW Vws:VIEWS,VWS Walk:WALK,WALKS Wall:WALL Way:WAY,WY Ways:WAYS Wl:WELL,WL ' +
    'Wls:WELLS,WLS Xing:CROSSING,CRSSNG,XING Xrd:CROSSROAD,XRD Xrds:CROSSROADS,XRDS'
  )
    .split(' ')
    .flatMap((g) => {
      const [abbr, names] = g.split(':')
      return names.split(',').map((n) => [n, abbr])
    }),
)
// Numbered routes keep their number ("N LOOP 1604 E", "US HWY 281"); elsewhere Accela writes a unit as a
// number after the suffix ("2230 SE MILITARY DR 102").
const ROUTE = new Set([
  'HWY',
  'HIGHWAY',
  'LOOP',
  'FM',
  'IH',
  'I',
  'US',
  'SH',
  'RR',
  'SPUR',
  'RTE',
  'ROUTE',
  'STATE',
  'INTERSTATE',
])
const UNIT = /\s+(?:APT|UNIT|STE|SUITE|BLDG|LOT|SPC|#)\s*#?\s*(\S.*)$/

export function normalizedAddress(text) {
  let a = clean(text).toUpperCase().replace(/[.,]/g, ' ').replace(/\s+/g, ' ').trim()
  const out = {
    street_number: null,
    street_pre_directional_text: null,
    street_name: null,
    street_suffix_type: null,
    street_post_directional_text: null,
    unit_identifier: null,
    city_name: null,
    state_code: 'TX',
    postal_code: null,
    plus_four_postal_code: null,
    country_code: 'US',
    route_number: null,
  }
  const zip = /\s(\d{5})(?:-?(\d{4}))?$/.exec(a)
  if (zip) {
    out.postal_code = zip[1]
    out.plus_four_postal_code = zip[2] || null
    a = a.slice(0, zip.index)
  }
  a = a.replace(/\s(?:TX|TEXAS)$/, '')
  const city = CITIES.find((c) => a === c || a.endsWith(` ${c}`))
  if (city) {
    out.city_name = CITY_NAME[city] || city
    a = a.slice(0, a.length - city.length).trim()
  }
  const unit = UNIT.exec(a)
  if (unit) {
    out.unit_identifier = unit[1]
    a = a.slice(0, unit.index)
  }
  const t = a.split(' ').filter(Boolean)
  if (t.length && /^\d+[A-Z]?(?:-\d+)?$/.test(t[0])) out.street_number = t.shift()
  // a leading direction is one when a street name follows it ("123 SOUTH ST" is South Street)
  if (t.length > 2 || (t.length === 2 && DIRECTIONS[t[0]] && !SUFFIX[t[1]])) {
    if (DIRECTIONS[t[0]]) out.street_pre_directional_text = DIRECTIONS[t.shift()]
  }
  const route = t.some((w) => ROUTE.has(w))
  if (!route && !out.unit_identifier) {
    // a trailing number after a suffix (and optional direction) is the unit
    for (let i = t.length - 2; i >= 1; i--) {
      if (!SUFFIX[t[i]]) continue
      const tail = t.slice(i + 1)
      const dir = tail.length > 1 && DIRECTIONS[tail[0]] ? 1 : 0
      if (tail.length === dir + 1 && /\d/.test(tail[dir])) {
        out.unit_identifier = tail[dir]
        t.splice(i + 1 + dir)
      }
      break
    }
  }
  if (t.length > 2 && DIRECTIONS[t[t.length - 1]])
    out.street_post_directional_text = DIRECTIONS[t.pop()]
  if (!route && t.length > 1 && SUFFIX[t[t.length - 1]]) out.street_suffix_type = SUFFIX[t.pop()]
  const name = t.join(' ')
  // the lexicon's street_name holds no directional word
  if (name && !t.some((w) => DIRECTIONS[w] && DIRECTIONS[w] === w)) out.street_name = name
  return out
}

export async function handler({ input, readCapture, writeJson, writeRelationship }) {
  const id = clean(input.captures && input.captures.request_identifier)
  if (!id) throw new Error('captures.json has no request_identifier (the BuildSA Record Number)')
  const row = parseCsv(await readCapture('permits')).find((r) => clean(r['Record Number']) === id)
  if (!row) throw new Error(`${id} is not in captures/permits`)
  await writeJson('property_improvement', mapPermit(row))
  await writeJson('address', normalizedAddress(row.Address))
  await writeRelationship({
    type: 'property_improvement_has_address',
    name: 'relationship_property_improvement_address',
    from: 'property_improvement',
    to: 'address',
  })
}
