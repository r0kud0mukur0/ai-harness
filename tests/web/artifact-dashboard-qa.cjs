const assert = require('node:assert/strict');
const http = require('node:http');
const fs = require('node:fs');
const path = require('node:path');
const { chromium } = require(process.env.HARNESS_PLAYWRIGHT_MODULE || 'playwright');
const root=path.resolve(__dirname,'../../web');
const fixture=`import {DashboardEditor} from '/dashboard.js';
const id='00000000-0000-4000-8000-000000000001';
const cells={A1:{value:'Month'},B1:{value:'Revenue'},C1:{value:'Costs'}};
for(let r=2;r<=130;r++){cells['A'+r]={value:'Month '+(r-1)};cells['B'+r]={value:String(r*3)};cells['C'+r]={value:String(r%9-3)}}
window.revoked=false;window.editor=new DashboardEditor(document.querySelector('main'),{charts:[{id:'chart',type:'bar',title:'Operating results',source_id:id,tab_id:'t',range:'A1:C130'}]}, {canEdit:true,onChange:()=>{},listSources:async()=>[{id,title:'Operations'}],readRevision:async()=>{if(window.revoked)throw Error('denied');return {revision:1}},loadArtifact:async()=>({id,kind:'sheet',revision:1,document:{active_tab:'t',tabs:[{id:'t',name:'Operations',rows:140,columns:3,cells}]}})});`;
const server=http.createServer((req,res)=>{
  if(req.url==='/'){res.setHeader('Content-Type','text/html');return res.end('<!doctype html><meta name="viewport" content="width=device-width,initial-scale=1"><link rel="stylesheet" href="/app.css"><style>body{overflow:auto}main{display:flex;flex-direction:column;min-height:100vh;width:100%}</style><main></main><script type="module" src="/fixture.js"></script>');}
  if(req.url==='/fixture.js'){res.setHeader('Content-Type','text/javascript');return res.end(fixture);}
  if(!/^\/[a-z0-9.-]+$/.test(req.url)){res.writeHead(404);return res.end();}
  const file=path.join(root,req.url.slice(1));if(!fs.existsSync(file)){res.writeHead(404);return res.end();}res.setHeader('Content-Type',file.endsWith('.css')?'text/css':'text/javascript');res.end(fs.readFileSync(file));
});
(async()=>{await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));const browser=await chromium.launch({headless:true,...(process.env.HARNESS_BROWSER_PATH?{executablePath:process.env.HARNESS_BROWSER_PATH}:{})});let count=0;try{
 for(const width of [375,1440]) for(const theme of ['light','dark']) for(const scale of [1,2]){
  const context=await browser.newContext({viewport:{width,height:1000},colorScheme:theme});const page=await context.newPage();const errors=[];page.on('pageerror',e=>errors.push(e.message));await page.goto(`http://127.0.0.1:${server.address().port}`);await page.waitForFunction(()=>window.editor?.lastRefresh);
  await page.evaluate(scale=>document.documentElement.style.fontSize=16*scale+'px',scale);
  const result=await page.evaluate(()=>{
    const texts=[...document.querySelectorAll('.dashboard-chart text')];
    const sizes=texts.map(e=>parseFloat(getComputedStyle(e).fontSize)*e.getScreenCTM().a);
    const rgb=color=>{const c=document.createElement('canvas');c.width=c.height=1;const x=c.getContext('2d');x.fillStyle=color;x.fillRect(0,0,1,1);return [...x.getImageData(0,0,1,1).data].slice(0,3)};
    const l=rgb=>rgb.map(n=>{const x=n/255;return x<=.04045?x/12.92:((x+.055)/1.055)**2.4}).reduce((s,x,i)=>s+x*[.2126,.7152,.0722][i],0);
    const bg=l(rgb(getComputedStyle(document.querySelector('.dashboard-card')).backgroundColor));
    const contrasts=[...document.querySelectorAll('.dashboard-series-swatch')].map(e=>{const fg=l(rgb(getComputedStyle(e).backgroundColor));return (Math.max(fg,bg)+.05)/(Math.min(fg,bg)+.05)});
    return {sizes,contrasts,overflow:document.documentElement.scrollWidth>innerWidth,tableRows:document.querySelectorAll('.dashboard-table tr').length};
  });
  assert(result.sizes.every(v=>v>=14),JSON.stringify(result));assert(result.contrasts.every(v=>v>=3),JSON.stringify(result));assert(!result.overflow,JSON.stringify(result));assert.equal(result.tableRows,130);
  await page.locator('.dashboard-config > summary').click();const input=page.locator('.dashboard-config-grid label').filter({has:page.locator('span',{hasText:'Title'})}).locator('input');await input.fill('Draft title');await page.evaluate(async()=>{await editor.refresh();await editor.refresh()});assert.equal(await input.inputValue(),'Draft title');assert(await input.evaluate(e=>e===document.activeElement));
  await page.locator('.dashboard-values > summary').click();await page.evaluate(()=>editor.refresh());assert(await page.locator('.dashboard-values').evaluate(e=>e.open));assert.equal(await page.locator('.dashboard-values > summary').textContent(),'Table of all values');
  if(process.env.HARNESS_QA_OUTPUT_DIR){fs.mkdirSync(process.env.HARNESS_QA_OUTPUT_DIR,{recursive:true});await page.screenshot({path:path.join(process.env.HARNESS_QA_OUTPUT_DIR,`dashboard-${width}-${theme}-${scale}x.png`),fullPage:false});}
  await page.evaluate(()=>{editor.document.charts[0].type='line';editor.render()});assert(await page.locator('.dashboard-chart circle').count()>0);
  await page.evaluate(async()=>{editor.canEdit=false;editor.render();await editor.refresh()});assert.equal(await page.locator('.dashboard-values > summary').textContent(),'Table of all values');
  await page.evaluate(async()=>{revoked=true;await editor.refresh()});assert.equal(await page.locator('.dashboard-chart,.dashboard-table,.dashboard-legend').count(),0);assert.match(await page.locator('.dashboard-card-content').textContent(),/unavailable/);assert.equal(errors.length,0,errors.join('\n'));
  console.log(`PASS ${width} ${theme} ${scale}x: labels≥14, marks≥3:1, no page overflow, 130 table rows, focus/expansion, line points, reader and revocation`);count++;await context.close();
 }
 console.log(`PASS ${count} dashboard render/interaction cases`);
}finally{await browser.close();await new Promise(resolve=>server.close(resolve));}})().catch(e=>{console.error(e);process.exitCode=1});
