// Actual CLI subprocesses against verified library HTTP shapes. No engine calls.
const assert = require('node:assert/strict');
const http = require('node:http');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawn } = require('node:child_process');
const binary = process.env.HARNESS_CLI_PATH || path.resolve(__dirname, '../../target/debug/harness-cli' + (process.platform === 'win32' ? '.exe' : ''));
const temp = fs.mkdtempSync(path.join(os.tmpdir(), 'library-cli-'));
const id = '00000000-0000-4000-8000-000000000001';
const childID = '00000000-0000-4000-8000-000000000002';
const pending = [], requests = [];
let fixtureError;
const server = http.createServer(async (req, res) => {
  try {
    let text = ''; for await (const bytes of req) text += bytes;
    const request = { method: req.method, path: req.url, body: text ? JSON.parse(text) : null };
    requests.push(request);
    assert.equal(req.headers.authorization, 'Bearer fixture-library');
    assert.equal(req.headers['cf-access-client-secret'], 'fixture-only-secret');
    const expected = pending.shift(); assert(expected, 'Unexpected HTTP request');
    assert.deepEqual(request, expected.request);
    res.writeHead(expected.status, { 'Content-Type': 'application/json', ...(expected.headers || {}) });
    res.end(expected.response === undefined ? '' : JSON.stringify(expected.response));
  } catch (error) {
    fixtureError = error; res.writeHead(500); res.end(JSON.stringify({ error: { message: 'Fixture mismatch' } }));
  }
});
async function cli(args, { input = '', fail = false, json = true } = {}) {
  const env = { ...process.env, HARNESS_URL: `http://127.0.0.1:${server.address().port}`, HARNESS_TOKEN: 'fixture-library', CF_ACCESS_CLIENT_ID: 'fixture-only-id', CF_ACCESS_CLIENT_SECRET: 'fixture-only-secret', APPDATA: temp, XDG_CONFIG_HOME: temp, NO_COLOR: '1' };
  const proc = spawn(binary, [...args, ...(json ? ['--json'] : [])], { env, stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true });
  let out = '', err = '';
  proc.stdout.on('data', b => out += b); proc.stderr.on('data', b => err += b);
  proc.stdin.on('error', e => { if (e.code !== 'EPIPE') fixtureError = e; });
  proc.stdin.end(input);
  const timer = setTimeout(() => proc.kill(), 15_000);
  const code = await new Promise((resolve, reject) => { proc.on('error', reject); proc.on('close', resolve); });
  clearTimeout(timer);
  if (fixtureError) throw fixtureError;
  assert.equal(code === 0, !fail, `${args.slice(0, 3).join(' ')}: ${err}`);
  assert(!out.includes('\x1b') && !err.includes('\x1b'));
  assert(!out.includes('fixture-only-secret') && !err.includes('fixture-only-secret'));
  if (fail) assert.equal(out, '', 'Errors must stay on stderr');
  return { out, err, data: !fail && json ? JSON.parse(out) : undefined };
}
async function expect(args, method, route, body, response, options = {}) {
  const before = requests.length;
  pending.push({ request: { method, path: route, body }, response, status: options.status || 200, headers: options.headers });
  const result = await cli(args, options);
  assert.equal(pending.length, 0); assert.equal(requests.length, before + 1, 'One request, no retries');
  return result;
}
async function invalid(args, input = '') {
  const count = requests.length; const result = await cli(args, { input, fail: true });
  assert.equal(requests.length, count, 'Invalid input must not reach HTTP'); return result;
}
async function test(name, fn) { await fn(); console.log(`PASS ${name}`); }
const prompt = {id, command:'review', title:'Review', content:'Review carefully', tags:[], owned:true};
const preset = {id, name:'Precise', base_model:'local-model', description:'', system_prompt:null, params:{}};
(async () => {
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  try {
    await test('all families expose complete command help', async () => {
      const help = (await cli(['--help'], {json:false})).out;
      for (const name of ['folder','tag','prompt','preset']) assert(help.includes(name));
      for (const args of [['folder','update'],['folder','move-conversation'],['tag','set'],['prompt','create'],['prompt','update'],['preset','create'],['preset','update']]) {
        const sub = await cli([...args,'--help'],{json:false}); assert(sub.out.includes('Usage:'));
      }
    });
    await test('folder CRUD, explicit null and false stay distinct from omission', async () => {
      const folder = {id,name:'Work',parent_id:null,expanded:false};
      assert.deepEqual((await expect(['folder','list'],'GET','/v1/folders',null,{data:[folder]})).data,{data:[folder]});
      await expect(['folder','create','--name',' Work ','--parent',childID],'POST','/v1/folders',{name:'Work',parent_id:childID},folder,{status:201});
      await expect(['folder','update',id,'--expanded','false','--clear-parent'],'PATCH',`/v1/folders/${id}`,{expanded:false,parent_id:null},folder);
      await expect(['folder','update',id,'--name','Renamed'],'PATCH',`/v1/folders/${id}`,{name:'Renamed'},folder);
      await invalid(['folder','update',id]); await invalid(['folder','update',id,'--parent',childID,'--clear-parent']);
      await invalid(['folder','delete',id]);
      assert.equal((await expect(['folder','delete',id,'--yes'],'DELETE',`/v1/folders/${id}`,null,undefined,{status:204})).data,null);
    });
    await test('conversation folder move and clear require explicit choice', async () => {
      await expect(['folder','move-conversation',id,'--folder',childID],'PATCH',`/v1/conversations/${id}`,{folder_id:childID},{id});
      await expect(['folder','move-conversation',id,'--clear-folder'],'PATCH',`/v1/conversations/${id}`,{folder_id:null},{id});
      await invalid(['folder','move-conversation',id]); await invalid(['folder','move-conversation',id,'--folder',childID,'--clear-folder']);
      await invalid(['folder','update','../admin','--name','Bad']);
    });
    await test('tag replacement normalizes and explicit clear sends empty array', async () => {
      await expect(['tag','list'],'GET','/v1/tags',null,{data:[{tag:'work',count:2}]});
      await expect(['tag','set',id,'--tag','#B','--tag','a','--tag','b'],'PUT',`/v1/conversations/${id}/tags`,{tags:['a','b']},{tags:['a','b']});
      await expect(['tag','set',id,'--clear'],'PUT',`/v1/conversations/${id}/tags`,{tags:[]},{tags:[]});
      await invalid(['tag','set',id]); await invalid(['tag','set',id,'--tag','a','--clear']);
    });
    await test('prompt create uses UTF-8 body/file content with named precedence', async () => {
      const contentFile=path.join(temp,'content.txt'); fs.writeFileSync(contentFile,'Review café');
      await expect(['prompt','create','--file','-','--command','/Named','--content-file',contentFile,'--tag','#Code'],'POST','/v1/prompts',{command:'named',title:'From JSON',content:'Review café',tags:['code']},prompt,{input:'{"command":"json","title":"From JSON"}',status:201});
      assert.equal(fs.readFileSync(contentFile,'utf8'),'Review café');
      await expect(['prompt','create','--command','minimal','--content','Text'],'POST','/v1/prompts',{command:'minimal',content:'Text',tags:[]},prompt,{status:201});
    });
    await test('prompt update preserves omissions and labels actual title/content changes', async () => {
      await expect(['prompt','update',id,'--content-file','-','--clear-tags','--note','Clarify'],'PATCH',`/v1/prompts/${id}`,{content:'Changed',tags:[],note:'Clarify'},prompt,{input:'Changed'});
      await expect(['prompt','update',id,'--body','{"content":null,"tags":null}','--title','New title'],'PATCH',`/v1/prompts/${id}`,{title:'New title'},prompt);
      await invalid(['prompt','update',id,'--title','  ']); await invalid(['prompt','update',id,'--note','alone']);
      await invalid(['prompt','update',id,'--tag','a','--clear-tags']); await invalid(['prompt','update',id]);
    });
    await test('strict base types cannot be masked by valid named overrides', async () => {
      for (const body of ['[]','{','{"unknown":1}','{"content":42}','{"tags":[1]}','{"note":null}']) {
        await invalid(['prompt','update',id,'--body',body,'--content','Good']);
      }
      await invalid(['prompt','create','--body','{"tags":null}','--command','x','--content','Good']);
      await invalid(['preset','update',id,'--body','{"params":true}','--params','{}']);
      await invalid(['preset','update',id,'--body','{"description":false}','--description','Good']);
    });
    await test('prompt list/get/versions and deletion exact routes and envelopes', async () => {
      await expect(['prompt','list'],'GET','/v1/prompts',null,{data:[prompt]});
      assert.deepEqual((await expect(['prompt','get',id],'GET',`/v1/prompts/${id}`,null,prompt)).data,prompt);
      await expect(['prompt','versions',id],'GET',`/v1/prompts/${id}/versions`,null,{data:[{id:childID,title:'Old',content:'Before',note:'Created'}]});
      await invalid(['prompt','delete',id]); await expect(['prompt','delete',id,'--yes'],'DELETE',`/v1/prompts/${id}`,null,undefined,{status:204});
    });
    await test('preset named fields preserve empty-string clearing and zero params', async () => {
      await expect(['preset','create','--name',' Precise ','--base-model','local-model','--description','Calm','--system-prompt-file','-','--params','{"temperature":0,"seed":0}'],'POST','/v1/presets',{name:'Precise',base_model:'local-model',description:'Calm',system_prompt:'Be precise',params:{temperature:0,seed:0}},preset,{input:'Be precise',status:201});
      await expect(['preset','update',id,'--description','','--system-prompt','','--params','{}'],'PATCH',`/v1/presets/${id}`,{description:'',system_prompt:'',params:{}},preset);
      await expect(['preset','update',id,'--body','{"description":null,"params":null}','--name','Renamed'],'PATCH',`/v1/presets/${id}`,{name:'Renamed'},preset);
      await invalid(['preset','update',id,'--params','null']); await invalid(['preset','update',id,'--params','[]']);
      await invalid(['preset','create','--name','Missing']); await invalid(['preset','update',id,'--body','{"params":null}']);
      for (const params of ['{"top_p":2}','{"temperature":-1}','{"max_tokens":1.5}','{"seed":-1}','{"stop":[1]}','{"unsupported":1}']) await invalid(['preset','update',id,'--params',params]);
    });
    await test('preset list/get/delete preserve API responses', async () => {
      await expect(['preset','list'],'GET','/v1/presets',null,{data:[preset]});
      await expect(['preset','get',id],'GET',`/v1/presets/${id}`,null,preset);
      await invalid(['preset','delete',id]); await expect(['preset','delete',id,'--yes'],'DELETE',`/v1/presets/${id}`,null,undefined,{status:204});
    });
    await test('bounded inputs and one stdin consumer are enforced before HTTP', async () => {
      await invalid(['prompt','create','--file','-','--content-file','-'],'{"command":"x"}');
      await invalid(['preset','create','--file','-','--system-prompt-file','-'],'{"name":"x","base_model":"m"}');
      await invalid(['prompt','update',id,'--file','-'],'x'.repeat(2*1024*1024+1));
      await invalid(['prompt','update',id,'--content-file','-'],'é'.repeat(1024*1024+1));
      await invalid(['prompt','update',id,'--content-file','-'],Buffer.from([0xff]));
      // Each raw file fits the bound; final JSON after escaping or merging must not.
      const f=path.join(temp,'bound.txt'); fs.writeFileSync(f,'\u0001'.repeat(400000));
      await invalid(['prompt','update',id,'--content-file',f]);
      const b=path.join(temp,'bound.json'); fs.writeFileSync(b,JSON.stringify({title:'x'.repeat(1100000)})); fs.writeFileSync(f,'y'.repeat(1100000));
      await invalid(['prompt','update',id,'--file',b,'--content-file',f]);
    });
    await test('HTTP errors do not retry mutations or follow redirects', async () => {
      for (const status of [401,403,409,429,503]) await expect(['prompt','delete',id,'--yes'],'DELETE',`/v1/prompts/${id}`,null,{error:{message:'Fixture refusal'}},{status,fail:true});
      await expect(['preset','delete',id,'--yes'],'DELETE',`/v1/presets/${id}`,null,undefined,{status:302,headers:{Location:`http://127.0.0.1:${server.address().port}/forbidden`},fail:true});
    });
    await test('human text escapes terminal controls while JSON remains exact', async () => {
      const hostile='\x1b]52;c;YQ==\x07\x9b31m\x00\x7f\rtext\nnext\tcolumn';
      const value={...prompt,title:hostile,content:hostile,command:hostile};
      const human=await expect(['prompt','get',id],'GET',`/v1/prompts/${id}`,null,value,{json:false});
      assert(!/[\u0000-\u0008\u000b-\u001f\u007f-\u009f]/.test(human.out)); assert(human.out.includes('text\nnext\tcolumn'));
      assert.deepEqual((await expect(['prompt','get',id],'GET',`/v1/prompts/${id}`,null,value)).data,value);
    });
    console.log('13 workspace library CLI HTTP groups passed.');
  } finally {
    await new Promise(resolve=>server.close(resolve));
    assert.equal(path.dirname(temp),fs.realpathSync(os.tmpdir()));
    fs.rmSync(temp,{recursive:true});
  }
})().catch(error=>{console.error(error);process.exitCode=1;});
