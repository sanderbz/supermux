import test from 'node:test';
import assert from 'node:assert/strict';
import {webcrypto} from 'node:crypto';

// One consent click after a claimed code confirms the displayed agent and exact
// origin and starts control on the tab the pairing came from, and nowhere else.
const event=()=>({listeners:[],addListener(fn){this.listeners.push(fn);}});
const server='https://server.example',site='https://one.example',other='https://two.example';
let generation=0;
async function fixture(){
 const local={},session={},tabs=new Map([[1,{id:1,url:site+'/page',title:'One'}],[2,{id:2,url:other+'/page',title:'Two'}]]);
 const detached=[],attached=[],created=[],injected=[],activated=[],sockets=[],auths=[],popups=[],icon=new Map();let handler,seq=0;
 const setIcon=key=>async value=>{icon.set(value.tabId,{...icon.get(value.tabId),[key]:value[key]});};
 const store=map=>({setAccessLevel:async()=>{},get:async key=>key===null?map:{[key]:map[key]},set:async value=>Object.assign(map,value),remove:async key=>{for(const k of [key].flat())delete map[k];}});
 class Socket{
  readyState=0;
  constructor(url){this.url=url;sockets.push(this);queueMicrotask(()=>{this.readyState=1;this.onopen?.();});}
  send(payload){const frame=JSON.parse(payload);if(frame.type==='auth'){auths.push(frame);queueMicrotask(()=>this.onmessage?.({data:JSON.stringify({type:'ready',lease_id:frame.lease_id,connection_id:'connection-'+sockets.length,...(frame.binding_id.startsWith('all-')?{scope:'all',expires_at:Date.now()+86400000}:{})})}));}}
  close(){this.readyState=3;queueMicrotask(()=>this.onclose?.());}
 }
 Object.defineProperty(globalThis,'crypto',{value:webcrypto,configurable:true});
 globalThis.WebSocket=Socket;
 globalThis.chrome={
  runtime:{id:'pair-control',getURL:path=>'chrome-extension://pair-control/'+path,onMessage:{addListener:fn=>handler=fn}},
  storage:{local:store(local),session:store(session)},
  permissions:{contains:async()=>true,onRemoved:event()},
  scripting:{async executeScript({target,files}){injected.push({tabId:target.tabId,files});}},
  tabs:{onRemoved:event(),onUpdated:event(),
   async get(id){const tab=tabs.get(id);if(!tab)throw new Error('No tab with id: '+id);return {...tab};},
   async create(value){created.push(value.url);return {id:99,...value};},
   async update(id,value){if(!("autoDiscardable" in value))activated.push({id,...value});return tabs.get(id);},
   async query(){return [];},
   async sendMessage(_id,message){return message.type==='control.prepare'?{ok:true}:undefined;}},
  debugger:{onEvent:event(),onDetach:event(),async attach(target){attached.push(target.tabId);},async detach(target){detached.push(target.tabId);},
   async sendCommand(_target,method){return method==='Page.getFrameTree'?{frameTree:{frame:{id:'main',url:site+'/page',loaderId:'doc'}}}:{};}},
  action:{onClicked:event(),setBadgeText:setIcon('text'),setTitle:setIcon('title'),setPopup:setIcon('popup'),setBadgeBackgroundColor:setIcon('color'),async openPopup(value){popups.push(value);}},commands:{onCommand:event()},
 };
 globalThis.fetch=async(url,init)=>{
  if(url.endsWith('/pairings')){const origin=JSON.parse(init.body).origin,id='pair-'+(++seq);return {ok:true,json:async()=>({ok:true,data:{id,code:'1234',poll_token:'private-poll-'+seq,origin}})};}
  if(url.includes('/pairings/')){const n=url.split('-').at(-1);return {ok:true,json:async()=>({ok:true,data:{status:'paired',binding:{id:'binding-'+n,origin:site,session:'agent-'+n,session_label:'Agent '+n,company_id:1,company_label:'Company',token:'private-binding-'+n}}})};}
  throw new Error('unexpected '+url);
 };
 await import('../src/worker.js?pair-control='+(++generation));
 const options=from=>({id:'pair-control',url:'chrome-extension://pair-control/options.html?site='+encodeURIComponent(site)+(from?'&from='+from:'')});
 const rpc=(type,extra={},sender=options())=>new Promise(resolve=>handler({type,...extra},sender,resolve));
 await rpc('connection.configure',{origin:server});
 session.annotationTabs={1:site+'/page',2:other+'/page'};
 // The page's own connection control opens settings; the worker remembers that tab.
 const opened=await rpc('settings.open',{},{id:'pair-control',tab:{...tabs.get(1)}});
 assert.equal(opened.ok,true);
 const from=new URL(created.at(-1)).searchParams.get('from');
 assert.match(from,/^[0-9a-f-]{36}$/);
 const begin=async(origin=site)=>{assert.equal((await rpc('pair.start',{site:origin,from})).ok,true);const polled=await rpc('pair.poll',{site:origin,from});assert.equal(polled.data.status,'awaiting-confirmation');return polled.data;};
 return {local,session,tabs,attached,detached,created,injected,activated,sockets,auths,popups,icon,rpc,from,begin,options};
}

