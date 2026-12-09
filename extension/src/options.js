// Connect screen. Connected is the main state: which Supermux servers can use
// this Chrome, live. The address + code form shows only when nothing is
// connected yet, or when the owner adds another server.
import {endpointOrigin,permissionFor} from './shared.js';

const $=id=>document.getElementById(id);
const OFFLINE_AFTER_MS=60000;
let servers=[],shownKey='',loaded=false,adding=false,busy=false,confirming=null,fresh=null,freshTimer=null,defaultServer='';

async function request(type,extra={}){
  const r=await chrome.runtime.sendMessage({type,...extra});
  if(!r?.ok)throw Object.assign(new Error(r?.error||'The extension is not responding. Reload it in chrome://extensions.'),{status:r?.status});
  return r.data;
}
const host=url=>url.replace(/^https?:\/\//,'').replace(/\/$/,'');
// "macmini.tail1234.ts.net" -> "macmini"; an IP or localhost stays whole.
const nameOf=url=>{const h=host(url).replace(/:\d+$/,'');return /^[\d.]+$|^\[|^localhost$/.test(h)?host(url):h.split('.')[0];};
const ago=ms=>{const m=Math.round(ms/60000);return m<1?'less than a minute':m===1?'1 minute':m<60?`${m} minutes`:`${Math.round(m/60)} hours`;};
const day=ms=>new Date(ms).toLocaleString([],{day:'numeric',month:'short',hour:'2-digit',minute:'2-digit'});

// Server and Chrome errors, in plain words, next to the field they concern.
function explain(error,server){
  const m=String(error?.message||error||'');
  if(/wrong, already used or expired|code expired|does not exist/i.test(m))return {field:'code',text:'That code did not work. Codes work once and for 10 minutes. Use the code Supermux shows now.'};
  if(/six-digit/i.test(m))return {field:'code',text:'The code has 6 digits.'};
  if(/chat that showed this code is gone/i.test(m))return {field:'code',text:'The chat that showed this code was closed. Open Chrome in a chat again for a new code.'};
  if(/not made by the Supermux owner/i.test(m))return {field:'code',text:'Only the owner of this Supermux can connect Chrome. Ask them for a code.'};
  if(/too many/i.test(m))return {field:'form',text:'Too many tries. Wait a minute, then try again.'};
  if(/did not grant|Grant access/i.test(m))return {field:'form',text:'Chrome needs your OK to reach this address. Click Connect and choose Allow.'};
  if(/Could not reach/i.test(m))return {field:'server',text:`Can't reach ${server?host(server):'this address'}. Check the address, and that this computer is on Tailscale.`};
  if(/web page instead|was not found|too old/i.test(m))return {field:'server',text:'This address is not a Supermux server, or it runs an old version. Check the address, or update Supermux.'};
  if(/origin|HTTPS|Invalid URL/i.test(m))return {field:'server',text:'Use the address Supermux shows, like https://your-machine.tailnet.ts.net'};
  return {field:'form',text:m||'Something went wrong. Try again.'};
}
function showError(where,text){
  for(const [field,el] of [['server','server-error'],['code','code-error'],['form','status']]){
    const on=field===where&&!!text;$(el).hidden=!on;$(el).textContent=on?text:'';
    if(field!=='form')$(field).setAttribute('aria-invalid',String(on));
  }
}

function state(s){
  if(s.connected)return 'on';
  if(s.at&&Date.now()-s.at<20000&&!s.error)return 'wait';
  if(s.error)return 'off';
  return s.since&&Date.now()-s.since>OFFLINE_AFTER_MS?'off':'wait';
}
const ICON='<svg viewBox="0 0 24 24"><rect x="3" y="4" width="18" height="12" rx="2"/><path d="M8 20h8M12 16v4"/></svg>';

function machine(s){
  const li=document.createElement('li'),st=state(s);
  li.className='machine'+(fresh===s.server?' fresh':'');li.dataset.server=s.server;
  const detail=st==='on'?(s.at?`Connected since ${day(s.at)}`:'Connected')
    :s.error?s.error
    :st==='wait'?(s.at&&Date.now()-s.at<20000?'Connecting…':'Reconnecting…')
    :`Not reachable for ${ago(Date.now()-(s.since||Date.now()))}. Check that the computer is on and connected to Tailscale. It reconnects by itself.`;
  li.innerHTML=`<div class="icon">${ICON}</div><div class="who"><div class="name"><span></span><span class="pill ${st}">${st==='on'?'Connected':st==='wait'?(s.at&&Date.now()-s.at<20000?'Connecting':'Reconnecting'):'Offline'}</span></div><div class="host"></div><div class="detail ${s.error?'bad':''}"></div></div><div class="actions"></div>`;
  li.querySelector('.name span').textContent=nameOf(s.server);
  li.querySelector('.host').textContent=host(s.server);li.querySelector('.host').hidden=host(s.server)===nameOf(s.server);
  li.querySelector('.detail').textContent=detail;
  const actions=li.querySelector('.actions');
  if(/access is missing/i.test(s.error||'')){
    const allow=button('Allow access','quiet');
    allow.addEventListener('click',async()=>{if(await chrome.permissions.request({origins:[permissionFor(s.server)]}).catch(()=>false))void refresh();});
    actions.append(allow);
  }
  if(confirming===s.server){
    const box=document.createElement('div');box.className='confirm';
    const text=document.createElement('span');text.textContent=`Disconnect ${nameOf(s.server)}? Its agents stop using this Chrome right away. You can connect again with a new code.`;
    const yes=button('Disconnect','danger'),no=button('Keep','quiet');
    yes.addEventListener('click',async()=>{yes.disabled=no.disabled=true;try{await request('agents.off',{server:s.server});}catch(e){showError('form',e.message);}confirming=null;await refresh();});
    no.addEventListener('click',()=>{confirming=null;draw();});
    box.append(text,yes,no);li.append(box);
    queueMicrotask(()=>no.focus());
  }else{
    const off=button('Disconnect','text');
    off.addEventListener('click',()=>{confirming=s.server;draw();});
    actions.append(off);
  }
  return li;
}
function button(label,kind){const b=document.createElement('button');b.type='button';b.className=kind;b.textContent=label;return b;}

function draw(){
  if(!loaded)return;
  const any=servers.length>0,live=servers.filter(s=>s.connected),showForm=!any||adding;
  const hero=$('hero');
  hero.dataset.state=!any?'empty':live.length||fresh?'ok':'warn';
  if(!any){
    $('headline').textContent='Let your agents use this Chrome';
    $('subline').textContent='Connect once. Every agent on that Supermux can then open tabs, read pages and fill in forms here, whenever it needs to.';
  }else if(fresh&&hero.classList.contains('celebrate')){
    $('headline').textContent=`Connected to ${nameOf(fresh)}`;
    $('subline').textContent='Your agents there can use this Chrome now. Nothing else to set up.';
  }else if(live.length){
    $('headline').textContent='Your agents can use this Chrome';
    $('subline').textContent=live.length===servers.length
      ?(servers.length===1?'Connected to 1 Supermux. Nothing else to set up.':`Connected to ${servers.length} Supermux servers. Nothing else to set up.`)
      :`${live.length} of ${servers.length} Supermux servers connected. The rest reconnect by themselves.`;
  }else{
    $('headline').textContent="Can't reach Supermux right now";
    $('subline').textContent='This Chrome stays connected. Agents can use it again as soon as Supermux is reachable.';
  }
  $('steps').hidden=any;
  const list=$('servers');list.hidden=!any;list.replaceChildren(...servers.map(machine));
  $('add').hidden=!any||adding;
  $('connect').hidden=!showForm;
  $('form-head').hidden=!any;
  $('cancel').hidden=!any;
}

async function refresh(force=false){
  try{
    const st=await request('agents.status');
    servers=st.servers||[];defaultServer=st.default_server||'';
    // Redraw only when something visible changed (storage changes often).
    const key=JSON.stringify(servers.map(s=>[s.server,state(s),s.error,s.at,s.connected?0:Math.floor((Date.now()-(s.since||0))/60000)]));
    if(loaded&&key===shownKey&&!force)return;
    shownKey=key;
    if(!loaded){
      loaded=true;
      const prefill=new URL(location.href).searchParams.get('server')||defaultServer;
      if(!servers.length&&prefill&&!$('server').value)$('server').value=prefill;
    }
  }catch(e){loaded=true;servers=[];showError('form',e.message);}
  draw();
}

// Pasting "https://host  123456" (address and code together) fills both.
$('server').addEventListener('paste',event=>{
  const text=event.clipboardData?.getData('text')||'';
  const code=text.match(/(?:^|\s)(\d{3}\s?\d{3})(?:\s|$)/),url=text.match(/https?:\/\/[^\s]+/);
  if(code&&url){event.preventDefault();$('server').value=url[0];$('code').value=code[1].replace(/\s/g,'').replace(/^(\d{3})(\d{3})$/,'$1 $2');$('connect-button').focus();}
});
// Without a scheme, assume https.
$('server').addEventListener('blur',()=>{const v=$('server').value.trim();if(v&&!/^https?:\/\//i.test(v))$('server').value='https://'+v;});
// "123456" reads as "123 456".
$('code').addEventListener('input',()=>{
  const digits=$('code').value.replace(/\D/g,'').slice(0,6);
  $('code').value=digits.length>3?digits.slice(0,3)+' '+digits.slice(3):digits;
  if($('code').getAttribute('aria-invalid')==='true')showError('',null);
});
$('server').addEventListener('input',()=>{if($('server').getAttribute('aria-invalid')==='true')showError('',null);});

$('add').addEventListener('click',()=>{adding=true;$('server').value='';$('code').value='';showError('',null);draw();$('server').focus();});
$('cancel').addEventListener('click',()=>{adding=false;showError('',null);draw();$('add').focus();});

$('connect').addEventListener('submit',async event=>{
  event.preventDefault();if(busy)return;
  showError('',null);
  let raw=$('server').value.trim();if(raw&&!/^https?:\/\//i.test(raw))raw='https://'+raw;
  let server;
  try{server=endpointOrigin(raw);}catch(e){showError('server',raw?explain(e).text:'Enter the address Supermux shows.');$('server').focus();return;}
  if($('code').value.replace(/\D/g,'').length!==6){showError('code','Enter the 6-digit code Supermux shows.');$('code').focus();return;}
  // Chrome asks for access from the click itself, before anything async.
  const permission=chrome.permissions.request({origins:[permissionFor(server)]});
  busy=true;$('connect-button').disabled=true;$('connect-button').classList.add('busy');$('connect-button').querySelector('.label').textContent='Connecting…';
  try{
    if(!await permission)throw new Error('Chrome did not grant access');
    await request('agents.connect',{server,code:$('code').value});
    $('server').value='';$('code').value='';adding=false;fresh=server;
    $('hero').classList.remove('celebrate');void $('hero').offsetWidth;$('hero').classList.add('celebrate');
    clearTimeout(freshTimer);freshTimer=setTimeout(()=>{fresh=null;$('hero').classList.remove('celebrate');draw();},8000);
  }catch(e){const x=explain(e,server);showError(x.field,x.text);(x.field==='form'?$('connect-button'):$(x.field)).focus();}
  finally{busy=false;$('connect-button').disabled=false;$('connect-button').classList.remove('busy');$('connect-button').querySelector('.label').textContent='Connect';}
  await refresh();
});

try{$('version').textContent='Extension '+chrome.runtime.getManifest().version;}catch{}
void refresh();
chrome.storage?.onChanged?.addListener?.((_c,area)=>{if(area==='local')void refresh();});
// The plain settings page: keep the live state current. (Tests load the
// script without a real page; they render once.)
if(location.protocol==='chrome-extension:'){const beat=setInterval(()=>{if(!busy&&!confirming)void refresh();},3000);beat?.unref?.();}
