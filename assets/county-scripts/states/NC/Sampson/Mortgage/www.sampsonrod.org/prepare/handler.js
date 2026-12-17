/** @import {CliListInput, CliFetchInput, CliParams, CliBrowserTools, CliPage} from '../../types.js' */
// Logan Systems public land indexes, as an elephant-cli `prepare` workflow (CLI 2.6.0+) that
// needs an attached browser (tools.page). `list` searches the month around one date and
// returns that day's rows; `fetch` repeats the month's search, opens the row's viewer and saves
// its PDF as the capture "document". Each CLI call is its own browser session, so both
// acknowledge the disclaimer first. A changed acknowledgement, verification, fee, or access
// condition stops with an error that asks for operator review.
/** @typedef {{county:string, host:string, codes:string[], notice:string}} Site */
/** @typedef {{county:string,state:string,recordDate:string,instrumentNumber:string,book:string,page:string,docTypeCode:string,requestIdentifier:string}} RecordKey */
/** @typedef {{start:string,end:string,records:ReturnType<typeof normalize>,verified?:string}} Grid */
/** @type {Map<string, Site>} */
const sites = new Map([
  [
    'vance',
    {
      county: 'vance',
      host: 'www.vancencrod.org',
      codes: ['D-T', 'MTG'],
      notice: '079d5ccf630fd3bb19f4923369bda399bbfdfe2e9d7ecd234d7dfbc5d7f2c1da',
    },
  ],
  [
    'sampson',
    {
      county: 'sampson',
      host: 'www.sampsonrod.org',
      codes: ['DEED TRUST'],
      notice: '2fe911ba956233817d9ab2b9fc466d13bc8c2d9e87bc7c5ab2329f3f6f9cad32',
    },
  ],
  [
    'lee',
    {
      county: 'lee',
      host: 'www.leencrod.org',
      codes: ['D T', 'MTG', 'DT&SA', 'DT&AS'],
      notice: '0677df94fb81392da1d2b657fabd23eb911e2ebc88d3778bb6549d80536ea602',
    },
  ],
  [
    'hoke',
    {
      county: 'hoke',
      host: 'www.hokencrod.org',
      codes: ['DT', 'MTG'],
      notice: 'fd9644e17c9720a4bad8cf081a9f4c07935e1ddfdeef5d7baf0d971519cfdbd2',
    },
  ],
  [
    'chatham',
    {
      county: 'chatham',
      host: 'www.chathamncrod.org',
      codes: ['D-T', 'MTG'],
      notice: 'cd7df1091fb4c5e8074998f40006f58963530bfae07ccad456ade2179e17accd',
    },
  ],
])

const approval =
  'Logan requires an approved county (params.county, params.disclaimerApproved === true)'

/** @param {{params?: CliParams}} input */
function site({ params }) {
  const config = sites.get(params?.county ?? '')
  if (!config || params?.disclaimerApproved !== true) throw Error(approval)
  return config
}

/** @param {CliBrowserTools} tools */
function browser(tools) {
  if (!tools.page) throw Error('Logan needs a browser: pass --cdp-url or --bidi-url')
  return tools.page
}