test('one click confirms the shown agent and origin and starts control on the originating tab',async()=>{
 const f=await fixture();
 const proposal=await f.begin();
 // The confirmation still shows exactly which agent and which origin, and that control is offered.
 assert.equal(proposal.binding.origin,site);assert.equal(proposal.binding.session,'agent-1');assert.equal(proposal.binding.session_label,'Agent 1');
 assert.equal(proposal.control_tab,true);
 assert.equal((await f.rpc('connection.get',{site,from:f.from})).data.control_tab,true);
 assert.equal(JSON.stringify(proposal).includes('private-'),false);
 assert.deepEqual(f.attached,[],'nothing is armed before the consent click');
 const confirmed=await f.rpc('pair.confirm',{site,from:f.from,id:proposal.id,binding_id:proposal.binding.id,server_origin:server,allow_control:true});
 assert.equal(confirmed.ok,true,confirmed.error);
 assert.equal(confirmed.data.paired,true);assert.equal(confirmed.data.session,'agent-1');
 assert.deepEqual(confirmed.data.control,{state:'active'});
 assert.deepEqual(f.attached,[1],'debugger attached to the originating tab only');
 assert.equal(f.auths.length,1);assert.equal(f.auths[0].origin,site);assert.equal(f.auths[0].binding_id,'binding-1');assert.equal(f.auths[0].token,'private-binding-1');
 assert.deepEqual(f.injected,[],'nothing is drawn on the page');
 assert.equal(f.icon.get(1).popup,'control.html','the toolbar popup offers Stop on that tab');
 assert.equal(f.icon.get(1).text,'ON');assert.equal(f.icon.get(1).color,'#1f5f3a');assert.match(f.icon.get(1).title,/Agent 1 controls this tab \(this website\)/);
 assert.deepEqual(f.activated,[{id:1,active:true}]);
 assert.equal(JSON.stringify(confirmed).includes('private-'),false);
 // The arming nonce is single-use: it cannot start control a second time.
 assert.equal((await f.rpc('connection.get',{site,from:f.from})).data.control_tab,false);
 // The toolbar popup is the one-click path for later reconnects; the page has none.
 const popup={id:'pair-control',url:'chrome-extension://pair-control/control.html?tab=1'};
 const status=await f.rpc('popup.status',{tabId:1},popup);
 assert.equal(status.data.state,'active');assert.equal(status.data.session_label,'Agent 1');assert.equal(status.data.scope,'origin');assert.equal(status.data.regular,true);
 assert.equal(JSON.stringify(status).includes('private-'),false);
 const fromPage=await f.rpc('control.stop',{},{id:'pair-control',tab:{...f.tabs.get(1)},frameId:0,url:site+'/page'});
 assert.equal(fromPage.ok,false,'a page can no longer start or stop control');
 for(const sender of [f.options(),{id:'other-extension',url:'chrome-extension://pair-control/control.html'},{id:'pair-control',url:'chrome-extension://pair-control/control.js'}]){
  const refused=await f.rpc('popup.stop',{tabId:1},sender);assert.equal(refused.ok,false);assert.match(refused.error,/toolbar popup/);
 }
 assert.equal((await f.rpc('popup.status',{tabId:1},popup)).data.state,'active');
 const stopped=await f.rpc('popup.stop',{tabId:1},popup);
 assert.equal(stopped.ok,true);assert.equal(stopped.data.state,'idle');assert.deepEqual(f.detached,[1]);
 assert.equal(f.icon.get(1).text,'','badge cleared');assert.equal(f.icon.get(1).popup,'control.html','a paired tab keeps its popup');
 const again=await f.rpc('popup.start',{tabId:1},popup);
 assert.equal(again.ok,true,again.error);assert.equal(again.data.state,'active');assert.deepEqual(f.attached,[1,1]);assert.equal(f.icon.get(1).text,'ON');
 assert.equal((await f.rpc('popup.stop',{tabId:1},popup)).data.state,'idle');
 // An unpaired tab cannot be controlled from the popup either.
 const unpaired=await f.rpc('popup.start',{tabId:2},popup);assert.equal(unpaired.ok,false);assert.match(unpaired.error,/Connect this website/);
 assert.equal((await f.rpc('popup.status',{tabId:2},popup)).data.paired,false);
 assert.equal((await f.rpc('popup.start',{tabId:42},popup)).ok,false);
 assert.deepEqual(f.attached,[1,1]);
 // "Annotate this page" runs what a plain icon click does.
 assert.equal((await f.rpc('popup.annotate',{tabId:1},popup)).ok,true);
 assert.deepEqual(f.injected,[{tabId:1,files:['content.js']}]);assert.equal(f.session.annotationTabs[1],site+'/page');
 // "Change agent / settings" opens settings armed for this tab.
 assert.equal((await f.rpc('popup.settings',{tabId:1},popup)).ok,true);
 const settings=new URL(f.created.at(-1));assert.equal(settings.searchParams.get('site'),site);assert.match(settings.searchParams.get('from'),/^[0-9a-f-]{36}$/);
 assert.equal(f.session.pairingTabs[settings.searchParams.get('from')].tabId,1);
});

