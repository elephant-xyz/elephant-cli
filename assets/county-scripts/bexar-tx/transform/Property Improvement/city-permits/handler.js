// Bexar suburban city permits -> Property Improvement data group (Transform v2 handler).
//
// Run with Elephant CLI 2:
//   elephant-cli transform --input-zip <propId>.zip --transform-zip handler.zip \
//     --data-group "Property Improvement" --output-zip pi.zip
//
// Input captures (prepare/build_inputs.py):
//   permits   linked raw permit records for this BCAD parcel (extract/extract_records.py)
//   property  the published TX/bexar county-group property record (kept byte for byte so
//             the group shares the county property CID, as the published San Antonio
//             permit group does)
//
// Maps only what the property_improvement class supports. Everything else the source
// prints stays in the raw record (the class has no source_payload) and is listed as a
// lexicon gap in docs/bexar-city-permits-findings.md. Contractor names printed on
// permits are not written: Texas has no general-contractor licence registry to resolve
// them against, and permit-copied contractors are never persisted.

export const config = { timeoutMs: 60000 };

// ---------------------------------------------------------------- helpers --

const key = (s) => String(s ?? "").toLowerCase().replace(/[^a-z0-9]/g, "");

export function mdyToIso(raw) {
  const m = /^(\d{1,2})\/(\d{1,2})\/(\d{4})$/.exec(String(raw ?? "").trim());
  if (!m) return null;
  return `${m[3]}-${m[1].padStart(2, "0")}-${m[2].padStart(2, "0")}`;
}

// Cloudpermit timestamps are UTC instants (ISO 8601); the permit day is the day in Texas (US Central).
export function instantToCentralDate(iso) {
  const ms = typeof iso === "string" ? Date.parse(iso) : NaN;
  if (!Number.isFinite(ms)) return null;
  const d = new Date(ms);
  const y = d.getUTCFullYear();
  // US Central: UTC-5 between 2nd Sunday of March 02:00 and 1st Sunday of November 02:00, else UTC-6
  const nthSunday = (month, n) => {
    const first = new Date(Date.UTC(y, month, 1)).getUTCDay();
    return 1 + ((7 - first) % 7) + 7 * (n - 1);
  };
  const dstStart = Date.UTC(y, 2, nthSunday(2, 2), 8); // 02:00 CST = 08:00 UTC
  const dstEnd = Date.UTC(y, 10, nthSunday(10, 1), 7); // 02:00 CDT = 07:00 UTC
  const offsetH = ms >= dstStart && ms < dstEnd ? 5 : 6;
  return new Date(ms - offsetH * 3600000).toISOString().slice(0, 10);
}

// ArcGIS date fields on the SWQ layer are UTC-midnight day values.
export const epochToUtcDate = (ms) => (typeof ms === "number" ? new Date(ms).toISOString().slice(0, 10) : null);

export function money(raw) {
  const m = /^\$?([\d,]+\.\d{2})$/.exec(String(raw ?? "").trim());
  if (!m) return null;
  const n = Number(m[1].replace(/,/g, ""));
  return Number.isFinite(n) ? n : null;
}

// ------------------------------------------------------------ type tables --
// value: [improvement_type, improvement_action] ; EXCLUDE = not a property improvement

const EXCLUDE = "EXCLUDE";

const SMARTGOV_TYPES = {
  firesuppression: ["FireProtectionSystem", null],
  residentialplumbing: ["Plumbing", null],
  plumbingpermit: ["Plumbing", null],
  reroof: ["Roofing", "Replacement"],
  roofpermit: ["Roofing", null],
  irrigationbackflowpermit: ["LandscapeIrrigation", null],
  residentialnewbuilding: ["ResidentialConstruction", "New"],
  zoningverificationletter: ["ZoningVerificationLetter", null],
};

