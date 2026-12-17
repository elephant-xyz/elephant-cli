
// ---- mortgage/parser.ts ----
// Rule-based mortgage field parser: OCR boxes -> reading-order text -> loan fields.
// No model calls. One parser for every OCR engine and county; the rules describe document
// wording (Fannie Mae/Freddie Mac uniform instruments, state-agency and commercial deeds of
// trust, home-equity liens), not a particular source.



// [text, left, top, height, width, confidence?], fractions of the page, top-left origin.
                                                                       

                                                   
                      
                            
                       
                            
                          
                              
                            
                         
                         
                                    
                          
                             
                                 
                                  
                                   
                           
                                                   
                                               
                                                  
                                
 
export const fieldNames = [
  'borrowers',
  'lender',
  'loan_amount',
  'note_date',
  'maturity_date',
  'term_months',
  'mers_min',
  'program',
  'prepayment_penalty',
  'parcel_id',
  'trustee_name',
  'property_address',
  'legal_description',
  'condominium_rider',
  'pud_rider',
  'interest_rate_type',
  'loan_purpose',
  'lien_priority',
  'occupancy',
]         

const MONTHS = [
  'JANUARY',
  'FEBRUARY',
  'MARCH',
  'APRIL',
  'MAY',
  'JUNE',
  'JULY',
  'AUGUST',
  'SEPTEMBER',
  'OCTOBER',
  'NOVEMBER',
  'DECEMBER',
]
const DATE = String.raw`([A-Za-z]{3,10}\.?\s*\d{1,2}\s*[,.]?\s*\d{4})`
const WATERMARKS = ['UNCERTIFIED', 'UNOFFICIAL', 'COPY']
const KEEP = new Set(['LLC', 'INC', 'CORP', 'CO', 'OF', 'IN', 'ED', 'AL', 'TIFFANY'])

// Group boxes into rows by vertical centre (anchored on the row mean), then read left to right.
export function orderPage(items                    )         {
  if (!items.length) return ''
  const heights = items.map((i) => i[3]).sort((a, b) => a - b)
  const tol = heights[Math.floor(heights.length / 2)] * 0.45
  const centre = (i         ) => i[2] + i[3] / 2
  const rows                                     = []
  for (const it of [...items].sort((a, b) => centre(a) - centre(b))) {
    const yc = centre(it)
    const last = rows.at(-1)
    if (last && Math.abs(yc - last.yc) <= tol) {
      last.items.push(it)
      last.yc = last.items.reduce((s, i) => s + centre(i), 0) / last.items.length
    } else rows.push({ yc, items: [it] })
  }
  return rows
    .map((r) =>
      [...r.items]
        .sort((a, b) => a[1] - b[1])
        .map((i) => i[0])
        .join(' '),
    )
    .join('\n')
}

export function luhn(digits        )          {
  let total = 0
  ;[...digits].reverse().forEach((c, k) => {
    let d = Number(c)
    if (k % 2) {
      d *= 2
      if (d > 9) d -= 9
    }
    total += d
  })
  return total % 10 === 0
}

// difflib.SequenceMatcher(None, a, b).ratio() (Ratcliff/Obershelp), for short strings.
export function similarity(a        , b        )         {
  const matches = (alo        , ahi        , blo        , bhi        )         => {
    let best = 0
    let bi = alo
    let bj = blo
    for (let i = alo; i < ahi; i++)
      for (let j = blo; j < bhi; j++) {
        let k = 0
        while (i + k < ahi && j + k < bhi && a[i + k] === b[j + k]) k++
        if (k > best) [best, bi, bj] = [k, i, j]
      }
    if (!best) return 0
    return best + matches(alo, bi, blo, bj) + matches(bi + best, ahi, bj + best, bhi)
  }
  const total = a.length + b.length
  return total ? (2 * matches(0, a.length, 0, b.length)) / total : 1
}

export function parseDate(s        )                {
  const m = /^([A-Za-z]{3,10})\.?\s*(\d{1,2})\s*[,.]?\s*(\d{4})/.exec(s.trim())
  if (!m) return null
  const word = m[1].toUpperCase()
  // difflib.get_close_matches(word, MONTHS, n=1, cutoff=0.6): best score, ties to the larger name.
  let month = -1
  let score = 0.6
  for (const [i, name] of MONTHS.entries()) {
    const r = similarity(word, name)
    if (r > score || (r === score && (month < 0 || name > MONTHS[month]))) [month, score] = [i, r]
  }
  const [day, year] = [Number(m[2]), Number(m[3])]
  // An OCR slip such as "August 73" is not a date.
  if (month < 0 || day < 1 || day > 31 || year < 1900 || year > 2100) return null
  const pad = (n        , w        ) => String(n).padStart(w, '0')
  return `${pad(year, 4)}-${pad(month + 1, 2)}-${pad(day, 2)}`
}

export function termFromDates(note               , maturity               )                {
  if (!note || !maturity) return null
  const [y1, m1] = note.split('-').map(Number)
  const [y2, m2] = maturity.split('-').map(Number)
  let months = (y2 - y1) * 12 + (m2 - m1)
  const rem = ((months % 12) + 12) % 12
  months += rem <= 2 ? -rem : rem >= 10 ? 12 - rem : 0
  return months > 0 ? months : null
}

const deaccent = (s        ) => s.normalize('NFKD').replace(/\p{M}/gu, '')

// minLength 3 keeps two-letter state codes ("NC" is inside "UNCERTIFIED").
function stripWatermark(s        , minLength = 2)         {
  return s
    .split(/\s+/)
    .filter(Boolean)
    .filter((tok) => {
      const t = tok.toUpperCase().replace(/[^A-Z]/g, '')
      const frag =
        t.length >= minLength && WATERMARKS.some((w) => w.includes(t) || similarity(t, w) >= 0.75)
      return !(frag && !KEEP.has(t))
    })
    .join(' ')
}

