// Toolbar popup. With Supermux connected for all agents there is nothing to
// set here: it says whether an agent is controlling this tab (with Stop), and
// offers Annotate and Settings. As a real action popup it acts on the active
// tab; ?tab=<id> names one explicitly.
const $=id=>document.getElementById(id);
const requested=Number.parseInt(new URL(location.href).searchParams.get('tab')||'',10);
let tabId=Number.isInteger(requested)&&requested>=0?requested:null,state=null,busy=false,message='';
async function request(type){
  const reply=await chrome.runtime.sendMessage({type,tabId});
  if(!reply?.ok)throw Object.assign(new Error(reply?.error||'Supermux is unavailable. Reload the extension.'),{code:reply?.code});
  return reply.data;
}
const on=()=>['starting','active','reconnecting'].includes(state?.state);
const host=url=>url.replace(/^https?:\/\//,'');
function render(){
  const active=on()||state?.state==='stopping',servers=state?.agents||[];
  const connected=servers.filter(s=>s.connected);
  $('agent').textContent=!state?'Loading…':state.supported===false?'Browser control unavailable':servers.length?'All your agents':'Supermux is not connected';
  $('company').textContent=servers.map(s=>host(s.server)+(s.connected?'':' (offline)')).join(' · ');
  $('state').textContent=!state?'':state.supported===false?'Browser control requires Chrome 125 or newer.':state.state==='starting'?'An agent is starting control…':state.state==='stopping'?'Stopping…':state.state==='reconnecting'?'Reconnecting to Supermux…':state.state==='active'?'An agent is controlling this tab.':!servers.length?'Open Settings and enter your Supermux address and code.':!connected.length?'Reconnecting to Supermux…':'Your agents can use this tab when they need it.';
  $('state').classList.toggle('on',state?.state==='active');
  const notice=message||(!active&&state?.error)||'';$('message').hidden=!notice;$('message').textContent=notice;
  $('control').hidden=!active;$('control').disabled=state?.state==='stopping';
  $('annotate').hidden=!state?.regular;
  $('hint').hidden=!active;
}
async function refresh(){
  try{
    if(tabId===null){const [tab]=await chrome.tabs.query({active:true,currentWindow:true});if(!tab?.id&&tab?.id!==0)throw new Error('Open a website tab first.');tabId=tab.id;}
    state=await request('popup.status');
  }catch(e){message=e.message;state=state||{state:'idle',regular:false};}
  render();
}
async function act(type,close){
  if(busy&&type!=='popup.stop')return;
  busy=true;message='';render();
  try{const result=await request(type);if(close){window.close();return;}if(result&&typeof result==='object')state={...state,...result};}
  catch(e){if(e.code!=='control_stopped')message=e.message;}
  finally{busy=false;}
  await refresh();
}
$('control').addEventListener('click',()=>void act('popup.stop'));
$('annotate').addEventListener('click',()=>void act('popup.annotate',true));
$('settings').addEventListener('click',()=>{void chrome.runtime.openOptionsPage();window.close();});
chrome.runtime.onMessage.addListener((m,sender)=>{
  if(sender.id!==chrome.runtime.id||m?.type!=='control.changed'||m.tabId!==tabId||busy)return;
  state={...state,...m.state};render();
});
window.addEventListener('focus',()=>void refresh());
render();void refresh();
