import {createControlService} from './control-session.js';
import {createHubs} from './hub.js';
import {endpointOrigin, permissionFor, safeUrl, validateFeedback} from './shared.js';
const storage=chrome.storage.local;
void storage.setAccessLevel({accessLevel:'TRUSTED_CONTEXTS'});
const config = async()=> (await storage.get('connection')).connection;
// "All my agents": per Supermux server, the owner's pairing that every agent
// there may use ({[server]: {id, token, origin, session_label}}).
const agentAccess=async()=>(await storage.get('agentAccess')).agentAccess||{};
const controls=createControlService({chrome,getConfig:config,getAgents:agentAccess});
// The connection annotation feedback goes to when a website has no pairing of
// its own: the first server switched on for all agents (the chat that showed
// the code receives it).
async function agentsDefault(){const [server,a]=Object.entries(await agentAccess())[0]||[];return server&&a?.token?{server,...a}:null;}
async function connectionFor(site){
 const c=await config(),all=await agentAccess(),can_pick=Object.keys(all).length>0;
 const pick=await recipientFor(site,c,all);
 const several=Object.keys(all).length>1;
 if(pick)return {origin:pick.server,site,control_enabled:controls.supported,paired:true,session:pick.session,session_label:(pick.label||pick.session)+(several?' · '+hostName(pick.server):''),scope:'all',agents:'all',expires_at:null,can_pick,picked:pick.explicit};
 if(c?.bindings?.[site])return {...publicConnection(c,site),can_pick};
 const a=await agentsDefault();
 return a?{origin:a.server,site,control_enabled:controls.supported,paired:true,session:a.session,session_label:(a.session_label||'your agents')+(several?' · '+hostName(a.server):''),scope:'all',agents:'all',expires_at:null,can_pick}:publicConnection(c,site);
}
// Who feedback from a website goes to, picked in the annotation bar: the chat
// picked for this website; else the website's own (older) pairing; else the
// chat picked last on any website; else the chat that showed the code.
// A pick is {server, session, label}; it only counts while that server is
// still connected for all agents.
async function recipientPicks(){return (await storage.get('feedbackRecipients')).feedbackRecipients||{sites:{}};}
async function recipientFor(site,c,all){
 const picks=await recipientPicks(),usable=p=>p&&typeof p.session==='string'&&all[p.server]?.token?p:null;
 const own=usable(picks.sites?.[site]);if(own)return {...own,explicit:true};
 if(c?.bindings?.[site])return null;
 const last=usable(picks.last);return last?{...last,explicit:false}:null;
}
const hostName=url=>{const h=url.replace(/^https?:\/\//,'').replace(/:\d+$/,'');return /^[\d.]+$|^localhost$/.test(h)?url.replace(/^https?:\/\//,''):h.split('.')[0];};
let chatCache={at:0,data:null};
async function recipientList(site){
 const all=await agentAccess(),live=hubs.status();
 if(!chatCache.data||Date.now()-chatCache.at>30000){
  const servers=await Promise.all(Object.entries(all).map(async([server,a])=>{
   const own={session:a.session,label:a.session_label||a.session,company:null};
   try{const d=await api(server,'/api/browser/agents',a.token);return {server,name:hostName(server),connected:!!live[server]?.connected,chats:(Array.isArray(d?.chats)?d.chats:[own]).slice(0,300).map(x=>({session:String(x.session),label:String(x.label||x.session),company:x.company?String(x.company):null}))};}
   catch{return {server,name:hostName(server),connected:!!live[server]?.connected,chats:[own],error:'Update Supermux on this server to pick another chat.'};}
  }));
  chatCache={at:Date.now(),data:servers};
 }
 const current=await connectionFor(site);
 return {servers:chatCache.data,current:{server:current?.origin,session:current?.session}};
}
// A saved feedback attempt still has the connection it was made with.
async function attemptCurrent(saved,c){
 if(saved.epoch==='agents'){const a=(await agentAccess())[saved.origin];return !!a&&a.token===saved.binding?.token;}
 return saved.origin===c?.origin&&saved.epoch===(c?.epoch||'');
}
let agentsQueue=Promise.resolve();
function agentsMutate(fn){const next=agentsQueue.then(async()=>{const {agentAccess:all={},agentPending:pending={}}=await storage.get(['agentAccess','agentPending']);const out=await fn(all,pending);await storage.set({agentAccess:all,agentPending:pending});return out;});agentsQueue=next.catch(()=>{});return next;}
const hubs=createHubs({chrome,controls,getAgents:agentAccess,removeAgents:server=>agentsMutate(all=>{delete all[server];})});
void hubs.sync();
chrome.runtime.onStartup?.addListener(()=>void hubs.sync());
chrome.alarms?.create('supermux-hubs',{periodInMinutes:1});
chrome.alarms?.onAlarm.addListener(alarm=>{if(alarm.name==='supermux-hubs')void hubs.sync();});
let connectionQueue=Promise.resolve();
function trusted(fn){const next=connectionQueue.then(fn);connectionQueue=next.catch(()=>{});return next;}
function mutateConnection(fn){return trusted(async()=>{const result=await fn(await config());if(result===null)await storage.remove('connection');else await storage.set({connection:result});await controls.connectionChanged();return result;});}
const extensionPage = sender => sender.id===chrome.runtime.id && sender.url?.split('?')[0]===chrome.runtime.getURL('options.html');
// The toolbar popup (control.html) is the only place to allow or stop control.
const controlPage = sender => sender.id===chrome.runtime.id && sender.url?.split(/[?#]/)[0]===chrome.runtime.getURL('control.html');
const regularPage = url => /^https?:\/\//.test(url||'');
const scopeOf=b=>b?.scope==='all'?'all':'origin';
const publicBinding=b=>b?{id:b.id,origin:b.origin,session:b.session,session_label:b.session_label,company_id:b.company_id,company_label:b.company_label,scope:scopeOf(b),expires_at:scopeOf(b)==='all'?b.expires_at??null:null}:null;
const publicConnection=(c,site)=>c?{origin:c.origin,site,control_enabled:controls.supported,paired:!!c.bindings?.[site],session:c.bindings?.[site]?.session,session_label:c.bindings?.[site]?.session_label,company_id:c.bindings?.[site]?.company_id,company_label:c.bindings?.[site]?.company_label,scope:scopeOf(c.bindings?.[site]),expires_at:c.bindings?.[site]?.expires_at??null}:null;
const websiteOrigin=value=>{const url=new URL(value);if(!['https:','http:'].includes(url.protocol)||url.username||url.password||url.origin!==value)throw new Error('Choose a regular website to pair.');return url.origin;};
// The tab that opened pairing is remembered only in the worker, keyed by a
// one-time nonce carried in that settings page's URL. A settings page opened by
// hand has no nonce, so it can never arm a tab it did not come from.
async function rememberPairingTab(tab){
 const from=crypto.randomUUID(),site=new URL(tab.url).origin;
 const {pairingTabs={}}=await chrome.storage.session.get('pairingTabs');
 const kept=Object.entries(pairingTabs).filter(([,v])=>Date.now()-(v.at||0)<3600000).sort((a,b)=>b[1].at-a[1].at).slice(0,19);
 await chrome.storage.session.set({pairingTabs:{...Object.fromEntries(kept),[from]:{tabId:tab.id,site,at:Date.now()}}});
 return from;
}
async function pairingTab(from,site,consume=false){
 if(typeof from!=='string'||!from)return null;
 const {pairingTabs={}}=await chrome.storage.session.get('pairingTabs'),saved=pairingTabs[from];
 if(consume&&saved){delete pairingTabs[from];await chrome.storage.session.set({pairingTabs});}
 if(!controls.supported||saved?.site!==site)return null;
 // Only arm the original tab while it still shows the exact website being paired.
 const tab=await chrome.tabs.get(saved.tabId).catch(()=>null);
 try{return tab?.url&&new URL(tab.url).origin===site?tab:null;}catch{return null;}
}
async function allowControl(from,site){
 const tab=await pairingTab(from,site,true);
 if(!tab)return {state:'idle',message:`The tab you started from is no longer on ${site}. Open it and click Allow control.`};
 try{
  await controls.show(tab);
  const state=await controls.handle('control.start',tab,{frameId:0,url:tab.url});
  await chrome.tabs.update(tab.id,{active:true}).catch(()=>{});
  return {state:state.state};
 }catch(e){return {state:'idle',message:`Connected, but control did not start: ${e.message||'Browser control failed.'} Click the Supermux icon and choose Allow control to try again.`};}
}
// One click in the toolbar popup: the owner's pairing for this tab (one
// website, or an active or expired All websites one) becomes an All websites
// pairing for the same agent for 24 hours, without a new code, and control
// starts on this tab. The server checks that the owner made the pairing.
async function allSites(tab){
 const site=await controls.bindingSite(tab.id),c=await config(),b=site&&c?.bindings?.[site];
 if(!b?.id||!b.token)throw new Error('Connect this website to an agent first.');
 let renewed;
 try{renewed=await api(c.origin,`/api/browser/bindings/${encodeURIComponent(b.id)}/all-sites`,b.token,{});}
 catch(e){if([404,405].includes(e.status))throw new Error('This Supermux server cannot switch to All websites from here yet. Update Supermux, or pair again with an All websites code.');throw e;}
 if(renewed?.scope!=='all'||!Number.isFinite(renewed.expires_at)||renewed.expires_at*1000<=Date.now()||renewed.origin!==site||renewed.session!==b.session||typeof renewed.id!=='string'||typeof renewed.token!=='string'||renewed.token.length<32)throw new Error('The server returned an unexpected All websites pairing.');
 await mutateConnection(latest=>{
  if(latest?.origin!==c.origin||(latest?.epoch||'')!==(c.epoch||'')||latest.bindings?.[site]?.id!==b.id)throw new Error('The connection changed. Try again.');
  return {...latest,bindings:{...latest.bindings,[site]:renewed}};
 });
 const current=await chrome.tabs.get(tab.id);
 if(!regularPage(current.url))return controls.status(tab.id);
 return controls.handle('control.start',current,{frameId:0,url:current.url},site);
}
async function openSettings(tab){await chrome.tabs.create({url:chrome.runtime.getURL('options.html')+'?site='+encodeURIComponent(new URL(tab.url).origin)+'&from='+encodeURIComponent(await rememberPairingTab(tab))});}
async function api(origin,path,token,body){
 const granted=await chrome.permissions.contains({origins:[permissionFor(origin)]});
 if(!granted) throw new Error('Server access is missing. Open connection settings to reconnect.');
 let response;
 try {response=await fetch(origin+path,{method:body?'POST':'GET',headers:{...(body?{'Content-Type':'application/json'}:{}),...(token?{Authorization:`Bearer ${token}`}:{})},...(body?{body:JSON.stringify(body)}:{}),credentials:'omit',redirect:'error',signal:AbortSignal.timeout(20000)});}catch{throw new Error('Could not reach Supermux. Your draft is saved. Check that your server and Tailscale are connected.');}
 const update='Update Supermux on this server to a version with browser feedback support, and check that this is the correct server address.';
 const contentType=response.headers?.get?.('content-type')||'';
 if(contentType.includes('text/html'))throw new Error(`The server returned a web page instead of the browser feedback API (HTTP ${response.status}). ${update}`);
 if([404,405].includes(response.status))throw Object.assign(new Error(`The browser feedback API was not found on this server (HTTP ${response.status}). ${update}`),{status:response.status});
 let result;try{result=await response.json();}catch{if(path==='/api/browser/feedback'&&response.status===422)throw new Error('This server could not read the screenshot context (HTTP 422). Update Supermux to accept numbered screenshots and crop context, then retry. Your draft is saved.');throw new Error(`The server returned an invalid browser feedback response. ${update}`);}
 if(!result||typeof result.ok!=='boolean'||(result.ok&&!Object.hasOwn(result,'data')))throw new Error(`The server response is missing the browser feedback API envelope. ${update}`);
 if(!response.ok||!result.ok){const detail=result.error?.message||result.error||`Server error (${response.status}).`;throw Object.assign(new Error(path==='/api/browser/feedback'&&/unknown field|deserialize|invalid json/i.test(detail)?`${detail} Update Supermux to accept numbered screenshots and crop context, then retry. Your draft is saved.`:detail),{status:response.status});}
 return result.data;
}
async function authorized(sender){
 if(!sender.tab?.id) throw new Error('Open annotation from the extension toolbar.');
 const state=await chrome.storage.session.get('annotationTabs');
 if(state.annotationTabs?.[sender.tab.id]!==sender.tab.url) throw new Error('This page changed. Click the extension icon again.');
 return sender.tab;
}
async function draftKey(url){return 'draft:'+Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256',new TextEncoder().encode(url)))).map(v=>v.toString(16).padStart(2,'0')).join('');}
let draftQueue=Promise.resolve();
function drafts(fn){const next=draftQueue.then(fn);draftQueue=next.catch(()=>{});return next;}
const byteSize=value=>new TextEncoder().encode(JSON.stringify(value)).length;
// Store repeated crop pixels once while preserving each crop's own metadata.
function packDraft(draft){
 const images=[],indices=new Map();
 function visit(value,key){
  if(typeof value==='string'&&(key==='data_base64'||key==='preview'&&value.startsWith('data:image/png;base64,'))){const preview=key==='preview',data=preview?value.slice(22):value;if(!indices.has(data)){indices.set(data,images.length);images.push(data);}return {image:indices.get(data),...(preview?{data_url:true}:{})};}
  if(Array.isArray(value))return value.map(v=>visit(v));
  if(value&&typeof value==='object')return Object.fromEntries(Object.entries(value).map(([k,v])=>[k,visit(v,k)]));
  return value;
 }
 return {format:1,draft:visit(draft),images,at:Date.now()};
}
function unpackDraft(saved){
 if(saved?.format!==1)return saved?.draft;
 function visit(value,key){
  if(value&&typeof value==='object'&&Number.isInteger(value.image)&&['data_base64','preview'].includes(key)){const image=saved.images[value.image];if(typeof image!=='string')throw new Error('Saved screenshot is unavailable. Capture it again.');return value.data_url?'data:image/png;base64,'+image:image;}
  if(Array.isArray(value))return value.map(v=>visit(v));
  if(value&&typeof value==='object')return Object.fromEntries(Object.entries(value).map(([k,v])=>[k,visit(v,k)]));
  return value;
 }
 return visit(saved.draft);
}
async function saveDraft(key,draft){
 if(!draft||typeof draft!=='object')throw new Error('Invalid draft.');
 const saved=packDraft(draft),size=byteSize(saved);
 if(size>48*1024*1024)throw new Error('Your latest changes could not be saved: this draft is too large. Keep this page open and retake its screenshot before retrying.');
 const all=await storage.get(null),older=Object.entries(all).filter(([k])=>k.startsWith('draft:')&&k!==key).sort((a,b)=>(b[1].at||0)-(a[1].at||0));
 let total=size;const prune=[];
 for(const [k,v] of older){const bytes=byteSize(v);if(Date.now()-(v.at||0)>7*86400000||total+bytes>80*1024*1024)prune.push(k);else total+=bytes;}
 try{await storage.set({[key]:saved});}catch{throw new Error('Your latest changes could not be saved to browser storage. Keep this page open and retry; your previous saved draft is preserved.');}
 if(prune.length)await storage.remove(prune);
 return true;
}
let captureQueue=Promise.resolve(),lastCapture=0;
async function capture(tab){const run=captureQueue.then(async()=>{const wait=Math.max(0,550-(Date.now()-lastCapture));if(wait)await new Promise(resolve=>setTimeout(resolve,wait));lastCapture=Date.now();return performCapture(tab);});captureQueue=run.catch(()=>{});return run;}
async function performCapture(tab){
 const original=await chrome.tabs.get(tab.id);
 let prepared=false;
 try{
  const active=(await chrome.tabs.query({active:true,windowId:tab.windowId}))[0];
  if(active?.id!==tab.id||original.url!==tab.url) throw new Error('Return to the page you are annotating before capturing.');
  prepared=true;
  const metadata=await chrome.tabs.sendMessage(tab.id,{type:'capture.prepare'});
  if(!metadata?.viewport) throw new Error('Page capture is unavailable. Reopen the extension.');
  const current=(await chrome.tabs.query({active:true,windowId:tab.windowId}))[0];
  if(current?.id!==tab.id||current.url!==original.url) throw new Error('The active page changed. Capture cancelled.');
  const dataUrl=await chrome.tabs.captureVisibleTab(tab.windowId,{format:'png'});
  const after=(await chrome.tabs.query({active:true,windowId:tab.windowId}))[0];
  if(after?.id!==tab.id||after.url!==original.url) throw new Error('The active page changed. Capture cancelled.');
  const valid=await chrome.tabs.sendMessage(tab.id,{type:'capture.validate',viewport:metadata.viewport,nonce:metadata.nonce});
  if(!valid)throw new Error('The viewport moved during capture. Please capture again.');
  return {dataUrl,...metadata};
 }finally{if(prepared) await chrome.tabs.sendMessage(tab.id,{type:'capture.restore'}).catch(()=>{});}
}
// A send retains its original destination, including when its response was
// lost and this website is subsequently paired with another agent. This trusted
// ledger stores no images and never leaves the worker. Never evict uncertain
// attempts: a missing authority must not silently acquire a new destination.
async function feedbackAuthority(tab,payload){
 const site=new URL(tab.url).origin,hash=Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256',new TextEncoder().encode(JSON.stringify(payload))))).map(v=>v.toString(16).padStart(2,'0')).join('');
 return trusted(async()=>{
  const c=await config(),all=(await storage.get('feedbackAttempts')).feedbackAttempts||{};
  const saved=all[payload.client_id];
  if(saved){
   if(saved.site!==site||saved.hash!==hash||!await attemptCurrent(saved,c)||!saved.binding?.token)throw new Error('This feedback belongs to an earlier connection. Capture again to create a new send.');
   return saved;
  }
  const access=await agentAccess(),pick=await recipientFor(site,c,access);
  const binding=pick?null:c?.bindings?.[site],agents=pick?{server:pick.server,...access[pick.server]}:binding?null:await agentsDefault();
  if(!binding&&!agents)throw new Error('Connect Supermux first: open the extension settings and enter your Supermux address and code.');
  // A picked chat other than the connection's own is named in the send.
  const recipient=pick&&pick.session!==agents.session?pick.session:null;
  if(Object.keys(all).length>=2048)throw new Error('Browser feedback recovery storage is full. Your draft is saved; no new send was started.');
  const authority=binding?{origin:c.origin,epoch:c.epoch||'',site,hash,binding:{...publicBinding(binding),token:binding.token},at:Date.now()}
   :{origin:agents.server,epoch:'agents',site,hash,recipient,binding:{id:agents.id,origin:agents.origin,session:recipient||agents.session,session_label:recipient?pick.label||recipient:agents.session_label,scope:'all',token:agents.token},at:Date.now()};
  const next={...all,[payload.client_id]:authority};
  if(byteSize(next)>4*1024*1024)throw new Error('Browser feedback recovery storage is full. Your draft is saved.');
  await storage.set({feedbackAttempts:next});return authority;
 });
}
async function rememberReceipt(clientId,receipt){
 return trusted(async()=>{const all=(await storage.get('feedbackAttempts')).feedbackAttempts||{};if(!all[clientId])throw new Error('Feedback recovery context is unavailable.');all[clientId]={...all[clientId],receipt_id:receipt.id};await storage.set({feedbackAttempts:all});});
}
const receiptTarget=(receipt,authority)=>({...receipt,target:publicBinding(authority.binding)});
async function agentsHandle(message){
 const {type}=message;
 if(type==='agents.status'){
  const [all,{agentPending:pending={}},live,c]=[await agentAccess(),await storage.get('agentPending'),hubs.status(),await config()];
  return {default_server:c?.origin||'',servers:Object.entries(all).map(([server,a])=>({server,label:a.session_label||'',at:a.at||null,connected:!!live[server]?.connected,since:live[server]?.since||null,error:live[server]?.error||''})),
   pending:[]};
 }
 const server=endpointOrigin(message.server||'');
 if(type==='agents.connect'){
  // "URL + code": the code Supermux shows makes this Chrome usable by every
  // agent on that server, at once.
  if(!await chrome.permissions.contains({origins:[permissionFor(server)]}))throw new Error('Grant access to this server first.');
  const code=String(message.code||'').replace(/\D/g,'');
  if(code.length!==6)throw new Error('Enter the six-digit code Supermux shows.');
  let b;
  try{b=await api(server,'/api/browser/connect',null,{code});}
  catch(e){if([404,405].includes(e.status))throw new Error('This Supermux server is too old for this extension. Update Supermux first.');throw e;}
  if(b?.agents!=='all'||b.scope!=='all'||typeof b.id!=='string'||typeof b.origin!=='string'||typeof b.token!=='string'||b.token.length<32)throw new Error('The server returned an unexpected connection.');
  await agentsMutate((all,pending)=>{all[server]={id:b.id,token:b.token,origin:b.origin,session:b.session,session_label:b.session_label||b.session||'',at:Date.now()};delete pending[server];});
  await hubs.sync();
  return {connected:true};
 }
 if(type==='agents.off'){
  const a=(await agentAccess())[server];
  if(a)try{await api(server,`/api/browser/bindings/${encodeURIComponent(a.id)}/revoke`,a.token,{});}catch{}
  await controls.stopServer(server);
  await agentsMutate((all,pending)=>{delete all[server];delete pending[server];});
  await hubs.sync();
  return true;
 }
 throw new Error('Unknown extension action.');
}
async function handle(message,sender){
 const {type}=message||{};
 if(type?.startsWith('agents.')){
  if(!extensionPage(sender))throw new Error('This action is only available in extension settings.');
  return agentsHandle(message);
 }
 if(type?.startsWith('connection.')||type==='pair.start'||type==='pair.poll'||type==='pair.confirm'){
  if(!extensionPage(sender)) throw new Error('This action is only available in extension settings.');
  if(type==='connection.get'){const c=await config(),p=c?.pending?.[message.site];return {...publicConnection(c,message.site),control_tab:!!p?.candidate&&!!await pairingTab(message.from,message.site),pending:p?{id:p.id,code:p.code,expires_at:p.expires_at,scope:scopeOf(p),candidate:publicBinding(p.candidate)}:null};}
  if(type==='connection.configure'){const origin=endpointOrigin(message.origin);if(!await chrome.permissions.contains({origins:[permissionFor(origin)]}))throw new Error('Grant server access first.');await mutateConnection(c=>c?.origin===origin?c:{origin,epoch:crypto.randomUUID(),bindings:{},pending:{}});return publicConnection(await config(),message.site);}
  if(type==='connection.clear'){await mutateConnection(()=>null);return true;}
  if(type==='pair.start'){
   const c=await config();if(!c?.origin)throw new Error('Connect your server first.');const site=websiteOrigin(message.site);
   if(message.scope!==undefined&&message.scope!=='origin'&&message.scope!=='all')throw new Error('Unknown pairing scope.');
   // Only an All websites request carries a scope, so pairing one website
   // keeps working with servers that predate scopes.
   const all=message.scope==='all';let p;
   try{p=await api(c.origin,'/api/browser/pairings',null,all?{origin:site,scope:'all'}:{origin:site});}
   catch(e){if(all&&[400,422].includes(e.status))throw new Error('This Supermux server does not support All websites yet. Update Supermux, or pair this website only.');throw e;}
   if(scopeOf(p)!==(all?'all':'origin'))throw new Error(all?'This Supermux server does not support All websites yet. Update Supermux, or pair this website only.':'The server returned an unexpected pairing scope.');
   await mutateConnection(latest=>{if(latest?.origin!==c.origin||(latest?.epoch||'')!==(c.epoch||''))throw new Error('The server connection changed. Try again.');return {...latest,pending:{...latest.pending,[site]:{...p,scope:scopeOf(p)}}};});
   return {id:p.id,code:p.code,expires_at:p.expires_at,scope:scopeOf(p)};
  }
  const c=await config(),site=websiteOrigin(message.site),pending=c?.pending?.[site];if(!pending) throw new Error('Create a new pairing code.');
  if(type==='pair.confirm'){
   if(c.origin!==message.server_origin||pending.id!==message.id||pending.candidate?.id!==message.binding_id||pending.candidate?.origin!==site)throw new Error('The pairing changed. Review a new code before connecting.');
   // Verify the proposed binding still exists before the user's explicit action
   // promotes it. Recheck local state after the network await as well.
   const verified=await api(c.origin,`/api/browser/pairings/${encodeURIComponent(pending.id)}`,pending.poll_token);
   const b=verified.binding;
   if(verified.status!=='paired'||b?.id!==pending.candidate.id||b.origin!==site||b.session!==pending.candidate.session||b.company_id!==pending.candidate.company_id||scopeOf(b)!==scopeOf(pending)||scopeOf(b)!==scopeOf(pending.candidate))throw new Error('This pairing is no longer available. Create a new code.');
   if(scopeOf(b)==='all'&&!(Number.isFinite(b.expires_at)&&b.expires_at*1000>Date.now()))throw new Error('This All websites pairing has expired. Create a new code.');
   await mutateConnection(latest=>{
    const current=latest?.pending?.[site];
    if(latest?.origin!==c.origin||(latest?.epoch||'')!==(c.epoch||'')||current?.id!==pending.id||current.candidate?.id!==pending.candidate.id)throw new Error('The pairing changed. Review a new code before connecting.');
    const nextPending={...latest.pending};delete nextPending[site];
    return {...latest,pending:nextPending,bindings:{...latest.bindings,[site]:{...b,token:b.token||current.candidate.token}}};
   });
   // The same click that confirmed the displayed agent and origin may also
   // allow control, but only on the tab this pairing was started from.
   const control=message.allow_control===true?await allowControl(message.from,site):(await pairingTab(message.from,site,true),null);
   return {...publicConnection(await config(),site),...(control?{control}:{})};
  }

  const p=await api(c.origin,`/api/browser/pairings/${encodeURIComponent(pending.id)}`,pending.poll_token);
  if(p.status==='paired'){
   if(p.binding?.origin!==site)throw new Error('The pairing does not match this website.');
   if(scopeOf(p.binding)!==scopeOf(pending))throw new Error('The pairing scope does not match what you chose. Create a new code.');
   if(!p.binding?.session) throw new Error('The pairing response is incomplete.');
   await mutateConnection(latest=>{if(latest?.origin!==c.origin||(latest?.epoch||'')!==(c.epoch||'')||latest.pending?.[site]?.id!==pending.id)throw new Error('The pairing changed. Create a new code.');return {...latest,pending:{...latest.pending,[site]:{...latest.pending[site],candidate:{...p.binding,token:p.binding.token||pending.poll_token}}}};});
  }
  return p.status==='paired'?{status:'awaiting-confirmation',id:pending.id,server_origin:c.origin,binding:publicBinding(p.binding),control_tab:!!await pairingTab(message.from,site)}:{status:p.status};
 }
 if(type?.startsWith('popup.')){
  if(!controlPage(sender))throw new Error('This action is only available in the Supermux toolbar popup.');
  if(!Number.isInteger(message.tabId))throw new Error('Open a website tab first.');
  const tab=await chrome.tabs.get(message.tabId).catch(()=>null);
  if(!tab)throw new Error('This tab is no longer open.');
  // Stop only removes this tab's grant, including during navigation/revocation.
  if(type==='popup.stop')return controls.handle('control.stop',tab,{frameId:0});
  if(type==='popup.status'){
   await controls.show(tab);
   const state=await controls.status(tab.id);
   const live=hubs.status(),servers=Object.keys(await agentAccess());
   return {...(state||{supported:false,state:'idle'}),tab_id:tab.id,regular:regularPage(tab.url),agents:servers.map(server=>({server,connected:!!live[server]?.connected}))};
  }
  if(!regularPage(tab.url))throw new Error('Open a regular website to use Supermux.');
  if(type==='popup.start')return controls.handle('control.start',tab,{frameId:0,url:tab.url});
  if(type==='popup.allSites')return allSites(tab);
  if(type==='popup.annotate'){await activate(tab);return true;}
  if(type==='popup.settings'){await openSettings(tab);return true;}
  throw new Error('Unknown extension action.');
 }
 const tab=await authorized(sender);
 if(type==='draft.load'){await controls.show(tab);if(message.connection_only)return {connection:await connectionFor(new URL(tab.url).origin)};const key=await draftKey(tab.url);const saved=await drafts(async()=>(await storage.get(key))[key]);return {draft:unpackDraft(saved),connection:await connectionFor(new URL(tab.url).origin)};}
 if(type==='draft.save'){
  const key=await draftKey(tab.url);return drafts(()=>saveDraft(key,message.draft));
 }
 if(type==='draft.clear'){const key=await draftKey(tab.url);await drafts(()=>storage.remove(key));return true;}
 if(type==='settings.open'){await openSettings(tab);return true;}
 if(type==='recipients.list')return recipientList(new URL(tab.url).origin);
 if(type==='recipient.set'){
  const site=new URL(tab.url).origin,all=await agentAccess(),server=String(message.server||''),session=String(message.session||'');
  if(!all[server]?.token||!/^[^\x00-\x1f]{1,100}$/.test(session))throw new Error('That chat is not available. Open the list again.');
  const pick={server,session,label:String(message.label||session).slice(0,120)};
  await trusted(async()=>{const picks=await recipientPicks();const sites={...(picks.sites||{}),[site]:pick};const keys=Object.keys(sites);if(keys.length>500)delete sites[keys[0]];await storage.set({feedbackRecipients:{sites,last:pick}});});
  return {connection:await connectionFor(site)};
 }
 if(type==='capture') return await capture(tab);
 if(type==='feedback.submit'){
  const payload=validateFeedback(message.payload);
  if(payload.url!==safeUrl(tab.url)) throw new Error('The page changed. Capture the current page again.');
  const authority=await feedbackAuthority(tab,payload);
  const receipt=await api(authority.origin,'/api/browser/feedback',authority.binding.token,authority.recipient?{...payload,session:authority.recipient}:payload);
  await rememberReceipt(payload.client_id,receipt);
  const key=await draftKey(tab.url);await drafts(()=>storage.remove(key));return receiptTarget(receipt,authority);
 }
 if(type==='feedback.status'){
  if(!message.id||message.id.length>100)throw new Error('Feedback status unavailable.');
  const authority=await trusted(async()=>{
   const c=await config(),all=(await storage.get('feedbackAttempts')).feedbackAttempts||{};
   const saved=Object.values(all).find(value=>value.receipt_id===message.id&&value.site===new URL(tab.url).origin);
   if(!saved||!await attemptCurrent(saved,c)||!saved.binding?.token)throw Object.assign(new Error('This feedback belongs to an earlier connection. Check its original chat for delivery.'),{code:'feedback-context-lost'});
   return saved;
  });
  return receiptTarget(await api(authority.origin,`/api/browser/feedback/${encodeURIComponent(message.id)}`,authority.binding.token),authority);
 }
 throw new Error('Unknown extension action.');
}
chrome.runtime.onMessage.addListener((message,sender,reply)=>{handle(message,sender).then(data=>reply({ok:true,data}),error=>reply({ok:false,error:error.message||'Something went wrong.',status:error.status,code:error.code}));return true;});
async function activate(tab){
 if(!tab?.id||!/^https?:\/\//.test(tab.url||'')){await chrome.action.setBadgeText({tabId:tab?.id,text:'!'});await chrome.action.setTitle({tabId:tab?.id,title:'Open a regular website to annotate it.'});return;}
 const {annotationTabs={}}=await chrome.storage.session.get('annotationTabs');annotationTabs[tab.id]=tab.url;await chrome.storage.session.set({annotationTabs});
 try{await chrome.scripting.executeScript({target:{tabId:tab.id},files:['content.js']});}catch{await chrome.action.setBadgeText({tabId:tab.id,text:'!'});await chrome.action.setTitle({tabId:tab.id,title:'Chrome prevents annotation on this page.'});}
}
// A paired website gets the control popup instead of this click. Chrome only
// shows the extension a tab's URL once a click granted it, so the first click on
// a paired tab opens that popup here; without openPopup it annotates as before.
async function clicked(tab){
 try{
  if(controls.supported&&regularPage(tab?.url)&&((await config())?.bindings?.[new URL(tab.url).origin]||Object.keys(await agentAccess()).length)){
   await controls.show(tab);
   if(chrome.action.openPopup){await chrome.action.openPopup({windowId:tab.windowId});return;}
  }
 }catch{}
 await activate(tab);
}
chrome.action.onClicked.addListener(tab=>void clicked(tab));
chrome.commands.onCommand.addListener(async command=>{if(command==='annotate')await activate((await chrome.tabs.query({active:true,currentWindow:true}))[0]);});
chrome.tabs.onRemoved.addListener(async id=>{const {annotationTabs={}}=await chrome.storage.session.get('annotationTabs');delete annotationTabs[id];await chrome.storage.session.set({annotationTabs});});
