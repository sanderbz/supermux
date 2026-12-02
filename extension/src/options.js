// Settings: "URL + code", nothing else. Supermux shows its address and a code;
// entering both here lets every agent on that server use this Chrome.
import {endpointOrigin,permissionFor} from './shared.js';
const $=id=>document.getElementById(id);
const status=message=>$('status').textContent=message;
async function request(type,extra={}){const r=await chrome.runtime.sendMessage({type,...extra});if(!r?.ok)throw Object.assign(new Error(r?.error||'Extension unavailable.'),{status:r?.status});return r.data;}
const host=url=>url.replace(/^https?:\/\//,'');
async function render(){
 let st;try{st=await request('agents.status');}catch(e){status(e.message);return;}
 const list=$('servers');list.replaceChildren();
 for(const s of st.servers){
  const li=document.createElement('li'),name=document.createElement('span'),state=document.createElement('span'),off=document.createElement('button');
  name.className='server';name.textContent=host(s.server);
  state.className=s.connected?'on':'off';state.textContent=s.connected?'Connected':s.error||'Reconnecting…';
  off.className='quiet';off.type='button';off.textContent='Disconnect';
  off.addEventListener('click',async()=>{off.disabled=true;try{await request('agents.off',{server:s.server});status('Disconnected from '+host(s.server)+'.');}catch(e){status(e.message);}await render();});
  li.append(name,state,off);list.append(li);
 }
 if(!$('server').value&&!st.servers.length&&st.default_server)$('server').value=st.default_server;
}
$('connect').addEventListener('submit',async event=>{
 event.preventDefault();status('');
 let server;try{server=endpointOrigin($('server').value.trim());}catch(e){status(e.message);return;}
 // Requested from the user's click, before any asynchronous work.
 const permission=chrome.permissions.request({origins:[permissionFor(server)]});
 $('connect-button').disabled=true;
 try{
  if(!await permission)throw new Error('Chrome did not grant access to this address. Click Connect again and allow it.');
  await request('agents.connect',{server,code:$('code').value});
  $('server').value='';$('code').value='';status('Connected. Your agents can use this Chrome now.');
 }catch(e){status(e.message);}
 finally{$('connect-button').disabled=false;}
 await render();
});
void render();
const beat=setInterval(()=>void render(),5000);beat?.unref?.();
