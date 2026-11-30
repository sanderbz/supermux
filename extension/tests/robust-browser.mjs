// Real Chromium: browser control survives what used to end it.
// - one click in the toolbar popup turns the owner's one-website pairing into
//   All websites for 24 h (no code), after a one-website pairing refused to
//   follow a popup to another website;
// - a 302 chain across three hosts in the controlled tab keeps control;
// - a login popup (window.open to another host, redirected across three hosts,
//   posting back to its opener and closing itself) is controlled as its own
//   target naming its opener; closing it ends only that target;
// - a popup that lands on a blocked site is never controlled, and one that
//   redirects there later ends only its own control;
// - a WebSocket dropped by the server, also while the server refuses new
//   connections for a few seconds, reconnects to the same target.
import {chromium} from '../../web/node_modules/playwright/index.mjs';
import {createRequire} from 'node:module';
import {mkdtemp,rm,cp,readFile,writeFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {fileURLToPath} from 'node:url';
import {createServer} from 'node:http';
import {randomUUID} from 'node:crypto';
import assert from 'node:assert/strict';
import {openPopup,press,control,icon} from './helpers/control-popup.mjs';
const {wsServer:WebSocketServer}=createRequire(import.meta.url)('../../web/node_modules/playwright-core/lib/utilsBundle.js');
const stage=name=>console.log('robust fixture:',name);
const profile=await mkdtemp(join(tmpdir(),'supermux-robust-'));
const HOSTS=['site.test','auth.test','idp.test','sso.test','one.test','two.test','three.test','www.paypal.com'];
let context,server,wss,port,refuseUpgrades=false;
const frames=[],auths=[],renewals=[],pending=new Map();
// The fixture server keeps one connection per (binding, tab key) and gives a
// tab that re-authenticates with its lease the same target, like Supermux.
const peers=new Map();let targets=0;
async function until(check,label,ms=10000){const end=Date.now()+ms;let error;while(Date.now()<end){try{return await check();}catch(e){error=e;}await new Promise(r=>setTimeout(r,50));}throw new Error(`${label}: ${error?.message||'timed out'}`);}
const peerOf=target=>[...peers.values()].find(p=>p.target===target);
function call(target,steps,timeout_ms=8000){
  const id=randomUUID(),peer=peerOf(target);assert.ok(peer?.ws,'no connection for '+target);
  return new Promise((resolve,reject)=>{const timer=setTimeout(()=>{pending.delete(id);reject(new Error('batch timed out'));},timeout_ms+2000);pending.set(id,{resolve,timer});peer.ws.send(JSON.stringify({type:'command',id,steps,timeout_ms}));});
}
async function okay(target,steps){const result=await call(target,steps);assert.equal(result.ok,true,JSON.stringify(result.error));return result.results;}
const json=(res,data,status=200)=>{res.statusCode=status;res.setHeader('Content-Type','application/json');res.end(JSON.stringify(status<400?{ok:true,data}:{ok:false,error:data}));};
const html=(res,body,title='Fixture')=>{res.setHeader('Content-Type','text/html');res.end(`<!doctype html><title>${title}</title>${body}`);};
const redirect=(res,to)=>{res.statusCode=302;res.setHeader('Location',to);res.end();};
try{
  server=createServer((req,res)=>{
    const host=(req.headers.host||'').split(':')[0],url=new URL(req.url,'http://x'),at=h=>`http://${h}:${port}`;
    if(req.method==='POST'&&url.pathname==='/api/browser/bindings/binding-one/all-sites'){
      renewals.push(req.headers.authorization);
      if(req.headers.authorization!=='Bearer synthetic-one-token-0123456789abcdef'){json(res,'unauthorized',401);return;}
      json(res,{id:'binding-all',origin:at('site.test'),session:'release-agent',session_label:'Release agent',company_id:null,scope:'all',expires_at:Math.floor(Date.now()/1000)+86400,owner_paired:true,token:'synthetic-all-token-0123456789abcdef'});return;
    }
    if(host==='www.paypal.com'){html(res,'<h1 id="bank">Bank</h1>','Blocked');return;}
    // The paired website: a login button opening a popup, a link through a redirect chain.
    if(host==='site.test'&&url.pathname==='/'){html(res,`<h1 id="page">Site</h1><p id="status">signed out</p>
      <button id="login" onclick="window.open('${at('auth.test')}/start','login','width=520,height=640')">Log in</button>
      <button id="bad" onclick="window.open('${at('auth.test')}/bad','bad','width=520,height=640')">Pay</button>
      <button id="late" onclick="window.open('${at('auth.test')}/late','late','width=520,height=640')">Later</button>
      <script>addEventListener('message',e=>{if(e.data&&e.data.token)document.querySelector('#status').textContent='signed in with '+e.data.token;});</script>`,'Site');return;}
    if(host==='site.test'&&url.pathname==='/hop'){redirect(res,at('one.test')+'/a');return;}
    if(host==='one.test'){redirect(res,at('two.test')+'/b');return;}
    if(host==='two.test'){redirect(res,at('three.test')+'/final');return;}
    if(host==='three.test'){html(res,'<h1 id="final">Arrived after three redirects</h1>','Final');return;}
    // A login popup: three hosts of redirects, then a consent page that posts
    // the token back to its opener and closes itself.
    if(host==='auth.test'&&url.pathname==='/start'){redirect(res,at('idp.test')+'/authorize');return;}
    if(host==='idp.test'){redirect(res,at('sso.test')+'/consent');return;}
    if(host==='sso.test'){html(res,`<h1>Sign in to Site</h1><button id="approve" onclick="window.opener.postMessage({token:'token-123'},'*');window.close()">Approve</button>`,'Consent');return;}
    if(host==='auth.test'&&url.pathname==='/bad'){redirect(res,at('www.paypal.com')+'/');return;}
    if(host==='auth.test'&&url.pathname==='/late'){html(res,`<h1 id="later">Redirecting soon</h1><script>setTimeout(()=>{location.href='${at('www.paypal.com')}/later'},1500)</script>`,'Later');return;}
    html(res,`<h1>${host}</h1>`);
  });
  wss=new WebSocketServer({server,path:'/api/browser/control/ws',verifyClient:(_info,done)=>refuseUpgrades?done(false,503):done(true)});
  wss.on('connection',ws=>ws.on('message',data=>{
    const frame=JSON.parse(data.toString());frames.push({...frame,at:Date.now()});
    if(frame.type==='auth'){
      auths.push(frame);const key=frame.binding_id+'/'+(frame.tab||'');const known=peers.get(key);
      const target=known&&known.lease===frame.lease_id?known.target:'target-'+(++targets);
      if(known&&known.ws!==ws&&known.ws.readyState===1)known.ws.close();
      peers.set(key,{ws,target,lease:frame.lease_id,tab:frame.tab,opener:frame.opener,binding:frame.binding_id,url:frame.url});
      const all=frame.binding_id==='binding-all';
      ws.send(JSON.stringify({type:'ready',lease_id:frame.lease_id,connection_id:target,tab:frame.tab,scope:all?'all':'origin',...(all?{expires_at:Date.now()+86400000,blocked_sites:['paypal.com'],blocked_hosts:[`127.0.0.1:${port}`]}:{})}));
      return;
    }
    if(frame.type==='ping'){ws.send('{"type":"pong"}');return;}
    if(frame.type==='stop'){for(const [key,peer] of peers)if(peer.ws===ws)peers.delete(key);return;}
    if(frame.type==='result'){const wait=pending.get(frame.id);if(wait){clearTimeout(wait.timer);pending.delete(frame.id);wait.resolve(frame);}}
  }));
  await new Promise(r=>server.listen(0,'127.0.0.1',r));port=server.address().port;
  const at=h=>`http://${h}:${port}`,server_origin=`http://127.0.0.1:${port}`,site=at('site.test');
  const extension=join(profile,'extension');await cp(fileURLToPath(new URL('../dist/',import.meta.url)),extension,{recursive:true});
  const manifest=JSON.parse(await readFile(join(extension,'manifest.json'),'utf8'));manifest.host_permissions=['http://127.0.0.1/*','http://site.test/*'];await writeFile(join(extension,'manifest.json'),JSON.stringify(manifest));
  stage('launch');context=await chromium.launchPersistentContext(profile,{channel:'chromium',headless:process.env.HEADED!=='1',args:[`--disable-extensions-except=${extension}`,`--load-extension=${extension}`,`--host-resolver-rules=${HOSTS.map(h=>`MAP ${h} 127.0.0.1`).join(', ')}`,`--unsafely-treat-insecure-origin-as-secure=${HOSTS.map(at).join(',')}`],viewport:{width:1280,height:860}});
  const worker=context.serviceWorkers()[0]||await context.waitForEvent('serviceworker');
  const page=await context.newPage();await page.goto(site);await page.locator('#page').waitFor();
  const tabId=await worker.evaluate(async({server_origin,site,url})=>{
    const [tab]=await chrome.tabs.query({url});
    await chrome.storage.local.set({connection:{origin:server_origin,epoch:'fixture-epoch',pending:{},bindings:{[site]:{id:'binding-one',origin:site,token:'synthetic-one-token-0123456789abcdef',scope:'origin',session:'release-agent',session_label:'Release agent',owner_paired:true}}}});
    return tab.id;
  },{server_origin,site,url:page.url()});
  const popup=await openPopup(context,worker,tabId);
  // Tab ids by the URL Chrome's debugger reports (no host permission needed).
  const tabsAt=host=>worker.evaluate(async host=>(await chrome.debugger.getTargets()).filter(t=>t.type==='page'&&t.url.includes(host)).map(t=>({id:t.tabId})),host);

  stage('one website: Allow control');await press(popup,page,'allow');
  await until(async()=>{assert.equal(auths.length,1);assert.equal(await control(popup),'Stop');},'control on the paired website');
  const first=auths[0];assert.match(first.tab,/^tab-[0-9a-f]{16}$/);assert.equal(first.binding_id,'binding-one');
  const oneTarget=peers.get('binding-one/'+first.tab).target;
  stage('one website: a popup to another website is not controlled');
  const ignored=context.waitForEvent('page');await page.locator('#login').click();const ignoredPage=await ignored;await ignoredPage.waitForURL(/sso\.test/);
  await new Promise(r=>setTimeout(r,1200));assert.equal(auths.length,1,'no control outside the paired website');await ignoredPage.close();

  stage('popup: All websites · 24 h in one click, no code');
  await popup.bringToFront();await popup.locator('#all-sites:not([hidden])').waitFor();
  assert.equal(await popup.locator('#all-sites').innerText(),'All websites · 24 h');
  await popup.locator('#all-sites').click();await page.bringToFront();
  await until(()=>assert.equal(auths.at(-1).binding_id,'binding-all'),'control under the new All websites pairing');
  assert.deepEqual(renewals,['Bearer synthetic-one-token-0123456789abcdef']);
  const main=auths.at(-1);const mainTarget=peers.get('binding-all/'+main.tab).target;assert.notEqual(mainTarget,oneTarget);
  await until(async()=>{const i=await icon(worker,tabId);assert.deepEqual([i.text,i.color],['ON','198,40,40']);},'red badge');
  await popup.reload();await until(async()=>{assert.match(await popup.locator('#scope').textContent(),/^All websites · until /);assert.equal(await control(popup),'Stop');},'popup shows All websites');
  assert.equal(await popup.locator('#all-sites').innerText(),'Renew All websites · 24 h');
  assert.equal(frames.some(f=>f.type==='stop'&&f.reason==='The connected agent changed'),true,'the one-website control handed over');

  stage('redirect chain across three hosts keeps control');
  const hop=await call(mainTarget,[{action:'navigate',url:site+'/hop'}]);assert.equal(hop.ok,true,JSON.stringify(hop.error));assert.equal(hop.origin,at('three.test'));
  assert.equal((await okay(mainTarget,[{action:'evaluate',expression:'document.querySelector("#final").textContent'}]))[0],'Arrived after three redirects');
  await until(()=>assert.ok(frames.some(f=>f.type==='navigated'&&f.origin===at('three.test')&&f.url===at('three.test')+'/final')),'navigation reported with its URL');
  // The page itself follows the chain too (no agent command involved).
  await okay(mainTarget,[{action:'navigate',url:site}]);await page.evaluate(()=>{location.href='/hop';});await page.locator('#final').waitFor();
  assert.equal((await okay(mainTarget,[{action:'evaluate',expression:'location.host'}]))[0],`three.test:${port}`);
  await okay(mainTarget,[{action:'navigate',url:site}]);await page.locator('#page').waitFor();

  stage('login popup across three hosts is controlled as its own target');
  const before=auths.length,opened=context.waitForEvent('page');
  await okay(mainTarget,[{action:'click',selector:'#login'}]);const login=await opened;
  await until(()=>assert.equal(auths.length,before+1),'popup authenticated');
  const loginAuth=auths.at(-1);assert.equal(loginAuth.binding_id,'binding-all');assert.equal(loginAuth.opener,mainTarget);assert.notEqual(loginAuth.tab,main.tab);
  assert.equal(new URL(loginAuth.url).host,`sso.test:${port}`,'controlled from its first website, after the redirects');
  const loginTarget=peers.get('binding-all/'+loginAuth.tab).target;assert.notEqual(loginTarget,mainTarget);
  const [{id:loginTab}]=await tabsAt('sso.test');
  await until(async()=>{const i=await icon(worker,loginTab);assert.deepEqual([i.text,i.color],['ON','198,40,40']);},'badge on the popup');
  const [snapshot]=await okay(loginTarget,[{action:'snapshot'}]);const approve=snapshot.nodes.find(n=>n.name==='Approve'&&n.role==='button');assert.ok(approve,'agent sees the popup');
  assert.equal((await okay(mainTarget,[{action:'evaluate',expression:'document.title'}]))[0],'Site','the opener stays controlled meanwhile');
  const closed=login.waitForEvent('close');await okay(loginTarget,[{action:'click',ref:approve.ref}]).catch(()=>{});await closed;
  await until(()=>assert.equal(peerOf(loginTarget),undefined),'popup control ended');
  assert.ok(frames.some(f=>f.type==='stop'&&f.reason==='The tab closed'));
  assert.equal((await okay(mainTarget,[{action:'evaluate',expression:'document.querySelector("#status").textContent'}]))[0],'signed in with token-123');
  assert.equal(await control(popup),'Stop');

  stage('a popup landing on a blocked site is never controlled');
  const bare=auths.length,badOpened=context.waitForEvent('page');await okay(mainTarget,[{action:'click',selector:'#bad'}]);const bad=await badOpened;
  await bad.locator('#bank').waitFor();await new Promise(r=>setTimeout(r,800));assert.equal(auths.length,bare,'no control on the blocked popup');
  // (Playwright is attached to every page itself; ask the extension's own debugger.)
  const [{id:badTab}]=await tabsAt('www.paypal.com');
  assert.match(await worker.evaluate(id=>chrome.debugger.sendCommand({tabId:id},'Runtime.evaluate',{expression:'1'}).then(()=>'attached',e=>e.message),badTab),/not attached/,'the extension never attached to the blocked popup');await bad.close();

  stage('a popup that later redirects to a blocked site ends only its own control');
  const lateOpened=context.waitForEvent('page');await okay(mainTarget,[{action:'click',selector:'#late'}]);const late=await lateOpened;
  await until(()=>assert.equal(new URL(auths.at(-1).url).host,`auth.test:${port}`),'late popup controlled');
  const lateTab=auths.at(-1).tab;
  await until(()=>assert.ok(frames.some(f=>f.type==='stop'&&f.code==='blocked_site'&&!peers.has('binding-all/'+lateTab))),'blocked_site stop of the popup',8000);
  await late.locator('#bank').waitFor();
  assert.equal((await okay(mainTarget,[{action:'evaluate',expression:'1+1'}]))[0],2,'the opener keeps control');await late.close();

  stage('WebSocket dropped by the server reconnects to the same target');
  const mainKey='binding-all/'+main.tab,authsBefore=auths.length;
  peers.get(mainKey).ws.terminate();
  await until(()=>{assert.equal(auths.length,authsBefore+1);assert.equal(auths.at(-1).lease_id,main.lease_id);assert.equal(auths.at(-1).tab,main.tab);},'re-authenticated',8000);
  assert.equal(peers.get(mainKey).target,mainTarget);
  assert.equal((await okay(mainTarget,[{action:'evaluate',expression:'document.title'}]))[0],'Site');
  stage('...also while the server refuses connections for a few seconds');
  refuseUpgrades=true;const dropped=Date.now(),authsBeforeRefusal=auths.length;peers.get(mainKey).ws.terminate();
  await until(async()=>assert.match(await popup.locator('#state').textContent(),/Reconnecting/),'popup shows reconnecting');
  await new Promise(r=>setTimeout(r,3500));refuseUpgrades=false;
  await until(()=>{assert.equal(auths.length,authsBeforeRefusal+1);assert.equal(auths.at(-1).lease_id,main.lease_id);},'re-authenticated after refusals',20000);
  assert.ok(Date.now()-dropped>3000);assert.equal(peers.get(mainKey).target,mainTarget);
  assert.equal((await okay(mainTarget,[{action:'evaluate',expression:'document.title'}]))[0],'Site');
  await until(async()=>assert.equal(await control(popup),'Stop'),'popup back to Stop');

  stage('Stop from the popup ends control');await press(popup,page,'stop');
  await until(async()=>assert.equal((await icon(worker,tabId)).text,''),'badge cleared');
  console.log(JSON.stringify({passed:'one-website popup refused, one-click All websites renew, 3-host redirect chain kept, login popup across 3 hosts controlled with opener and ended alone, blocked popup never attached, late blocked redirect ended popup only, WebSocket drop and refused reconnects kept the target'}));
}catch(e){console.log('frames:',JSON.stringify(frames.filter(f=>f.type!=='ping').map(f=>({...f,token:undefined,results:undefined}))));throw e;}
finally{stage('cleanup');await context?.close();for(const client of wss?.clients||[])client.terminate();wss?.close();server?.closeAllConnections?.();await new Promise(r=>server?.close(r)||r());await rm(profile,{recursive:true,force:true});}
