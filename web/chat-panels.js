import { request, getToken } from './api.js';
import { h, openModal, toast } from './ui.js';
import { openCaptures } from './lifeos.js';
import { openShip } from './ship.js';
import { openScopedArtifacts, openContextKnowledge } from './context.js';

const TABS = [['changes','Changes'],['browser','Browser'],['files','Files'],['terminal','Terminal'],['side','Side chat'],['tasks','Background tasks'],['notes','Quick notes']];
export class ChatPanels {
  constructor({ main, chat, onSplit, onOpenArtifact }) {
    this.main=main; this.chat=chat; this.onSplit=onSplit; this.onOpenArtifact=onOpenArtifact; this.id=null; this.activeType=null; this.version=0; this.cleanup=null;
    this.panel=h('aside',{class:'chat-tools-panel',hidden:true,'aria-label':'Chat workspace panel'});
    this.body=h('div',{class:'chat-tools-body'});
    this.heading=h('h2',{text:'Workspace'});
    this.panel.append(h('header',{class:'chat-tools-header'},this.heading,h('button',{class:'icon-btn',type:'button',text:'×','aria-label':'Close workspace panel',onclick:()=>this.close()})),this.body);
    main.append(this.panel);
    const button=h('button',{class:'icon-btn',type:'button',text:'☷','aria-label':'Chat panels',title:'Chat panels',onclick:()=>this.menu()});
    const icons={changes:'M6 3h9l3 3v15H6z M9 10h6 M12 7v6 M9 17h6',browser:'M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0 M3 12h18 M12 3c5 5 5 13 0 18 M12 3c-5 5-5 13 0 18',files:'M3 6h7l2 2h9v12H3z',terminal:'M4 6l6 6-6 6 M13 18h7',tasks:'M3 5h8v6H3z M15 5h6 M15 9h6 M3 15h8v6H3z M15 15h6 M15 19h6'};
    const controls=h('div',{class:'chat-panel-controls','aria-label':'Workspace tools'},TABS.filter(([type])=>!['side','goals','notes'].includes(type)).map(([type,title])=>h('button',{class:'icon-btn',type:'button',html:`<svg width=20 height=20 viewBox="0 0 24 24" fill=none stroke=currentColor stroke-width=1.6 stroke-linecap=round stroke-linejoin=round aria-hidden=true><path d="${icons[type]}"/></svg>`,'aria-label':title,title,onclick:()=>this.open(type)})));
    main.querySelector('.topbar-actions').prepend(controls,button);
    new ResizeObserver(([entry])=>main.classList.toggle('compact-workspace',entry.contentRect.width<800)).observe(main);
    this.controls=controls;
    window.addEventListener('harness-account-changed',()=>{this.close();this.id=null;});
    document.addEventListener('keydown',event=>{
      if(!(event.ctrlKey||event.metaKey)||event.altKey)return;
      const type=event.shiftKey?({d:'changes',b:'browser',f:'files'}[event.key.toLowerCase()]):event.key==='`'?'terminal':null;
      if(type){event.preventDefault();this.open(type);}
    });
  }
  setConversation(id) { if(this.id===id)return; this.close();this.id=id; }
  close() { this.activeType=null; this.version++;this.cleanup?.();this.cleanup=null;this.panel.hidden=true;this.main.classList.remove('has-workspace-panel');this.body.replaceChildren();this.controls?.querySelectorAll('button').forEach(b=>b.setAttribute('aria-pressed','false')); }
  menu() {
    const id=this.id, mine=!this.chat.conversation?.owner_id||this.chat.conversation.owner_id===this.chat.callbacks.getUserId?.();
    const scoped=id?[h('h3',{text:'This chat'}),h('div',{class:'chat-panel-menu'},
      h('button',{class:'btn',type:'button',text:'Artifacts',onclick:()=>{modal.close();openScopedArtifacts({conversationId:id},{onOpenArtifact:this.onOpenArtifact});}}),
      mine?h('button',{class:'btn',type:'button',text:'Knowledge',onclick:()=>{modal.close();openContextKnowledge({conversationId:id});}}):'')]:[];
    const modal=openModal({title:'Chat options',content:h('div',{},...scoped,h('h3',{text:'Panels'}),h('div',{class:'chat-panel-menu'},TABS.map(([type,title])=>h('button',{class:'btn',type:'button',text:title,onclick:()=>{modal.close();this.open(type);}}))))});
  }
  async open(type) {
    if(type==='side')return this.sideChat();
    if(this.activeType===type&&!this.panel.hidden){this.close();return;}
    this.close();this.activeType=type;this.panel.hidden=false;this.main.classList.add('has-workspace-panel');
    this.heading.textContent=TABS.find(([id])=>id===type)?.[1]||'Workspace';
    this.controls.querySelectorAll('button').forEach(b=>b.setAttribute('aria-pressed',String(b.title===this.heading.textContent)));
    const version=this.version, account=getToken(), controller=new AbortController();
    this.cleanup=()=>controller.abort();
    const alive=()=>version===this.version&&account===getToken();
    const conversation=this.id;
    const api=(suffix,options={})=>request(`/v1/conversations/${conversation}/workspace/${suffix}`,{...options,signal:controller.signal});
    this.body.textContent='Loading…';
    try {
      if(type==='notes') { await openCaptures({container:this.body}); return; }
      if(type==='browser') { this.browser(api,alive);return; }
      if(!this.id)throw Error('Choose or create a chat first.');
      if(type==='files')await this.files(api,alive);
      if(type==='changes') {
        const result=await api('changes');if(!alive())return;
        this.body.replaceChildren(h('p',{class:'muted small',text:'Current project working tree, including changes made by other chats.'}),h('button',{class:'btn',text:'Publish changes',onclick:()=>openShip({conversationId:conversation})}),h('pre',{class:'workspace-code',text:result.output||result.error||'No changes.'}));
      }
      if(type==='tasks') {
        const result=await request('/v1/runs',{signal:controller.signal});if(!alive())return;
        const runs=(result.data||[]).filter(run=>run.conversation_id===this.id);
        this.body.replaceChildren(...runs.map(run=>h('div',{class:'workspace-task'},h('span',{text:run.title||'Active reply'}),h('button',{class:'btn',text:'Stop',onclick:async()=>{try{await request(`/v1/runs/${run.run_id}/cancel`,{method:'POST'});if(alive()){this.activeType=null;this.open('tasks');}}catch(e){toast(e.message);}}}))));
        for(const task of this.chat.subagents.values())this.body.append(h('pre',{class:'workspace-code',text:JSON.stringify(task,null,2)}));
        if(!this.body.children.length)this.body.textContent='No background tasks in this chat.';
        this.body.append(h('button',{class:'btn',text:'Refresh',onclick:()=>{this.activeType=null;this.open('tasks');}}));
      }
      if(type==='terminal')await this.terminal(api,alive,controller,conversation);
    }catch(error){if(alive()&&error.name!=='AbortError')this.body.replaceChildren(h('p',{role:'alert',text:error.message}),h('button',{class:'btn',text:'Retry',onclick:()=>{this.activeType=null;this.open(type);}}));}
  }
  async files(api,alive,path='') {
    const navigation=this.fileNavigation=(this.fileNavigation||0)+1;
    const result=await api('files',{query:{path}});if(!alive()||navigation!==this.fileNavigation)return;
    this.body.replaceChildren(h('p',{class:'muted small',text:path||'Project files'}));
    if(path)this.body.append(h('button',{class:'btn',text:'↑ Parent folder',onclick:()=>this.files(api,alive,path.split('/').slice(0,-1).join('/')).catch(e=>toast(e.message))}));
    for(const entry of result.data||[]) {
      const target=[path,entry.name].filter(Boolean).join('/'),directory=entry.kind==='directory'||entry.kind==='dir';
      this.body.append(h('button',{class:'workspace-file',type:'button',text:`${directory?'▸ ':'  '}${entry.name}`,onclick:async()=>{
        try {if(directory)return await this.files(api,alive,target);
          const selection=++this.fileNavigation;
          const file=await api('files',{query:{path:target,content:true}});if(!alive()||selection!==this.fileNavigation)return;
          this.body.replaceChildren(h('button',{class:'btn',text:'← Files',onclick:()=>this.files(api,alive,path).catch(e=>toast(e.message))}),h('h3',{text:entry.name}),h('pre',{class:'workspace-code',text:file.content}));
        }catch(e){if(alive())toast(e.message);}
      }}));
    }
    if(!result.data?.length)this.body.append(h('p',{text:'This folder is empty.'}));
  }
  browser(api,alive) {
    const url=h('input',{type:'url',placeholder:'https://example.com','aria-label':'Preview address'});
    const frame=h('iframe',{class:'workspace-preview',title:'Website preview',sandbox:'allow-scripts allow-forms allow-popups',referrerpolicy:'no-referrer'});
    const form=h('form',{class:'preview-address'},url,h('button',{class:'btn',type:'submit',text:'Open'}));
    const external=h('a',{class:'btn',text:'Open in browser',target:'_blank',rel:'noopener noreferrer',hidden:true});
    form.addEventListener('submit',event=>{event.preventDefault();try{const address=new URL(url.value);if(!['https:','http:'].includes(address.protocol)||address.username||address.password)throw Error('Use an HTTP or HTTPS address without credentials.');frame.src=address.href;external.href=address.href;external.hidden=false;}catch(e){toast(e.message);}});
    const vm=h('button',{class:'btn',type:'button',text:'Open agent’s VM browser',onclick:()=>this.vmBrowser(api,alive)});
    this.body.replaceChildren(h('div',{class:'preview-address'},h('strong',{text:'Website preview'}),vm),form,h('p',{class:'muted small',text:'Some websites block embedded previews. Open those in your browser.'}),external,frame);
  }
  vmBrowser(api,alive) {
    let busy=false, timer, stopped=false;
    const status=h('p',{class:'muted small',text:'Starting project browser…'});
    const image=h('img',{class:'vm-browser-screen',alt:'Live project browser',tabindex:0});
    const address=h('input',{type:'url','aria-label':'VM browser address',placeholder:'https://example.com'});
    const text=h('input',{'aria-label':'Text to type in VM browser',placeholder:'Type in the selected field'});
    const action=async(body)=>{
      if(busy||stopped||!alive())return;busy=true;
      try{const result=await api('browser',{method:'POST',body:{...body,image:true}});if(!alive())return;
        if(result.closed){stopped=true;image.removeAttribute('src');status.textContent='Browser closed';return;}
        if(result.image)image.src='data:image/jpeg;base64,'+result.image;
        if(document.activeElement!==address)address.value=result.url||'';
        status.textContent=result.title||result.url||'VM browser';
      }catch(e){if(alive()){status.textContent=e.message;stopped=true;retry.hidden=false;}}finally{busy=false;}
    };
    const retry=h('button',{class:'btn',text:'Reconnect',hidden:true,onclick:()=>{stopped=false;retry.hidden=true;poll();}});
    const navigate=h('form',{class:'preview-address'},address,h('button',{class:'btn',type:'submit',text:'Go'}));
    navigate.onsubmit=e=>{e.preventDefault();action({action:'navigate',url:address.value});};
    const typing=h('form',{class:'preview-address'},text,h('button',{class:'btn',type:'submit',text:'Type'}));
    typing.onsubmit=e=>{e.preventDefault();action({action:'type',text:text.value});};
    image.addEventListener('click',e=>{const box=image.getBoundingClientRect();action({action:'click',x:(e.clientX-box.left)*1280/box.width,y:(e.clientY-box.top)*800/box.height});});
    image.addEventListener('keydown',e=>{if(['Enter','Tab','Escape','Backspace','ArrowUp','ArrowDown','ArrowLeft','ArrowRight'].includes(e.key)){e.preventDefault();action({action:'press',key:e.key});}});
    this.body.replaceChildren(h('p',{class:'muted small',text:'This project browser is shared with the agent. Click the image to focus a field, then type below.'}),navigate,status,retry,image,typing,
      h('div',{class:'preview-address'},...['Enter','Tab','Escape'].map(key=>h('button',{class:'btn',text:key,onclick:()=>action({action:'press',key})})),h('button',{class:'btn',text:'Scroll down',onclick:()=>action({action:'scroll',delta:600})})),
      h('button',{class:'btn',text:'Close VM browser',onclick:()=>action({action:'close'})}));
    const previous=this.cleanup;this.cleanup=()=>{stopped=true;clearTimeout(timer);previous?.();};
    const poll=async()=>{if(stopped||!alive())return;await action({action:'snapshot'});if(!stopped&&alive())timer=setTimeout(poll,1500);};poll();
  }