// These scripts operate on visible form controls. Only the URL actually
// displayed by the selected viewer may be passed to the paced PDF fetch.
const ui = String.raw`async raw=>{
  const p=JSON.parse(raw)
  const adaptive=p.action==='image' && p.adaptive===true
  const sleep=ms=>new Promise(resolve=>setTimeout(resolve,ms))
  const visible=sel=>Array.from(document.querySelectorAll(sel)).filter(e=>{
    const box=e.getBoundingClientRect()
    return box.width>0 && box.height>0 && getComputedStyle(e).visibility==='visible'
  })
  const clean=s=>s.replace(/\s+/g,' ').trim()
  const text=()=>clean(document.body.innerText)
  const verifiedDate=()=>/\bLand\)?\s+\d{2}\/\d{2}\/\d{4} to (\d{2}\/\d{2}\/\d{4})/i.exec(text())?.[1]
  const button=prefix=>visible('button').find(e=>clean(e.innerText).startsWith(prefix))
  const tab=prefix=>visible('[role=tab]').find(e=>clean(e.innerText).startsWith(prefix))
  const guard=()=>{
    if(location.origin!==p.origin||/payment required|login required|sign in to (view|continue)|verify you are|captcha|access (is )?denied|too many requests|subscription required|fee required|purchase (copy|document|image)|accept terms|prohibited|automated access|human verification/i.test(text())) throw Error('hold')
    if(/reconnect|unhandled error/i.test(text())) throw Error('connection')
  }
  async function until(test,label,ms=16000){
    const end=Date.now()+ms
    while(Date.now()<end){
      guard()
      const ok=test()
      if(ok) return ok
      await sleep(adaptive?100:300)
    }
    throw Error(label)
  }
  const rows=()=>visible('tr[data-visible-index]')
  const fields=tr=>Array.from(tr.cells).slice(4,9).map(e=>clean(e.innerText))
  try {
    guard()
    if(p.action==='notice'){
      const ack=await until(()=>button('Acknowledge Disclaimer to Begin'),'landing')
      await sleep(1350)
      const t=text()
      const start=t.indexOf('The records on this site are unofficial')
      const end=t.indexOf('Acknowledge Disclaimer to Begin')
      if(start<0||end<start||/waiver|indemn|commercial|redistribut|harvest|automated|penalty|register to search/i.test(t)) throw Error('hold')
      const bytes=new TextEncoder().encode(t.slice(start,end).trim())
      const digest=Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256',bytes)),b=>b.toString(16).padStart(2,'0')).join('')
      if(digest!==p.notice) return {error:'hold',reason:'notice changed'}
      ack.click()
      return {ok:true}
    }
    if(p.action==='full'){
      const full=await until(()=>button('Full System (Indexing'),'menu')
      await sleep(750)
      const verified=verifiedDate()
      full.click()
      return {ok:true,verified}
    }
    if(p.action==='search'){
      const dateTab=await until(()=>tab('Instrument Date'),'date tab')
      await sleep(800)
      dateTab.click()
      const inputs=()=>visible('input')
      await until(()=>text().includes('Instrument Types (sep by ,)')&&inputs()[2]?.getAttribute('aria-describedby')==='date-editor-instructions'&&inputs()[4]?.type==='text','date form')
      if(!/land/i.test(inputs()[0].value)||inputs()[1].value!=='Recorded')throw Error('index type')
      await sleep(600)
      const values=[p.start,p.end,p.codes]
      for(let i=0;i<3;i++){
        const field=inputs()[i+2]
        field.focus()
        await sleep(300)
        field.select()
        field.value=values[i]
        field.dispatchEvent(new InputEvent('input',{bubbles:true,data:values[i],inputType:'insertText'}))
        field.dispatchEvent(new Event('change',{bubbles:true}))
        await sleep(250)
        field.blur()
        await sleep(1000)
      }
      const compact=x=>x.replace(/\b0(\d)\b/g,'$1')
      if(!values.every((v,i)=>compact(inputs()[i+2].value)===compact(v)))throw Error('form values')
      guard()
      const verified=verifiedDate()
      document.querySelector('#btnSearch').click()
      const count=await until(()=>{
        const t=text()
        if(/no matches|maximum number|too many records|exceeds/i.test(t))throw Error('empty or capped')
        const m=/Index Detail \(([\d,]+)\)/.exec(t)
        if(!m||!t.includes(p.start+' thru '+p.end)||!t.includes('Instrument Type : '+p.codes)||t.includes('Loading...'))return false
        const n=Number(m[1].replace(/,/g,''))
        if(n>0 && rows().length===n)return n
      },'results',52000)
      const records=rows().map(fields)
      return {records,count,verified}
    }
    if(p.action==='image'){
      const matches=r=>r.cells.length>=9&&fields(r).every((v,i)=>v===p.fields[i])
      const target=()=>rows().find(matches)
      const previous=visible('embed').map(e=>e.src)
      if(!rows().length){
        const detail=await until(()=>tab('Index Detail ('),'index tab')
        detail.click()
        await until(()=>rows().length,'index rows')
        if(!adaptive) await sleep(800)
      }
      const expanded=visible('button[aria-label=Collapse]')
      if(expanded.length){
        expanded[0].click()
        await until(()=>!visible('button[aria-label=Collapse]').length&&!button('Image - '),'collapse')
        if(!adaptive) await sleep(500)
      }
      const ready=()=>{
        const item=target()
        if(item?.querySelector('button[aria-label=Expand]:enabled')&&!button('Image - '))return item
      }
      const row=adaptive?await until(ready,'index ready'):target()
      const open=row?.querySelector('button[aria-label=Expand]')
      if(!open||button('Image - ')) throw Error('index binding')
      guard()
      open.click()
      const expandedImage=()=>{
        const link=button('Image - ')
        if(!adaptive) return link
        if(link && !link.disabled && row.isConnected && matches(row) &&
            row.querySelector('button[aria-label=Collapse]'))return link
      }
      const image=await until(expandedImage,'image link')
      const pages=Number(/(\d+)\s+page/i.exec(image.innerText)?.[1])
      if(!pages || !row.isConnected || !row.querySelector('[aria-label=Collapse]') || visible('button').filter(b=>clean(b.innerText).startsWith('Image - ')).length!==1)throw Error('image selection')
      if(!adaptive) await sleep(1200)
      guard()
      image.click()
      const read=()=>{
        const inputs=visible('input')
        if(!text().includes('Available Images')||Number(inputs[2]?.value)!==Number(p.fields[2])||Number(inputs[3]?.value)!==Number(p.fields[3]))return
        const docs=visible('embed').filter(x=>/\.pdf(?:$|\?)/i.test(x.src))
        if(docs.length!==1||previous.includes(docs[0].src))return
        return docs[0].src
      }
      const url=await until(read,'viewer',26000)
      // Re-check the same book, page and new URL after the viewer settles.
      await sleep(adaptive?300:1800)
      guard()
      if(read()!==url)throw Error('viewer changed')
      return {url,pages}
    }
    throw Error('unknown action')
  }catch(err){return {error:err.message}}
}`