test('a toolbar click on a paired tab opens the control popup; elsewhere it annotates',async()=>{
 const f=await fixture();const proposal=await f.begin();
 assert.equal((await f.rpc('pair.confirm',{site,from:f.from,id:proposal.id,binding_id:proposal.binding.id,server_origin:server})).ok,true);
 f.injected.length=0;
 const click=tab=>globalThis.chrome.action.onClicked.listeners[0]({...tab,windowId:5});
 await click(f.tabs.get(1));await new Promise(r=>setTimeout(r,10));
 assert.deepEqual(f.popups,[{windowId:5}]);assert.equal(f.icon.get(1).popup,'control.html');assert.deepEqual(f.injected,[]);
 await click(f.tabs.get(2));await new Promise(r=>setTimeout(r,10));
 assert.deepEqual(f.popups,[{windowId:5}]);assert.deepEqual(f.injected,[{tabId:2,files:['content.js']}]);assert.equal(f.icon.get(2)?.popup,undefined);
 // Without openPopup (older Chrome) the first click still annotates.
 delete globalThis.chrome.action.openPopup;await click(f.tabs.get(1));await new Promise(r=>setTimeout(r,10));
 assert.deepEqual(f.injected.at(-1),{tabId:1,files:['content.js']});
});

test('a tab that navigated away is not armed; the binding is still confirmed',async()=>{
 const f=await fixture();
 const proposal=await f.begin();
 f.tabs.set(1,{id:1,url:other+'/elsewhere',title:'Elsewhere'});
 assert.equal((await f.rpc('connection.get',{site,from:f.from})).data.control_tab,false);
 const confirmed=await f.rpc('pair.confirm',{site,from:f.from,id:proposal.id,binding_id:proposal.binding.id,server_origin:server,allow_control:true});
 assert.equal(confirmed.ok,true,confirmed.error);
 assert.equal(confirmed.data.paired,true);
 assert.equal(confirmed.data.control.state,'idle');assert.match(confirmed.data.control.message,/no longer on https:\/\/one\.example/);
 assert.deepEqual(f.attached,[]);assert.equal(f.sockets.length,0);
});

