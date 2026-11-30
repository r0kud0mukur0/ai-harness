// Runs inside the account's VM, never on the Harness API host.
const fs=require('node:fs'),path=require('node:path'),net=require('node:net'),os=require('node:os'),crypto=require('node:crypto'),{spawn}=require('node:child_process');
const root=process.cwd(), key=crypto.createHash('sha256').update(root).digest('hex').slice(0,24);
const socket=process.platform==='win32'?`\\\\.\\pipe\\harness-browser-${key}`:path.join(os.tmpdir(),`harness-browser-${process.getuid?.()||0}-${key}.sock`);
async function call(input){return new Promise((resolve,reject)=>{const client=net.createConnection(socket),chunks=[];client.setTimeout(45000,()=>client.destroy(Error('Browser request timed out')));client.on('connect',()=>client.write(JSON.stringify(input)+'\n'));client.on('data',b=>{chunks.push(b);if(chunks.reduce((n,b)=>n+b.length,0)>2*1024*1024)client.destroy(Error('Browser response too large'));});client.on('end',()=>{try{resolve(JSON.parse(Buffer.concat(chunks)))}catch(e){reject(e)}});client.on('error',reject);});}
async function daemon(){
  let context,page,opening,last=Date.now(),queue=Promise.resolve(),queued=0;
  async function open(){
    if(page&&!page.isClosed())return;
    if(opening)return opening;
    opening=(async()=>{
      let playwright;try{playwright=require(process.env.HARNESS_PLAYWRIGHT_MODULE||'/opt/harness-browser/node_modules/playwright');}catch{throw Error('Install the Harness browser runtime in this VM first. See the browser runtime setup guide.');}
      const proxy=process.env.HTTPS_PROXY||process.env.HTTP_PROXY;
      context=await playwright.chromium.launchPersistentContext(path.join(os.homedir(),'.local','share','harness-browser',key),{headless:true,...(process.env.HARNESS_BROWSER_EXECUTABLE?{executablePath:process.env.HARNESS_BROWSER_EXECUTABLE}:{}),viewport:{width:1280,height:800},acceptDownloads:false,...(proxy?{proxy:{server:proxy,bypass:'localhost,127.0.0.1,[::1]'}}:{})});
      page=context.pages()[0]||await context.newPage();page.setDefaultTimeout(10000);
    })().finally(()=>opening=null);return opening;
  }
  async function action(input){
    last=Date.now();
    if(input.action==='close'){await context?.close();context=null;page=null;setTimeout(()=>server.close(()=>process.exit(0)),50).unref();return {closed:true};}
    await open();
    switch(input.action){
      case 'navigate': {const url=new URL(input.url);if(!['http:','https:'].includes(url.protocol)||url.username||url.password)throw Error('Use an HTTP or HTTPS URL without credentials.');await page.goto(url.href,{waitUntil:'domcontentloaded',timeout:30000});break;}
      case 'click': if(input.selector)await page.locator(input.selector).click();else {if(!Number.isFinite(input.x)||!Number.isFinite(input.y)||input.x<0||input.x>1280||input.y<0||input.y>800)throw Error('Click outside viewport');await page.mouse.click(input.x,input.y);}break;
      case 'type': if(typeof input.text!=='string'||input.text.length>16000)throw Error('Text is too long');if(input.selector)await page.locator(input.selector).fill(input.text);else await page.keyboard.insertText(input.text);break;
      case 'press': if(!['Enter','Tab','Escape','Backspace','ArrowDown','ArrowUp','ArrowLeft','ArrowRight','Control+A','Meta+A'].includes(input.key))throw Error('Unsupported key');await page.keyboard.press(input.key);break;
      case 'scroll': await page.mouse.wheel(0,Math.max(-2000,Math.min(2000,Number(input.delta)||600)));break;
      case 'snapshot': break;
      default: throw Error('Unknown browser action');
    }
    const text=(await page.locator('body').innerText().catch(()=>'' )).slice(0,10000);
    const elements=await page.locator('a,button,input,textarea,select').evaluateAll(nodes=>nodes.slice(0,100).map(n=>({tag:n.tagName.toLowerCase(),id:n.id,label:n.getAttribute('aria-label')||n.getAttribute('placeholder')||n.innerText?.slice(0,100)||'',type:n.getAttribute('type')})));
    const result={url:page.url(),title:await page.title(),text,elements};
    if(input.image)result.image=(await page.screenshot({type:'jpeg',quality:65,timeout:10000})).toString('base64');
    return result;
  }
  const server=net.createServer(client=>{let input='',handled=false;client.setTimeout(45000,()=>client.destroy());client.on('error',()=>{});client.on('data',b=>{if(handled)return;input+=b;if(input.length>32768){handled=true;client.destroy();return;}if(!input.endsWith('\n'))return;handled=true;if(queued>=8){client.end(JSON.stringify({error:'Browser is busy. Try again shortly.'}));return;}queued++;queue=queue.then(async()=>{try{if(!client.destroyed)client.end(JSON.stringify(await action(JSON.parse(input))))}catch(e){client.end(JSON.stringify({error:e.message}))}finally{queued--;}});});});
  server.on('error',()=>process.exit(1));server.listen(socket,()=>{if(process.platform!=='win32')fs.chmodSync(socket,0o600);});
  setInterval(async()=>{if(Date.now()-last>1800000){await context?.close();server.close();if(process.platform!=='win32')try{fs.unlinkSync(socket)}catch{};process.exit(0);}},15000).unref();
}
(async()=>{
  if(process.argv[2]==='--daemon')return daemon();
  let input='';for await(const b of process.stdin){input+=b;if(input.length>32768)throw Error('Browser input too large');}const command=JSON.parse(input);
  let result;
  try{result=await call(command);}catch(e){
    if(!['ENOENT','ECONNREFUSED'].includes(e.code))throw e;
    const lock=path.join(os.tmpdir(),`harness-browser-start-${key}.lock`);
    let acquired=false;
    // Recover an abandoned startup lock after a crashed client.
    try{if(Date.now()-fs.statSync(lock).mtimeMs>60000)fs.rmdirSync(lock);}catch{}
    try {fs.mkdirSync(lock);acquired=true;} catch(error) {if(error.code!=='EEXIST')throw error;}
    if(acquired){
      try {
        try {result=await call(command);} catch(error){
          if(!['ENOENT','ECONNREFUSED'].includes(error.code))throw error;
          if(error.code==='ECONNREFUSED'&&process.platform!=='win32')try{fs.unlinkSync(socket)}catch{}
          const child=spawn(process.execPath,[__filename,'--daemon'],{cwd:root,env:process.env,detached:true,stdio:'ignore',windowsHide:true});child.unref();
          await new Promise(r=>setTimeout(r,300));
        }
      } finally {fs.rmdirSync(lock);}
    }
    for(let n=0;!result&&n<50;n++){await new Promise(r=>setTimeout(r,100));try{result=await call(command);break}catch(e){if(!['ENOENT','ECONNREFUSED'].includes(e.code))throw e;}}
    if(!result)throw Error('Browser process did not start');
  }
  process.stdout.write(JSON.stringify(result));
})().catch(e=>{process.stdout.write(JSON.stringify({error:e.message}));process.exitCode=1;});