/** @typedef {{error?:string,ok?:boolean,count?:number,records?:string[][],url?:string,pages?:number,verified?:string}} View */
/** @param {CliPage} page @param {Site} c @param {string} action @param {object} [args] */
async function run(page, c, action, args = {}) {
  const result = /** @type {View} */ (
    await page.evaluate(ui, JSON.stringify({ action, origin: 'https://' + c.host, ...args }))
  )
  if (result?.error === 'hold') throw Error('Logan access requires operator review')
  if (!result || result.error)
    throw Error('Logan ' + action + ': ' + (result?.error ?? 'no result'))
  return result
}

/** @param {string} iso */
function us(iso) {
  return iso.slice(5, 7) + '/' + iso.slice(8, 10) + '/' + iso.slice(0, 4)
}

/** @param {Site} c @param {string} start @param {string} end @param {View} response */
export function normalize(c, start, end, response) {
  if (!response.records?.length || response.count !== response.records.length)
    throw Error('Logan count mismatch')
  const seen = new Map()
  const capturedAt = new Date().toISOString()
  return response.records.flatMap((fields) => {
    const [date, number, book, page, code] = fields
    const match = /^(\d\d)\/(\d\d)\/(\d{4})$/.exec(date)
    if (
      !match ||
      !/^\d+$/.test(book) ||
      !/^\d+$/.test(page) ||
      !/^[\w.-]+$/.test(number) ||
      !c.codes.includes(code)
    )
      throw Error('Invalid Logan instrument')
    const recordDate = match[3] + '-' + match[1] + '-' + match[2]
    if (
      recordDate < start ||
      recordDate > end ||
      new Date(recordDate).toISOString().slice(0, 10) !== recordDate
    )
      throw Error('Stale Logan date')
    // Several NC registers restart their instrument sequence each year.
    const requestIdentifier = c.county + '-or:' + match[3] + '-' + number
    const key = [date, book, page].join(':')
    if (seen.has(requestIdentifier)) {
      if (seen.get(requestIdentifier) !== key) throw Error('Conflicting Logan instrument')
      return []
    }
    seen.set(requestIdentifier, key)
    return [
      {
        schemaVersion: 'elephant.mortgage-index.v1',
        county: c.county,
        state: 'NC',
        recordDate,
        instrumentNumber: number,
        requestIdentifier,
        request_identifier: requestIdentifier,
        docTypeCode: code,
        docType: code === 'MTG' ? 'MORTGAGE' : 'DEED OF TRUST',
        book,
        page,
        source: { vendor: 'logan-systems', capturedAt, host: c.host, key: book + '/' + page },
      },
    ]
  })
}

