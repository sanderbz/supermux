import {endpointOrigin,permissionFor} from './shared.js';
const $=id=>document.getElementById(id);
let timer,flow=0,confirmation=null,renewals=0,scope='origin';
const params=new URL(location.href).searchParams,site=params.get('site'),from=params.get('from');
if(site){const context=document.createElement('p');context.className='hint';context.textContent='Pairing website: '+site;$('connect').prepend(context);}
else $('connect-button').textContent='Save server';
async function request(type,extra={}){const r=await chrome.runtime.sendMessage({type,site,...(from?{from}:{}),...extra});if(!r?.ok)throw Object.assign(new Error(r?.error||'Extension unavailable.'),{status:r?.status});return r.data;}
const status=message=>$('status').textContent=message;
const agentLabel=c=>c.session_label&&c.session_label!==c.session?`${c.session_label} (${c.session})`:c.session;
const until=seconds=>new Date(seconds*1000).toLocaleString([],{weekday:'short',hour:'2-digit',minute:'2-digit'});
// "This website" is the default. Choosing "All websites" requests its code at
// once; only the Supermux owner can claim it.
function showScope(choice){
 $('scope-site').setAttribute('aria-pressed',String(choice==='origin'));$('scope-all').setAttribute('aria-pressed',String(choice==='all'));
}
function connected(c){
 clearTimeout(timer);confirmation=null;$('confirmation').hidden=true;$('pairing').hidden=true;$('connect').hidden=true;$('connected').hidden=false;
 $('session').textContent=agentLabel(c);$('connected-company').textContent=c.company_label||'';
 $('connected-site').textContent=site?`Feedback from ${site} goes to this agent.`:'Open a website and click the Supermux extension icon to start.';
 $('change-agent').hidden=!site;$('endpoint').value=c.origin||$('endpoint').value;status('');
 if(c.control?.state==='active')$('connected-site').textContent=c.scope==='all'?`${agentLabel(c)} now controls the tab you started from and may use other websites until ${c.expires_at?until(c.expires_at):'the pairing expires'}. To end control, click the Supermux icon on that tab and choose Stop, or Cancel in Chrome’s debugging bar.`:`${agentLabel(c)} now controls the tab you started from on ${site}. To end control, click the Supermux icon on that tab and choose Stop, or Cancel in Chrome’s debugging bar.`;
 else if(c.control?.message)status(c.control.message);
}
function proposed(p){
 clearTimeout(timer);confirmation=p;
 // All websites: the owner already chose it here and claimed the code in
 // Supermux (the server refuses anyone else), so it connects and starts
 // control on the tab pairing started from without another click.
 if(p.binding.scope==='all'){$('pairing').hidden=true;$('connect').hidden=true;$('connected').hidden=true;$('confirmation').hidden=true;void confirm(!!p.control_tab);return;}$('pairing').hidden=true;$('connect').hidden=true;$('connected').hidden=true;$('confirmation').hidden=false;
 $('confirm-site').textContent=p.binding.origin;$('confirm-target').textContent=(p.binding.company_label?p.binding.company_label+' · ':'')+agentLabel(p.binding);status('');
 // One click confirms this exact agent and origin and allows control of the tab
 // pairing started from; the summary above stays the thing the user approves.
 const control=!!p.control_tab;
 $('confirm-title').textContent=control?'Connect and allow control?':'Connect this website?';
 $('confirm').textContent=control?'Connect and allow control':'Connect this website';
 $('confirm-control').hidden=!control;$('confirm-only').hidden=!control;
 $('confirm-control').textContent=control?`This agent can then read and act in the tab you started from on ${p.binding.origin}, until you press Stop. Chrome shows that Supermux is debugging that tab.`:'';
}
function pairing(p){
 confirmation=null;scope=p.scope==='all'?'all':'origin';$('confirmation').hidden=true;$('connected').hidden=true;$('connect').hidden=true;$('pairing').hidden=false;showScope(scope);$('code').textContent=p.code;
 $('code-scope').textContent=scope==='all'?'All websites for 24 hours, except blocked sites (accounts, payments, banks, government, password managers). Only the Supermux owner can claim this code; control starts here once it is claimed.':'';
 void poll(flow);
}
async function poll(version){
 try{const p=await request('pair.poll');if(version!==flow)return;
  if(p.status==='awaiting-confirmation'){proposed(p);return;}
  if(p.status!=='pending'){await refreshExpired();return;}
  timer=setTimeout(()=>poll(version),2500);
 }catch(e){if(version!==flow)return;if([404,410].includes(e.status)||/pairing.*expired|code.*expired/i.test(e.message)){await refreshExpired();return;}status(e.message);$('retry-pairing').hidden=false;}
}
async function refreshExpired(){if(renewals++<1){await newCode(true);}else{status('This pairing code is no longer available. Create a new one.');$('retry-pairing').hidden=false;}}
async function newCode(automatic=false){
 if(!automatic)renewals=0;const version=++flow;clearTimeout(timer);$('retry-pairing').hidden=true;status('');
 try{const p=await request('pair.start',scope==='all'?{scope:'all'}:{});if(version!==flow)return;pairing(p);}catch(e){if(version===flow){status(e.message);$('retry-pairing').hidden=false;$('connect').hidden=false;}}
}
$('scope-site').addEventListener('click',()=>{if(scope==='all'){scope='origin';void newCode();}else showScope('origin');});
$('scope-all').addEventListener('click',()=>{if(scope!=='all'){scope='all';showScope('all');void newCode();}});
$('connect').addEventListener('submit',async event=>{
 event.preventDefault();const version=++flow;clearTimeout(timer);status('');
 let origin;try{origin=endpointOrigin($('endpoint').value.trim());}catch(e){status(e.message);return;}
 // Request from the user's explicit form action, before any asynchronous work.
 const permission=chrome.permissions.request({origins:[permissionFor(origin)]});
 $('connect-button').disabled=true;
 try{if(!await permission)throw new Error('Server access was not granted. Click Connect to try again.');await request('connection.configure',{origin});$('change-server').hidden=false;$('disconnect').hidden=false;if(version!==flow)return;if(site){const p=await request('pair.start');if(version===flow)pairing(p);}else status('Server saved. Open a website and click the extension icon to pair it with a chat.');}catch(e){if(version===flow)status(e.message);}finally{$('connect-button').disabled=false;}
});
async function confirm(allowControl){
 if(!confirmation||$('confirm').disabled)return;
 const version=flow,p=confirmation;$('confirm').disabled=$('confirm-only').disabled=true;status(allowControl?'Connecting and starting control…':p.binding.scope==='all'?'Connecting…':'');
 try{const c=await request('pair.confirm',{id:p.id,binding_id:p.binding.id,server_origin:p.server_origin,...(allowControl?{allow_control:true}:{})});if(version===flow)connected(c);}catch(e){if(version===flow){status(e.message);$('retry-pairing').hidden=false;}}finally{$('confirm').disabled=$('confirm-only').disabled=false;}
}
$('confirm').addEventListener('click',()=>void confirm(!!confirmation?.control_tab));
$('confirm-only').addEventListener('click',()=>void confirm(false));
$('retry-pairing').addEventListener('click',()=>void newCode());
$('change-server').addEventListener('click',()=>{$('connect').hidden=false;$('endpoint').focus();});
$('change-agent').addEventListener('click',()=>{scope='origin';void newCode();});
$('new-code').addEventListener('click',()=>void newCode());
$('copy').addEventListener('click',async()=>{await navigator.clipboard.writeText($('code').textContent);$('copy').textContent='Copied';setTimeout(()=>$('copy').textContent='Copy code',1500);});
$('disconnect').addEventListener('click',async()=>{
 const version=++flow;clearTimeout(timer);
 try{const c=await request('connection.get');await request('connection.clear');if(c.origin)await chrome.permissions.remove({origins:[permissionFor(c.origin)]});if(version!==flow)return;confirmation=null;$('change-server').hidden=true;$('disconnect').hidden=true;$('confirmation').hidden=true;$('connected').hidden=true;$('pairing').hidden=true;$('connect').hidden=false;status('Disconnected. Your page drafts are still saved.');}catch(e){if(version===flow){status(e.message);$('retry-pairing').hidden=false;$('connect').hidden=false;}}
});
request('connection.get').then(async c=>{
 if(c?.origin){$('endpoint').value=c.origin;$('change-server').hidden=false;$('disconnect').hidden=false;}
 if(c?.pending?.candidate)proposed({id:c.pending.id,server_origin:c.origin,binding:c.pending.candidate,control_tab:c.control_tab});
 else if(c?.pending)pairing(c.pending);
 else if(c?.paired)connected(c);
 else if(site&&c?.origin&&await chrome.permissions.contains({origins:[permissionFor(c.origin)]}))await newCode();
}).catch(e=>status(e.message));

