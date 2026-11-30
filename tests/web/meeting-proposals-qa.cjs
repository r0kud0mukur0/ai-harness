// Actual CLI + Chrome against the Rust fixture's isolated DB schema and mock engine.
const assert=require('node:assert/strict');
const fs=require('node:fs');const os=require('node:os');const path=require('node:path');
const {spawn}=require('node:child_process');
const {chromium}=require(process.env.QA_PLAYWRIGHT_MODULE||'playwright');
const qa=JSON.parse(process.env.MEETING_QA);const results=[];
async function test(name,fn){await fn();results.push(name);console.log(`PASS ${name}`);}
async function api(route,body,method=body===undefined?'GET':'POST',token=qa.token){
  const r=await fetch(qa.base+route,{method,headers:{Authorization:`Bearer ${token}`,'Content-Type':'application/json'},body:body===undefined?undefined:JSON.stringify(body)});
  const text=await r.text();return{status:r.status,data:text?JSON.parse(text):null};
}
(async()=>{
  const scratch=fs.mkdtempSync(path.join(os.tmpdir(),'harness-meeting-qa-'));
  const browser=await chromium.launch({headless:true,...(process.env.QA_CHROME_EXECUTABLE?{executablePath:process.env.QA_CHROME_EXECUTABLE}:{})});
  try {
    assert(process.env.HARNESS_CLI_QA_EXE,'matching CLI binary required');
    async function cli(args,body,good=true,token=qa.token){
      const child=spawn(process.env.HARNESS_CLI_QA_EXE,['meeting',...args],{env:{...process.env,HARNESS_URL:qa.base,HARNESS_TOKEN:token,CF_ACCESS_CLIENT_ID:'fixture-only',CF_ACCESS_CLIENT_SECRET:'fixture-only',APPDATA:scratch,XDG_CONFIG_HOME:scratch,NO_COLOR:'1'},stdio:['pipe','pipe','pipe']});
      let stdout='',stderr='';child.stdout.on('data',b=>stdout+=b);child.stderr.on('data',b=>stderr+=b);child.stdin.end(body);
      const timer=setTimeout(()=>child.kill(),20000);const code=await new Promise((r,j)=>{child.on('error',j);child.on('close',r);});clearTimeout(timer);
      assert.equal(code===0,good,`${args.join(' ')} failed: ${stderr}`);
      return{data:good?JSON.parse(stdout):null,stdout,stderr};
    }
    let meeting,proposal;
    await test('CLI create, nullable metadata, explicit notes revision and conflict draft',async()=>{
      meeting=(await cli(['create','--file','-','--json'],JSON.stringify({title:'Meeting parity QA',meet_url:'https://meet.google.com/abc-defg-hij'}))).data.meeting;
      meeting=(await cli(['update',meeting.id,'--clear-url','--json'])).data.meeting;assert.equal(meeting.meet_url,null);
      meeting=(await cli(['notes',meeting.id,'--notes','Approved release <private>MEETING_QA_PRIVATE</private>','--action-items','Ada verifies','--expected-notes-revision','0','--json'])).data.meeting;
      const bad=await cli(['notes',meeting.id,'--notes','Stale replacement','--expected-notes-revision','0','--json'],undefined,false);assert(bad.stderr.includes('409'));
      assert.equal((await cli(['get',meeting.id,'--json'])).data.meeting.notes,meeting.notes);
    });
    await test('CLI pairing is explicit and Stop works after a notes conflict',async()=>{
      const ordinary=await cli(['start',meeting.id,'--json']);assert(!ordinary.stdout.includes('capture_token'));assert(!ordinary.stdout.includes('hm_'));assert(!ordinary.stderr.includes('hm_'));
      const pairing=(await cli(['start',meeting.id,'--pairing','--json'])).data;assert(pairing.capture_token.startsWith('hm_'));assert.equal(pairing.server,qa.base);
      const ingested=await api(`/v1/meetings/${meeting.id}/ingest`,{segments:[{client_id:'qa:caption',revision:1,text:'Approve release <private>CAPTION_QA_PRIVATE</private>',speaker:'Ada',captured_at:new Date().toISOString()}]},'POST',pairing.capture_token);assert.equal(ingested.status,200);
      assert.equal((await cli(['stop',meeting.id,'--json'])).data.meeting.status,'stopped');
      assert.equal((await api(`/v1/meetings/${meeting.id}/ingest`,{segments:[{client_id:'qa:after-stop',revision:1,text:'Must not ingest',captured_at:new Date().toISOString()}]},'POST',pairing.capture_token)).status,401);
      assert.equal((await cli(['transcript',meeting.id,'--after','0','--limit','1','--json'])).data.data.length,1);
    });
    await test('CLI export requires destination and protects existing files',async()=>{
      const output=path.join(scratch,'evidence.json');await cli(['export',meeting.id,'--format','json','--output',output,'--json']);
      const bytes=fs.readFileSync(output);assert.equal(JSON.parse(bytes).meeting.id,meeting.id);
      await cli(['export',meeting.id,'--format','text','--output',output,'--json'],undefined,false);assert.deepEqual(fs.readFileSync(output),bytes);
    });
    await test('CLI proposal preview, exact hash, concurrent-safe repeat and owner isolation',async()=>{
      proposal=(await cli(['proposal','generate',meeting.id,'--expected-transcript-revision','1','--expected-notes-revision','1','--kind','whiteboard','--title','CLI decisions','--json'])).data.proposal;
      assert.equal(proposal.state,'pending');assert.equal((await api('/v1/artifacts')).data.data.length,0);
      assert.equal((await cli(['proposal','get',meeting.id,proposal.id,'--json'])).data.proposal.content_hash,proposal.content_hash);
      await cli(['proposal','apply',meeting.id,proposal.id,'--content-hash','wrong','--yes','--json'],undefined,false);
      await cli(['proposal','get',meeting.id,proposal.id,'--json'],undefined,false,qa.otherToken);
      const applied=(await cli(['proposal','apply',meeting.id,proposal.id,'--content-hash',proposal.content_hash,'--yes','--json'])).data;
      const repeated=(await cli(['proposal','apply',meeting.id,proposal.id,'--content-hash',proposal.content_hash,'--yes','--json'])).data;
      assert.equal(applied.artifact_id,repeated.artifact_id);assert.equal(repeated.already_applied,true);assert.equal((await api('/v1/artifacts')).data.data.length,1);
    });
    const context=await browser.newContext({viewport:{width:1280,height:1000}});const page=await context.newPage();const errors=[];page.on('pageerror',e=>errors.push(e.message));
    await page.goto(qa.base);await page.evaluate(t=>localStorage.setItem('harness.token',t),qa.token);await page.reload();await page.locator('#shell').waitFor({state:'visible'});
    const top=()=>page.locator('#modal-root > .modal-overlay').last();
    async function closeAll(){while(await page.locator('#modal-root > .modal-overlay').count())await top().getByRole('button',{name:'Close',exact:true}).click();}
    async function openManager(){await page.locator('#meetings-btn').click();await page.getByRole('button',{name:/Meeting parity QA/}).click();await page.getByRole('button',{name:'Artifact proposals',exact:true}).click();await top().getByRole('button',{name:'Generate proposal',exact:true}).waitFor();}
    await test('Chrome generation and preview preserve dirty meeting notes; apply opens native web editor',async()=>{
      await page.locator('#meetings-btn').click();await page.getByRole('button',{name:/Meeting parity QA/}).click();await page.getByLabel('Markdown notes',{exact:true}).fill('Unsaved meeting draft');
      await page.getByRole('button',{name:'Artifact proposals',exact:true}).click();await top().getByLabel('New artifact title',{exact:true}).fill('Browser decisions');
      await top().getByRole('button',{name:'Generate proposal',exact:true}).click();await top().getByRole('button',{name:'Apply reviewed proposal',exact:true}).waitFor();
      assert((await top().locator('pre').first().textContent()).includes('board_put'));
      await top().getByRole('button',{name:'Apply reviewed proposal',exact:true}).click();await top().getByRole('button',{name:'Apply proposal',exact:true}).click();
      await top().getByText('Applied · artifact revision 1',{exact:true}).waitFor();
      await top().getByRole('button',{name:'Open artifact editor',exact:true}).click();await top().getByRole('button',{name:'Cancel',exact:true}).click();
      assert.equal(await page.getByLabel('Markdown notes',{exact:true}).inputValue(),'Unsaved meeting draft');
      await top().getByRole('button',{name:'Open artifact editor',exact:true}).click();await top().getByRole('button',{name:'Leave draft',exact:true}).click();
      await page.locator('.whiteboard-canvas').waitFor();assert.equal(await page.locator('#modal-root > .modal-overlay').count(),0);
    });
    await test('Chrome stale source returns conflict and keeps exact preview',async()=>{
      await openManager();await top().getByRole('button',{name:'Generate proposal',exact:true}).click();await top().getByRole('button',{name:'Apply reviewed proposal',exact:true}).waitFor();
      const before=await top().locator('pre').first().textContent();const source=(await api(`/v1/meetings/${meeting.id}`)).data.meeting;
      assert.equal((await api(`/v1/meetings/${meeting.id}`,{notes:'Updated source',expected_notes_revision:source.notes_revision},'PATCH')).status,200);
      await top().getByRole('button',{name:'Apply reviewed proposal',exact:true}).click();await top().getByRole('button',{name:'Apply proposal',exact:true}).click();
      await top().getByText('meeting source changed; generate and review a new proposal',{exact:true}).waitFor();assert.equal(await top().locator('pre').first().textContent(),before);
      await top().getByRole('button',{name:'Discard proposal',exact:true}).click();await closeAll();
    });
    await test('Chrome cancellation before reservation prevents delayed generation',async()=>{
      await openManager();let reached;const arrived=new Promise(r=>reached=r);let release;const hold=new Promise(r=>release=r);
      await page.route(`**/v1/meetings/${meeting.id}/proposals`,async route=>{if(route.request().method()==='POST'){reached();await hold;}await route.continue().catch(()=>{});});
      await top().getByRole('button',{name:'Generate proposal',exact:true}).click();await arrived;
      await top().getByRole('button',{name:'Cancel generation',exact:true}).click();await top().getByRole('button',{name:'Cancel generation',exact:true}).waitFor({state:'hidden'});release();
      await page.unroute(`**/v1/meetings/${meeting.id}/proposals`);await closeAll();
    });
    await test('Chrome proposal controls remain readable at 375px and 200 percent text in both themes',async()=>{
      await page.setViewportSize({width:375,height:812});await page.locator('#menu-btn').click();await page.locator('#meetings-btn').click();await page.getByRole('button',{name:/Meeting parity QA/}).click();await page.getByRole('button',{name:'Artifact proposals',exact:true}).click();
      await page.evaluate(()=>document.documentElement.style.fontSize='32px');
      for(const theme of ['light','dark']){
        await page.emulateMedia({colorScheme:theme,reducedMotion:'reduce'});
        const sizes=await top().evaluate(el=>({overflow:document.documentElement.scrollWidth>innerWidth+1,controls:[...el.querySelectorAll('button,input,select')].filter(e=>e.getBoundingClientRect().width).map(e=>({font:parseFloat(getComputedStyle(e).fontSize),width:e.getBoundingClientRect().width,height:e.getBoundingClientRect().height}))}));
        assert.equal(sizes.overflow,false);for(const size of sizes.controls){assert(size.font>=28,JSON.stringify(size));assert(size.width>=44&&size.height>=44,JSON.stringify(size));}
        if(process.env.QA_SCREENSHOT_DIR){fs.mkdirSync(process.env.QA_SCREENSHOT_DIR,{recursive:true});await top().getByLabel('Proposal target').scrollIntoViewIfNeeded();await page.screenshot({path:path.join(process.env.QA_SCREENSHOT_DIR,`meeting-proposal-375-${theme}.png`)});}
      }
      await closeAll();
    });
    assert.deepEqual(errors,[]);await context.close();console.log(JSON.stringify({passed:results.length,tests:results}));
  } finally {
    await browser.close();if(path.dirname(scratch)!==os.tmpdir()||!path.basename(scratch).startsWith('harness-meeting-qa-'))throw new Error('Unsafe fixture cleanup');fs.rmSync(scratch,{recursive:true,force:true});
  }
})().catch(e=>{console.error(e);process.exitCode=1;});