// Leon Valley MGO "Permit Totals" project types, with the (Residential)/(Commercial)/(R)/(C)
// suffix removed first.
const LEON_VALLEY_TYPES = {
  plumbing: ["Plumbing", null],
  plumbingirrigation: ["LandscapeIrrigation", null],
  mechanical: ["MechanicalHVAC", null],
  fencepermit: ["Fencing", null],
  buildingsolar: ["Solar", null],
  electrical: ["Electrical", null],
  buildingelectricalrepair: ["Electrical", "Repair"],
  buildingelectricalnew: ["Electrical", "New"],
  buildingnewconstruction: ["@construction", "New"],
  newconstructionbuildingsite: ["@construction", "New"],
  buildingremodel: ["@construction", "Alteration"],
  makeready: ["@construction", "Alteration"],
  gaspermit: ["GasInstallation", null],
  buildingfoundationrepair: ["GeneralBuilding", "Repair"],
  foundationrepair: ["GeneralBuilding", "Repair"],
  buildingroofpermit: ["Roofing", null],
  roofpermit: ["Roofing", null],
  utilityconstructionpermit: ["UtilitiesConnection", null],
  sewerandtrenchpermit: ["Plumbing", null],
  firesprinklermodification: ["FireProtectionSystem", "Alteration"],
  firesprinklernew: ["FireProtectionSystem", "New"],
  firealarmmodifications: ["FireProtectionSystem", "Alteration"],
  firealarmnew: ["FireProtectionSystem", "New"],
  accessdrivewaypermit: ["DrivewayPermit", null],
  buildingdemolitiononly: ["Demolition", "Remove"],
  demolitiononly: ["Demolition", "Remove"],
  constructionpermit: ["GeneralBuilding", null],
  certificateofoccupancy: [null, null], // building record; the class has no occupancy type
  signpermanent: [null, null], // signage: no class type
  permanentsign: [null, null],
  signtemporary: [null, null],
  tempsign: [null, null],
  foodpermit: EXCLUDE,
  garagesales: EXCLUDE,
  animaltag: EXCLUDE,
  impactfee: EXCLUDE,
  bulkwaterpermit: EXCLUDE,
};

const CLOUDPERMIT_CATEGORIES = {
  electrical: ["Electrical", null],
  plumbing: ["Plumbing", null],
  mechanical: ["MechanicalHVAC", null],
  roofing: ["Roofing", null],
  fireprotection: ["FireProtectionSystem", null],
  commercialbuilding: ["CommercialConstruction", null],
  residentialbuilding: ["ResidentialConstruction", null],
  accessorystructures: ["GeneralBuilding", null],
  otherstructures: ["@otherstructure", null],
  occupancy: [null, null],
  signs: [null, null],
  variance: ["Variance", null],
  zoningverificationletter: ["ZoningVerificationLetter", null],
  stormwatermanagementreview: ["SiteDevelopment", null],
};

const NON_PERMIT_TYPES = new Set(["ZoningVerificationLetter", "Variance"]);

// --------------------------------------------------------- status tables --

const SMARTGOV_STATUS = {
  issued: "Permitted",
  closed: "@closed",
  inreview: "Planned",
  requiredinspectionscompleteinfinalreview: "InProgress",
};
const LEON_VALLEY_STATUS = {
  permitissued: "Permitted",
  projectclosedcomplete: "Completed",
  pendingunderreview: "Planned",
  pendingpayment: "Planned",
  pendingcustomerresponse: "Planned",
};
const CLOUDPERMIT_STATE = {
  "execution.state/permit-issued": "Permitted",
  "execution.state/construction-started": "InProgress",
  "state.application/submitted": "Planned",
  "state.application/in-review": "Planned",
  "state.application/in-approval": "Planned",
};
const SWQ_STATUS = {
  permitissued: "Permitted",
  issuedpendingamendmentseenotes: "Permitted",
  completed: "Completed",
  inreview: "Planned",
  pending: "Planned",
  acceptedpendingotherpermits: "Planned",
  onhold: "OnHold",
  canceled: "Cancelled",
  withdrawn: "Cancelled",
};

// ----------------------------------------------------------------- mappers --

function base(rec) {
  return {
    source_http_request: rec.source_http_request,
    request_identifier: rec.source_record_id,
    improvement_type: null,
    improvement_status: null,
    completion_date: null,
    contractor_type: null,
  };
}

function actionFrom(...values) {
  for (const v of values.flatMap((x) => String(x ?? "").split(";"))) {
    const k = key(v);
    if (k === "new") return "New";
    if (k === "replacement" || k === "fulltearoffandreplace") return "Replacement";
    if (k === "repair") return "Repair";
    if (k === "remodel") return "Alteration";
  }
  return null;
}

export function mapSmartGov(rec, warn) {
  const f = rec.fields;
  const out = base(rec);
  out.permit_number = f["Record Number"];
  const t = SMARTGOV_TYPES[key(f["Record Type"])];
  if (t) [out.improvement_type, out.improvement_action] = t;
  else warn(`smartgov: unmapped record type "${f["Record Type"]}"`);
  out.application_received_date = mdyToIso(f["Submitted"]) ?? mdyToIso(f["Created"]);
  out.permit_issue_date = mdyToIso(f["Issued"]);
  out.permit_close_date = mdyToIso(f["Closed"]);
  let s = SMARTGOV_STATUS[key(f["Status"])];
  // SmartGov "Closed" is an end state; it means completed only when the permit was issued.
  if (s === "@closed") s = out.permit_issue_date ? "Completed" : null;
  if (s === undefined) warn(`smartgov: unmapped status "${f["Status"]}"`);
  out.improvement_status = s ?? null;
  return out;
}