/** @param {CliPage} page @param {Site} c @param {string} day @returns {Promise<Grid>} */
async function gridFor(page, c, day) {
  const first = day.slice(0, 7) + '-01'
  const last = new Date(Date.UTC(Number(day.slice(0, 4)), Number(day.slice(5, 7)), 0))
    .toISOString()
    .slice(0, 10)
  const start = first < '2019-12-16' ? '2019-12-16' : first
  const end = last > '2026-12-15' ? '2026-12-15' : last
  if (day < start || day > end) throw Error('Logan date outside archive')
  // No WebSocket readiness wait: BiDi browsers (Camoucat) reject it. The notice step instead
  // waits for the acknowledgement button that the live Blazor circuit renders.
  const home = await page.goto('https://' + c.host + '/')
  if (home?.status !== 200) throw Error('Logan home unavailable')
  await run(page, c, 'notice', { notice: c.notice })
  const homeIndex = await run(page, c, 'full')
  const results = await run(page, c, 'search', {
    start: us(start),
    end: us(end),
    codes: c.codes.join(','),
  })
  const records = normalize(c, start, end, results)
  const stamp = results.verified ?? homeIndex.verified
  const verified = stamp?.replace(/^(\d\d)\/(\d\d)\/(\d{4})$/, '$3-$1-$2')
  return { start, end, records, verified }
}

/** @param {CliListInput & {tools: CliBrowserTools}} input */
export async function list({ from, to, params, tools }) {
  const c = site({ params })
  if (from !== to || params?.docTypes?.join(',') !== c.codes.join(','))
    throw Error('Expected one Logan date and all approved types')
  const grid = await gridFor(browser(tools), c, from)
  const rows = grid.records.filter((r) => r.recordDate === from)
  const provisional = grid.end === '2026-12-15' && (!grid.verified || from > grid.verified)
  return {
    rows,
    portalTotal: rows.length,
    truncated: false,
    gaps: provisional ? ['Land index verified through ' + (grid.verified ?? 'unknown date')] : [],
  }
}

/** @param {RecordKey} row @param {string} url @param {string} host */
export function validateUrl(row, url, host) {
  const u = new URL(url)
  if (
    u.origin !== 'https://' + host ||
    u.username ||
    u.password ||
    u.search ||
    u.hash ||
    !/^\/PDFs\/\d+(?:_\d+)?\.pdf$/i.test(u.pathname)
  )
    throw Error('Unexpected Logan URL')
  const key = /^\/PDFs\/(\d+)/i.exec(u.pathname)?.[1]
  const book = String(Number(row.book)),
    page = String(Number(row.page))
  if (!key || !new RegExp('^0*' + book + '0*' + page + '$').test(key))
    throw Error('Stale Logan PDF')
}

/** Decode bytes one per character; the CLI's Buffer has no latin1. @param {Buffer} body */
function latin1(body) {
  let text = ''
  for (let i = 0; i < body.length; i += 8192)
    text += String.fromCharCode(...body.subarray(i, i + 8192))
  return text
}

/** @param {Buffer} body @param {number} pages */
export function validatePdf(body, pages) {
  const data = latin1(body)
  if (
    !data.startsWith('%PDF-') ||
    !/%%EOF\s*$/.test(data) ||
    !Number.isSafeInteger(pages) ||
    pages < 1 ||
    (data.match(/\/Type\s*\/Page\b/g) ?? []).length !== pages
  )
    throw Error('Logan PDF page mismatch')
}

/**
 * Saves the row's PDF as the capture "document". Throws on any failure: "missing: ..." for a
 * row that is not a Logan record of this county, anything else is worth retrying.
 * @param {CliFetchInput<RecordKey> & {tools: CliBrowserTools}} input
 */
export async function fetch({ input: row, params, tools }) {
  const c = site({ params })
  if (!tools.capture) throw Error('fetch needs the CLI capture tools')
  if (row?.county !== c.county || row.state !== 'NC' || !c.codes.includes(row.docTypeCode))
    throw Error('missing: Unexpected Logan county or code')
  const page = browser(tools)
  const grid = await gridFor(page, c, row.recordDate)
  const expected = grid.records.find((a) => a.requestIdentifier === row.requestIdentifier)
  if (
    !expected ||
    expected.instrumentNumber !== row.instrumentNumber ||
    expected.recordDate !== row.recordDate ||
    expected.book !== row.book ||
    expected.page !== row.page ||
    expected.docTypeCode !== row.docTypeCode
  )
    throw Error('Logan row changed')
  const fields = [us(row.recordDate), row.instrumentNumber, row.book, row.page, row.docTypeCode]
  const { url, pages } = await run(page, c, 'image', {
    fields,
    adaptive: params?.adaptiveViewerWait === true,
  })
  if (!url || !pages) throw Error('Logan viewer incomplete')
  validateUrl(row, url, c.host)
  // The viewer shows the PDF's own URL; a redirect fails in the CLI's page.fetch.
  const reply = await page.fetch(url)
  if (reply.status !== 200) throw Error('Logan image unavailable')
  validatePdf(reply.body, pages)
  await tools.capture.save('document', reply)
}