  async terminal(api,alive,controller,conversation) {
    const [{Terminal},{FitAddon}]=await Promise.all([import('./vendor/xterm.mjs'),import('./vendor/addon-fit.mjs')]);if(!alive())return;
    const start=h('button',{class:'btn',text:'Start terminal',type:'button'});
    const providerButtons=['claude','codex'].flatMap(provider=>[
      h('button',{class:'btn',text:provider==='claude'?'Claude Code':'Codex',onclick:()=>connect(`/usr/local/bin/harness-provider ${provider} open\n`)}),
      h('button',{class:'btn',text:`Sign in to ${provider==='claude'?'Claude':'Codex'}`,onclick:()=>connect(`/usr/local/bin/harness-provider ${provider} login\n`)})
    ]);
    this.body.replaceChildren(h('p',{class:'muted small',text:'An interactive shell in this project’s VM workspace. Closing the panel keeps it running; End terminal stops it. Idle terminals close after 30 minutes.'}),start,h('div',{class:'preview-address'},...providerButtons),h('p',{class:'muted small',text:'Provider buttons open the official CLI in a separate persistent session. Complete its sign-in link yourself. Provider conversations remain in that CLI.'}));
    start.onclick=()=>connect();
    const connect=async(command)=>{
      start.disabled=true;providerButtons.forEach(b=>b.disabled=true);
      try {
        const existing=command?{data:[]}:await api('terminals');
        const opened=existing.data.find(t=>!t.ended)||await api('terminals',{method:'POST'});
        const endpoint=`/v1/conversations/${conversation}/workspace/terminals/${opened.id}`;
        if(!alive())return;
        const term=new Terminal({fontSize:13,scrollback:3000,theme:{background:'#171717',foreground:'#eeeeee'}}), fit=new FitAddon();term.loadAddon(fit);
        const surface=h('div',{class:'workspace-terminal'}),status=h('p',{class:'muted small',text:'Connected'});
        this.body.replaceChildren(h('div',{class:'preview-address'},status,h('button',{class:'btn',text:'End terminal',onclick:()=>request(endpoint,{method:'POST',body:{close:true}}).catch(e=>toast(e.message))})),surface);term.open(surface);fit.fit();term.focus();
        let stopped=false,after=0,pending='',sending=false,timer;
        const send=async()=>{if(sending||!pending||stopped)return;sending=true;const data=Array.from(pending).slice(0,4096).join('');pending=pending.slice(data.length);try{await request(endpoint,{method:'POST',body:{data},signal:controller.signal});}catch(e){pending='';status.textContent='Input failed. Check the terminal before retrying.';}finally{sending=false;if(pending)send();}};
        const listener=term.onData(data=>{if(new TextEncoder().encode(pending+data).length>262144){status.textContent='Paste is too large. Send less than 256 KiB at a time.';return;}pending+=data;send();});
        const resize=new ResizeObserver(()=>{fit.fit();request(endpoint,{method:'POST',body:{cols:term.cols,rows:term.rows},signal:controller.signal}).catch(()=>{});});resize.observe(surface);
        const previous=this.cleanup;
        this.cleanup=()=>{stopped=true;clearTimeout(timer);listener.dispose();resize.disconnect();term.dispose();previous?.();};
        const poll=async()=>{
          try{const result=await request(endpoint,{query:{after},signal:controller.signal});if(!alive()||stopped)return;
            if(result.truncated){term.reset();status.textContent='Earlier terminal output expired.';}
            for(const [seq,data] of result.chunks){term.write(Uint8Array.from(atob(data),c=>c.charCodeAt(0)));after=seq;}
            if(result.ended){status.textContent='Terminal closed';stopped=true;return;}
          }catch(e){if(!alive())return;status.textContent=e.message;if([401,403,404,409].includes(e.status)){stopped=true;return;}}
          if(!stopped)timer=setTimeout(poll,350);
        };poll();
        if(command)await request(endpoint,{method:'POST',body:{data:command},signal:controller.signal});
      }catch(e){if(alive()){start.disabled=false;providerButtons.forEach(b=>b.disabled=false);toast(e.message);}}
    };
  }
  async sideChat() {
    try{const result=await request('/v1/conversations');const modal=openModal({title:'Open a side chat',content:h('div',{},(result.data||[]).map(c=>h('button',{class:'workspace-file',text:c.title||'New chat',onclick:()=>{modal.close();this.onSplit(c.id);}})))});}catch(e){toast(e.message);}
  }
}