function leonValleyTypeKey(raw) {
  return key(String(raw ?? "").replace(/\((Residential|Commercial|Temporary|R|C)\)\s*$/i, ""));
}

export function mapLeonValley(rec, warn) {
  const f = rec.fields;
  const t = LEON_VALLEY_TYPES[leonValleyTypeKey(f["Project Type"])];
  if (t === EXCLUDE) return null;
  const out = base(rec);
  out.permit_number = f["Project"];
  if (t) {
    let [type, action] = t;
    if (type === "@construction") type = /\(Commercial\)/i.test(f["Project Type"]) ? "CommercialConstruction" : "ResidentialConstruction";
    out.improvement_type = type;
    out.improvement_action = action;
  } else warn(`leon-valley: unmapped project type "${f["Project Type"]}"`);
  out.application_received_date = mdyToIso(f["Created"]);
  const s = LEON_VALLEY_STATUS[key(f["Status"])];
  if (s === undefined) warn(`leon-valley: unmapped status "${f["Status"]}"`);
  out.improvement_status = s ?? null;
  const fee = money(f["Total Fees"]);
  if (fee !== null) out.fee = fee;
  return out;
}

export function mapCloudpermit(rec, warn) {
  const f = rec.fields;
  const out = base(rec);
  out.permit_number = f["Record No"];
  const t = CLOUDPERMIT_CATEGORIES[key(f["Category"])];
  if (t) {
    let [type, action] = t;
    if (type === "@otherstructure") type = key(f["Work Target"]) === "fence" ? "Fencing" : "GeneralBuilding";
    out.improvement_type = type;
    out.improvement_action = action ?? actionFrom(f["Work Type"], f["Work Target"]);
  } else warn(`cloudpermit: unmapped category "${f["Category"]}"`);
  out.application_received_date = instantToCentralDate(f["Submitted"]);
  const s = CLOUDPERMIT_STATE[f["State"]];
  if (s === undefined) warn(`cloudpermit: unmapped state "${f["State"]}"`);
  out.improvement_status = s ?? null;
  return out;
}

export function mapSwq(rec, warn) {
  const f = rec.fields;
  const out = base(rec);
  out.permit_number = f["PERMIT_NUMBER"];
  // Storm-water quality permit for a construction site (County Public Works).
  out.improvement_type = "SiteDevelopment";
  out.permit_issue_date = epochToUtcDate(f["ISSUED_DATE"]);
  const s = SWQ_STATUS[key(f["PERMIT_STATUS"])];
  if (s === undefined && f["PERMIT_STATUS"]) warn(`bexar-swq: unmapped status "${f["PERMIT_STATUS"]}"`);
  out.improvement_status = s ?? null;
  return out;
}

const MAPPERS = {
  smartgov: mapSmartGov,
  "leon-valley-pdf": mapLeonValley,
  cloudpermit: mapCloudpermit,
  "bexar-swq": mapSwq,
};

export function mapPermit(rec, warn = () => {}) {
  const fn = MAPPERS[rec.source];
  if (!fn) throw new Error(`unknown permit source ${rec.source}`);
  const out = fn(rec, warn);
  if (!out) return null;
  if (!NON_PERMIT_TYPES.has(out.improvement_type)) out.permit_required = true;
  for (const k of Object.keys(out)) if (out[k] === undefined) delete out[k];
  for (const k of ["permit_number", "application_received_date", "permit_issue_date", "permit_close_date", "improvement_action"])
    if (out[k] === null) delete out[k];
  return out;
}

// ----------------------------------------------------------------- handler --

export async function handler({ readCapture, writeJson, writeRelationship }) {
  const permits = JSON.parse(await readCapture("permits"));
  const property = JSON.parse(await readCapture("property"));
  const warnings = [];
  const mapped = [];
  const seen = new Set();
  for (const rec of permits) {
    const out = mapPermit(rec, (w) => warnings.push(w));
    if (!out) continue;
    // one improvement per source record (dedupe repeated listings across monthly reports)
    const id = `${rec.jurisdiction}|${out.permit_number ?? rec.source_record_id}`;
    if (seen.has(id)) continue;
    seen.add(id);
    mapped.push(out);
  }
  if (mapped.length === 0) return;
  await writeJson("property", property);
  for (let i = 0; i < mapped.length; i++) {
    const name = `property_improvement_${i + 1}`;
    await writeJson(name, mapped[i]);
    await writeRelationship({
      type: "property_has_property_improvement",
      name: `relationship_property_property_improvement_${i + 1}`,
      from: "property",
      to: name,
    });
  }
  for (const w of warnings) console.warn(w);
}
