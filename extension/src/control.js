// Toolbar popup for browser control. Nothing is drawn on the page; this popup
// shows which agent may control the tab and offers Allow control / Stop. As a
// real action popup it acts on the active tab; ?tab=<id> names one explicitly.
const $=id=>document.getElementById(id);
const requested=Number.parseInt(new URL(location.href).searchParams.get('tab')||'',10);
let tabId=Number.isInteger(requested)&&requested>=0?requested:null,state=null,busy=false,message='';
const until=ms=>new Date(ms).toLocaleString([],{weekday:'short',hour:'2-digit',minute:'2-digit'});
const clock=ms=>new Date(ms).toLocaleTimeString([],{hour:'2-digit',minute:'2-digit'});
async function request(type){
  const reply=await chrome.runtime.sendMessage({type,tabId});
  if(!reply?.ok)throw Object.assign(new Error(reply?.error||'Supermux is unavailable. Reload the extension.'),{code:reply?.code});
  return reply.data;
}
const on=()=>['starting','active','reconnecting'].includes(state?.state);
function render(){
  const active=on()||state?.state==='stopping',all=state?.scope==='all',paired=!!state?.paired;
  $('agent').textContent=!state?'Loading…':state.supported===false?'Browser control unavailable':paired?state.session_label||state.session||'Your agent':'No agent connected';
  $('company').textContent=paired?state.company_label||'':'';
  $('scope').hidden=!paired;$('scope').classList.toggle('all',all);
  $('scope').textContent=all?`All websites${state?.expires_at?` · until ${until(state.expires_at)}`:''}`:'This website';
  const elsewhere=!!state?.current_site&&(all||state.current_site!==state.site);
  const where=elsewhere?` on ${state.current_site.replace(/^https?:\/\//,'')}`:'';
  $('state').textContent=!state?'':state.supported===false?'Browser control requires Chrome 125 or newer.':state.state==='starting'?'Starting control…':state.state==='stopping'?'Stopping…':state.state==='reconnecting'?'Reconnecting to Supermux…':state.state==='active'?`Controlling this ${state.popup?'popup':'tab'}${where}${!all&&state.lease_expires_at?` · until ${clock(state.lease_expires_at)}`:''}`:!state.regular?'Open a regular website to use Supermux.':paired?'Not controlling this tab':'This website is not connected to a Supermux agent.';
  $('state').classList.toggle('on',state?.state==='active');$('state').classList.toggle('all',all);
  const notice=message||(!active&&state?.error)||'';$('message').hidden=!notice;$('message').textContent=notice;
  const control=$('control');control.hidden=!state||state.supported===false||!active&&(!paired||!state.regular);
  control.dataset.action=active?'stop':'allow';control.textContent=active?'Stop':'Allow control';control.classList.toggle('stop',active);
  // Stop stays available while control is still starting.
  control.disabled=state?.state==='stopping'||busy&&!active;
  // One click: the owner's pairing becomes All websites for 24 hours (no code).
  const allSites=$('all-sites');allSites.hidden=!state||state.supported===false||!paired||!state.regular||state.owner_paired===false||state.state==='stopping';
  allSites.disabled=busy;allSites.textContent=all?'Renew All websites · 24 h':'All websites · 24 h';
  $('annotate').hidden=!state?.regular;$('settings').hidden=!state?.regular;
  $('settings').textContent=paired?'Change agent / settings':'Connect this website';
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
  const stopping=type==='popup.stop';
  if(busy&&!stopping)return;
  if(!stopping)busy=true;
  message='';if(type==='popup.start'||type==='popup.allSites')state={...state,state:'starting'};render();
  try{
    const result=await request(type);
    if(close){window.close();return;}
    if(result&&typeof result==='object')state={...state,...result};
  }catch(e){if(e.code!=='control_stopped')message=e.message;}
  finally{if(!stopping)busy=false;}
  await refresh();
}
$('control').addEventListener('click',()=>void act($('control').dataset.action==='stop'?'popup.stop':'popup.start'));
$('all-sites').addEventListener('click',()=>void act('popup.allSites'));
$('annotate').addEventListener('click',()=>void act('popup.annotate',true));
$('settings').addEventListener('click',()=>void act('popup.settings',true));
chrome.runtime.onMessage.addListener((m,sender)=>{
  if(sender.id!==chrome.runtime.id||m?.type!=='control.changed'||m.tabId!==tabId||busy)return;
  state={...state,...m.state};render();
});
window.addEventListener('focus',()=>void refresh());
render();void refresh();