test('a closed originating tab, a hand-opened settings page, or Connect without control never arms a tab',async()=>{
 {
  const f=await fixture();const proposal=await f.begin();f.tabs.delete(1);
  const confirmed=await f.rpc('pair.confirm',{site,from:f.from,id:proposal.id,binding_id:proposal.binding.id,server_origin:server,allow_control:true});
  assert.equal(confirmed.ok,true);assert.equal(confirmed.data.control.state,'idle');assert.deepEqual(f.attached,[]);
 }
 {
  // Without the worker-issued nonce there is no originating tab to control.
  const f=await fixture();assert.equal((await f.rpc('pair.start',{site})).ok,true);const polled=await f.rpc('pair.poll',{site});
  assert.equal(polled.data.control_tab,false);
  const forged=await f.rpc('pair.confirm',{site,from:'00000000-0000-4000-8000-000000000000',id:polled.data.id,binding_id:polled.data.binding.id,server_origin:server,allow_control:true});
  assert.equal(forged.ok,true);assert.equal(forged.data.control.state,'idle');assert.deepEqual(f.attached,[]);
 }
 {
  const f=await fixture();const proposal=await f.begin();
  const confirmed=await f.rpc('pair.confirm',{site,from:f.from,id:proposal.id,binding_id:proposal.binding.id,server_origin:server});
  assert.equal(confirmed.ok,true);assert.equal(confirmed.data.control,undefined);assert.deepEqual(f.attached,[]);
  assert.equal((await f.rpc('connection.get',{site,from:f.from})).data.control_tab,false,'the nonce is spent by Connect without control');
 }
 {
  // A page cannot ask the worker to confirm and arm on its own.
  const f=await fixture();const proposal=await f.begin();
  const fromPage=await f.rpc('pair.confirm',{site,from:f.from,id:proposal.id,binding_id:proposal.binding.id,server_origin:server,allow_control:true},{id:'pair-control',tab:{...f.tabs.get(1)}});
  assert.equal(fromPage.ok,false);assert.deepEqual(f.attached,[]);
 }
});

test('All websites: the scope is requested only on demand, checked on every step, and stored with its expiry',async()=>{
 const f=await fixture();const bodies=[];const expires=Math.floor(Date.now()/1000)+86400;
 globalThis.fetch=async(url,init)=>{
  if(url.endsWith('/pairings')){const body=JSON.parse(init.body);bodies.push(body);return {ok:true,json:async()=>({ok:true,data:{id:'pair-all',code:'4321',poll_token:'private-poll-all',scope:body.scope==='all'?'all':'origin'}})};}
  if(url.includes('/pairings/'))return {ok:true,json:async()=>({ok:true,data:{status:'paired',binding:{id:'binding-all',origin:site,session:'agent-all',company_id:1,scope:'all',expires_at:expires,token:'private-binding-all'}}})};
  throw new Error('unexpected '+url);
 };
 // A single-website pairing never sends a scope (old servers reject unknown fields).
 assert.equal((await f.rpc('pair.start',{site})).ok,true);assert.equal(Object.hasOwn(bodies[0],'scope'),false);
 // ...and a binding that comes back wider than requested is refused.
 const mismatch=await f.rpc('pair.poll',{site});assert.equal(mismatch.ok,false);assert.match(mismatch.error,/scope does not match/);
 const started=await f.rpc('pair.start',{site,scope:'all',from:f.from});assert.equal(started.ok,true);assert.equal(started.data.scope,'all');
 assert.deepEqual(bodies[1],{origin:site,scope:'all'});
 const proposal=(await f.rpc('pair.poll',{site,from:f.from})).data;
 assert.equal(proposal.binding.scope,'all');assert.equal(proposal.binding.expires_at,expires);
 const confirmed=await f.rpc('pair.confirm',{site,id:proposal.id,binding_id:proposal.binding.id,server_origin:server});
 assert.equal(confirmed.ok,true,confirmed.error);assert.equal(confirmed.data.scope,'all');assert.equal(confirmed.data.expires_at,expires);
 assert.equal(f.local.connection.bindings[site].scope,'all');
 // A server without scope support answers an All websites request plainly.
 globalThis.fetch=async()=>new Response(JSON.stringify({ok:false,error:'unknown field `scope`'}),{status:422,headers:{'Content-Type':'application/json'}});
 const old=await f.rpc('pair.start',{site,scope:'all'});assert.equal(old.ok,false);assert.match(old.error,/does not support All websites/);
});

