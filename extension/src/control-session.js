import {createCdpController,CONTROL_ACTIONS} from './control-cdp.js';
import {blockedList,parseSelfHost,refusal} from './sites.js';

const failure=(code,message)=>Object.assign(new Error(message),{code});
const bytes=value=>new TextEncoder().encode(JSON.stringify(value)).length;
const MAX_RESULT=8*1024*1024-4096;

// A timed-out or cancelled batch normally ends at its next await. One stuck in
// Chrome for longer ends control, so a later batch never overlaps it.
const RUN_GRACE_MS=5000;
const BLOCKED_MESSAGE='Browser control ended: agents may not use this website (accounts, payments, banks, government, password managers or Supermux itself)';
const EXPIRED_MESSAGE='The 24-hour All websites pairing expired. Pair again to continue';
const SERVER_STOPS={lease_expired:'Browser control ended after 1 hour without agent activity',revoked:'The connected agent no longer has access',replaced:'Browser control moved to a newer connection',authorization_unverifiable:'Supermux could not verify access',blocked_site:BLOCKED_MESSAGE,all_sites_expired:EXPIRED_MESSAGE,too_many_tabs:'The agent already controls the maximum number of tabs for this pairing'};
const MAX_TIMER=2147483647;
const DEFAULT_TITLE='Annotate this page with Supermux';
const DETACHED=/Debugger is not attached/i;
const NO_RECEIVER=/Receiving end does not exist|Could not establish connection/i;
const untilText=ms=>new Date(ms).toLocaleString([],{weekday:'short',hour:'2-digit',minute:'2-digit'});
// Chrome can detach the debugger without the user asking (a tab swap, a
// renderer crash, a cross-process navigation). Control re-attaches, at most
// this many times per minute.
const REATTACH_LIMIT=3,REATTACH_WINDOW_MS=60000;
// Another extension (a password manager's menu on a focused field) put its own
// frame in the tab: Chrome drops the debugger and refuses it until that frame
// is gone. Control waits for it and takes the tab back by itself.
const FOREIGN=/chrome-extension:\/\/ URL of different extension|URL of different extension/i;
const FOREIGN_WAIT_MS=120000;
const FOREIGN_MESSAGE='Another Chrome extension (often a password manager) opened its own menu inside this tab, and Chrome blocks control while it is open. Supermux takes the tab back as soon as it closes. Avoid focusing that field, or set its value another way.';
// A lost Supermux connection is retried with backoff for about a minute.
const RECONNECT_DELAYS_MS=[1000,2000,4000,8000,15000,30000];
// No frame from the server for this long: the connection is treated as lost.
const SILENT_MS=65000;
// A popup or new tab opened by a controlled tab is controlled too, once it
// shows its first website within this time.
const POPUP_WAIT_MS=15000,MAX_TABS=8;
const ON=['starting','active','reconnecting'];
const sleep=ms=>new Promise(resolve=>setTimeout(resolve,ms));

