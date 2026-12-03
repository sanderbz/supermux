// "All my agents": one connection per Supermux server for which the owner
// switched this on. It reports this Chrome's tabs and, when an agent asks,
// starts control on an open tab or opens a new one, without a click. The tab
// itself is controlled by the control service (its own connection, the
// blocklist, Chrome's debugging bar).
import {permissionFor} from './shared.js';

const RECONNECT_DELAYS_MS=[1000,2000,5000,10000,20000,30000,60000];
const SILENT_MS=65000;
const OPEN_WAIT_MS=15000;
const sleep=ms=>new Promise(resolve=>setTimeout(resolve,ms));

export function createHubs({chrome:c,controls,getAgents,removeAgents,WebSocketClass=globalThis.WebSocket,delays=RECONNECT_DELAYS_MS}){
  const hubs=new Map();
  let tabsTimer=null;
  function send(h,frame){if(h.socket?.readyState===1)try{h.socket.send(JSON.stringify(frame));}catch{}}
  // Every tab showing a website, from Chrome's debugger target list (it has
  // each tab's URL without a host permission and without attaching).
  async function snapshot(){
    let targets=[];try{targets=await c.debugger.getTargets();}catch{}
    let active=new Set();try{active=new Set((await c.tabs.query({active:true})).map(t=>t.id));}catch{}
    const seen=new Set();
    return targets.filter(t=>t.type==='page'&&Number.isInteger(t.tabId)&&/^https?:\/\//.test(t.url||'')&&!seen.has(t.tabId)&&seen.add(t.tabId))
      .slice(0,500).map(t=>({tab:t.tabId,url:t.url.slice(0,8192),title:(t.title||'').slice(0,300),active:active.has(t.tabId)}));
  }
  async function sendTabs(h){if(h.ready)send(h,{type:'tabs',tabs:(await snapshot()).map(t=>{const key=controls.agentsKey?.(t.tab,h.server);return key?{...t,key}:t;})});}
  function tabsChanged(){clearTimeout(tabsTimer);tabsTimer=setTimeout(()=>{for(const h of hubs.values())void sendTabs(h);},300);}
  async function waitForWebsite(tabId){
    const end=Date.now()+OPEN_WAIT_MS;
    while(Date.now()<end){
      let targets=[];try{targets=await c.debugger.getTargets();}catch{}
      const url=targets.find(t=>t.tabId===tabId&&t.type==='page')?.url;
      if(url&&/^https?:\/\//.test(url))return;
      await sleep(150);
    }
    throw Object.assign(new Error('The new tab did not load a website in time.'),{code:'open_timeout'});
  }
  async function command(h,m){
    if(typeof m.id!=='string'||m.id.length>100)return;
    try{
      let tabId;
      if(m.type==='open'){
        if(typeof m.url!=='string'||!/^https?:\/\//.test(m.url))throw Object.assign(new Error('Only http(s) websites can be opened.'),{code:'invalid_url'});
        const tab=await c.tabs.create({url:m.url,active:m.active===true});
        tabId=tab.id;await waitForWebsite(tabId);
      }else{
        if(!Number.isInteger(m.tab))throw Object.assign(new Error('Unknown tab.'),{code:'no_tab'});
        tabId=m.tab;
      }
      // Close a tab, or bring it to the front (some menus only open there).
      if(m.type==='close'){await c.tabs.remove(tabId);send(h,{type:'reply',id:m.id,ok:true,tab:tabId,closed:true});void sendTabs(h);return;}
      if(m.type==='front'||m.active===true&&m.type==='attach'){const tab=await c.tabs.update(tabId,{active:true});if(tab?.windowId!==undefined)try{await c.windows?.update?.(tab.windowId,{focused:true});}catch{}}
      if(m.type==='front'){send(h,{type:'reply',id:m.id,ok:true,tab:tabId});return;}
      const result=await controls.startAgents(tabId,h.server);
      send(h,{type:'reply',id:m.id,ok:true,tab:tabId,tab_key:result.tab_key});
    }catch(e){send(h,{type:'reply',id:m.id,ok:false,error:{code:e?.code||'failed',message:String(e?.message||e).slice(0,300)}});}
    void sendTabs(h);
  }
  function retry(h){
    if(h.closed)return;clearTimeout(h.timer);
    const delay=delays[Math.min(h.attempt++,delays.length-1)];
    h.timer=setTimeout(()=>void connect(h),delay);
  }
  async function connect(h){
    h.timer=null;
    if(h.closed||h.socket)return;
    const access=(await getAgents())[h.server];
    if(!access){close(h.server);return;}
    if(!await c.permissions.contains({origins:[permissionFor(h.server)]}).catch(()=>false)){h.error='Chrome access to this address is missing. Click Allow access.';retry(h);return;}
    const endpoint=new URL('/api/browser/control/hub',h.server);endpoint.protocol=endpoint.protocol==='https:'?'wss:':'ws:';
    let socket;try{socket=new WebSocketClass(endpoint.href);}catch{retry(h);return;}
    h.socket=socket;h.ready=false;
    const lost=()=>{if(h.socket!==socket)return;h.socket=null;h.ready=false;h.since=h.since||Date.now();retry(h);};
    socket.onopen=()=>{try{socket.send(JSON.stringify({type:'hub',version:1,token:access.token,binding_id:access.id}));}catch{}};
    socket.onmessage=event=>{
      if(h.socket!==socket)return;
      h.lastSeen=Date.now();
      let m;try{m=JSON.parse(event.data);}catch{return;}
      if(m.type==='ready'){h.ready=true;h.attempt=0;h.since=null;h.error='';void sendTabs(h);return;}
      if(m.type==='ping'){send(h,{type:'pong'});return;}
      if(m.type==='pong')return;
      if(m.type==='stop'){
        // Revoked in Supermux: forget this server's switch for good.
        if(m.reason==='revoked'){h.closed=true;void controls.stopServer(h.server,'All my agents was turned off in Supermux').then(()=>removeAgents(h.server));}
        return;
      }
      if(['attach','open','front','close'].includes(m.type))void command(h,m);
    };
    socket.onclose=lost;socket.onerror=()=>{try{socket.close();}catch{}lost();};
  }
  function open(server){const h={server,attempt:0,socket:null,ready:false,closed:false,since:Date.now(),error:''};hubs.set(server,h);void connect(h);}
  function close(server){
    const h=hubs.get(server);if(!h)return;
    h.closed=true;clearTimeout(h.timer);hubs.delete(server);
    const socket=h.socket;h.socket=null;if(socket)try{socket.close(1000,'off');}catch{}
  }
  // Connect every switched-on server; reconnect the ones that went quiet.
  async function sync(){
    const access=await getAgents();
    for(const server of Object.keys(access))if(!hubs.has(server))open(server);
    for(const server of [...hubs.keys()])if(!access[server])close(server);
    for(const h of hubs.values()){
      if(h.ready&&Date.now()-(h.lastSeen||0)>SILENT_MS){const socket=h.socket;if(socket){socket.onclose=socket.onerror=null;try{socket.close();}catch{}}h.socket=null;h.ready=false;retry(h);}
      else if(!h.socket&&!h.timer)void connect(h);
    }
  }
  function status(){return Object.fromEntries([...hubs.values()].map(h=>[h.server,{connected:h.ready,since:h.since||null,error:h.error||''}]));}
  // Heartbeat: keeps the connection (and the extension's worker) alive.
  const beat=setInterval(()=>{for(const h of hubs.values())if(h.ready){send(h,{type:'ping'});void sendTabs(h);}void sync();},20000);
  beat?.unref?.();
  for(const event of [c.tabs.onCreated,c.tabs.onRemoved,c.tabs.onActivated,c.tabs.onReplaced])event?.addListener(tabsChanged);
  c.tabs.onUpdated?.addListener((_id,change)=>{if(change.url||change.title||change.status==='complete')tabsChanged();});
  return {sync,status,close};
}
