// Actual CLI subprocesses against a local HTTP fixture; no engine or credentials.
const assert = require('node:assert/strict');
const http = require('node:http');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawn } = require('node:child_process');
const binary = process.env.HARNESS_CLI_PATH || path.resolve(__dirname, '../../target/debug/harness-cli' + (process.platform === 'win32' ? '.exe' : ''));
const temp = fs.mkdtempSync(path.join(os.tmpdir(), 'artifact-cli-'));
const docs = new Map(); const history = new Map(); const requests = []; let next = 1; let race = false; let revoked = false;
const id = () => `00000000-0000-4000-8000-${String(next++).padStart(12, '0')}`;
const sheet = () => ({active_tab:'t',tabs:[{id:'t',name:'Main',rows:12,columns:8,cells:{}}]});
const server = http.createServer(async (req,res) => {
  let raw=''; for await (const chunk of req) raw += chunk;
  const body=raw?JSON.parse(raw):null; const url=new URL(req.url,'http://localhost'); const parts=url.pathname.split('/').filter(Boolean); const key=parts[2];
  requests.push({method:req.method,url:req.url,body});
  const reply=(status,value)=>{res.writeHead(status,{'Content-Type':'application/json'});res.end(value==null?'':JSON.stringify(value));};
  const viewer=req.headers.authorization==='Bearer qa-viewer';
  if(!['Bearer qa-owner','Bearer qa-viewer'].includes(req.headers.authorization)) return reply(401,{error:{message:'fixture token required'}});
  assert.equal(req.headers['cf-access-client-secret'],'qa-not-a-secret');
  if(parts.length===2) {
    if(req.method==='GET')return reply(200,{data:[...docs.values()].map(v=>({...v,document:null}))});
    const key=id(),artifact={id:key,title:body.title,kind:body.kind,revision:1,can_edit:true,access:'owner',document:body.document || (body.kind==='sheet'?sheet():body.kind==='whiteboard'?{elements:[],connectors:[]}:{charts:[]})};
    docs.set(key,artifact);history.set(key,[structuredClone(artifact)]);return reply(201,{artifact});
  }
  const a=docs.get(key); if(!a || (viewer&&revoked))return reply(404,{error:{message:'artifact not found'}});
  if(viewer&&req.method!=='GET')return reply(403,{error:{message:'read-only'}});
  if(parts[3]==='computed')return reply(200,{artifact_id:key,revision:a.revision,computed:{range:url.searchParams.get('range'),tab_id:url.searchParams.get('tab_id'),values:{A1:3}}});
  if(parts[3]==='members') {if(req.method==='DELETE'){revoked=true;return reply(204)}return reply(200,req.method==='POST'?{member:body}:{data:[]});}
  if(parts[3]==='history') {
    if(req.method==='GET')return reply(200,{data:history.get(key).map(v=>({revision:v.revision,document:v.document}))});
    if(body.revision!==a.revision)return reply(409,{error:{message:'revision conflict'}});
    a.document=structuredClone(history.get(key).find(v=>v.revision===Number(parts[4])).document);a.revision++;history.get(key).push(structuredClone(a));return reply(200,{artifact:a});
  }
  if(req.method==='PATCH') {
    if(body.document) {if(race){race=false;a.revision++;}if(body.revision!==a.revision)return reply(409,{error:{message:'revision conflict'}});a.document=body.document;a.revision++;history.get(key).push(structuredClone(a));}
    if(body.title)a.title=body.title;return reply(200,{artifact:a});
  }
  if(req.method==='DELETE'){docs.delete(key);return reply(204)}
  reply(200,{artifact:{...a,can_edit:!viewer,access:viewer?'view':'owner'}});
});
async function cli(args,{input='',fail=false,viewer=false}={}) {
  const env={...process.env,HARNESS_URL:`http://127.0.0.1:${server.address().port}`,HARNESS_TOKEN:viewer?'qa-viewer':'qa-owner',CF_ACCESS_CLIENT_ID:'qa-client',CF_ACCESS_CLIENT_SECRET:'qa-not-a-secret',APPDATA:temp,XDG_CONFIG_HOME:temp,NO_COLOR:'1'};
  const child=spawn(binary,['artifact',...args],{env,stdio:['pipe','pipe','pipe'],windowsHide:true});let out='',err='';
  child.stdout.on('data',c=>out+=c);child.stderr.on('data',c=>err+=c);child.stdin.end(input);
  const code=await new Promise((resolve,reject)=>{child.on('error',reject);child.on('exit',resolve)});
  assert.equal(code===0,!fail,`${args.join(' ')}\n${err}`);assert(!out.includes('\x1b')&&!err.includes('\x1b'));assert(!out.includes('qa-not-a-secret')&&!err.includes('qa-not-a-secret'));
  return {out,err,json:()=>JSON.parse(out)};
}
async function test(name,fn){await fn();console.log('PASS '+name)}
(async()=>{await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));try{
  let s,b,d; const rev=key=>String(docs.get(key).revision);
  await test('create/list/get and document-only export',async()=>{s=(await cli(['create','sheet','Budget','--json'])).json().artifact.id;b=(await cli(['create','whiteboard','Board','--json'])).json().artifact.id;d=(await cli(['create','dashboard','Overview','--json'])).json().artifact.id;assert.equal((await cli(['list','--json'])).json().data.length,3);assert.equal((await cli(['get',s,'--json'])).json().artifact.title,'Budget');assert((await cli(['document','get',s,'--json'])).json().tabs);});
  await test('cell write, raw read and authoritative range read',async()=>{await cli(['sheet','cell','set',s,'t','A1','=1+2','--revision',rev(s)]);assert.equal((await cli(['sheet','cell','get',s,'t','A1','--json'])).json().cell.value,'=1+2');assert.equal((await cli(['sheet','range','get',s,'t','A1:B2','--json'])).json().computed.values.A1,3);});
  await test('stale expected revision rejects before PATCH',async()=>{const n=requests.filter(r=>r.method==='PATCH').length;const result=await cli(['sheet','cell','set',s,'t','A1','lost','--revision','1'],{fail:true});assert.match(result.err,/revision conflict/);assert.equal(requests.filter(r=>r.method==='PATCH').length,n);});
  await test('HTTP 409 is surfaced without retry',async()=>{race=true;const n=requests.filter(r=>r.method==='PATCH').length;await cli(['sheet','cell','set',s,'t','A1','lost','--revision',rev(s)],{fail:true});assert.equal(requests.filter(r=>r.method==='PATCH').length,n+1);assert.equal(docs.get(s).document.tabs[0].cells.A1.value,'=1+2');});
  await test('range JSON stdin preserves formats and rejects malformed matrix',async()=>{await cli(['sheet','cell','set',s,'t','A1','3','--revision',rev(s),'--format','-'],{input:'{"bold":true}'});await cli(['sheet','range','set',s,'t','A1','--file','-','--revision',rev(s),'--yes'],{input:'[["4","5"],["6","7"]]'});assert.equal(docs.get(s).document.tabs[0].cells.A1.format.bold,true);await cli(['sheet','range','set',s,'t','A1','--file','-','--revision',rev(s),'--yes'],{input:'[[1]]',fail:true});});
  await test('destructive stdin requires explicit yes and bounded JSON',async()=>{const n=requests.length;await cli(['document','set',s,'--revision',rev(s),'--file','-'],{input:'{}',fail:true});assert.equal(requests.length,n);await cli(['document','set',s,'--revision',rev(s),'--file','-','--yes'],{input:'x'.repeat(512*1024+1),fail:true});await cli(['document','set',s,'--revision',rev(s),'--file','-','--yes'],{input:'{',fail:true});assert.equal(requests.length,n);});
  await test('tab add/select/rename/shrink guard/remove and cell clear',async()=>{await cli(['sheet','tab','add',s,'More','--tab-id','t2','--revision',rev(s)]);await cli(['sheet','tab','select',s,'t','--revision',rev(s)]);await cli(['sheet','tab','update',s,'t','--name','Renamed','--revision',rev(s)]);await cli(['sheet','tab','update',s,'t','--rows','1','--revision',rev(s)],{fail:true});await cli(['sheet','cell','clear',s,'t','B2','--revision',rev(s),'--yes']);await cli(['sheet','tab','remove',s,'t2','--revision',rev(s),'--yes']);assert.equal((await cli(['sheet','tab','list',s,'--json'])).json().data.length,1);});
  await test('safe CSV import/export, Unicode operators, CRLF and no overwrite',async()=>{await cli(['sheet','csv','import',s,'t','--file','-','--revision',rev(s),'--yes'],{input:'"a\r\nb",=\u0301x\r\n\uFEFF@bad,-3\r\n'});const raw=(await cli(['sheet','csv','export',s,'t'])).out;assert.equal(raw,'"a\r\nb",\'=\u0301x\r\n\'\uFEFF@bad,\'-3\r\n');const output=path.join(temp,'safe.csv');await cli(['sheet','csv','export',s,'t','--output',output]);await cli(['sheet','csv','export',s,'t','--output',output],{fail:true});assert.equal(fs.readFileSync(output,'utf8'),raw);});
  await test('board put/connect/remove also removes incident connectors',async()=>{for(const key of ['a','b'])await cli(['board','element','put',b,'--file','-','--revision',rev(b),'--yes'],{input:JSON.stringify({id:key,type:'note',x:0,y:0,width:100,height:80,text:'<script>&',color:'#ffffff'})});await cli(['board','connector','put',b,'--file','-','--revision',rev(b),'--yes'],{input:JSON.stringify({id:'c',from:'a',to:'b',label:'Link',color:'#222222'})});const svg=(await cli(['board','svg',b])).out;assert(svg.includes('&lt;script&gt;&amp;'));assert(!svg.includes('<script>'));await cli(['board','element','remove',b,'a','--revision',rev(b),'--yes']);assert.equal(docs.get(b).document.connectors.length,0);});
  await test('chart put/list/remove and encoded computed query',async()=>{await cli(['chart','put',d,'--file','-','--revision',rev(d),'--yes'],{input:JSON.stringify({id:'c',type:'bar',title:'Chart',source_id:s,tab_id:'t',range:'A1:B2'})});assert.equal((await cli(['chart','list',d,'--json'])).json().data.length,1);await cli(['computed',d,'--chart','c']);await cli(['chart','remove',d,'c','--revision',rev(d),'--yes']);});
  await test('history show/restore increments revision and retains document contract',async()=>{const before=Number(rev(s));await cli(['history','show',s,'1','--json']);await cli(['history','restore',s,'1','--revision',rev(s),'--yes']);assert.equal(Number(rev(s)),before+1);assert.deepEqual(docs.get(s).document,sheet());});
  await test('member permissions and revocation, no viewer mutation',async()=>{await cli(['members','grant',s,'reader@example.test','view']);await cli(['members','list',s]);await cli(['sheet','cell','set',s,'t','A1','x','--revision',rev(s)],{viewer:true,fail:true});await cli(['members','revoke',s,'00000000-0000-4000-8000-000000000099','--yes']);await cli(['get',s],{viewer:true,fail:true});});
  await test('document import/export, rename, delete and error help',async()=>{await cli(['import',s,'--file','-','--revision',rev(s),'--yes'],{input:JSON.stringify(sheet())});assert.equal(JSON.parse((await cli(['export',s])).out).active_tab,'t');await cli(['rename',s,'New title']);assert.equal(docs.get(s).title,'New title');await cli(['delete',s,'--yes']);assert(!docs.has(s));const help=await cli(['sheet','--help']);assert.match(help.out,/cell/);const bad=await cli(['sheet','unknown'],{fail:true});assert.match(bad.err,/Usage|usage/);});
}finally{await new Promise(resolve=>server.close(resolve));fs.rmSync(temp,{recursive:true,force:true});}})().catch(e=>{console.error(e);process.exitCode=1});
