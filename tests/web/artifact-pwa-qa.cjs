// Invoked by the Rust real-DB test with temporary fixture tokens, never real accounts.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const http = require('node:http');
const os = require('node:os');
const { chromium } = require(process.env.HARNESS_PLAYWRIGHT_MODULE || 'playwright');
const qa = JSON.parse(process.env.ARTIFACT_QA);
const root = path.resolve(__dirname, '../../web');
const launchOptions = process.env.HARNESS_BROWSER_PATH ? {executablePath:process.env.HARNESS_BROWSER_PATH} : {};
const outputDirectory = process.env.HARNESS_QA_OUTPUT_DIR;
const results = [];
const publics = ['/artifact-offline.html','/artifact-offline.js','/app.css','/icon.svg','/artifact-icon-192.png','/artifact-icon-512.png'];
async function test(name, fn) { await fn(); results.push(name); console.log(`PASS ${name}`); }
async function api(url, token, options={}) { const response=await fetch(qa.base+url,{...options,headers:{Authorization:`Bearer ${token}`,'Content-Type':'application/json'}});const body=await response.text();return {status:response.status,headers:response.headers,body:body?JSON.parse(body):null}; }

(async()=>{
  const browser=await chromium.launch({...launchOptions,headless:true});
  let gate, appContext;
  const tempRoot=path.resolve(os.tmpdir());
  const profile=fs.mkdtempSync(path.join(tempRoot,'harness-artifact-'));
  try {
    await test('public manifest identity, MIME and authenticated computation',async()=>{
      const a=await fetch(`${qa.base}/artifact-app/${qa.sheetId}/manifest.webmanifest`); assert.equal(a.status,200);assert(a.headers.get('content-type').includes('application/manifest+json'));
      const manifest=await a.json();assert.equal(manifest.id,`/artifact-app/${qa.sheetId}`);assert.equal(manifest.start_url,manifest.id);assert.equal(manifest.display,'standalone');assert(!JSON.stringify(manifest).includes('Private AI sheet'));
      assert.equal((await fetch(`${qa.base}/v1/artifacts/${qa.sheetId}/computed`)).status,401);
      assert.equal((await fetch(`${qa.base}/artifact-app/not-a-uuid`)).status,400);
      const other=await (await fetch(`${qa.base}/artifact-app/${qa.dashboardId}/manifest.webmanifest`)).json();assert.notEqual(other.id,manifest.id);
      const data=await api(`/v1/artifacts/${qa.sheetId}/computed?range=A1:B1`,qa.ownerToken);assert.equal(data.status,200);assert.equal(data.headers.get('cache-control'),'no-store');assert.equal(data.body.computed.values.B1,0.333333333333);
    });
    const context=appContext=await chromium.launchPersistentContext(profile,{...launchOptions,headless:true,viewport:{width:375,height:812}});
    await context.addInitScript(()=>{window.addEventListener('beforeinstallprompt',e=>{window.actualInstallPrompt=true;e.preventDefault();e.stopImmediatePropagation();});});
    const page=await context.newPage();const errors=[];page.on('pageerror',e=>errors.push(e.message));
    await page.goto(qa.base);await page.evaluate(token=>localStorage.setItem('harness.token',token),qa.ownerToken);
    await page.goto(`${qa.base}/artifact-app/${qa.sheetId}`);
    await page.getByRole('textbox',{name:'Selected cell value or formula'}).waitFor();
    await test('deep-link shell loads authenticated sheet and uses compatible CSP',async()=>{
      assert.equal(await page.locator('.artifact-title-input').inputValue(),'Private AI sheet');
      assert.equal(await page.locator('link[rel=manifest]').getAttribute('href'),`/artifact-app/${qa.sheetId}/manifest.webmanifest`);
      assert((await (await fetch(page.url())).headers.get('content-security-policy')).includes("script-src 'self'"));
      assert.equal(errors.length,0,errors.join('\n'));
    });
    await test('Chrome manifest and service worker installability',async()=>{
      await page.evaluate(()=>navigator.serviceWorker.ready);await page.waitForFunction(()=>navigator.serviceWorker.controller);
      const cdp=await context.newCDPSession(page);await cdp.send('Page.enable');
      const manifest=await cdp.send('Page.getAppManifest');assert.equal(manifest.errors.length,0,JSON.stringify(manifest.errors));
      const state=await cdp.send('Page.getInstallabilityErrors');assert.equal(state.installabilityErrors.length,0,JSON.stringify(state));
      console.log('Chrome installability checks passed; OS installation was not performed.');
    });
    await test('install guidance is keyboard accessible and preserves unsaved draft',async()=>{
      const input=page.getByRole('textbox',{name:'Selected cell value or formula'});await input.fill('owner-only local draft');
      const install=page.getByRole('button',{name:'Install this artifact',exact:true});const box=await install.boundingBox();assert(box.width>=44&&box.height>=44);
      await install.focus();await page.keyboard.press('Enter');await page.getByText('Use your browser’s Install app or Add to Home Screen action for this page.',{exact:false}).waitFor();
      await page.keyboard.press('Escape');assert.equal(await input.inputValue(),'owner-only local draft');assert.equal(new URL(page.url()).pathname,`/artifact-app/${qa.sheetId}`);
    });
    async function expiredLogin(token) {
      await page.route('**/v1/auth/login',route=>route.fulfill({status:200,contentType:'application/json',body:JSON.stringify({token})}));
      await page.route(`**/v1/artifacts/${qa.sheetId}/revision`,route=>route.fulfill({status:401,contentType:'application/json',body:JSON.stringify({error:{message:'Expired fixture'}})}),{times:1});
      await page.evaluate(async id=>{try {await (await import('/api.js')).request(`/v1/artifacts/${id}/revision`);}catch{}},qa.sheetId);
      await page.locator('#auth-email').fill('fixture@example.test');await page.locator('#auth-password').fill('fixture-password');await page.locator('#auth-submit').click();
      await page.getByRole('textbox',{name:'Selected cell value or formula'}).waitFor();await page.unroute('**/v1/auth/login');
    }
    await test('same-account reauthentication retains in-memory draft',async()=>{await expiredLogin(qa.ownerToken);assert.equal(await page.getByRole('textbox',{name:'Selected cell value or formula'}).inputValue(),'owner-only local draft');});
    await test('account switch cannot inherit another account draft',async()=>{await expiredLogin(qa.readerToken);assert.notEqual(await page.getByRole('textbox',{name:'Selected cell value or formula'}).inputValue(),'owner-only local draft');});
    await test('standalone URL reload returns to selected artifact',async()=>{await page.reload();await page.getByRole('textbox',{name:'Selected cell value or formula'}).waitFor();assert.equal(await page.locator('.artifact-title-input').inputValue(),'Private AI sheet');});
    await test('narrow install action remains reachable with 200 percent text',async()=>{
      await page.addStyleTag({content:'html{font-size:200%}'});const button=page.getByRole('button',{name:'Install this artifact',exact:true});await button.scrollIntoViewIfNeeded();await button.focus();assert(await button.evaluate(e=>document.activeElement===e));
      assert(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth+1));
      if(outputDirectory){fs.mkdirSync(outputDirectory,{recursive:true});await page.screenshot({path:path.join(outputDirectory,'artifact-pwa-375.png'),fullPage:true});}
    });
    await test('revoked dashboard source returns no cached data',async()=>{
      let data=await api(`/v1/artifacts/${qa.dashboardId}/computed`,qa.readerToken);assert(data.body.computed.charts[0].matrix);
      assert.equal((await api(`/v1/artifacts/${qa.sheetId}/members/${qa.readerId}`,qa.ownerToken,{method:'DELETE'})).status,204);
      data=await api(`/v1/artifacts/${qa.dashboardId}/computed`,qa.readerToken);assert.deepEqual(data.body.computed.charts,[{id:'chart',error:'source_unavailable'}]);
      await page.goto(`${qa.base}/artifact-app/${qa.sheetId}`);await page.getByText('No artifacts yet',{exact:false}).waitFor({timeout:1000}).catch(()=>{});
      assert.equal(await page.locator('.sheet-grid').count(),0);
    });
    await test('offline shell contains no private content and cache excludes API/session data',async()=>{
      const cached=await page.evaluate(async()=>{const rows=[];for(const name of await caches.keys()){if(name.startsWith('harness-artifact-shell-'))for(const req of await (await caches.open(name)).keys())rows.push(new URL(req.url).pathname);}return rows;});
      assert.deepEqual(cached.sort(),[...publics].sort());
      await context.setOffline(true);await page.goto(`${qa.base}/artifact-app/${qa.sheetId}`);await page.getByRole('heading',{name:'Connection needed'}).waitFor();assert(!(await page.content()).includes('Private AI sheet'));assert(!(await page.content()).includes('owner-only local draft'));await context.setOffline(false);
    });
    await context.close();
    let challenge=false;const gated=[];
    gate=http.createServer((req,res)=>{
      const pathname=new URL(req.url,'http://localhost').pathname;
      if(pathname.startsWith('/artifact-app/')){res.setHeader('Content-Type','text/html');res.end('<!doctype html><title>Fixture gate</title><script src="/gate-boot.js"></script>');return;}
      if(pathname==='/gate-boot.js'){res.setHeader('Content-Type','text/javascript');res.end("navigator.serviceWorker.register('/artifact-sw.js',{scope:'/artifact-app/'}).then(r=>window.registration=r).catch(e=>window.workerError=e.message)");return;}
      if(!publics.includes(pathname)&&pathname!=='/artifact-sw.js'){res.writeHead(404);res.end();return;}
      if(publics.includes(pathname)){gated.push({path:pathname,cookie:req.headers.cookie||''});if(challenge||!req.headers.cookie?.includes('fixture_gate=allowed')){res.setHeader('Content-Type','text/html');res.end('<html>PRIVATE ACCESS CHALLENGE</html>');return;}res.setHeader('X-Harness-Public-Asset','artifact-shell-v1');}
      res.setHeader('Content-Type',pathname.endsWith('.js')?'text/javascript':pathname.endsWith('.css')?'text/css':pathname.endsWith('.svg')?'image/svg+xml':pathname.endsWith('.png')?'image/png':'text/html');res.end(fs.readFileSync(path.join(root,pathname)));
    });await new Promise(resolve=>gate.listen(0,'127.0.0.1',resolve));const origin=`http://127.0.0.1:${gate.address().port}`;
    await test('cookie-gated public assets can install without caching gate credentials',async()=>{
      const ctx=await browser.newContext();await ctx.addCookies([{name:'fixture_gate',value:'allowed',url:origin,httpOnly:true,sameSite:'Lax'}]);const p=await ctx.newPage();await p.goto(`${origin}/artifact-app/${qa.sheetId}`);await p.evaluate(()=>navigator.serviceWorker.ready);
      assert.equal(gated.length,publics.length);assert(gated.every(r=>r.cookie.includes('fixture_gate=allowed')));
      const data=await p.evaluate(async()=>{const c=await caches.open('harness-artifact-shell-v1');return Promise.all((await c.keys()).map(async r=>({headers:[...r.headers],body:await (await c.match(r)).text()})));});assert(data.every(r=>!JSON.stringify(r).includes('fixture_gate')));await ctx.close();
    });
    await test('200 HTML Access challenge is rejected without the public marker',async()=>{
      challenge=true;const ctx=await browser.newContext();const p=await ctx.newPage();await p.goto(`${origin}/artifact-app/${qa.sheetId}`);await p.waitForFunction(()=>window.registration?.installing?.state==='redundant'||window.registration&&!window.registration.installing&&!window.registration.active);
      const cached=await p.evaluate(async()=>{const c=await caches.open('harness-artifact-shell-v1');return (await c.keys()).map(r=>r.url);});assert.equal(cached.length,0);await ctx.close();
    });
    console.log(JSON.stringify({passed:results.length,tests:results,osInstallation:'not performed'}));
  }finally{
    if(gate)await new Promise(resolve=>gate.close(resolve));await appContext?.close();await browser.close();
    const resolved=path.resolve(profile);if(path.dirname(resolved)!==tempRoot||!path.basename(resolved).startsWith('harness-artifact-'))throw new Error('Unsafe QA cleanup path');
    fs.rmSync(resolved,{recursive:true,force:true});
  }
})().catch(e=>{console.error(e);process.exitCode=1;});