export function cleanName(s        )         {
  return deaccent(s)
    .toUpperCase()
    .replace(/\bL\.?\s?L\.?\s?C\b\.?/g, 'LLC')
    .replace(/[^A-Z0-9&' ]/g, ' ')
    .replace(/\s+/g, ' ')
    .trim()
}

// Vesting, marital and capacity words that are not part of a name.
const VESTING = [
  String.raw`AS (HIS|HER|THEIR) SOLE AND SEPARATE PROPERTY`,
  String.raw`(HIS|HER) SOLE AND SEPARATE PROPERTY`,
  String.raw`AS (JOINT TENANTS|TENANTS IN COMMON|COMMUNITY PROPERTY)\b.*`,
  String.raw`JOINT TENANTS\b.*`,
  String.raw`\bALSO KNOWN AS\b.*?(?=\bAND\b|$)`,
  String.raw`\bA ?K ?A\b.*?(?=\bAND\b|$)`,
  String.raw`\bAS TRUSTEES? OF\b.*`,
  String.raw`\b(BOTH|ALL) (UN)?MARRIED\b`,
  String.raw`\bAN? (UN)?MARRIED (MAN|WOMAN|PERSON|COUPLE)\b`,
  String.raw`\bAN? (SINGLE|SINGL) (MAN|WOMAN|PERSON)\b`,
  String.raw`\b(UN)?MARRIED\b`,
  String.raw`\bSINGLE (MAN|WOMAN|PERSON)\b`,
  String.raw`\b(WIFE AND HUSBAND|HUSBAND AND WIFE)\b`,
  String.raw`\b(HUSBAND|WIFE|SPOUSES?)\b`,
  String.raw`,?\s*\bA\s?N? (?:[A-Z]{2,} ){0,3}(LIMITED LIABILITY COMPANY|CORPORATION|LIMITED PARTNERSHIP|BANKING ASSOCIATION)\b.*?(?=\bAND\b|$)`,
  String.raw`\bWHO ACQUIRED TITLE AS\b.*?(?=\bAND\b|$)`,
].map((v) => new RegExp(v.replaceAll(' ', '[ \\t]+'), 'g'))

export function splitNames(raw        , onePerLine = false)                  {
  let s = deaccent(
    raw
      .split('\n')
      .map((line) => stripWatermark(line))
      .join('\n'),
  ).toUpperCase()
  if (!onePerLine) s = s.replaceAll('\n', ' ') // a name wrapped onto the next line stays one name
  s = s.replace(/^\W*(\(A\)\s*)?\W*BORROWER\W{0,3}\s*(IS|A|I|1S|LS)?\s+/, '') // garbled label left over
  for (const v of VESTING) s = s.replace(v, ' ')
  s = s.replace(/,\s*(JR|SR|II|III|IV)\b\.?/g, ' $1') // keep a suffix with its name
  // ...and a company's form: "EXAMPLE HOLDINGS, LLC" is one borrower.
  s = s.replace(/,\s*(L\.?\s?L\.?\s?C|INC|L\.?\s?P|LTD|CORP|CO|N\.?\s?A|PLLC|LLLP)\b\.?/g, ' $1')
  const parts = s
    .split(/\s+AND\s+|,|;|\n/)
    .map((p) => cleanName(p).replace(/^AND\s+/, ''))
    .filter(
      (p) =>
        p &&
        p.length > 2 &&
        p.includes(' ') && // one word is a city or a stray word, not a person or company
        !['A', 'AN', 'THE'].includes(p) &&
        !/RESID|ADDRESS|AGREEMENT|INSTRUMENT|SUBMITTER/.test(p) && // boilerplate, not a name
        // A number belongs to an address, except in a company's name ("SAMPLE 22D LLC",
        // "4 OAKS HOLDINGS INC"): one ending in its company form, with no ZIP or street word.
        (!/\d/.test(p) ||
          (/\b(?:LLC|L\.?L\.?C|INC|LP|LTD|CORP|CO|PLLC|LLLP|COMPANY|CORPORATION)\.?$/.test(p) &&
            !/\b\d{5}\b|\b(?:STREET|ST|AVENUE|AVE|ROAD|RD|SUITE|STE|DRIVE|DR|BLVD|LANE|LN|WAY|BOX|UNIT|APT|HWY|PKWY|CT|PL)\b/.test(
              p,
            ))),
    )
  return parts.length ? parts : null
}

// The party named just before a defined term: 'and ACME BANK, a Florida corporation, whose
// address is ... (herein "Lender")', 'Rocket Mortgage, LLC ("Lender")', '; Soto Law, as
// trustee ("Trustee")'. The name runs from the nearest opening word or sentence break up to
// its description (", a ...", ", whose address ...", ", as trustee"). Null when unclear.
// The term may be plural ('(the "Mortgagors")') or give a second name for the role
// ('(herein, the "Lender" or "Mortgagee")').
export function namedBefore(flat        , role        )                {
  // '... (herein "Lender")' or '..., hereinafter called the Lender.'
  const term = new RegExp(
    String.raw`\(([^()]{0,80}?)["“”']{1,2}` +
      role +
      String.raw`s?["“”']{0,2}(?:\s*(?:or|and)\s*["“”']{1,2}[A-Za-z]+s?["“”']{0,2})?\s*\)|,?\s*(?:herein(?:after)?\s+)?called\s+(?:the\s+)?["“”']?` +
      role +
      String.raw`\b`,
    'g',
  )
  for (const t of flat.matchAll(term)) {
    // Several parties under one term ("collectively ... as the "Lender"") have no one name.
    // "collectively referred to, whether singular or plural" is also boilerplate for one party:
    // it names several only when they hold shares ("as to a 37.55% undivided interest").
    const prefix = t[1] ?? ''
    if (/\b(?:Bond|Owner|Borrower)\b/i.test(prefix)) continue
    const window = flat.slice(Math.max(0, t.index - 320), t.index)
    const before = window.split(')').at(-1) 
    if (
      /\bcollectively\b/i.test(prefix) &&
      (!/\bsingular or plural\b/i.test(prefix) || /undivided interest|\d\s*%/i.test(before))
    )
      continue
    // The window's first character opens a name only at the start of the text or after a ")".
    const whole = t.index <= 320 || before.length < window.length
    const starts = [
      ...before.matchAll(
        // Word openers before "^", so a name at the very start is not read as "to NAME".
        /(?:\b(?:between|among|to|in favor of|for the benefit of|nominee for|by|and)\s+|(?<=\d)and\s+|(?<!\b[A-Z]|\b(?:Co|Inc|Corp|Ltd|St|Jr|Sr|Mr|Mrs|Ms|Dr|N\.A))\.\s+|[;:]\s+|^)(?=\S)/g,
      ),
    ]
      .filter((s) => s.index > 0 || s[0] !== '' || whole)
      .reverse()
    for (const s of starts) {
      // "and" opens a name only after the other party ('JANE DOE ("Borrower"), and ...').
      if (
        /\band\s+$/.test(s[0]) &&
        !/(?:^|,|\d{5}|Borrower|Mortgagor|Grantor|Trustor|[;"”/])\s*$/.test(
          before.slice(0, s.index),
        )
      )
        continue
      const rest = before.slice(s.index + s[0].length)
      // Never reach back across the other party's own defined term.
      if (/["“”'](?:Owner|Borrower|Grantor|Mortgagor|Trustor)s?\b/i.test(rest)) break
      const described =
        /,?\s+(?:an?|whose|its|which|organized|having|with|as|being|and its successors)\s/i.exec(
          rest,
        )
      const name = (described ? rest.slice(0, described.index) : rest)
        .replace(/^[\s;:.,]*(?:the\s+)?/i, '')
        .replace(/^(?:Mortgagee|Beneficiary|Lender|Trustee)\b[\s,]*/i, '')
        .replace(/[\s,]+(?:and)?$/i, '')
      if (!/^[A-Z0-9]/.test(name) || name.length > 100) continue
      // The tail of an address is not a name: look further back.
      if (
        /\b\d{5}(?:-\d{4})?$|\b(?:P\.?\s?O\.? Box|Street|St|Ave|Avenue|Road|Rd|Suite|Drive|Dr|Blvd|Lane|Way)\b/i.test(
          name,
        )
      )
        continue
      if (/\b(?:Borrower|Mortgagor|Grantor|Trustor|address)\b/i.test(name)) break
      return name
    }
  }
  return null
}

function tidyLender(value        )                {
  let v = stripWatermark(value).split(
    /(?:^|[\s.]+)Lender\s*is\s*an?\b|\s+Lender'?s address|\.\s+Lender\b|,\s+an?\s+(?=[A-Za-z])|\s+as\s+(?:beneficiary|lender|mortgagee)\b|\s*\((?:herein\w*|the)?\s*["“”]|\.?\s+(?:ICE Mortgage Technology|Wolters Kluwer|DocMagic|Ellie Mae)\b|\s+whose address\b/i,
  )[0]
  v = v
    .replace(/^[ .,;:]+|[ .,;:]+$/g, '')
    .replace(/,\s*In$/, ', Inc') // OCR dropped the c of "Inc."
    .replace(
      /,?\s+(?:L\.?\s?L\.?\s?C|I\.\s?I\.\s?C|L[IU1]C|I[LI1]C|LL[CO(]?)\.?$/i, // OCR reads L as I
      ', LLC',
    ) // LIC / LL / LL( misreads
  if (!v || /^an?\s+(?!&)|organized and existing/i.test(v)) return null // "A & D MORTGAGE" is a name
  return v.replace(/[^A-Za-z]/g, '').length >= 5 ? v : null // a few stray letters are not a lender
}

// A figure like 150,228.00 / 150.228.00 / 1,443, 750.00 / 325,000. / 513,739.0 / 6,037,000/00.
// Thousands may use "," or "." (OCR swaps them); only a final two-digit group counts as cents.
const MONEY = String.raw`(\d{1,3}(?:\s?[.,]\s?\d{3})+|\d{4,9})(?:\s?[.,/]\s?(\d{1,2}))?(?!\d)`
function amountOf(whole        , decimals                    )                {
  const value = Number(whole.replace(/\D/g, '') + '.' + (decimals?.length === 2 ? decimals : '00'))
  return value >= 1000 ? value : null // a loan amount, never a fee or a misread cents figure
}

export function extract(input        )         {
  const text = deaccent(input)
  const flat = text.replace(/\s+/g, ' ')

  // MERS MIN: 18 digits passing Luhn, next to a MIN label or starting with 1 (MERS org ids do).
  const mins                                                   = []
  for (const m of flat.matchAll(/(?<![\d-])(\d[\d\- ]{16,26}\d)(?!\d)/g)) {
    const digits = m[1].replace(/\D/g, '')
    if (digits.length !== 18 || !luhn(digits)) continue
    const label = /MIN\b[^0-9]{0,30}$/.test(flat.slice(Math.max(0, m.index - 40), m.index))
    if (label || digits.startsWith('1')) mins.push({ label, at: m.index, digits })
  }
  mins.sort((x, y) => Number(y.label) - Number(x.label) || x.at - y.at)
  const mers_min = mins[0]?.digits ?? null

  // Loan amount: "(U.S. $216,997.00)", tolerant to a stray character and 0-1 decimals,
  // never the "15 U.S.C. § 7001" citation.
  let loan_amount                = null
  const us = new RegExp(
    String.raw`U\.?\s?S\.?(?!\.?\s?C\b)[^\d$]{0,4}[$S]\s*` + MONEY, // OCR may read "$" as "S"
  ).exec(flat)
  if (us) loan_amount = amountOf(us[1], us[2])
  if (loan_amount === null) {
    // Figures lost after "Dollars (U.S. $": the amount written in words just before them is
    // the instrument's own amount. Never fall through to another note it mentions.
    const lost = /Dollars\s*\(?\s*U\.?\s?S\.?\s*\$\s*(?!\s*\d)/i.exec(flat)
    if (lost) loan_amount = amountInWords(flat.slice(Math.max(0, lost.index - 260), lost.index + 7))
  }
  if (loan_amount === null) {
    // Label lost: the first $NNN,NNN inside the "Note" definition only.
    const n = /promissory note|"Note" means/i.exec(flat)
    if (n) {
      const window = flat.slice(n.index, n.index + 900).split(/later than|"Riders"/i)[0]
      const m = new RegExp(String.raw`\$\s?` + MONEY).exec(window)
      if (m) loan_amount = amountOf(m[1], m[2])
    }
  }
  if (loan_amount === null) {
    // Other instruments name the principal in their own words: credit lines, reverse
    // mortgages, commercial and agency loans. Recording fees and taxes never use these phrases.
    const m = new RegExp(
      String.raw`(?:principal (?:amou\w*|sum|balance)|Note Amount|in the (?:sum|amount) of|credit limit|Maximum Principal Balance|Maximum Credit)[^$]{0,140}?\$\s?` +
        MONEY,
      'i',
    ).exec(flat)
    if (m) loan_amount = amountOf(m[1], m[2])
  }
  if (loan_amount === null) {
    // Any "... Dollars ($NNN,NNN.NN)" whose figures equal the words written before them.
    for (const m of flat.matchAll(
      new RegExp(
        // "Dollars (U.S. $1,000.00)", "dollars & no cents (U.S. ) 146,000.00)" (the $ read as a
        // bracket): safe only because the words must equal the figures.
        String.raw`Dollars(?:\s*(?:&|and)\s*no\s*cents)?\W{0,8}(?:U\.?\s?S\.?\s*)?[$)(]?\s?` +
          MONEY,
        'gi',
      ),
    )) {
      const value = amountOf(m[1], m[2])
      const words = amountInWords(flat.slice(Math.max(0, m.index - 260), m.index + 7))
      if (value !== null && words !== null && Math.abs(words - value) < 0.5) {
        loan_amount = value
        break
      }
    }
  }

  // Dates. "the 9th day of May, 2025" reads as "May 9, 2025".
  const dated = flat.replace(
    /\b(\d{1,2})\s*(?:st|nd|rd|th)?\s+day\s+of\s+([A-Za-z]{3,10})\.?,?\s*(\d{4})/gi,
    '$2 $1, $3',
  )
  const noteMatch =
    new RegExp(String.raw`promissory note dated\s+` + DATE, 'i').exec(dated) ??
    new RegExp(String.raw`\bnote,?\s+dated\s+` + DATE, 'i').exec(dated) ??
    new RegExp(String.raw`\bis dated\s+(?:as of\s+)?` + DATE, 'i').exec(dated) ??
    new RegExp(String.raw`(?:Note|Agreement)\b[^.]{0,60}?\bdated\s+` + DATE, 'i').exec(dated) ??
    // The instrument's own date: "THIS MORTGAGE is made on May 9, 2025", "THIS HOMESTEAD
    // LIEN CONTRACT AND DEED OF TRUST dated March 18, 2026", "This Mortgage is made this
    // 9th day of May, 2025".
    new RegExp(
      String.raw`\b(?:THIS|This)\s+(?:[A-Z][A-Za-z,'-]*\s+){1,9}?(?:is\s+|was\s+)?(?:made|dated|executed)\b[^.]{0,20}?` +
        DATE,
    ).exec(dated)
  const note_date = noteMatch ? parseDate(noteMatch[1]) : null
  const maturityMatch =
    new RegExp(String.raw`later than\s+` + DATE, 'i').exec(dated) ??
    new RegExp(String.raw`\blater\b[^.]{0,30}?than\W[^.]{0,15}?` + DATE, 'i').exec(dated) ??
    // Credit lines, balloon and commercial notes state the maturity date directly.
    new RegExp(
      String.raw`(?:maturity date,?\s*(?:of|is|shall be)?|matures? on|maturing on|due (?:and payable )?(?:upon|on))\s*,?\s*` +
        DATE,
      'i',
    ).exec(dated)
  const maturity_date = maturityMatch ? parseDate(maturityMatch[1]) : null

  // Borrower(s)
  let raw                = null
  let onePerLine = false
  let m                         =
    /(?:\(A\)\s*\W{0,2}Borrower\W{0,3}|Borrower[»"”'’])\s*(?:is|a|i|1s|ls)\s+(.+?)(?:,?\s*curren\w*\s+resid|,?\s*\w*ntly\s+\w*s\w?ding\b|\s+residing\s+at\b|\.?\s*Borrower is t\w{0,3}\s|\n\s*Borrower is|[\s•.]*\(B\)|[\s•.]*["“]?Lender["”]?\s+is\b)/is.exec(
      text,
    )
  if (m && m[1].length < 300) raw = m[1]
  if (raw === null) {
    // Older forms: "THIS MORTGAGE is made on May 9, 2025. The mortgagor is JANE DOE, A SINGLE WOMAN."
    m =
      /\bThe\s+(?:mortgagor|grantor|trustor)s?\s+(?:is|are)\s+(.+?)(?:\.\s|,?\s+whose (?:mailing )?address|\s*\()/i.exec(
        flat,
      )
    // A name starts with a capital: "the Mortgagor is justly indebted" is not one.
    if (m && m[1].length < 300 && /^[A-Z]/.test(m[1])) raw = m[1]
  }
  if (raw === null) {
    m =
      /(?<![A-Za-z])by[\W_]*\s*(.+?)\s*(?:[\W_]*[[I]?NOTE:|\(individually and collectively)/is.exec(
        text,
      )
    if (m && m[1].length < 200) [raw, onePerLine] = [m[1].replaceAll('_', ' '), true]
  }
  if (raw === null) {
    m = /given by\s+(.+?),\s+(?:an?)\s.{0,200}?as (?:trustor|grantor|mortgagor)/i.exec(flat)
    if (m) raw = m[1]
  }
  if (raw === null) {
    // "between X (referred to below as "Owner")", "among X, whose address is ... ("Grantor")",
    // "between the Mortgagor, X (herein "Borrower")".
    m =
      /\b(?:between|among)\s+(?:the\s+(?:Mortgagor|Grantor|Trustor),?\s+)?(.+?)\s*\((?:herein(?:after)?|referred to below as|the|collectively)?[^()"“”]{0,40}["“”']{0,2}(?:Owner|Borrower|Grantor|Mortgagor|Trustor)s?["“”']{0,3}\)/i.exec(
        flat,
      )
    if (m && m[1].length < 300) raw = m[1].replace(/,\s*whose address is.*?(?=\s+and\s+|$)/gi, '')
  }
  if (raw === null) {
    // Business, private and subordinate mortgages: "is made by X, a Florida limited liability
    // company, (hereinafter referred to as the "Borrower")", "by X and Y, Husband and Wife, with
    // principal address of ... (the "Mortgagors")", "(herein, the "Borrower" or "Mortgagor")".
    raw = namedBefore(flat, 'Borrower') ?? namedBefore(flat, 'Mortgagor')
  }
  if (raw === null) {
    // Label lost under a watermark: the first line of the Parties section.
    m = /\bParties\b[^\n]*\n\W*(?:\(A\)\s*)?([^\n]+)/.exec(text)
    if (m) raw = m[1]
  }
  const borrowers = raw === null ? null : splitNames(raw, onePerLine)

  // Lender
  let lender                = null
  for (const l of text.matchAll(
    /(?:\([A-Z]\)\s*\W{0,2}(?:The\s+)?[LDBbl]?[eE]nder\W{0,3}\w?|Lender[»"”'’]\w?)\s*(?:is\b|Ys\b|1s\b|ls\b|[;:])\s*([^\n]+)/gi,
  )) {
    lender = tidyLender(l[1])
    // "the beneficiary ..." is wording; "The Federal Savings Bank" is a name.
    if (lender && !/^[Tt]he\s+[a-z]/.test(lender)) break
    lender = null
  }
  if (lender === null) {
    // Deeds of trust: "The beneficiary is TowneBank, which is organized ..."
    const b =
      /\bThe beneficiary (?:is|under this \w+ \w+ is)\s+([A-Z][^,;]{2,80}?)(?:,|\s+which\b|\s+whose\b|\s*\()/.exec(
        flat,
      )
    if (b) lender = tidyLender(b[1])
  }
  if (lender === null) {
    // "in favor of X (the "Lender" or "Mortgagee")", or commercial forms with "Mortgagee" alone.
    const named = namedBefore(flat, 'Lender') ?? namedBefore(flat, 'Mortgagee')
    if (named) lender = tidyLender(named)
  }
  if (lender === null) {
    m = /for the benefit of\s+(.+?),\s+an?\s/i.exec(flat)
    if (m && m[1].length < 120) lender = tidyLender(m[1])
  }
  if (lender === null) {
    m =
      /\band\s+([A-Z][A-Za-z0-9 .,&'-]{2,80}?),\s+whose address is[^()]{0,200}\(referred to below as "?Lender"?\)/.exec(
        flat,
      )
    if (m) lender = tidyLender(m[1])
  }
  if (lender === null) {
    // Label lost: the company line printed just above the lender's own street address.
    const a = /Lender'?s address is\s+(\d+\s+[A-Za-z0-9 .]{6,40})/i.exec(flat)
    if (a) {
      const key = a[1]
        .toUpperCase()
        .replace(/[^A-Z0-9]/g, '')
        .slice(0, 14)
      const lines = text.split('\n')
      for (let k = 1; k < lines.length; k++) {
        if (
          !lines[k]
            .toUpperCase()
            .replace(/[^A-Z0-9]/g, '')
            .startsWith(key)
        )
          continue
        const prev = lines[k - 1].trim()
        if (
          /\b(LLC|L\.L\.C|Inc|Corp|Corporation|Company|Bank|N\.A|Mortgage|Lending|Funding|Credit Union|Loans?|Financial|Group)\b/i.test(
            prev,
          )
        ) {
          lender = tidyLender(prev)
          break
        }
      }
    }
  }

  // Program: FHA / VA / USDA markers beat the GSE uniform-instrument footer.
  const program                 =
    /FHA Case|Modified for FHA|HUD Handbook|\bFHA\s+(?:[A-Z][a-z]+\s+){0,2}(?:Deed of Trust|Mortgage)\b|\bFHA\s+DEED OF TRUST\b/i.test(
      flat,
    )
      ? 'FHA'
      : /VA Case|Modified for VA|Veterans Affairs|VA Guaranteed|\b\d{2}-\d{2}-\d-\d{6,8}\b/i.test(
            flat,
          )
        ? 'VA'
        : /Rural Housing|Rural Development|USDA/i.test(flat)
          ? 'USDA'
          : /Fannie\s*Mae\s*\/\s*Freddie\s*Mac|UNIFORM INSTRUMENT/i.test(flat)
            ? 'GSE'
            : null

  // Prepayment: a named rider, else the program rule (FHA/VA/USDA/GSE instruments have none).
  const prepayment_penalty =
    /Prepayment\s+(Fee\s+|Penalty\s+)?Rider|Prepayment\s+(Fee|Penalty)\b[^.]{0,60}?\bRider/i.test(
      flat,
    )
      ? true
      : program
        ? false
        : null

  return {
    borrowers,
    lender,
    loan_amount,
    note_date,
    maturity_date,
    term_months: termFromDates(note_date, maturity_date),
    mers_min,
    program,
    prepayment_penalty,
    parcel_id: parcelId(text),
    ...instrumentFacts(text),
  }
}

// Parcel (tax account) number as printed on the instrument: next to the property address
// ("APN #:", "Parcel ID Number:", "Tax/Parcel ID Number:") or in the header ("PIN:", which on
// these forms is the Parcel Identification Number). Specific labels win over "PIN".
// ---------- facts the instrument states about itself ----------

// The riders list ('"Riders" means ... [X] Adjustable Rate Rider [ ] Condominium Rider ...').
// A rider is ticked when a tick mark directly precedes its name and not ticked when an empty
// box does. OCR reads an empty box as "[ ]", "]", "I", "L", "J", "_", "•" and the like, and
// a ticked one as "X", "×", "[X]" or, LiveText above all, "*". A rider printed with no box at
// all is unknown: the lost box may have been the ticked one.
const CHECKED = /^[[(|]?[xX×☒☑✓✔Ⓧ*][\])|IlJ1]?$/
const EMPTY = /^(?:\[\s*[\]J|]?|\[\]|\(\s*\)|[\]|IlJLCUD0Oo•·_—–☐□口▢-]|L\/|LJ|LI|_+)$/

function riderMark(window        , name        )                            {
  const words = name
    .replace(/\./g, String.raw`\.?`)
    .split(' ')
    .join(String.raw`\s*`)
  const m = new RegExp(String.raw`(\[\s*[^\]\s]?\s*\]|\S{0,4})\s*` + words, 'i').exec(window)
  if (!m) return null
  const mark = m[1]
  if (CHECKED.test(mark)) return true
  if (EMPTY.test(mark)) return false
  // Nothing in front of the name, or the end of the previous rider's name.
  if (mark === '' || /^(?:ider|der|er|r|s)$/i.test(mark)) return 'absent'
  return null
}

export function riderTicked(flat        , name        )                 {
  // The definition's label may be garbled; the list's own lead-in then finds it.
  const list =
    /"?Riders"?\s*means/i.exec(flat) ??
    /following Riders are to be|check box(?:es)? as applicable/i.exec(flat)
  if (!list) return null
  const window = flat.slice(list.index, list.index + 900)
  const mark = riderMark(window, name)
  return mark === 'absent' ? null : mark
}

// An address ends at its ZIP code; without one, at the defined term or the next clause that
// OCR ran into it ('(herein "Property', 'Address")', 'This Property includes').
function trimAddress(v        )         {
  // The ZIP comes after the street and city: a 5-digit house number ("22203 Main") is not it.
  const zip = /^(.*?[A-Za-z].*?\b\d{5}(?:-\d{4})?)(?!\d)/.exec(v)
  if (zip) return zip[1]
  return v.split(
    /\s*\(\s*(?:herein\s*)?["“”']{0,2}\s*Property\b|["“”']{1,2}\s*Property Address|\bAddress["”']*\)|\bThis Property includes|\bTOGETHER\b/i,
  )[0]
}

// Street and city labels printed under the blanks: "[Street]", "(City]", "[Zip Codel".
function tidyPhrase(v        , max        )                {
  // Watermark pieces ("UNCERTIFIED COPY" read as "NCERT", "UNC") are not part of the text.
  const t = stripWatermark(v, 3)
    .replace(
      /[[(|]\s*(?:Str\w*|Ci[lt]\w*|Zip\s*Cod\w*|State|County)\s*[\])|]?|\b(?:city|street)l\b|\bIStre\w*/gi,
      ' ',
    )
    .replace(/[[(]\s*(?:Type|Name) of Recording Jurisd\w*\s*[\])|]/gi, ' ')
    .replace(/\s[|!]+(?=\s)/g, ' ')
    .replace(/\s+/g, ' ')
    .replace(/^[\s:,.]+|[\s:,(]+$/g, '')
    .trim()
  return t.length >= 6 ? t.slice(0, max) : null
}

export function instrumentFacts(text        ) {
  const flat = text.replace(/\s+/g, ' ')
  // Trustee of a deed of trust: '(C) "Trustee" is NAME.' or '... to NAME, as trustee'.
  let trustee_name                = null
  const t =
    /"?Trustee"?\s+is\s+(.+?)(?:\.\s+Trustee'?s (?:mailing )?address|,?\s+whose address|\.\s+The term|\s+Trustee'?s address|\s+with an address|\.\s*\(D\))/i.exec(
      flat,
    )
  if (t) trustee_name = tidyPhrase(t[1].replace(/^.*\b(?:Instrument|Agreement)\s+is\s+/i, ''), 120)
  // '...; Soto Law, as trustee ("Trustee"); and ...'
  if (!trustee_name) {
    const named = namedBefore(flat, 'Trustee')
    if (named) trustee_name = tidyPhrase(named, 120)
  }
  if (!trustee_name) {
    const to = /\bto\s+([A-Z][A-Za-z0-9 .,&'-]{3,80}?),\s+(?:as\s+)?trustee\b/.exec(flat)
    if (to) trustee_name = tidyPhrase(to[1], 120)
  }
  // "which currently has the address of 1 Main St [Street] City [City], Texas 75001 [Zip Code]
  // ("Property Address")", "which has the address of ... (herein "Property Address")".
  let property_address                = null
  // A party's own mailing address ("MERS ... which has the address of P.O. Box 2026") is not
  // the property's; nor is any P.O. Box.
  for (const a of flat.matchAll(
    /\bhas the address of\s+(.+?)(?=\(\s*(?:herein\s+)?["“]{0,2}Property Address|TO HAVE AND TO HOLD|TOGETHER WITH|Borrower covenants|\bhas the address of|$)/gi,
  )) {
    const before = flat
      .slice(Math.max(0, a.index - 160), a.index)
      .split(/[.;]\s/)
      .at(-1)  // the same sentence only
    // '... ("MERS"), which has the address of', '..., Inc., which has the address of'
    if (
      /(?:\([^()]{0,80}\)|\b(?:Inc|LLC|Corporation|Company|MERS|Bank|N\.A)\.?)\s*,?\s*(?:which|who|that)?\s*$/i.test(
        before,
      )
    )
      continue
    const v = tidyPhrase(trimAddress(a[1].slice(0, 200)), 200)
    // A street, not only "Texas 77070"; never a P.O. Box.
    if (v && v.split(/\s+/).length >= 3 && !/^P\.?\s?O\.?\s*Box\b/i.test(v)) {
      property_address = v
      break
    }
  }
  if (!property_address) {
    // A "Property Address: 1 Main St, City, ST 12345" line in the header or beside the parcel.
    const line = /^.*?\bProperty Address\s*[:#]\s*(\d[^\n]{8,150})$/im.exec(text)
    if (line) property_address = tidyPhrase(line[1], 200)
  }
  if (!property_address) {
    // A line-of-credit form: "The Real Property or its address is commonly known as 1 Main St,
    // City, FL 32225. The Real Property tax identification number is ...", up to the ZIP code.
    const known = /\baddress is commonly known as\s+(\d.{5,180}?\b\d{5}(?:-\d{4})?)\b/i.exec(flat)
    if (known) property_address = tidyPhrase(known[1], 200)
  }
  // Legal description as written (often "See Exhibit A") before the address clause.
  let legal_description                = null
  const l =
    /(?:described property located in the|following described (?:real )?property)(?:(?!APN|A\.P\.N|Parcel|Tax\b)[^:]){0,160}?(?::|County of [A-Za-z]+\s*\.|(?:[[(]\s*(?:Type|Name) of Recording Jurisd\w*\s*[\])|]\s*){2})\s*(.{6,1500}?)(?=\s+(?:APN|A\.P\.N|Parcel ID|Tax\s*\/?\s*Parcel|(?:which\s+)?(?:currently\s+)?has the address|Property Address|TOGETHER WITH|TO HAVE AND TO HOLD))/i.exec(
      flat,
    )
  if (l) legal_description = tidyPhrase(l[1], 600)
  if (!legal_description) {
    // The lead-in was lost but the instrument points to its exhibit: 'SEE LEGAL DESCRIPTION
    // ATTACHED HERETO AND MADE A PART HEREOF AS "EXHIBIT A".', 'more particularly described
    // on Exhibit A attached hereto and incorporated herein'.
    const see =
      /\b(SEE\s+(?:ATTACHED\s+)?(?:LEGAL DESCRIPTION|EXHIBIT|SCHEDULE)\b.{0,120}?)(?:\.(?=\s)|(?=\s+(?:APN|A\.P\.N|Parcel|which|BORROWER|TOGETHER|TO HAVE|The Real Property or its address)))/i.exec(
        flat,
      ) ??
      /more particularly described (?:on|in)\s+((?:the\s+)?Exhibit\s*"?A"?.{0,80}?)(?=\s*\(|\.\s)/i.exec(
        flat,
      )
    if (see) legal_description = tidyPhrase(see[1], 600)
  }
  // A page footer read into the text ("TEXAS-Single Family-Fannie Mae/Freddie Mac UNIFORM
  // INSTRUMENT") is not part of the description.
  if (legal_description)
    legal_description = tidyPhrase(
      legal_description.split(
        /\s+\S{0,8}\s*-?\s*(?:Sing\w*\s+Famil|Fannie\s*Ma[ce]|UNIFORM INSTRUMENT)/i,
      )[0],
      600,
    )
  const condominium_rider = riderTicked(flat, 'Condominium Rider')
  const pud_rider = riderTicked(flat, 'Planned Unit Development Rider')
  const arm = riderTicked(flat, 'Adjustable Rate Rider')
  const interest_rate_type = arm === true ? 'Adjustable' : arm === false ? 'Fixed' : null
  const second = riderTicked(flat, 'Second Home Rider')
  const loan_purpose = /PURCHASE MONEY/i.test(flat)
    ? 'Purchase'
    : /renewal and extension|\brefinanc/i.test(flat)
      ? 'Refinance'
      : null
  const lien_priority = /\b(?:subordinate|second|junior)\s+lien\b/i.test(flat)
    ? 'SecondLien'
    : /\bfirst lien\b/i.test(flat)
      ? 'FirstLien'
      : null
  return {
    trustee_name,
    property_address,
    legal_description,
    condominium_rider,
    pud_rider,
    interest_rate_type: interest_rate_type                                 ,
    loan_purpose: loan_purpose                                   ,
    lien_priority: lien_priority                                     ,
    occupancy: second === true ? ('SecondHome'         ) : null,
  }
}

const PARCEL_LABELS = [
  String.raw`A\.?\s?P\.?\s?N\.?\s*\/\s*Tax\s*I\.?D\.?`,
  String.raw`A\.?\s?P\.?\s?N\.?`,
  String.raw`Assessor'?s?\s+Parcel\s*(?:No\.?|Number|#|I\.?D\.?)`,
  String.raw`Tax\s*\/?\s*Parcel\s*(?:I\.?D\.?)?\s*(?:No\.?|Number\(?s?\)?|#)?`,
  String.raw`Parcel\s*(?:I\.?D\.?|Identification)\s*(?:No\.?|Number\s*\(?s?\)?|#)?`,
  String.raw`Tax\s+Account\s+Number\(?s?\)?(?:\s+of\s+Real\s+Property)?`,
  String.raw`Tax\s+I\.?D\.?\s+or\s+PIN\s*#?`,
  String.raw`(?:Property|Folio)\s*(?:I\.?D\.?|No\.?|Number)`,
  String.raw`(?:Real Property\s+)?tax identification number is`,
  String.raw`\bRE\s?#`, // Duval County real estate number
  String.raw`\bPIN\b`,
].map(
  (label) =>
    new RegExp(String.raw`(?:^|[^A-Za-z])(?:` + label + String.raw`)\s*[#:.]?\s*[#:]?\s*(.*)`, 'i'),
)

export function parcelId(text        )                {
  const lines = text.split('\n')
  for (const label of PARCEL_LABELS) {
    for (const [i, line] of lines.entries()) {
      const m = label.exec(line)
      if (!m) continue
      // The value follows the label, or sits alone on the next line.
      const rest = m[1].trim() || (lines[i + 1] ?? '').trim()
      const token = /^[A-Z0-9][A-Z0-9.-]*[A-Z0-9]/i.exec(rest.split(/\s+which\b/i)[0])?.[0]
      if (!token) continue
      const digits = token.replace(/\D/g, '')
      // A parcel number has digits; an 18-digit Luhn-valid number is a MERS MIN, not a parcel.
      if (digits.length < 4 || (digits.length === 18 && luhn(digits))) continue
      return token.replace(/[.]$/, '').toUpperCase()
    }
  }
  return null
}

// ---- mortgage/checks.ts ----
// Consistency checks that need no model and no second source: they compare what the
// instrument says with itself and with the county index. They do not change any field;
// they label each record so a county gate (and the transform) can judge the extraction.


                                                       
                      
                                                                                    
                                                                              
                                          
                                                                   
 

const SMALL                         = {
  ZERO: 0,
  ONE: 1,
  TWO: 2,
  THREE: 3,
  FOUR: 4,
  FIVE: 5,
  SIX: 6,
  SEVEN: 7,
  EIGHT: 8,
  NINE: 9,
  TEN: 10,
  ELEVEN: 11,
  TWELVE: 12,
  THIRTEEN: 13,
  FOURTEEN: 14,
  FIFTEEN: 15,
  SIXTEEN: 16,
  SEVENTEEN: 17,
  EIGHTEEN: 18,
  NINETEEN: 19,
  TWENTY: 20,
  THIRTY: 30,
  FORTY: 40,
  FIFTY: 50,
  SIXTY: 60,
  SEVENTY: 70,
  EIGHTY: 80,
  NINETY: 90,
}
const SCALE                         = {
  THOUSAND: 1e3,
  MILLION: 1e6,
  BILLION: 1e9,
}
const WORDS = [...Object.keys(SMALL), 'HUNDRED', ...Object.keys(SCALE)]

// Map an OCR token to a number word, tolerating one slip ("THOUSAN", "SEVENTV").
function numberWord(token        )                {
  const t = token.toUpperCase().replace(/[^A-Z]/g, '')
  if (t.length < 3) return t === 'AND' ? 'AND' : null
  if (t === 'AND') return 'AND'
  if (WORDS.includes(t)) return t
  // OCR reads a capital T as I: "IWO", "Iwo", "IHIRTY".
  if (t[0] === 'I' && WORDS.includes('T' + t.slice(1))) return 'T' + t.slice(1)
  let best                = null
  let score = 0.85
  for (const w of WORDS) {
    const r = similarity(t, w)
    if (r >= score) [best, score] = [w, r]
  }
  return best
}

// The loan amount as written in words before "Dollars", e.g.
// "TWO HUNDRED NINE THOUSAND AND 00/100 Dollars (U.S. $209,000.00)". Null when absent.
export function amountInWords(text        )                {
  const flat = text.replace(/\s+/g, ' ')
  for (const m of flat.matchAll(/Dollars/gi)) {
    // "... DOLLARS AND 85 CENTS": the cents follow; read at the next "Dollars".
    if (/^\s*AND\s+(?:\d{2}|NO)\s+CENTS/i.test(flat.slice(m.index + 7, m.index + 30))) continue
    const before = flat.slice(Math.max(0, m.index - 260), m.index)
    // Cents: "AND 00/100", "AND NO/100", "and 95/100ths"; asterisks and dashes are filler.
    const cents =
      /(\d{2}|NO)\s*\/\s*100(?:THS)?[\s*.-]*$/i.exec(before) ??
      /DOLLARS\s+AND\s+(\d{2}|NO)\s+CENTS[\s*.-]*$/i.exec(before) // "... DOLLARS AND 85 CENTS Dollars"
    const head = cents ? before.slice(0, cents.index) : before
    const tokens = head
      .replace(/[*_.,]/g, ' ')
      .replace(/&/g, ' AND ')
      .split(/[\s-]+/)
      .filter(Boolean)
    const run           = []
    for (let i = tokens.length - 1; i >= 0; i--) {
      const w = numberWord(tokens[i])
      if (!w) break
      run.unshift(w)
    }
    while (run[0] === 'AND') run.shift()
    if (!run.some((w) => w !== 'AND')) continue
    let total = 0
    let current = 0
    for (const w of run) {
      if (w === 'AND') continue
      if (w in SMALL) current += SMALL[w]
      else if (w === 'HUNDRED') current = (current || 1) * 100
      else {
        total += (current || 1) * SCALE[w]
        current = 0
      }
    }
    const value = total + current + (cents && /\d/.test(cents[1]) ? Number(cents[1]) / 100 : 0)
    if (value >= 1000) return value
  }
  return null
}

const days = (a        , b        ) => (Date.parse(b) - Date.parse(a)) / 86400000

export function checkRecord(
  record   
                              
                            
                           
                              
                    
   ,
  texts          , // reading-order text of each engine
  recordDate        , // from the county index receipt
)         {
  let amount_words          = 'skip'
  if (record.loan_amount !== null) {
    const written = texts.map(amountInWords).filter((v)              => v !== null)
    if (written.length)
      amount_words = written.some((v) => Math.abs(v - record.loan_amount ) < 0.5) ? 'pass' : 'fail'
  }
  let dates          = 'skip'
  const recorded = /^\d{4}-\d{2}-\d{2}/.exec(recordDate)?.[0]
  if (record.note_date || record.end_date) {
    dates = 'pass'
    if (record.note_date && recorded && days(record.note_date, recorded) < -1) dates = 'fail'
    if (record.note_date && record.end_date && record.end_date <= record.note_date) dates = 'fail'
    // A note years older than its recording is possible (modifications) but worth a look.
    if (dates === 'pass' && record.note_date && recorded && days(record.note_date, recorded) > 730)
      dates = 'warn'
  }
  const term          =
    record.term_months === null
      ? 'skip'
      : record.term_months % 12 === 0 && record.term_months <= 600
        ? 'pass'
        : 'warn'
  const engines          = record.review.some((r) => r.startsWith('engines disagree'))
    ? 'fail'
    : 'pass'
  return { amount_words, dates, term, engines }
}

// ---- mortgage/lexicon.ts ----
// Extraction record -> Elephant lexicon `loan` (Mortgage data group).
//
// Follows the published `loan` class (lexicon manifest, 2026-12-17): 22 required keys and no
// others, all nullable except `loan_identifier` ("<FIPS>:<instrument>"). The legal description
// is no longer a loan field. Values come from the document
// as extracted, or from the county index receipt (recording date). Nothing is inferred
// beyond the parser's own rules; a field the document did not show stays null.

export const loanKeys = [
  'borrower_count',
  'condominium_rider_indicator',
  'end_date',
  'interest_rate_type',
  'lender_name',
  'lien_priority_type',
  'loan_amount',
  'loan_closing_date',
  'loan_identifier',
  'loan_purpose_type',
  'loan_term_months',
  'mers_mortgage_identification_number',
  'mortgage_type',
  'note_amount',
  'note_date',
  'note_rate_percent',
  'occupancy',
  'planned_unit_development_rider_indicator',
  'prepayment_penalty_indicator',
  'property_address_as_written',
  'recording_date',
  'trustee_name',
]         
                                                             

                                            
                          
                           
 

const list = (v         ) => (Array.isArray(v) && v.length ? v : null)

// Dates that cannot be true are left out rather than published: a note dated after its own
// recording, a maturity on or before the note date, or a term over 50 years (an OCR misread
// such as 2086 for 2056). The extraction record keeps them, flagged by its checks.
function possibleDates(record           ) {
  let note = (record.note_date                 ) ?? null
  let end = (record.end_date                 ) ?? null
  let term = (record.term_months                 ) ?? null
  const recorded = /^\d{4}-\d{2}-\d{2}/.exec(record.recordDate ?? '')?.[0]
  if (note && recorded && Date.parse(note) - Date.parse(recorded) > 86400000) {
    note = null
    term = null
  }
  if ((note && end && end <= note) || (term !== null && term > 600)) {
    end = null
    term = null
  }
  return { note, end, term }
}

export function toLoan(record           , fips        )       {
  const names = list(record.borrower_names)
  const dates = possibleDates(record)
  return {
    borrower_count: names ? names.length : null,
    condominium_rider_indicator: record.condominium_rider ?? null,
    end_date: dates.end,
    interest_rate_type: record.interest_rate_type ?? null,
    lender_name: record.lender_name ?? null,
    lien_priority_type: record.lien_priority ?? null,
    loan_amount: record.loan_amount ?? null,
    loan_closing_date: null, // not stated separately on a recorded instrument
    loan_identifier: `${fips}:${record.instrumentNumber}`,
    loan_purpose_type: record.loan_purpose ?? null,
    loan_term_months: dates.term,
    mers_mortgage_identification_number: record.mers_min ?? null,
    mortgage_type: record.mortgage_type ?? null,
    note_amount: record.note_amount ?? null,
    note_date: dates.note,
    note_rate_percent: null, // a recorded instrument does not state the note rate
    occupancy: record.occupancy ?? null,
    planned_unit_development_rider_indicator: record.pud_rider ?? null,
    prepayment_penalty_indicator: record.prepayment_penalty_indicator ?? null,
    property_address_as_written: record.property_address ?? null,
    recording_date: /^\d{4}-\d{2}-\d{2}/.exec(record.recordDate ?? '')?.[0] ?? null,
    trustee_name: record.trustee_name ?? null,
  }
}

// The `loan` class constraints, checked locally (elephant-cli validates the full group).
const ENUMS                                                 = {
  interest_rate_type: ['Fixed', 'Adjustable'],
  lien_priority_type: ['FirstLien', 'SecondLien', 'ThirdLien', 'FourthLien'],
  loan_purpose_type: ['Refinance', 'Purchase', 'MortgageModification', 'Unknown'],
  mortgage_type: [
    'Conventional',
    'Va',
    'UsdaRuralDevelopment',
    'LocalAgency',
    'Fha',
    'PublicAndIndianHousing',
    'StateAgency',
  ],
  occupancy: ['SecondHome', 'PrimaryResidence', 'Investment'],
}
const DATES = ['end_date', 'loan_closing_date', 'note_date', 'recording_date']         
const NUMBERS = ['loan_amount', 'note_amount', 'note_rate_percent']         
const INTEGERS = ['borrower_count', 'loan_term_months']         
const BOOLEANS = [
  'condominium_rider_indicator',
  'planned_unit_development_rider_indicator',
  'prepayment_penalty_indicator',
]         

export function validateLoan(loan      )           {
  const errors           = []
  for (const k of loanKeys) if (!(k in loan)) errors.push(`${k}: missing`)
  if (
    typeof loan.loan_identifier !== 'string' ||
    !/^[0-9]{5}:\S(.*\S)?$/.test(loan.loan_identifier)
  )
    errors.push('loan_identifier: must be <5-digit FIPS>:<instrument>')
  const mers = loan.mers_mortgage_identification_number
  if (mers !== null && !(typeof mers === 'string' && /^[0-9]{18}$/.test(mers)))
    errors.push('mers_mortgage_identification_number: 18 digits')
  for (const [k, allowed] of Object.entries(ENUMS)) {
    const v = loan[k              ]
    if (v !== null && !allowed .includes(v          )) errors.push(`${k}: ${String(v)} not allowed`)
  }
  for (const k of DATES) {
    const v = loan[k]
    if (
      v !== null &&
      !(typeof v === 'string' && /^\d{4}-\d{2}-\d{2}$/.test(v) && !isNaN(Date.parse(v)))
    )
      errors.push(`${k}: not a date`)
  }
  for (const k of NUMBERS) {
    const v = loan[k]
    if (
      v !== null &&
      !(
        typeof v === 'number' &&
        isFinite(v) &&
        v >= 0 &&
        Math.abs(Math.round(v * 100) - v * 100) < 1e-6 // whole cents, despite float error
      )
    )
      errors.push(`${k}: not a currency amount`)
  }
  for (const k of INTEGERS)
    if (loan[k] !== null && !Number.isInteger(loan[k])) errors.push(`${k}: not an integer`)
  for (const k of BOOLEANS)
    if (loan[k] !== null && typeof loan[k] !== 'boolean') errors.push(`${k}: not true/false`)
  for (const k of ['lender_name', 'trustee_name', 'property_address_as_written']         )
    if (loan[k] !== null && typeof loan[k] !== 'string') errors.push(`${k}: not text`)
  return errors
}

// Share of loans with each key filled.
export function completion(loans        ) {
  const n = loans.length || 1
  return Object.fromEntries(
    loanKeys.map((k) => [
      k,
      Math.round((loans.filter((l) => l[k] !== null).length / n) * 100) / 100,
    ]),
  )
}

// ---- mortgage/place.ts ----
// Where a mortgage was recorded, and the address it secures as the lexicon's `normalized_address`.
//
// A prepared input from `elephant-cli prepare fetch` carries no receipt: only the document and
// its `request_identifier` ("<county>-or:<instrument>", as each county workflow lists it). The
// county gives the loan identifier's FIPS code, the state and the county name; the instrument
// number is the recorder's. The address is the one the document prints ("which currently has
// the address of ..."), split into the class's parts; a part it does not show stays null.

                                                                   

// Every county a county-scripts workflow lists, by the prefix of its request identifiers.
// `county` is the lexicon's county_name.
export const counties                        = {
  hillsborough: { fips: '12057', state: 'FL', county: 'Hillsborough' },
  duval: { fips: '12031', state: 'FL', county: 'Duval' },
  'lake-fl': { fips: '12069', state: 'FL', county: 'Lake' },
  'osceola-fl': { fips: '12097', state: 'FL', county: 'Osceola' },
  'pasco-fl': { fips: '12101', state: 'FL', county: 'Pasco' },
  'pinellas-fl': { fips: '12103', state: 'FL', county: 'Pinellas' },
  'polk-fl': { fips: '12105', state: 'FL', county: 'Polk' },
  cobb: { fips: '13067', state: 'GA', county: 'Cobb' },
  fulton: { fips: '13121', state: 'GA', county: 'Fulton' },
  gwinnett: { fips: '13135', state: 'GA', county: 'Gwinnett' },
  maricopa: { fips: '04013', state: 'AZ', county: 'Maricopa' },
  pima: { fips: '04019', state: 'AZ', county: 'Pima' },
  'pinal-az': { fips: '04021', state: 'AZ', county: 'Pinal' },
  'sacramento-ca': { fips: '06067', state: 'CA', county: 'Sacramento' },
  'san-bernardino': { fips: '06071', state: 'CA', county: 'San Bernardino' },
  'san-diego-ca': { fips: '06073', state: 'CA', county: 'San Diego' },
  clark: { fips: '32003', state: 'NV', county: 'Clark' },
  wake: { fips: '37183', state: 'NC', county: 'Wake' },
  mecklenburg: { fips: '37119', state: 'NC', county: 'Mecklenburg' },
  chatham: { fips: '37037', state: 'NC', county: 'Chatham' },
  hoke: { fips: '37093', state: 'NC', county: 'Hoke' },
  lee: { fips: '37105', state: 'NC', county: 'Lee' },
  sampson: { fips: '37163', state: 'NC', county: 'Sampson' },
  vance: { fips: '37181', state: 'NC', county: 'Vance' },
  bexar: { fips: '48029', state: 'TX', county: 'Bexar' },
  collin: { fips: '48085', state: 'TX', county: 'Collin' },
  dallas: { fips: '48113', state: 'TX', county: 'Dallas' },
  denton: { fips: '48121', state: 'TX', county: 'Denton' },
  harris: { fips: '48201', state: 'TX', county: 'Harris' },
  tarrant: { fips: '48439', state: 'TX', county: 'Tarrant' },
}

// "hillsborough-or:2026000001" -> the county and the instrument number, each null when unknown.
export function fromIdentifier(id         )                                                     {
  const m = typeof id === 'string' ? /^(.+?)-or:(\S(?:.*\S)?)$/.exec(id) : null
  if (!m) return { place: null, instrument: null }
  return { place: counties[m[1]] ?? null, instrument: m[2] }
}

// The county the text names ("County of Hillsborough", "HILLSBOROUGH COUNTY, FLORIDA"), when
// exactly one known county matches.
export function fromText(text        )               {
  const found = Object.values(counties).filter((p) =>
    new RegExp(
      `\\bCounty of ${p.county}\\b|\\b${p.county} County\\b`.replaceAll(' ', '\\s+'),
      'i',
    ).test(text),
  )
  return found.length === 1 ? found[0] : null
}

// The recorder's stamp on each page: "Instrument #: 2026000001, Pg 2 of 19". The number the
// pages agree on most; the date is page 1's, read by either engine ("..., Pg 1 of 19, 12/9/2026 4:47 PM").
export function fromStamp(pages          )   
                           
                           
  {
  const counts = new Map                ()
  for (const page of pages)
    for (const m of page.matchAll(
      /\b(?:Instrument|INSTR|CFN|Doc(?:ument)?)\s*(?:No\.?|Number|#)\s*:?\s*(\d[\d-]{5,}\d)\b/gi,
    ))
      counts.set(m[1], (counts.get(m[1]) ?? 0) + 1)
  const instrument = [...counts].sort((a, b) => b[1] - a[1])[0]?.[0] ?? null
  // Page 1's stamp lines (one per engine): the first that holds a real date. The time can run
  // into the year ("12/9/20264:38:27 PM").
  const dates = (pages[0] ?? '')
    .split('\n')
    .filter((l) => instrument && l.includes(instrument))
    .map((l) => /\b(\d{1,2})\/(\d{1,2})\/(20\d{2})/.exec(l))
    .map((d) => d && `${d[3]}-${d[1].padStart(2, '0')}-${d[2].padStart(2, '0')}`)
    .filter(
      (d)              => !!d && !isNaN(Date.parse(d)) && new Date(d).toISOString().startsWith(d),
    )
  return { instrument, recordDate: dates[0] ?? null }
}

const STATES                         = {
  ALABAMA: 'AL',
  ALASKA: 'AK',
  ARIZONA: 'AZ',
  ARKANSAS: 'AR',
  CALIFORNIA: 'CA',
  COLORADO: 'CO',
  CONNECTICUT: 'CT',
  DELAWARE: 'DE',
  'DISTRICT OF COLUMBIA': 'DC',
  FLORIDA: 'FL',
  GEORGIA: 'GA',
  HAWAII: 'HI',
  IDAHO: 'ID',
  ILLINOIS: 'IL',
  INDIANA: 'IN',
  IOWA: 'IA',
  KANSAS: 'KS',
  KENTUCKY: 'KY',
  LOUISIANA: 'LA',
  MAINE: 'ME',
  MARYLAND: 'MD',
  MASSACHUSETTS: 'MA',
  MICHIGAN: 'MI',
  MINNESOTA: 'MN',
  MISSISSIPPI: 'MS',
  MISSOURI: 'MO',
  MONTANA: 'MT',
  NEBRASKA: 'NE',
  NEVADA: 'NV',
  'NEW HAMPSHIRE': 'NH',
  'NEW JERSEY': 'NJ',
  'NEW MEXICO': 'NM',
  'NEW YORK': 'NY',
  'NORTH CAROLINA': 'NC',
  'NORTH DAKOTA': 'ND',
  OHIO: 'OH',
  OKLAHOMA: 'OK',
  OREGON: 'OR',
  PENNSYLVANIA: 'PA',
  'RHODE ISLAND': 'RI',
  'SOUTH CAROLINA': 'SC',
  'SOUTH DAKOTA': 'SD',
  TENNESSEE: 'TN',
  TEXAS: 'TX',
  UTAH: 'UT',
  VERMONT: 'VT',
  VIRGINIA: 'VA',
  WASHINGTON: 'WA',
  'WEST VIRGINIA': 'WV',
  WISCONSIN: 'WI',
  WYOMING: 'WY',
}
const CODES = new Set(Object.values(STATES))
const DIRECTIONS                         = {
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
// The class's street_suffix_type values (USPS abbreviations), and the words they stand for.
const SUFFIX_CODES = new Set(
  (
    'Aly Anx Arc Ave Bch Bg Bgs Blf Blfs Blvd Bnd Br Brg Brk Brks Btm Byp Byu Cir Cirs Clb Clf ' +
    'Clfs Cmn Cmns Cor Cors Cp Cpe Cres Crk Crse Crst Cswy Ct Ctr Ctrs Cts Curv Cv Cvs Cyn Dl Dm ' +
    'Dr Drs Dv Est Ests Expy Ext Exts Fall Fld Flds Fls Flt Flts Frd Frds Frg Frgs Frk Frks Frst ' +
    'Fry Ft Fwy Gdn Gdns Gln Glns Grn Grns Grv Grvs Gtwy Hbr Hbrs Hl Hls Holw Hts Hvn Hwy Inlt ' +
    'Is Isle Iss Jct Jcts Knl Knls Ky Kys Land Lck Lcks Ldg Lf Lgt Lgts Lk Lks Ln Lndg Loop Mall ' +
    'Mdw Mdws Mews Ml Mls Mnr Mnrs Msn Mt Mtn Mtns Mtwy Nck Opas Orch Oval Park Pass Path Pike ' +
    'Pkwy Pl Pln Plns Plz Pne Pnes Pr Prt Prts Psge Pt Pts Radl Ramp Rd Rdg Rdgs Rds Riv Rnch Row ' +
    'Rpd Rpds Rst Rte Rue Run Shl Shls Shr Shrs Skwy Smt Spg Spgs Spur Sq Sqs St Sta Stra Strm ' +
    'Sts Ter Tpke Trak Trce Trfy Trl Trlr Trwy Tunl Un Uns Upas Via Vis Vl Vlg Vlgs Vly Vlys Vw ' +
    'Vws Walk Wall Way Ways Wl Wls Xing Xrd Xrds'
  ).split(' '),
)
const SUFFIX_WORDS                         = {
  ALLEY: 'Aly',
  AV: 'Ave',
  AVE: 'Ave',
  AVENUE: 'Ave',
  BEND: 'Bnd',
  BLUFF: 'Blf',
  BOULEVARD: 'Blvd',
  BRANCH: 'Br',
  BRIDGE: 'Brg',
  BROOK: 'Brk',
  BYPASS: 'Byp',
  CANYON: 'Cyn',
  CAUSEWAY: 'Cswy',
  CENTER: 'Ctr',
  CIRCLE: 'Cir',
  CLIFF: 'Clf',
  CLUB: 'Clb',
  COMMON: 'Cmn',
  CORNER: 'Cor',
  COURSE: 'Crse',
  COURT: 'Ct',
  COURTS: 'Cts',
  COVE: 'Cv',
  CREEK: 'Crk',
  CRESCENT: 'Cres',
  CREST: 'Crst',
  CROSSING: 'Xing',
  CROSSROAD: 'Xrd',
  CURVE: 'Curv',
  DALE: 'Dl',
  DRIVE: 'Dr',
  ESTATE: 'Est',
  ESTATES: 'Ests',
  EXPRESSWAY: 'Expy',
  EXTENSION: 'Ext',
  FALLS: 'Fls',
  FERRY: 'Fry',
  FIELD: 'Fld',
  FIELDS: 'Flds',
  FLAT: 'Flt',
  FLATS: 'Flts',
  FOREST: 'Frst',
  FORGE: 'Frg',
  FORK: 'Frk',
  FORT: 'Ft',
  FREEWAY: 'Fwy',
  GARDEN: 'Gdn',
  GARDENS: 'Gdns',
  GATEWAY: 'Gtwy',
  GLEN: 'Gln',
  GREEN: 'Grn',
  GROVE: 'Grv',
  HARBOR: 'Hbr',
  HAVEN: 'Hvn',
  HEIGHTS: 'Hts',
  HIGHWAY: 'Hwy',
  HILL: 'Hl',
  HILLS: 'Hls',
  HOLLOW: 'Holw',
  INLET: 'Inlt',
  ISLAND: 'Is',
  JUNCTION: 'Jct',
  KEY: 'Ky',
  KNOLL: 'Knl',
  LAKE: 'Lk',
  LAKES: 'Lks',
  LANDING: 'Lndg',
  LANE: 'Ln',
  LODGE: 'Ldg',
  MANOR: 'Mnr',
  MEADOW: 'Mdw',
  MEADOWS: 'Mdws',
  MILL: 'Ml',
  MOUNT: 'Mt',
  MOUNTAIN: 'Mtn',
  ORCHARD: 'Orch',
  PARKWAY: 'Pkwy',
  PASSAGE: 'Psge',
  PINES: 'Pnes',
  PLACE: 'Pl',
  PLAIN: 'Pln',
  PLAINS: 'Plns',
  PLAZA: 'Plz',
  POINT: 'Pt',
  POINTE: 'Pt',
  PORT: 'Prt',
  PRAIRIE: 'Pr',
  RANCH: 'Rnch',
  RAPIDS: 'Rpds',
  REST: 'Rst',
  RIDGE: 'Rdg',
  RIVER: 'Riv',
  ROAD: 'Rd',
  ROUTE: 'Rte',
  SHOAL: 'Shl',
  SHORE: 'Shr',
  SHORES: 'Shrs',
  SKYWAY: 'Skwy',
  SPRING: 'Spg',
  SPRINGS: 'Spgs',
  SQUARE: 'Sq',
  STATION: 'Sta',
  STREAM: 'Strm',
  STREET: 'St',
  SUMMIT: 'Smt',
  TERRACE: 'Ter',
  TRACE: 'Trce',
  TRAIL: 'Trl',
  TRAILER: 'Trlr',
  TUNNEL: 'Tunl',
  TURNPIKE: 'Tpke',
  VALLEY: 'Vly',
  VIEW: 'Vw',
  VILLAGE: 'Vlg',
  VILLE: 'Vl',
  VISTA: 'Vis',
  WY: 'Way',
}
const suffixOf = (word        ) => {
  const w = word.replace(/\.$/, '').toUpperCase()
  const code = w.charAt(0) + w.slice(1).toLowerCase()
  return SUFFIX_WORDS[w] ?? (SUFFIX_CODES.has(code) ? code : null)
}
const UNIT = /^(?:APT|APARTMENT|UNIT|STE|SUITE|#|LOT|BLDG|NO)\.?$/i

                                 
                              
                                            
                            
                                   
                                             
                                
                    
                          
                           
                            
                                      
                             
                      
 

// "1 Example Court, Lithia, Florida 33547" -> the lexicon's normalized_address. `place`
// is the recording county: its state stands when the text shows none, and its county_name.
export function toAddress(printed                           , place              ) {
  const tokens = (printed ?? '').toUpperCase().replace(/,/g, ' , ').split(/\s+/).filter(Boolean)
  let postal                = null
  let plus                = null
  const zip = /^(\d{5})(?:-(\d{4}))?$/.exec(tokens.at(-1) ?? '')
  if (zip) {
    tokens.pop()
    postal = zip[1]
    plus = zip[2] ?? null
  }
  while (tokens.at(-1) === ',') tokens.pop()
  let state                = null
  for (const n of [3, 2, 1]) {
    const words = tokens.slice(-n).join(' ').replace(/\./g, '')
    const code = STATES[words] ?? (n === 1 && CODES.has(words) ? words : null)
    if (tokens.length > n && code) {
      state = code
      tokens.splice(-n)
      break
    }
  }
  while (tokens.at(-1) === ',') tokens.pop()
  // The city follows the last comma or, with none, the street's suffix (and its unit).
  const comma = tokens.lastIndexOf(',')
  let street = comma > 0 ? tokens.slice(0, comma) : tokens
  let city = comma > 0 ? tokens.slice(comma + 1) : []
  if (comma < 0) {
    const at = street.findLastIndex((t, i) => i > 1 && suffixOf(t))
    const after = at > 0 && (DIRECTIONS[street[at + 1]] ? at + 2 : at + 1)
    // ...and its unit ("Apt 4B")
    const end = after && UNIT.test(street[after] ?? '') && street[after + 1] ? after + 2 : after
    if (end) {
      city = street.slice(end)
      street = street.slice(0, end)
    }
  }
  street = street.filter((t) => t !== ',')
  const number = /^\d+[A-Z]?(?:-\d+)?$/.test(street[0] ?? '') ? street.shift()  : null
  let unit                = null
  const marker = street.findIndex((t, i) => i > 0 && UNIT.test(t))
  if (marker > 0 && street[marker + 1]) {
    unit = street.slice(marker + 1).join(' ')
    street = street.slice(0, marker)
  }
  // "4100 Example Cypress Circle 202": a number after the suffix is the unit.
  if (!unit && street.length > 2 && /^\d+[A-Z]?$/.test(street.at(-1) ) && suffixOf(street.at(-2) ))
    unit = street.pop() 
  let post                = null
  if (street.length > 2 && DIRECTIONS[street.at(-1) ] && suffixOf(street.at(-2) ))
    post = DIRECTIONS[street.pop() ]
  let suffix                = null
  if (street.length > 1 && suffixOf(street.at(-1) )) suffix = suffixOf(street.pop() )
  let pre                = null
  if (street.length > 1 && DIRECTIONS[street[0]]) pre = DIRECTIONS[street.shift() ]
  // The class's street name has no direction words of its own.
  const name = street.filter((t) => !/^(?:N|S|E|W|NE|NW|SE|SW)$/.test(t)).join(' ')
  const cityName = city
    .join(' ')
    .replace(/[^A-Z\s\-']/g, '')
    .replace(/\s+/g, ' ')
    .trim()
  const address                    = {
    street_number: number,
    street_pre_directional_text: pre,
    street_name: name || null,
    street_suffix_type: suffix,
    street_post_directional_text: post,
    unit_identifier: unit,
    route_number: null,
    city_name: cityName || null,
    state_code: state ?? place?.state ?? null,
    postal_code: postal,
    plus_four_postal_code: plus,
    country_code: 'US',
  }
  if (place) address.county_name = place.county
  return address
}

// ---- mortgage/record.ts ----
// From OCR text to an extraction record: how the two engines combine, which fields are read
// again from the next page, and the record's own field names. The node runs the OCR and
// stores the record; everything that decides a value is here.



                                          
                                                   
                       
                
                                 
                  
 

const keyFields = ['loan_amount', 'note_date', 'maturity_date']         
const mortgageType = {
  FHA: 'Fha',
  VA: 'Va',
  USDA: 'UsdaRuralDevelopment',
  GSE: 'Conventional',
}
// Fields read again from the following page when the first pages left them blank: the
// property clause, parcel number and riders often continue there. Party names and the MERS
// MIN are defined on the first pages only.
const nextPageFields = [
  'loan_amount',
  'note_date',
  'maturity_date',
  'term_months',
  'program',
  'prepayment_penalty',
  'parcel_id',
  'trustee_name',
  'property_address',
  'legal_description',
  'condominium_rider',
  'pud_rider',
  'interest_rate_type',
  'loan_purpose',
  'lien_priority',
  'occupancy',
]         

const isBlank = (v         ) => v === null || v === undefined || (Array.isArray(v) && !v.length)
const sameValue = (a         , b         ) => JSON.stringify(a) === JSON.stringify(b)
const engineOrder = (t                                  ) =>
  (['vision', 'livetext']         ).filter((e) => t[e] !== undefined)

// A county cover sheet (e-recording receipt, return-to page) carries none of the instrument's
// own wording; the mortgage itself then starts on the next page. It is short; a full page of an
// instrument is not, whatever its wording.
export function isCoverSheet(text        ) {
  const lines = text.split('\n').filter((l) => l.trim()).length
  return (
    lines < 40 &&
    !/Borrower\W{0,3}\s*(is|a|i)\b|DEFINITIONS|Security Instrument|promissory note|trustor|mortgagor|grantor|"Owner"|"Lender"/i.test(
      text,
    )
  )
}

// Each engine's reading-order text of the first pages -> one reading. Vision first; LiveText
// fills a field only when Vision left it blank. Blank or disagreeing key fields go to review.
export function read(texts       )          {
  const order = engineOrder(texts)
  const results = Object.fromEntries(order.map((e) => [e, extract(texts[e] )]))            
                          
   
  const fields = {}                                                
  const sources                         = {}
  const review           = []
  for (const name of fieldNames) {
    const engine = order.find((e) => !isBlank(results[e] [name]))
    fields[name] = engine ? results[engine] [name] : null
    if (engine) sources[name] = engine
  }
  for (const name of keyFields) {
    if (isBlank(fields[name])) review.push('missing ' + name)
    const [a, b] = order.map((e) => results[e] [name])
    if (order.length === 2 && !isBlank(a) && !isBlank(b) && !sameValue(a, b))
      review.push('engines disagree on ' + name)
  }
  return { fields: fields          , sources, review }
}

// Whether the next page is worth reading: a field it often carries is still blank.
export function needsNextPage(reading         ) {
  return nextPageFields.some((f) => isBlank(reading.fields[f]))
}

// The reading, with blanks filled from each engine's text of the first pages plus the next.
export function readWithNextPage(reading         , texts       )          {
  const fields = { ...reading.fields }                           
  const sources = { ...reading.sources }
  for (const engine of engineOrder(texts)) {
    const again = extract(texts[engine] )                           
    for (const f of nextPageFields)
      if (isBlank(fields[f]) && !isBlank(again[f])) {
        fields[f] = again[f]
        sources[f] = engine
      }
  }
  return { fields: fields          , sources, review: [...reading.review] }
}

// A parcel number printed on a skipped county cover sheet, Vision first.
export function coverParcel(reading         , texts       )          {
  if (reading.fields.parcel_id) return reading
  for (const engine of engineOrder(texts)) {
    const id = parcelId(texts[engine] )
    if (id)
      return {
        fields: { ...reading.fields, parcel_id: id },
        sources: { ...reading.sources, parcel_id: engine },
        review: [...reading.review],
      }
  }
  return reading
}

// The record's fields and checks. `texts` is each engine's text of every page read.
export function finish(
  reading         ,
  recordDate        ,
  texts       ,
)   
                                 
                                 
                  
                
  {
  const f = reading.fields
  const term = termFromDates(f.note_date, f.maturity_date) ?? f.term_months
  const review = reading.review.filter(
    (r) => !keyFields.some((k) => r === 'missing ' + k && !isBlank(f[k])),
  )
  const fields = {
    loan_amount: f.loan_amount,
    note_amount: f.loan_amount,
    note_date: f.note_date,
    end_date: f.maturity_date,
    term_months: term,
    mortgage_type: f.program ? mortgageType[f.program] : null,
    prepayment_penalty_indicator: f.prepayment_penalty,
    mers_min: f.mers_min,
    parcel_id: f.parcel_id,
    trustee_name: f.trustee_name,
    property_address: f.property_address,
    legal_description: f.legal_description,
    condominium_rider: f.condominium_rider,
    pud_rider: f.pud_rider,
    interest_rate_type: f.interest_rate_type,
    loan_purpose: f.loan_purpose,
    lien_priority: f.lien_priority,
    occupancy: f.occupancy,
    // Names read from the document. The county index stays the source of truth for parties.
    lender_name: f.lender,
    borrower_names: f.borrowers,
  }
  const checks = checkRecord(
    {
      loan_amount: f.loan_amount,
      note_date: f.note_date,
      end_date: f.maturity_date,
      term_months: term,
      review,
    },
    Object.values(texts).filter((t)              => typeof t === 'string'),
    recordDate,
  )
  return { fields, sources: reading.sources, review, checks }
}

// ---------- one document ----------

// One OCR'd page: each engine's reading-order text (orderPage applied by the caller).
                                                      

// The pages' text per engine, numbered from 1 as the parser expects.
function textsOf(pages            )        {
  const texts        = {}
  for (const engine of ['vision', 'livetext']         ) {
    if (!pages.length || pages.some((p) => typeof p[engine] !== 'string')) continue
    texts[engine] = pages.map((p, i) => `=== PAGE ${i + 1} ===\n` + p[engine]).join('\n')
  }
  return texts
}

// How many pages the host should OCR: up to two of the instrument, a cover sheet before them,
// and the page after them, where the property clause often continues.
export const pagesToRead = 4

// The extraction record of one document from its first pages. A short county cover sheet is
// skipped (its parcel number still counts); fields still blank after the first two pages of
// the instrument are read again with the next page.
export function record(
  pages            ,
  recordDate        ,
)   
                                 
                                 
                  
                
                                                          
  {
  const cover = pages.length > 1 && isCoverSheet(pages[0].vision ?? pages[0].livetext ?? '')
  const start = cover ? 1 : 0
  const first = pages.slice(start, start + 2)
  let reading = read(textsOf(first))
  const used = first.map((_, i) => start + i + 1)
  // The property facts (parcel number, address) often follow on a later page: keep reading the
  // pages already OCR'd while one is still blank.
  const more             = []
  for (let n = start + 2; n < pages.length && needsNextPage(reading); n++) {
    more.push(pages[n])
    reading = readWithNextPage(reading, textsOf([...first, ...more]))
    used.push(n + 1)
  }
  if (cover) reading = coverParcel(reading, textsOf([pages[0]]))
  const all = textsOf(used.map((n) => pages[n - 1]))
  return { ...finish(reading, recordDate, all), pages: used }
}

// ---- mortgage/transform.ts ----
// The Mortgage group of the Elephant lexicon, written by the Elephant CLI from a prepared input:
//
//   captures.json {"sourceUrl", "request_identifier", "captures": [{"name", "path", "type"}]}
//   captures/<name>.pdf     the archived document
//   captures/receipt.json   optional (the mining node's): the loans, and per loan its PDF capture
//   parcel.json, address.json  optional Seed: the county's parcel and address records
//
// `elephant-cli prepare fetch` writes the first two only: one document, and its
// request_identifier ("hillsborough-or:2026000001") naming the county and the instrument. The
// node's receipt names them instead. Whatever neither says comes from the document: the
// recorder's stamp ("Instrument #: 2026000001, Pg 1 of 19, 12/9/2026") and the county it names.
//
// `elephant-cli transform --data-group Mortgage` runs `handler` below. It OCRs each loan's PDF
// with the CLI's ocr() (Apple Vision and LiveText on macOS, Tesseract on Linux), reads it with
// `record`, and writes each loan with the address it secures and its borrowers:
//   loan -loan_has_address-> address           normalized_address: the Seed's, or the printed one
//   parcel -parcel_has_loan-> loan            only with a Seed (parcel.json)
//   person|company -person_has_loan|company_has_loan-> loan
// With a Seed, the address and parcel are the Seed's own records (same content, same CID), so the
// loan joins the county's property. Without one, the address is the one the document prints,
// split into the lexicon's parts (place.ts), and the group is a Seedless Mortgage group. The CLI
// embeds the PDF as a source_document (`transform --embed-captures`); the group has no file.




                                                          
                          
                       
                           
                                  
                                  
 

// The property's seed for a record, or why the loan is held back. `parcelIdentifier` is the
// county handler's rule (county-scripts `<county>/handler.js`); without one every loan is held.
export function seed(
  rec                  ,
  parcelIdentifier                                     ,
)                                                         {
  if (!rec.parcel_id) return { held: 'no parcel number on the document' }
  if (!parcelIdentifier)
    return {
      held: 'no parcel rule for this county (its county-scripts handler has no parcelIdentifier)',
    }
  const parcel = parcelIdentifier(rec.parcel_id)
  if (!parcel)
    return { held: `parcel ${rec.parcel_id} is not in ${rec.county}'s parcel number form` }
  if (typeof rec.property_address !== 'string')
    return {
      held: "no property address on the document (the property's Seed is its address and parcel)",
    }
  return { parcel, address: rec.property_address }
}

const ORG =
  /\b(?:LLC|L\.L\.C|INC|TRUST|CORP|CORPORATION|COMPANY|LP|LLP|LTD|BANK|ASSOCIATION|HOLDINGS|PROPERTIES|INVESTMENTS?|PARTNERS|FUND|CHURCH|MINISTRIES)\b/i
const ROLE = /\b(?:TRUSTEE|TR|ET UX|ET VIR)\b\.?/gi
const SUFFIXES                         = { JR: 'Jr.', SR: 'Sr.', II: 'II', III: 'III', IV: 'IV' }
// The person name patterns allow a capital only at the start of each word part
// ("Mcconnell", not "McConnell"; "Smith-Jones", "O'Sample").
const capitalize = (w        ) =>
  w.toLowerCase().replace(/(^|[-' ])([a-z])/g, (_, sep        , c        ) => sep + c.toUpperCase())
const PERSON_NAME = /^[A-Z][a-z]*(?:[ \-',.][A-Za-z][a-z]*)*$/

// A borrower name as printed -> a person's name parts, or null when it is not clearly one.
export function personName(name        ) {
  const words = name
    .replace(ROLE, ' ')
    .replace(/[^A-Za-z\-' ]/g, ' ')
    .split(/\s+/)
    // OCR leaves stray marks at a word's edges ("JOHN' SMITH"): a name never starts or ends
    // with an apostrophe or hyphen.
    .map((w) => w.replace(/^['-]+|['-]+$/g, ''))
    .filter(Boolean)
  const last = words.at(-1)?.toUpperCase()
  const suffix = last && SUFFIXES[last] ? SUFFIXES[last] : null
  if (suffix) words.pop()
  if (words.length < 2) return null
  const first = capitalize(words[0])
  const lastName = capitalize(words.at(-1) )
  const middle = words.length > 2 ? capitalize(words.slice(1, -1).join(' ')) : null
  if (!PERSON_NAME.test(first) || !PERSON_NAME.test(lastName)) return null
  if (middle && !/^[A-Z][a-zA-Z\s\-',.]*$/.test(middle)) return null
  return { first_name: first, middle_name: middle, last_name: lastName, suffix_name: suffix }
}

// What the node puts in captures/receipt.json. A prepared input with no receipt is read as one
// loan (see `receiptOf`): what it cannot tell is null until the document's text fills it.
                       
                     
           
                                   
                                    
                             
                        
                         
                      
       
                                                                         
                                                                                                               
      
 

// captures.json, as `elephant-cli prepare fetch` writes it.
                 
                    
                                    
                                                            
 

                
                                                                                 
                                            
                                            
                                                                                
                                                       
                                                                                               
 

// OCR runs inside the handler: about 1.5 s a page with Vision and LiveText, documents up to 100 pages.
export const config = { timeoutMs: 300000 }

// Write a Seed record. `elephant-cli transform` leaves the seed's records to the handler; `package`
// writes them itself (reserved names). Either way it is the seed's record, so the same CID.
async function seedRecord(writeJson                      , name        , value        ) {
  try {
    await writeJson(name, value)
  } catch (error) {
    if (!/Reserved output name/.test(String(error))) throw error
  }
}

// The loans to write: the node's receipt when the input has one, or else the one document
// `prepare fetch` captured, its county and instrument from captures.json's request_identifier.
export async function receiptOf(helpers                                        )                   {
  const listed = helpers.input.captures?.captures
  if (!listed || listed.some((c) => c.name === 'receipt'))
    return JSON.parse(await helpers.readCapture('receipt'))           
  const pdf = listed.find((c) => c.type === 'pdf' || /\.pdf$/i.test(c.path))
  if (!pdf) throw Error('The input has neither a receipt nor a PDF capture to read')
  const id = helpers.input.captures?.request_identifier ?? null
  const { place, instrument } = fromIdentifier(id)
  return {
    fips: place?.fips ?? null,
    loans: [
      {
        instrumentNumber: instrument,
        requestIdentifier: id,
        recordDate: null,
        state: place?.state ?? null,
        county: place?.county ?? null,
        sourceUrl: helpers.input.captures?.sourceUrl,
        document: pdf.name,
      },
    ],
  }
}

// Elephant CLI Transform v2 entry point (`--data-group Mortgage`).
export async function handler(helpers         ) {
  const { input, readCapture, readCaptureBytes, ocr, writeJson, writeRelationship } = helpers
  if (input.parcel) await seedRecord(writeJson, 'parcel', input.parcel)
  if (input.address) await seedRecord(writeJson, 'address', input.address)
  const receipt = await receiptOf(helpers)
  let k = 0
  for (const loan of receipt.loans) {
    k++
    const pages             = []
    // Only the first pages: the fields are there (record reads no further), and a long document
    // costs no more than a short one. An elephant-cli before `pages` reads every page.
    if ('document' in loan)
      pages.push(...ocr(readCaptureBytes(loan.document), { engines: true, pages: pagesToRead }))
    for (const page of 'pages' in loan ? loan.pages : []) {
      const text           = {}
      for (const engine of ['vision', 'livetext']         )
        if (page[engine]) text[engine] = await readCapture(page[engine] )
      pages.push(text)
    }
    // What the receipt left unknown, from the document: the recorder's stamp, the county named.
    const texts = pages.map((p) => [p.vision, p.livetext].filter(Boolean).join('\n'))
    const stamp = fromStamp(texts)
    const known = receipt.fips ? Object.values(counties).find((c) => c.fips === receipt.fips) : null
    const place = known ?? fromText(texts.join('\n'))
    const fips = receipt.fips ?? place?.fips ?? null
    const instrumentNumber = loan.instrumentNumber ?? stamp.instrument
    const recordDate = loan.recordDate ?? stamp.recordDate
    if (!fips || !instrumentNumber)
      throw Error(
        `Cannot name loan ${k}: no ${fips ? 'instrument number' : 'county FIPS code'} in the receipt, request_identifier or document`,
      )
    const { fields } = record(pages, recordDate ?? '')
    const rec = {
      ...loan,
      instrumentNumber,
      recordDate,
      ...fields,
    }                                                               
    const loanName = `loan_${k}`
    await writeJson(loanName, toLoan(rec, fips))
    if (input.parcel)
      await writeRelationship({
        type: 'parcel_has_loan',
        name: `parcel_has_loan_${k}`,
        from: 'parcel',
        to: loanName,
      })
    // The address the loan secures: the Seed's, or else the one its document prints, normalized
    // (the group requires one; a part the document does not show is null).
    const address = input.address ? 'address' : `address_${k}`
    if (!input.address) await writeJson(address, toAddress(rec.property_address, place))
    await writeRelationship({
      type: 'loan_has_address',
      name: `loan_has_address_${k}`,
      from: loanName,
      to: address,
    })
    let b = 0
    for (const raw of rec.borrower_names ?? []) {
      b++
      if (ORG.test(raw)) {
        const name = `company_${k}_${b}`
        await writeJson(name, { name: raw.trim(), sunbiz_document_number: null })
        await writeRelationship({
          type: 'company_has_loan',
          name: `company_has_loan_${k}_${b}`,
          from: name,
          to: loanName,
        })
        continue
      }
      const person = personName(raw)
      if (!person) continue
      const name = `person_${k}_${b}`
      await writeJson(name, {
        ...person,
        prefix_name: null,
        birth_date: null,
        us_citizenship_status: null,
        veteran_status: null,
      })
      await writeRelationship({
        type: 'person_has_loan',
        name: `person_has_loan_${k}_${b}`,
        from: name,
        to: loanName,
      })
    }
  }
}

// ---- mortgage/gate.ts ----
// A county's readiness gate, without any model: how often each field was filled on a sample
// of the county's documents, how often a record contradicts itself or the county index (see
// checks.ts), and which fields got worse than an earlier gate. The node samples and extracts the
// documents; this decides PASS or FAIL.
                                             
                                 
                        
 
                            
              
                
                           
 
                          
                                                                           
                                                                     
                                                                                    
                                                                                
                                                                       
 
export const gateThresholds             = {
  maxAmountMismatch: 1,
  maxDateFailures: 1,
  maxEngineDisagreements: 3,
  minFill: 0.6,
  maxFailedDocuments: 2,
}
const reportedFields = [
  'loan_amount',
  'note_date',
  'end_date',
  'term_months',
  'mers_min',
  'mortgage_type',
  'prepayment_penalty_indicator',
  'parcel_id',
  'lender_name',
  'borrower_names',
]         
const gateKeyFields = ['loan_amount', 'note_date', 'end_date', 'mers_min']         

export function gateReport(
  docs                ,
  thresholds            ,
  baseline                                 ,
) {
  const read = docs.filter((d) => d.record && d.status !== 'missing' && d.status !== 'failed')
  const n = read.length || 1
  const fill = Object.fromEntries(
    reportedFields.map((f) => {
      const filled = read.filter((d) => {
        const v = d.record [f]
        return v !== null && v !== undefined && !(Array.isArray(v) && !v.length)
      }).length
      return [f, Math.round((filled / n) * 100) / 100]
    }),
  )
  const checks                                         = {}
  const failures   
                
                 
                                   
      = []
  for (const d of read) {
    for (const [name, verdict] of Object.entries(d.record .checks ?? {})) {
      checks[name] ??= { pass: 0, fail: 0, warn: 0, skip: 0 }
      checks[name][verdict]++
      if (verdict === 'fail')
        failures.push({
          base: d.base,
          check: name,
          values: Object.fromEntries(
            ['loan_amount', 'note_date', 'end_date', 'term_months'].map((k) => [k, d.record [k]]),
          ),
        })
    }
  }
  const regressions   
                
                 
                   
                  
      = []
  if (baseline)
    for (const d of docs) {
      const before = baseline.get(d.base)
      if (!before) continue
      for (const f of [...gateKeyFields, 'parcel_id', 'mortgage_type', 'term_months']) {
        const [b, a] = [before[f] ?? null, d.record?.[f] ?? null]
        if (b !== null && JSON.stringify(a) !== JSON.stringify(b))
          regressions.push({ base: d.base, field: f, before: b, after: a })
      }
    }
  const count = (name        ) => checks[name]?.fail ?? 0
  const failed = docs.length - read.length
  const reasons           = []
  if (count('amount_words') > thresholds.maxAmountMismatch)
    reasons.push(`${count('amount_words')} loan amounts differ from the amount in words`)
  if (count('dates') > thresholds.maxDateFailures)
    reasons.push(`${count('dates')} documents have impossible dates`)
  if (count('engines') > thresholds.maxEngineDisagreements)
    reasons.push(`${count('engines')} documents where Vision and LiveText disagree`)
  for (const f of ['loan_amount', 'note_date', 'end_date'])
    if (fill[f] < thresholds.minFill)
      reasons.push(
        `${f} filled on ${Math.round(fill[f] * 100)}% of documents (wording the parser may not know)`,
      )
  if (failed > thresholds.maxFailedDocuments) reasons.push(`${failed} documents could not be read`)
  if (regressions.length) reasons.push(`${regressions.length} fields got worse than the baseline`)
  return {
    documents: docs.length,
    read: read.length,
    review: read.filter((d) => d.record .needs_review).length,
    fill,
    checks,
    failures,
    regressions,
    thresholds,
    verdict: reasons.length ? ('FAIL'         ) : ('PASS'         ),
    reasons,
    sample: docs.map((d) => d.base),
  }
}
                                                      

// ---- mortgage/handler.ts ----
// The shared mortgage package: every rule applied to an archived mortgage, from OCR text to the
// lexicon. One handler.js serves both consumers:
//   - the Elephant CLI runs `handler` (Transform v2) to write the Mortgage group;
//   - the mining node imports `orderPage`, `pagesToRead`, `record`, `seed` and the gate to read
//     each document, store its extraction record and prepare the CLI's input.
// The node only runs OCR, pins documents and calls the CLI; changing what is read or how it maps
// to the lexicon is a release of this package, recorded in every record (`method.package`).
// See README "Mortgage package" and types.d.ts. build.js joins these files into one handler.js.
export const version = 'mortgage-1'