// "All my agents": one switch per Supermux server.
let agentsTimer=null;
const agentsStatus=m=>$('agents-status').textContent=m;
async function agentsRender(){
 let st;try{st=await request('agents.status');}catch(e){agentsStatus(e.message);return;}
 const list=$('agents-list');list.replaceChildren();
 for(const s of st.servers){
  const li=document.createElement('li'),text=document.createElement('span'),state=document.createElement('span'),off=document.createElement('button');
  text.className='server';text.textContent=s.server.replace(/^https?:\/\//,'');
  state.className=s.connected?'on':'off';state.textContent=s.connected?'On · connected':s.error||'On · reconnecting…';
  off.className='quiet';off.type='button';off.textContent='Turn off';
  off.addEventListener('click',async()=>{off.disabled=true;try{await request('agents.off',{server:s.server});agentsStatus('Turned off for '+s.server);}catch(e){agentsStatus(e.message);}await agentsRender();});
  li.append(text,state,off);list.append(li);
 }
 if(!$('agents-server').value)$('agents-server').value=st.default_server&&!st.servers.some(s=>s.server===st.default_server)?st.default_server:'';
 const pending=st.pending[0];
 $('agents-code').hidden=!pending;
 if(pending){$('agents-code-server').textContent=pending.server;$('agents-code-value').textContent=pending.code;clearTimeout(agentsTimer);agentsTimer=setTimeout(()=>void agentsPoll(pending.server),2500);}
}
async function agentsPoll(server){
 try{const r=await request('agents.poll',{server});
  if(r.status==='paired'){agentsStatus('All your agents on '+server+' may now use this Chrome.');}
  else if(r.status==='expired'){agentsStatus('The code expired. Click Turn on again.');}
 }catch(e){agentsStatus(e.message);}
 await agentsRender();
}
$('agents-add').addEventListener('submit',async event=>{
 event.preventDefault();agentsStatus('');
 let server;try{server=endpointOrigin($('agents-server').value.trim());}catch(e){agentsStatus(e.message);return;}
 // Requested from the user's click, before any asynchronous work.
 const permission=chrome.permissions.request({origins:[permissionFor(server)]});
 $('agents-on').disabled=true;
 try{if(!await permission)throw new Error('Server access was not granted.');await request('agents.start',{server});$('agents-server').value='';}
 catch(e){agentsStatus(e.message);}
 finally{$('agents-on').disabled=false;}
 await agentsRender();
});
// Shown on the plain settings page; pairing a website keeps its own flow.
$('agents').hidden=!!site;
if(!site)void agentsRender();
const agentsBeat=site?null:setInterval(()=>{if($('agents-code').hidden)void agentsRender();},5000);agentsBeat?.unref?.();