export function createControlService({chrome:c,getConfig,getAgents=async()=>({}),WebSocketClass=globalThis.WebSocket,runGraceMs=RUN_GRACE_MS,reconnectDelaysMs=RECONNECT_DELAYS_MS,popupWaitMs=POPUP_WAIT_MS}) {
  if(!c.debugger||!WebSocketClass)return {supported:false,show:async()=>{},connectionChanged:async()=>{},status:async()=>null,bindingSite:async()=>null,startAgents:async()=>{throw new Error('Browser control requires Chrome 125 or newer.');},stopServer:async()=>{},handle:async()=>{throw new Error('Browser control requires Chrome 125 or newer.');}};
  const sessions=new Map(),shown=new Set(),intents=new Map(),endings=new Map();
  let lifecycle=Promise.resolve(),tabUpdates=Promise.resolve(),actionUpdates=Promise.resolve();
  function serialized(fn){const next=lifecycle.then(fn);lifecycle=next.catch(()=>{});return next;}
  const ready=(async()=>{
    const {controlSessions=[]}=await c.storage.session.get('controlSessions');
    // A worker restart never silently revives a previous control grant.
    for(const previous of controlSessions){try{await c.debugger.detach({tabId:previous.tabId});}catch{}shown.add(previous.tabId);}
    await c.storage.session.set({controlSessions:[]});
    for(const previous of controlSessions)void refreshAction(previous.tabId);
  })();
  function identity(config,site){
    const binding=config?.bindings?.[site];
    return binding?{server:config.origin,epoch:config.epoch||'',site,bindingId:binding.id,token:binding.token,scope:binding.scope==='all'?'all':'origin',expiresAt:binding.scope==='all'&&Number.isFinite(binding.expires_at)?binding.expires_at*1000:null}:null;
  }
  // "All my agents": one pairing per server that every agent there may use,
  // on every website except blocked ones, with no expiry.
  function agentsIdentity(access,server){
    const a=access?.[server];
    return a?.id&&a.token&&a.origin?{server,epoch:'agents',site:a.origin,bindingId:a.id,token:a.token,scope:'all',expiresAt:null,agents:true}:null;
  }
  async function currentIdentity(authority,config){
    return authority.agents?agentsIdentity(await getAgents(),authority.server):identity(config??await getConfig(),authority.site);
  }
  function same(a,b){return !!a&&!!b&&['server','epoch','site','bindingId','token','scope','expiresAt','agents'].every(key=>a[key]===b[key]);}
  // null when the session may act on `url`, else the failure to raise. An
  // origin binding stays on its exact website; an All websites binding goes
  // anywhere http(s) except blocked sites, until its hard expiry.
  function refusalFor(session,url){
    const a=session.authority,changed=()=>failure('authority_changed','The website or connected agent changed. Allow control again.');
    if(a.scope!=='all'){try{return url&&new URL(url).origin===a.site?null:changed();}catch{return changed();}}
    if(session.blockedSite)return failure('blocked_site',BLOCKED_MESSAGE+'.');
    const expiresAt=a.agents?Infinity:Math.min(a.expiresAt||0,session.expiresAt??Infinity);
    if(!expiresAt||Date.now()>=expiresAt)return failure('all_sites_expired',EXPIRED_MESSAGE+'.');
    const why=url?refusal(url,session.blocked):'invalid';
    return why==='blocked'?failure('blocked_site',BLOCKED_MESSAGE+'.'):why?failure('authority_changed','This page cannot be controlled. Allow control again on a regular website.'):null;
  }
  // Without a host permission Chrome hides a foreign tab's URL. An All websites
  // session, and a popup (which never had the user's click), then use the URL
  // their attached debugger reported for the main frame.
  const urlOf=(session,tab)=>tab?.url||(session.authority.scope==='all'||session.popup?session.url:undefined);
  function blocklist(session,ready){
    const list=blockedList(ready),own=parseSelfHost(new URL(session.authority.server).host);
    if(own)list.hosts.push(own);return list;
  }
  async function persist(){await c.storage.session.set({controlSessions:[...sessions.values()].map(s=>({tabId:s.tabId,origin:s.authority.site,bindingId:s.authority.bindingId,leaseId:s.leaseId}))});}
  const live=(session,run)=>sessions.get(session.tabId)===session&&!session.stopped&&intents.get(session.tabId)===session.intent&&!run?.cancelled;
  async function ensure(session,run) {
    if(!live(session,run))throw failure('control_stopped','Browser control stopped.');
    if(run?.interrupt)throw run.interrupt;
    const [tab,config]=await Promise.all([c.tabs.get(session.tabId),getConfig()]);
    if(!same(session.authority,await currentIdentity(session.authority,config)))throw failure('authority_changed','The website or connected agent changed. Allow control again.');
    const refused=refusalFor(session,urlOf(session,tab))||(session.authority.scope==='all'&&tab.pendingUrl?refusalFor(session,tab.pendingUrl):null);
    if(refused){if(refused.code==='blocked_site')session.blockedSite=true;throw refused;}
    if(!await c.permissions.contains({origins:[session.authority.server+'/*']}))throw failure('authority_changed','Server access was removed.');
    if(!live(session,run))throw failure('control_stopped','Browser control stopped.');
    if(run?.interrupt)throw run.interrupt;
    return tab;
  }
  function write(session,frame){
    if(session.socket?.readyState!==1)return false;
    const payload=JSON.stringify(frame);if(new TextEncoder().encode(payload).length>8*1024*1024)throw failure('result_too_large','Browser result exceeds the transport limit.');
    session.socket.send(payload);return true;
  }
  function bindingFor(config,tab,session){
    let origin=null;const url=tab.url||session?.url;
    try{origin=url&&/^https?:$/.test(new URL(url).protocol)?new URL(url).origin:null;}catch{}
    if(session?.authority.agents)return {origin,site:session.authority.site,binding:{session_label:'All your agents',scope:'all',agents:'all',owner_paired:true}};
    const site=session?session.authority.site:origin;
    return {origin,site,binding:site?config?.bindings?.[site]:null};
  }
  async function status(tabId){
    await ready;const tab=await c.tabs.get(tabId),config=await getConfig(),session=sessions.get(tabId);
    const {origin,binding}=bindingFor(config,tab,session);
    const all=binding?.scope==='all';
    return {supported:true,paired:!!binding,state:session?.state||'idle',site:origin,current_site:session?.currentOrigin||origin,session:binding?.session,session_label:binding?.session_label,company_label:binding?.company_label,scope:all?'all':'origin',expires_at:all&&Number.isFinite(binding.expires_at)?binding.expires_at*1000:null,owner_paired:binding?.owner_paired??null,popup:!!session?.popup,lease_expires_at:session&&session.state!=='starting'?session.leaseExpiresAt??null:null,error:session?.error||(session?null:endings.get(tabId))||null};
  }
  // The stored binding (its site key) that applies to this tab, if any.
  async function bindingSite(tabId){
    await ready;const tab=await c.tabs.get(tabId),config=await getConfig(),{site,binding}=bindingFor(config,tab,sessions.get(tabId));
    return binding?site:null;
  }
  // Nothing is drawn on the page for control. Its status and the Allow control /
  // Stop actions live in the toolbar icon: a per-tab popup on paired or
  // controlled tabs, and a badge while control is on. Chrome's own "is being
  // debugged" bar (with Cancel) is the on-page signal.
  function refreshAction(tabId){
    const next=actionUpdates.then(async()=>{
      const a=c.action;if(!a?.setPopup)return;
      let tab;try{tab=await c.tabs.get(tabId);}catch{return;}
      const config=await getConfig(),session=sessions.get(tabId);
      const url=tab.url||session?.url;
      const {binding}=bindingFor(config,tab,session);
      if(!session&&!binding){
        if(!shown.has(tabId))return;
        await a.setBadgeText?.({tabId,text:''});
        // Chrome hides the URL of a tab without a host or activeTab grant. Such a
        // tab keeps the popup, which rechecks the website once it is opened.
        if(!url){await a.setTitle?.({tabId,title:'Supermux'});return;}
        shown.delete(tabId);
        await a.setPopup({tabId,popup:''});await a.setTitle?.({tabId,title:DEFAULT_TITLE});return;
      }
      shown.add(tabId);
      await a.setPopup({tabId,popup:'control.html'});
      const label=binding?.session_label||binding?.session||'Your agent';
      const on=session&&ON.includes(session.state),all=(session?session.authority.scope:binding?.scope)==='all';
      if(on){
        const until=session.expiresAt??session.authority.expiresAt;
        await a.setBadgeText?.({tabId,text:'ON'});
        await a.setBadgeBackgroundColor?.({tabId,color:all?'#c62828':'#1f5f3a'});
        await a.setBadgeTextColor?.({tabId,color:'#ffffff'});
        await a.setTitle?.({tabId,title:session.state==='starting'?`Supermux: starting control for ${label}…`:session.state==='reconnecting'?`Supermux: reconnecting control for ${label}…`:`Supermux: ${label} controls this tab (${all?`All websites${until?` until ${untilText(until)}`:''}`:'this website'})`});
      }else{
        await a.setBadgeText?.({tabId,text:''});
        await a.setTitle?.({tabId,title:`Supermux: ${label} is connected to this ${all?'browser (All websites)':'website'}. Click for browser control or annotation`});
      }
    });
    actionUpdates=next.catch(()=>{});return next;
  }
  async function notify(tabId){
    let state=null;try{state=await status(tabId);}catch{}
    try{await refreshAction(tabId);}catch{}
    if(!state)return;
    // An open annotation overlay pauses itself; an open toolbar popup re-renders.
    try{await c.tabs.sendMessage(tabId,{type:'control.changed',state});}catch{}
    try{await c.runtime?.sendMessage?.({type:'control.changed',tabId,state});}catch{}
  }
  async function show(tab){
    await ready;
    if(!tab?.id)return;
    await notify(tab.id);
  }
  async function stop(session,reason='Stopped by you',refreshUrl=false,code){
    if(!session||session.stopped)return;
    session.stopped=true;session.state='stopping';if(session.run)session.run.cancelled=true;
    if(reason!=='Stopped by you')endings.set(session.tabId,reason);
    clearInterval(session.heartbeat);clearTimeout(session.authTimer);clearTimeout(session.run?.timer);clearTimeout(session.run?.grace);clearTimeout(session.expiryTimer);
    session.rejectReady?.(failure('control_stopped',reason));session.rejectReady=null;
    try{write(session,{type:'stop',reason,...(code?{code}:{})});}catch{}
    try{session.socket?.close(1000,'Control stopped');}catch{}
    try{await c.debugger.detach({tabId:session.tabId});}catch{}
    try{await c.tabs.update(session.tabId,{autoDiscardable:true});}catch{}
    if(refreshUrl)try{await updateTabCache(session.tabId,session.authority);}catch{}
    if(sessions.get(session.tabId)===session){sessions.delete(session.tabId);await persist();await notify(session.tabId);}
  }
  function abandon(session,run,code){
    if(run.cancelled)return;run.cancelled=true;run.cancelCode=code;
    // Still stuck after the grace (a page that never answers, e.g. a slow
    // site or its 502): drop that debugger attachment and attach afresh, so
    // the stuck command can never land and the tab stays controlled. Ending
    // control here made a slow page cost the owner a re-pairing.
    run.grace=setTimeout(()=>{
      if(session.run!==run||session.stopped)return;
      session.run=null;
      session.cdpEpoch=(session.cdpEpoch||0)+1;
      void (async()=>{try{await c.debugger.detach({tabId:session.tabId});}catch{}await heal(session,code==='timeout'?'a timed-out action did not finish':'a cancelled action did not finish');})();
    },runGraceMs);
  }
  async function execute(session,frame){
    if(typeof frame.id!=='string'||!/^[\w-]{1,100}$/.test(frame.id))return;
    if(session.run){write(session,{type:'result',id:frame.id,origin:session.authority.site,ok:false,completed:0,results:[],error:{code:'busy',message:'This tab is already running a batch.'}});return;}
    if(!Array.isArray(frame.steps)||frame.steps.length<1||frame.steps.length>32||frame.steps.some(step=>!step||!CONTROL_ACTIONS.has(step.action))||!Number.isInteger(frame.timeout_ms??30000)||(frame.timeout_ms??30000)<1||(frame.timeout_ms??30000)>30000){
      write(session,{type:'result',id:frame.id,origin:session.authority.site,ok:false,completed:0,results:[],error:{code:'invalid_action',message:'Invalid browser batch.'}});return;
    }
    const run={id:frame.id,cancelled:false,completed:0,results:[],deadline:Date.now()+(frame.timeout_ms??30000)};
    session.run=run;
    if(Number.isFinite(frame.lease_expires_at)){const minute=Math.floor(frame.lease_expires_at/60000)!==Math.floor((session.leaseExpiresAt||0)/60000);session.leaseExpiresAt=frame.lease_expires_at;if(minute)void notify(session.tabId);}
    // A timeout ends this batch only; control stays connected.
    run.timer=setTimeout(()=>abandon(session,run,'timeout'),frame.timeout_ms??30000);
    let error;
    try{
      for(let attempt=0;;attempt++){
        try{
          // A batch that arrives while Chrome's debugger is being re-attached
          // waits for it, unless another extension's menu is blocking it.
          if(session.foreign)throw failure('extension_frame',FOREIGN_MESSAGE);
          if(session.healing)await session.healing;
          run.epoch=session.cdpEpoch;
          for(const step of frame.steps){
            await ensure(session,run);
            run.mutationStep=['click','type','fill','key','scroll','navigate','back','reload','evaluate','dialog'].includes(step.action);run.mayHaveActed=false;
            const value=await session.cdp.execute(step,run.deadline);
            await ensure(session,run);run.completed++;
            write(session,{type:'progress',id:run.id,completed:run.completed});
            const candidate=[...run.results,value];
            if(bytes(candidate)>MAX_RESULT)throw failure('result_too_large','Batch output exceeds 8 MiB. Request fewer images or smaller results.');
            run.results=candidate;
          }
          break;
        }catch(e){
          // Chrome dropped the debugger before anything ran: attach again and
          // run the batch once more, instead of failing a batch that never acted.
          const detached=e?.code==='debugger_detached'||run.interrupt?.code==='debugger_detached';
          if(attempt>0||!detached||run.completed>0||run.mayHaveActed||run.cancelled||run.cancelCode||session.stopped)throw e;
          run.interrupt=null;
          if(session.healing)await session.healing;
          if(session.stopped)throw e;
        }
      }
    }catch(e){
      const cause=run.interrupt&&!run.cancelCode?run.interrupt:e;
      error=run.cancelCode&&e.code==='control_stopped'?{code:run.cancelCode,message:run.cancelCode==='timeout'?'The batch timed out. Browser control is still connected; inspect the page before trying again.':'The batch was cancelled. Browser control is still connected; inspect the page before trying again.'}
        :FOREIGN.test(String(cause.message||''))?{code:'extension_frame',message:FOREIGN_MESSAGE}
        :{code:cause.code||'action_failed',message:String(cause.message||'Browser action failed.').slice(0,2000)};
    }
    finally{
      clearTimeout(run.timer);clearTimeout(run.grace);
      if(session.run===run)session.run=null;
    }
    if(session.stopped||sessions.get(session.tabId)!==session)return;
    // The server answered the agent when the connection dropped; a reconnected
    // socket never carries this batch's result.
    if(run.interrupt?.code==='connection_lost')return;
    // Detached mid-batch: say why if another extension's menu is in the way,
    // instead of a bare "detached" (the re-attach keeps going meanwhile).
    if(error?.code==='debugger_detached'&&session.healing){
      for(let i=0;i<20&&session.healing&&!session.foreign;i++)await sleep(100);
      if(session.foreign)error={code:'extension_frame',message:FOREIGN_MESSAGE};
    }
    try{
      const tab=await ensure(session);
      write(session,{type:'result',id:run.id,origin:new URL(urlOf(session,tab)).origin,ok:!error,completed:run.completed,results:run.results,...(error?{error,outcome_unknown:!!run.mayHaveActed}:{})});
    }catch(e){await stopFor(session,e,'Browser control authority changed');}
  }
  // A fresh CDP controller for each attachment: refs and frames of an earlier
  // attachment never carry over, and its late commands are refused.
  function controller(session){
    const epoch=session.cdpEpoch=(session.cdpEpoch||0)+1;
    const stale=()=>epoch!==session.cdpEpoch;
    return createCdpController({origin:session.authority.scope==='all'?session.currentOrigin:session.authority.site,generation:(epoch-1)*100000,navigable:url=>{const refused=refusalFor(session,url);return refused?(refused.code==='blocked_site'?'blocked_site':'origin_changed'):null;},check:()=>{
      if(session.stopped||sessions.get(session.tabId)!==session||session.run?.epoch===epoch&&session.run.cancelled)throw failure('control_stopped','Browser control stopped.');
      if(stale())throw failure('debugger_detached',REATTACHED);
      if(session.blockedSite)throw failure('blocked_site',BLOCKED_MESSAGE+'.');
    },send:async(method,params={},sessionId)=>{
      // Only a batch that started on this attachment is checked here; an
      // earlier one is refused above as stale.
      const run=session.run?.epoch===epoch?session.run:null;
      if(stale())throw failure('debugger_detached',REATTACHED);
      await ensure(session,run);
      if(run?.mutationStep&&(/^(Input\.|Page\.(navigate|reload|handleJavaScriptDialog)|DOM\.(focus|scrollIntoViewIfNeeded))/.test(method)||method==='Runtime.evaluate'))run.mayHaveActed=true;
      let result;
      try{result=await c.debugger.sendCommand({tabId:session.tabId,...(sessionId?{sessionId}:{})},method,params);}
      catch(e){
        // Chrome detached the debugger without telling onDetach: attach again.
        if(!sessionId&&DETACHED.test(String(e?.message||e))&&!stale()){void heal(session,'not_attached');throw failure('debugger_detached',REATTACHED);}
        throw e;
      }
      if(stale())throw failure('debugger_detached',REATTACHED);
      await ensure(session,run);return result;
    },onMainNavigation:url=>{
      if(stale())return;
      session.url=url;
      if(session.authority.scope==='all'){observe(session,url);return;}
      try{if(new URL(url).origin!==session.authority.site)void stop(session,'The tab left the paired website');}catch{void stop(session,'The tab left the paired website');}
    }});
  }
  const REATTACHED='Chrome detached the debugger from this tab during the batch; Supermux attached it again. Take a fresh snapshot before trying again.';
  async function attach(session){
    await c.debugger.attach({tabId:session.tabId},'1.3');
    if(!live(session))throw failure('control_stopped','Browser control stopped.');
    const cdp=session.cdp=controller(session);
    await cdp.initialize();
    // The blocked-site guard needs the main frame's id; a popup or a
    // re-attached tab also learns its current URL here.
    const {frameTree}=await c.debugger.sendCommand({tabId:session.tabId},'Page.getFrameTree');
    session.mainFrameId=frameTree?.frame?.id;
    if(frameTree?.frame?.url&&/^https?:/.test(frameTree.frame.url))session.url=frameTree.frame.url;
    if(!live(session))throw failure('control_stopped','Browser control stopped.');
  }
  // Opens the control WebSocket and authenticates. Resolves with the ready
  // frame; rejects with `refused` when the server answered but did not accept.
  function connect(session){
    return new Promise((resolve,reject)=>{
      const authority=session.authority;
      const endpoint=new URL('/api/browser/control/ws',authority.server);endpoint.protocol=endpoint.protocol==='https:'?'wss:':'ws:';
      const socket=session.socket=new WebSocketClass(endpoint.href);
      let opened=false,settled=false;
      const settle=(error,value)=>{if(settled)return;settled=true;clearTimeout(timer);session.rejectReady=null;if(error)reject(error);else resolve(value);};
      const fail=(refused,message)=>{settle(Object.assign(failure(refused?'connection_refused':'connection_failed',message),{refused}));try{socket.close();}catch{}};
      session.rejectReady=e=>settle(e);
      const timer=setTimeout(()=>fail(false,'Could not connect browser control'),5000);
      socket.onopen=async()=>{
        opened=true;
        try{const actual=await ensure(session);write(session,{type:'auth',version:1,token:authority.token,binding_id:authority.bindingId,lease_id:session.leaseId,origin:authority.site,url:urlOf(session,actual),title:actual.title||'',tab:session.tabKey,...(session.opener?{opener:session.opener}:{})});}
        catch(e){settle(e);try{socket.close();}catch{}}
      };
      socket.onmessage=event=>{
        if(session.stopped||session.socket!==socket)return;
        session.lastSeen=Date.now();
        if(typeof event.data!=='string'||new TextEncoder().encode(event.data).length>8*1024*1024){if(settled)void stop(session,'Invalid browser control frame');else fail(true,'Invalid browser control frame');return;}
        let message;try{message=JSON.parse(event.data);}catch{if(settled)void stop(session,'Invalid browser control frame');else fail(true,'Invalid browser control frame');return;}
        if(!settled){
          if(message.type==='stop'){fail(true,SERVER_STOPS[message.reason]||'Browser control authentication failed');return;}
          if(message.type!=='ready'||message.lease_id!==session.leaseId||typeof message.connection_id!=='string'||message.connection_id.length>128){fail(true,'Browser control authentication failed');return;}
          // An All websites binding needs the server to agree on the scope.
          if(authority.scope==='all'&&(message.scope!=='all'||(authority.agents?message.agents!==true:!Number.isFinite(message.expires_at)))){fail(true,authority.agents?'This Supermux server does not support All my agents':'This Supermux server does not support All websites control');return;}
          if(authority.scope!=='all'&&message.scope!==undefined&&message.scope!=='origin'){fail(true,'Browser control authentication failed');return;}
          settle(null,message);return;
        }
        handle_(session,message);
      };
      socket.onclose=()=>{if(!settled)fail(opened,opened?'Supermux closed the browser control connection':'Could not reach Supermux browser control');else lost(session,socket);};
      socket.onerror=()=>{if(!settled)fail(false,'Could not reach Supermux browser control');else lost(session,socket);};
    });
  }
  // Applies a ready frame (first connection or a reconnect).
  function accept(session,message){
    const authority=session.authority;
    if(authority.scope==='all'){
      session.blocked=blocklist(session,message);
      clearTimeout(session.expiryTimer);
      // "All my agents" has no expiry; All websites ends at its hard expiry.
      if(!authority.agents){
        session.expiresAt=Math.min(authority.expiresAt,message.expires_at);
        session.expiryTimer=setTimeout(()=>{void stop(session,EXPIRED_MESSAGE,false,'all_sites_expired');},Math.max(0,Math.min(MAX_TIMER,session.expiresAt-Date.now())));
      }
    }
    // A server that echoes the tab key keeps several tabs per pairing (popups).
    session.multiTab=message.tab===session.tabKey;
    session.state='active';session.connectionId=message.connection_id;session.leaseExpiresAt=Number.isFinite(message.lease_expires_at)?message.lease_expires_at:null;session.lastSeen=Date.now();
    clearInterval(session.heartbeat);
    session.heartbeat=setInterval(()=>{
      if(session.state!=='active')return;
      if(Date.now()-(session.lastSeen||0)>SILENT_MS){const socket=session.socket;if(socket){socket.onclose=socket.onerror=null;try{socket.close();}catch{}}lost(session,socket);return;}
      try{write(session,{type:'ping'});void ensure(session).catch(e=>stopFor(session,e,'Browser connection changed'));}catch{void stop(session,'Browser connection lost');}
    },20000);
  }
  function handle_(session,message){
    if(message.type==='ping'){write(session,{type:'pong'});return;}
    if(message.type==='pong')return;
    // A server that lost our heartbeat says so; the same tab connects again.
    if(message.type==='stop'&&message.reason==='disconnected'){const socket=session.socket;if(socket){socket.onclose=socket.onerror=null;try{socket.close();}catch{}}lost(session,socket);return;}
    if(message.type==='stop'){void stop(session,SERVER_STOPS[message.reason]||'The agent stopped browser control');return;}
    // Cancelling ends that batch only; control stays connected.
    if(message.type==='cancel'){if(session.run?.id===message.id)abandon(session,session.run,'cancelled');return;}
    if(message.type==='command')void execute(session,message);
  }
  // The control WebSocket dropped without a stop: reconnect with backoff,
  // keeping the lease (the server keeps the agent's target), the debugger and
  // the tab. A batch in flight ends with a retryable error, never a replay.
  function lost(session,socket){
    if(session.stopped||session.socket!==socket||session.state!=='active')return;
    session.state='reconnecting';session.socket=null;clearInterval(session.heartbeat);
    if(session.run&&!session.run.interrupt)session.run.interrupt=failure('connection_lost','The connection to Supermux dropped during this batch; it reconnects by itself. Inspect the page before trying again.');
    void notify(session.tabId);
    void (async()=>{
      for(const delay of reconnectDelaysMs){
        await sleep(delay);
        if(session.stopped)return;
        try{await ensure(session);}catch(e){await stopFor(session,e,'Browser connection changed');return;}
        try{const message=await connect(session);if(session.stopped)return;accept(session,message);void notify(session.tabId);return;}
        catch(e){if(session.stopped)return;if(e.refused){await stop(session,e.message);return;}if(e.code&&!['connection_failed','connection_refused'].includes(e.code)){await stopFor(session,e,'Browser connection changed');return;}}
      }
      await stop(session,'Browser connection lost: Supermux could not be reached for a minute');
    })();
  }
  // Chrome detached the debugger without the user's Cancel: attach again while
  // the tab is still allowed, at most REATTACH_LIMIT times a minute.
  function heal(session,reason){
    if(!session||session.stopped)return Promise.resolve();
    if(session.healing)return session.healing;
    const healing=session.healing=(async()=>{
      try{
        session.cdpEpoch=(session.cdpEpoch||0)+1;
        if(session.run&&!session.run.interrupt)session.run.interrupt=failure('debugger_detached',REATTACHED);
        const now=Date.now();session.reattaches=(session.reattaches||[]).filter(at=>now-at<REATTACH_WINDOW_MS);
        if(session.reattaches.length>=REATTACH_LIMIT){await stop(session,`Chrome kept detaching browser control from this tab (${reason})`);return;}
        session.reattaches.push(now);
        let tab=await c.tabs.get(session.tabId).catch(()=>null);
        // A replaced tab (tabs.onReplaced) moves the session to its new id.
        if(!tab){await sleep(500);if(session.stopped)return;tab=await c.tabs.get(session.tabId).catch(()=>null);}
        if(!tab){await stop(session,'The tab closed');return;}
        // Chrome discarded the tab (Memory Saver, or by hand): load it again
        // before attaching, or every command would hang on an unloaded page.
        if(tab.discarded){
          await c.tabs.reload(session.tabId).catch(()=>{});
          for(let i=0;i<100&&(tab?.discarded||tab?.status==='loading');i++){await sleep(100);tab=await c.tabs.get(session.tabId).catch(()=>null);}
          if(!tab){await stop(session,'The tab closed');return;}
          if(session.stopped)return;
        }
        const before=urlOf(session,tab);
        if(before){const refused=refusalFor(session,before);if(refused){if(refused.code==='blocked_site')session.blockedSite=true;await stopFor(session,refused,'The tab left the paired website');return;}}
        for(const end=Date.now()+FOREIGN_WAIT_MS;;){
          try{await c.debugger.attach({tabId:session.tabId},'1.3');break;}
          catch(e){
            const m=String(e?.message||e);
            if(/already attached/i.test(m))break;
            if(!FOREIGN.test(m))throw e;
            if(!session.foreign){session.foreign=true;void notify(session.tabId);}
            if(Date.now()>end)throw Object.assign(new Error(m),{foreign:true});
            await sleep(1000);
            if(session.stopped||!await c.tabs.get(session.tabId).catch(()=>null))return;
          }
        }
        session.foreign=false;
        if(!live(session)){try{await c.debugger.detach({tabId:session.tabId});}catch{}return;}
        const cdp=session.cdp=controller(session);
        await cdp.initialize();
        const {frameTree}=await c.debugger.sendCommand({tabId:session.tabId},'Page.getFrameTree');
        session.mainFrameId=frameTree?.frame?.id;
        const url=frameTree?.frame?.url;
        if(url&&/^https?:/.test(url))session.url=url;
        const refused=refusalFor(session,tab.url||url);
        if(refused){if(refused.code==='blocked_site')session.blockedSite=true;await stopFor(session,refused,'The tab left the paired website');return;}
        if(session.authority.scope==='all'&&url)observe(session,url);
      }catch(e){if(!session.stopped)await stop(session,e?.foreign?'Another extension kept its menu open in this tab for 2 minutes, so Chrome did not allow control. Pick the tab up again once it is closed.':`Chrome stopped browser control (${reason})`);}
      finally{if(session.healing===healing)session.healing=null;session.foreign=false;}
    })();
    return healing;
  }
  function newSession({tabId,authority,url,origin,popup=false,opener=null,parentTab=null}){
    const intent=(intents.get(tabId)||0)+(popup?1:0);if(popup)intents.set(tabId,intent);
    // An "All my agents" tab has a stable key (its Chrome tab id), so the
    // server keeps the same target when control is picked up again.
    const tabKey=authority.agents?'ct-'+tabId:'tab-'+crypto.randomUUID().replace(/-/g,'').slice(0,16);
    const session={tabId,intent,authority,leaseId:crypto.randomUUID(),tabKey,state:'starting',stopped:false,run:null,currentOrigin:origin,url,popup,opener,parentTab,reattaches:[]};
    session.blocked=blocklist(session,null);
    return session;
  }
  // Debugger first, then the authenticated WebSocket.
  async function launch(session){
    clearTimeout(session.authTimer);session.authTimer=setTimeout(()=>{void stop(session,'Browser control initialization timed out');},10000);
    await ensure(session);await attach(session);await ensure(session);
    // Chrome's Memory Saver must not discard a controlled tab (that ends control).
    try{await c.tabs.update(session.tabId,{autoDiscardable:false});}catch{}
    clearTimeout(session.authTimer);
    const message=await connect(session);
    if(session.stopped)throw failure('control_stopped','Browser control stopped.');
    accept(session,message);void notify(session.tabId);
    await ensure(session);
  }
  async function start(tab,sender,intent,siteKey){
    await ready;
    if(sender.frameId!==undefined&&sender.frameId!==0)throw failure('wrong_tab','Allow control from the top-level website.');
    const current=await c.tabs.get(tab.id);
    if(!current.url||current.url!==tab.url||(sender.url&&new URL(sender.url).origin!==new URL(current.url).origin))throw failure('wrong_tab','This page changed. Click the extension icon again.');
    const origin=new URL(current.url).origin,site=siteKey||origin,config=await getConfig(),authority=identity(config,site);
    if(!authority?.bindingId||!authority.token)throw failure('not_paired','Connect this website to an agent first.');
    // Another website's pairing applies here only when it covers All websites.
    if(site!==origin&&authority.scope!=='all')throw failure('not_paired','Connect this website to an agent first.');
    if(intents.get(tab.id)!==intent)throw failure('control_stopped','Browser control stopped.');
    if(sessions.has(tab.id))return status(tab.id);
    endings.delete(tab.id);
    const session=newSession({tabId:tab.id,authority,url:current.url,origin});session.intent=intent;
    const refused=refusalFor(session,current.url);if(refused)throw refused;
    sessions.set(tab.id,session);
    try{
      await persist();await notify(tab.id);await ensure(session);
      // Hide annotation editing before awaiting storage; the retained editor DOM is saved by prepare.
      // Without an annotation overlay on the page nothing answers; there is no draft to save.
      let prepared;
      try{prepared=await c.tabs.sendMessage(tab.id,{type:'control.prepare'},{frameId:0});}
      catch(e){if(!NO_RECEIVER.test(String(e?.message||e)))throw failure('draft_not_saved','Your annotation draft could not be saved. Try Allow control again.');prepared={ok:true};}
      if(prepared?.ok!==true)throw failure('draft_not_saved',prepared?.error||'Your annotation draft could not be saved. Try Allow control again.');
      await launch(session);return status(tab.id);
    }catch(e){await stop(session,e.message);throw e;}
  }
  // A popup or new tab opened by a controlled tab: same agent and pairing, its
  // own tab key, the opener's target named. All websites: any allowed website;
  // one website: that website only.
  async function startPopup(tabId,parent,url){
    await ready;
    if(sessions.has(tabId)||parent.stopped||!ON.includes(parent.state))return;
    if([...sessions.values()].filter(s=>s.authority.bindingId===parent.authority.bindingId).length>=MAX_TABS)return;
    if(!same(parent.authority,await currentIdentity(parent.authority)))return;
    let origin;try{origin=new URL(url).origin;}catch{return;}
    const session=newSession({tabId,authority:parent.authority,url,origin,popup:true,opener:parent.connectionId,parentTab:parent.tabId});
    if(refusalFor(session,url))return;
    endings.delete(tabId);sessions.set(tabId,session);
    try{await persist();await notify(tabId);await launch(session);}
    catch(e){await stop(session,e.message);}
  }
  // The URL Chrome's debugger reports for a tab, without attaching and
  // without a host permission.
  async function targetUrl(tabId){
    try{return (await c.debugger.getTargets()).find(t=>t.tabId===tabId&&t.type==='page')?.url||null;}catch{return null;}
  }
  const adopting=new Set();
  async function adopt(tabId,parent){
    if(adopting.has(tabId))return;adopting.add(tabId);
    try{
      const end=Date.now()+popupWaitMs;
      while(Date.now()<end){
        if(parent.stopped||sessions.has(tabId)||!adopting.has(tabId))return;
        const url=await targetUrl(tabId);
        if(url&&/^https?:\/\//.test(url)){await serialized(()=>startPopup(tabId,parent,url));return;}
        await sleep(100);
      }
    }finally{adopting.delete(tabId);}
  }
  // Ends a session for a failed check, carrying blocked_site / expiry codes.
  function stopFor(session,e,fallback){
    if(e?.code==='blocked_site')return stop(session,BLOCKED_MESSAGE,false,'blocked_site');
    if(e?.code==='all_sites_expired')return stop(session,EXPIRED_MESSAGE,false,'all_sites_expired');
    return stop(session,fallback);
  }
  // All websites: every top-level navigation is checked against the blocklist
  // (no CDP command is sent after landing on a blocked site) and reported to
  // the server, which writes the audit log for each origin change.
  function observe(session,url){
    if(session.stopped)return;
    const refused=refusalFor(session,url);
    if(refused){if(refused.code==='blocked_site')session.blockedSite=true;void stopFor(session,refused,'The tab left the allowed websites');return;}
    const origin=new URL(url).origin;
    if(origin!==session.currentOrigin||url!==session.reportedUrl){session.currentOrigin=origin;session.reportedUrl=url;try{write(session,{type:'navigated',origin,url});}catch{}}
  }
  c.debugger.onEvent.addListener((source,method,params)=>{
    const session=sessions.get(source.tabId);if(!session||session.stopped)return;
    if(session.authority.scope==='all'&&!source.sessionId){
      if(method==='Page.frameNavigated'&&!params?.frame?.parentId)session.mainFrameId=params.frame.id;
      // Stop before a renderer-requested navigation to a blocked site commits.
      if(method==='Page.frameRequestedNavigation'&&params?.frameId===session.mainFrameId&&refusal(params.url,session.blocked)==='blocked'){session.blockedSite=true;void stopFor(session,{code:'blocked_site'});return;}
    }
    session.cdp?.event(method,params,source.sessionId);
  });
  // Chrome's own Cancel (the "is being debugged" bar) ends control. Any other
  // detach (the tab swapped, crashed or changed process) re-attaches.
  c.debugger.onDetach.addListener((source,reason)=>{
    const session=sessions.get(source.tabId);if(!session)return;
    if(reason==='canceled_by_user'||session.state==='starting'){void stop(session,reason==='canceled_by_user'?'Stopped in Chrome':'Chrome stopped browser control');return;}
    void heal(session,reason||'detached');
  });
  c.tabs.onRemoved.addListener(tabId=>{shown.delete(tabId);adopting.delete(tabId);void stop(sessions.get(tabId),'The tab closed').then(()=>endings.delete(tabId));});
  // Chrome swapped the tab (prerender, back/forward cache): control follows.
  c.tabs.onReplaced?.addListener((added,removed)=>{
    const session=sessions.get(removed);if(!session||session.stopped||sessions.has(added))return;
    sessions.delete(removed);session.tabId=added;sessions.set(added,session);
    intents.set(added,session.intent);intents.delete(removed);shown.delete(removed);
    void persist();void heal(session,'replaced').then(()=>notify(added));
  });
  // A controlled tab opened a popup or a new tab (window.open, a target=_blank
  // link): control it too once it shows a website, if the server keeps several
  // tabs per pairing.
  c.tabs.onCreated?.addListener(tab=>{
    if(!Number.isInteger(tab?.openerTabId)||!Number.isInteger(tab.id))return;
    const parent=sessions.get(tab.openerTabId);
    if(!parent||parent.stopped||!parent.multiTab||!ON.includes(parent.state)||!c.debugger.getTargets)return;
    void adopt(tab.id,parent);
  });
  function updateTabCache(tabId,authority){
    // Serialize control-navigation writes and read current URL at execution time.
    const next=tabUpdates.then(async()=>{
      const stored=await c.storage.session.get('annotationTabs');
      const [tab,config]=await Promise.all([c.tabs.get(tabId),getConfig()]);
      if(!tab.url)return;
      if(authority&&(new URL(tab.url).origin!==authority.site||!same(authority,identity(config,authority.site))))return;
      if(authority&&!await c.permissions.contains({origins:[authority.server+'/*']}))return;
      const [latest,latestConfig]=await Promise.all([c.tabs.get(tabId),getConfig()]);
      if(!latest.url||new URL(latest.url).origin!==new URL(tab.url).origin)return;
      if(authority&&!same(authority,identity(latestConfig,authority.site)))return;
      await c.storage.session.set({annotationTabs:{...stored.annotationTabs,[tabId]:latest.url}});
    });
    tabUpdates=next.catch(()=>{});return next;
  }
  c.tabs.onUpdated.addListener((tabId,change)=>{
    const session=sessions.get(tabId);
    if(session&&change.url&&session.authority.scope==='all'&&session.state==='active')observe(session,change.url);
    if(session&&(change.url||change.status)&&!session.healing)void ensure(session).catch(e=>stopFor(session,e,'The tab left the paired website'));
    if(change.url&&session?.state==='active'||change.status==='complete'&&(session||shown.has(tabId)))void updateTabCache(tabId,session?.authority).catch(()=>{});
    // Chrome may drop per-tab icon state on navigation; set it again.
    if(change.url||change.status==='complete')void refreshAction(tabId).catch(()=>{});
  });
  c.permissions.onRemoved?.addListener(()=>{void Promise.all([...sessions.values()].map(s=>ensure(s).catch(()=>stop(s,'Server access removed'))));});
  async function connectionChanged(){await ready;for(const session of [...sessions.values()])try{await ensure(session);}catch{await stop(session,'The connected agent changed');}for(const id of new Set([...shown,...sessions.keys()]))await notify(id);}
  // Stop also ends the popups this tab opened.
  async function stopTree(tabId,reason){
    for(const child of [...sessions.values()])if(child.parentTab===tabId&&child.tabId!==tabId)await stopTree(child.tabId,reason);
    await stop(sessions.get(tabId),reason,true);
  }
  // "All my agents": an agent asked (through the server's hub) to control this
  // tab. No click is needed: the owner switched this on for the server once.
  async function startAgentsNow(tabId,server){
    await ready;
    const existing=sessions.get(tabId);
    if(existing&&!existing.stopped){
      if(existing.authority.agents&&existing.authority.server===server&&ON.includes(existing.state))return {tab_key:existing.tabKey};
      // Another Supermux server (or a pairing of one agent) controls this tab.
      // Between batches the tab moves to the agent asking now; the other one
      // picks it up again on its next batch.
      if(existing.run)throw failure('busy','An agent is running a batch in this tab right now. Try again in a moment.');
      await stop(existing,'Browser control moved to an agent on another Supermux server');
    }
    let tab=await c.tabs.get(tabId).catch(()=>null);
    if(!tab)throw failure('no_tab','This tab is no longer open.');
    // A tab Chrome discarded must load again before it can be controlled.
    if(tab.discarded){await c.tabs.reload(tabId);for(let i=0;i<100&&(tab?.discarded||tab?.status==='loading');i++){await sleep(100);tab=await c.tabs.get(tabId).catch(()=>null);}}
    const url=tab?.url||await targetUrl(tabId);
    if(!url||!/^https?:\/\//.test(url))throw failure('not_a_website','This tab does not show a website.');
    const authority=agentsIdentity(await getAgents(),server);
    if(!authority)throw failure('not_paired','All my agents is turned off for this Supermux server.');
    const intent=(intents.get(tabId)||0)+1;intents.set(tabId,intent);
    endings.delete(tabId);
    const session=newSession({tabId,authority,url,origin:new URL(url).origin});session.intent=intent;
    const refused=refusalFor(session,url);if(refused)throw refused;
    sessions.set(tabId,session);
    try{await persist();await notify(tabId);await launch(session);return {tab_key:session.tabKey};}
    catch(e){await stop(session,e.message);throw e;}
  }
  const startAgents=(tabId,server)=>serialized(()=>startAgentsNow(tabId,server));
  // The owner turned "All my agents" off for this server (or it was revoked).
  async function stopServer(server,reason='All my agents was turned off'){
    for(const session of [...sessions.values()])if(session.authority.agents&&session.authority.server===server)await stop(session,reason);
  }
  async function handle(type,tab,sender,siteKey){
    if(type==='control.status')return status(tab.id);
    if(type==='control.start'){if(sessions.has(tab.id))return status(tab.id);const intent=(intents.get(tab.id)||0)+1;intents.set(tab.id,intent);return serialized(()=>start(tab,sender,intent,siteKey));}
    if(type==='control.stop'){intents.set(tab.id,(intents.get(tab.id)||0)+1);endings.delete(tab.id);await stopTree(tab.id,'Stopped by you');return status(tab.id);}
    throw new Error('Unknown browser control action.');
  }
  // The control key of a tab an agent of this server controls (it survives
  // Chrome replacing the tab), for the hub's tab list.
  function agentsKey(tabId,server){const s=sessions.get(tabId);return s&&!s.stopped&&s.authority.agents&&s.authority.server===server?s.tabKey:null;}
  return {supported:true,show,status,bindingSite,handle,connectionChanged,startAgents,stopServer,agentsKey};
}