test('the toolbar popup switches the owner pairing to All websites in one click and starts control there',async()=>{
 const f=await fixture();const proposal=await f.begin();
 assert.equal((await f.rpc('pair.confirm',{site,from:f.from,id:proposal.id,binding_id:proposal.binding.id,server_origin:server})).ok,true);
 const popup={id:'pair-control',url:'chrome-extension://pair-control/control.html?tab=1'},requests=[],previous=globalThis.fetch;
 const json=(status,body)=>({ok:status<400,status,json:async()=>body});
 globalThis.fetch=async(url,init)=>{
  if(url.endsWith('/all-sites')){requests.push({url,auth:init.headers.Authorization,method:init.method});return json(200,{ok:true,data:{id:'all-1',origin:site,session:'agent-1',session_label:'Agent 1',company_id:1,scope:'all',expires_at:Math.floor(Date.now()/1000)+86400,owner_paired:true,token:'private-all-token-0123456789abcdef0123'}});}
  return previous(url,init);
 };
 try{
  assert.equal((await f.rpc('popup.status',{tabId:1},popup)).data.scope,'origin');
  // Only the toolbar popup may ask.
  assert.equal((await f.rpc('popup.allSites',{tabId:1},f.options())).ok,false);assert.equal(requests.length,0);
  const result=await f.rpc('popup.allSites',{tabId:1},popup);
  assert.equal(result.ok,true,result.error);assert.equal(result.data.state,'active');assert.equal(result.data.scope,'all');
  assert.deepEqual(requests,[{url:server+'/api/browser/bindings/binding-1/all-sites',auth:'Bearer private-binding-1',method:'POST'}]);
  assert.equal(f.auths.at(-1).binding_id,'all-1');assert.equal(f.auths.at(-1).token,'private-all-token-0123456789abcdef0123');
  assert.equal(f.local.connection.bindings[site].scope,'all');assert.equal(JSON.stringify(result).includes('private-'),false);
  assert.equal(f.icon.get(1).color,'#c62828','red All websites badge');
  // A server without the endpoint, or one that refuses: a clear message, nothing stored.
  globalThis.fetch=async(url,init)=>url.endsWith('/all-sites')?json(404,{ok:false,error:'not found'}):previous(url,init);
  const old=await f.rpc('popup.allSites',{tabId:1},popup);assert.equal(old.ok,false);assert.match(old.error,/Update Supermux/);
  globalThis.fetch=async(url,init)=>url.endsWith('/all-sites')?json(403,{ok:false,error:'only a pairing the Supermux owner made can switch to All websites'}):previous(url,init);
  const refused=await f.rpc('popup.allSites',{tabId:1},popup);assert.equal(refused.ok,false);assert.match(refused.error,/owner/);
  assert.equal(f.local.connection.bindings[site].id,'all-1');
 }finally{globalThis.fetch=previous;await f.rpc('popup.stop',{tabId:1},popup);}
});
