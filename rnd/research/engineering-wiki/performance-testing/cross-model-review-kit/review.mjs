import { createHash, randomInt } from 'node:crypto';
import { existsSync, mkdirSync, readFileSync, writeFileSync, realpathSync } from 'node:fs';
import { dirname, join, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const kit = dirname(fileURLToPath(import.meta.url));
const [command, campaignArg, wikiArg] = process.argv.slice(2);
if (!campaignArg) throw Error('Usage: node review.mjs prepare|collect|stage CAMPAIGN [WIKI]');
const campaign = resolve(campaignArg);
const read = p => JSON.parse(readFileSync(p, 'utf8'));
const sha = bytes => createHash('sha256').update(bytes).digest('hex');
const write = (p, value) => {
  mkdirSync(dirname(p), {recursive: true, mode: 0o700});
  writeFileSync(p, typeof value === 'string' ? value : JSON.stringify(value, null, 2) + '\n', {mode: 0o600});
};
const check = (v, msg) => { if (!v) throw Error(msg); };
const text = v => typeof v === 'string' && v.trim().length > 0 && !v.includes('REPLACE');
const domains = read(join(kit, 'domains.json'));
const schema = read(join(kit, 'return.schema.json'));
const roles = ['Claude','Codex/GPT','Gemini'];
const aliases = ['A','B','C'];
const manifestPath = join(campaign,'private','assignments.json');
const groupedPath = join(campaign,'grouped.json');
const keyOf = role => role === 'Codex/GPT' ? 'codex-gpt' : role.toLowerCase();
const validDay = date => /^\d{4}-\d{2}-\d{2}$/.test(date) && Number.isFinite(Date.parse(date)) &&
  new Date(date).toISOString().slice(0,10) === date;
function validate(input, rule, path) {
  if (rule.enum) check(rule.enum.includes(input), path + ' unknown value');
  if (rule.type === 'object') {
    check(input && input.constructor === Object, path + ' expected object');
    for (const name of Object.keys(input)) check(Object.hasOwn(rule.properties,name), path + ' unexpected ' + name);
    for (const name of rule.required) validate(input[name],rule.properties[name],path + '.' + name);
  }
  if (rule.type === 'array') {
    check(Array.isArray(input), path + ' expected array');
    check(input.length >= (rule.minItems ?? 0) && input.length <= (rule.maxItems ?? Infinity), path + ' length');
    for (const item of input) validate(item, rule.items, path + '[]');
  }
  if (rule.type === 'string') {
    check(text(input), path + ' missing text');
    if (rule.pattern) check(new RegExp(rule.pattern).test(input), path + ' invalid format');
    if (rule.format === 'date') check(validDay(input), path + ' invalid date');
  }
}
function prepare() {
  check(!existsSync(campaign), 'Use a new campaign directory.');
  const manifest = [];
  for (const domain of domains) {
    const packet = readFileSync(join(kit,'packets',domain.domain + '.md'),'utf8') +
      '\n## JSON return schema\n\n```json\n' + JSON.stringify(schema,null,2) + '\n```\n';
    write(join(campaign,'packets',domain.domain + '.md'), packet);
    const order = [...roles];
    for (let i=order.length-1;i>0;i--) {
      const j = randomInt(i+1);
      [order[i],order[j]] = [order[j],order[i]];
    }
    manifest.push({domain:domain.domain,packet_sha256:sha(packet),assignments:aliases.map((alias,i)=>({alias,family:order[i]}))});
    mkdirSync(join(campaign,'private','returns',domain.domain),{recursive:true,mode:0o700});
  }
  write(manifestPath,manifest);
}
function collect() {
  const manifest = read(manifestPath);
  const sealPath = join(campaign,'private','seals.json');
  const seals = existsSync(sealPath) ? read(sealPath) : {};
  const usedSessions = new Set();
  const grouped = {planned_returns:36,observed_returns:0,claims:{}};
  for (const domain of domains) {
    const meta = manifest.find(record => record.domain === domain.domain);
    check(meta && new Set(meta.assignments.map(a=>a.family)).size === roles.length &&
      roles.every(f=>meta.assignments.some(a=>a.family===f)) && aliases.every(s=>meta.assignments.some(a=>a.alias===s)), 'Invalid assignment');
    check(sha(readFileSync(join(campaign,'packets',domain.domain+'.md'))) === meta.packet_sha256,'Packet changed: '+domain.domain);
    for (const claim of domain.claim_ids) grouped.claims[claim]={primary_page:domain.primary_page,packet_sha256:meta.packet_sha256,returns:{}};
    for (const {alias,family} of meta.assignments) {
      const key = domain.domain+'/'+keyOf(family);
      const path=join(campaign,'private','returns',key+'.json');
      if (!existsSync(path)) {check(!seals[key], 'Sealed response missing: '+key); continue;}
      const bytes=readFileSync(path), receipt=JSON.parse(bytes);
      const digest=sha(bytes);
      check(!seals[key] || seals[key]===digest,'Sealed response changed: '+key);
      check(receipt.family===family && receipt.fresh_context===true && receipt.live_response===true &&
        text(receipt.actual_model) && text(receipt.source_session) && !usedSessions.has(receipt.source_session),'Invalid identity, attestation or reused session: '+key);
      check(typeof receipt.returned_utc==='string' && /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z$/.test(receipt.returned_utc) &&
        Number.isFinite(Date.parse(receipt.returned_utc)) && validDay(receipt.returned_utc.slice(0,10)), 'Invalid receipt time: '+key);
      check(receipt.packet_sha256===meta.packet_sha256,'Receipt packet mismatch: '+key);
      validate(receipt.return,schema,key);
      const result=receipt.return;
      check(result.domain===domain.domain && domain.claim_ids.every(c=>result.findings.some(f=>f.claim_id===c)),'Wrong claim set: '+key);
      for (const finding of result.findings) {
        check(finding.sources.length>0 || finding.assessment==='INSUFFICIENT','A supported claim needs a source: '+key);
        grouped.claims[finding.claim_id].returns[alias]={receipt_sha256:digest,...finding};
      }
      usedSessions.add(receipt.source_session); seals[key]=digest; grouped.observed_returns++;
    }
  }
  write(sealPath,seals);
  write(groupedPath,grouped);
  return grouped;
}
function stage() {
  check(wikiArg,'Stage requires the wiki directory.');
  const grouped = collect();
  check(grouped.observed_returns===36,'Three independent live family returns per domain required for this three-family merge.');
  const decisions = read(join(campaign,'decisions.json'));
  check(decisions.grouped_sha256===sha(readFileSync(groupedPath)), 'Decisions refer to another set of returns.');
  const rows=decisions.decisions, ids=Object.keys(grouped.claims);
  check(Array.isArray(rows) && rows.length===ids.length &&
    ids.every(c=>rows.some(r=>r.claim_id===c)), 'Adjudicate every claim exactly once.');
  const wiki=realpathSync(wikiArg), files=new Map(), trace=[];
  for (const row of [...rows].sort((a,b)=>a.claim_id.localeCompare(b.claim_id,'en'))) {
    check(['CONFIRMED','CORRECTED','REMOVED_HALLUCINATION','UNVERIFIED_TAGGED'].includes(row.disposition) &&
      text(row.rationale) && text(row.dissent) && Array.isArray(row.sources) && Array.isArray(row.edits), 'Incomplete arbitration: '+row.claim_id);
    check(row.sources.every(s=>/^https?:\/\//.test(s.url) && text(s.locator)) &&
      (row.sources.length || row.disposition==='UNVERIFIED_TAGGED'), 'Missing support: '+row.claim_id);
    if (['CORRECTED','REMOVED_HALLUCINATION'].includes(row.disposition)) check(row.edits.length>0,'Missing correction: '+row.claim_id);
    trace.push({claim_id:row.claim_id,disposition:row.disposition,packet_sha256:grouped.claims[row.claim_id].packet_sha256,
      receipts:Object.fromEntries(Object.entries(grouped.claims[row.claim_id].returns).map(([k,v])=>[k,v.receipt_sha256])),
      sources:row.sources,rationale:row.rationale,dissent:row.dissent,edits:row.edits});
    for (const edit of row.edits) {
      check(text(edit.page) && !edit.page.startsWith('/') && !edit.page.split('/').includes('..') &&
        edit.page.endsWith('.md') && /^[a-f0-9]{64}$/.test(edit.base_sha256) && text(edit.old) && typeof edit.new==='string' &&
        edit.old !== edit.new,'Invalid edit: '+row.claim_id);
      const p=realpathSync(join(wiki,edit.page));
      check(!relative(wiki,p).startsWith('..'),'Edit escaped wiki');
      if (!files.has(edit.page)) {
        const bytes=readFileSync(p);
        files.set(edit.page,{base:sha(bytes),content:bytes.toString('utf8')});
      }
      const file=files.get(edit.page);
      check(file.base===edit.base_sha256,'Wiki changed: '+edit.page);
      const pos=file.content.indexOf(edit.old);
      check(pos>=0 && file.content.indexOf(edit.old,pos+1)<0,'Ambiguous or stale old text: '+edit.page);
      file.content=file.content.slice(0,pos)+edit.new+file.content.slice(pos+edit.old.length);
    }
  }
  const out=join(campaign,'stage-'+sha(readFileSync(join(campaign,'decisions.json'))).slice(0,16));
  for (const [page,data] of files) write(join(out,'wiki',page),data.content);
  write(join(out,'arbitration-log.json'),trace);
  write(join(out,'pages.json'),Object.fromEntries([...files].map(([page,f])=>[page,{before:f.base,after:sha(f.content)}])));
  return out;
}
if (command==='prepare') prepare();
else if (command==='collect') {
  const data=collect(); console.log(data.observed_returns+'/36 live returns, grouped SHA-256 '+sha(readFileSync(groupedPath)));
} else if (command==='stage') console.log(stage());
else throw Error('Unknown command');
