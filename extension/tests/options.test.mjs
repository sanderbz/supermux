import test from 'node:test';
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {JSDOM} from '../../web/node_modules/jsdom/lib/api.js';
import {endpointOrigin,permissionFor} from '../src/shared.js';

// The Connect screen: connected is the main state; the address + code form
// shows when nothing is connected, or to add another Supermux.
const html=await readFile(new URL('../src/options.html',import.meta.url),'utf8');
const script=(await readFile(new URL('../src/options.js',import.meta.url),'utf8')).replace(/^import[^\n]*\n/m,'');
const settle=()=>new Promise(resolve=>setTimeout(resolve,20));
function page({granted=true,servers=[],connect,default_server=''}={}){
 const dom=new JSDOM(html,{url:'https://extension.test/options.html',runScripts:'outside-only'});
 const w=dom.window,calls=[],asked=[];
 w.endpointOrigin=endpointOrigin;w.permissionFor=permissionFor;
 w.chrome={permissions:{request:async p=>{asked.push(p);return granted;}},runtime:{getManifest:()=>({version:'0.8.0'}),sendMessage:async m=>{
  calls.push(m);
  if(m.type==='agents.status')return {ok:true,data:{default_server,servers,pending:[]}};
  if(m.type==='agents.connect'){const r=connect?connect(m):{ok:true,data:{connected:true}};if(r.ok)servers=[...servers,{server:m.server,connected:true,at:Date.now()}];return r;}
  if(m.type==='agents.off')return {ok:true,data:true};
  return {ok:false,error:'unexpected '+m.type};
 }}};
 w.eval(script);
 return {dom,w,calls,asked,$:id=>w.document.getElementById(id)};
}
const submit=async p=>{p.$('connect').dispatchEvent(new p.w.Event('submit',{bubbles:true,cancelable:true}));await settle();};
const shown=(p,id)=>!p.$(id).hidden;
const fill=(p,server,code)=>{p.$('server').value=server;p.$('code').value=code;};

test('nothing connected: three steps and the form, address prefilled',async()=>{
 const p=page({default_server:'https://mini.example.ts.net'});await settle();
 assert.ok(shown(p,'steps')&&shown(p,'connect'));
 assert.ok(!shown(p,'servers')&&!shown(p,'add')&&!shown(p,'cancel'));
 assert.equal(p.$('server').value,'https://mini.example.ts.net');
 assert.equal(p.$('hero').dataset.state,'empty');
 p.dom.window.close();
});
test('connected is the main state: the machine, no form, a small way to add another',async()=>{
 const p=page({servers:[{server:'https://macmini.tail1.ts.net',connected:true,at:Date.now()}]});await settle();
 assert.ok(!shown(p,'connect')&&!shown(p,'steps'));
 assert.equal(p.$('hero').dataset.state,'ok');
 assert.match(p.$('headline').textContent,/Your agents can use this Chrome/);
 const card=p.$('servers').querySelector('.machine');
 assert.equal(card.querySelector('.name span').textContent,'macmini');
 assert.match(card.textContent,/Connected/);
 p.$('add').click();await settle();
 assert.ok(shown(p,'connect')&&shown(p,'form-head')&&shown(p,'cancel'));
 assert.equal(p.$('server').value,'','adding starts empty');
 p.$('cancel').click();await settle();
 assert.ok(!shown(p,'connect')&&shown(p,'add'));
 p.dom.window.close();
});
test('address + code connects, and the page celebrates the new machine',async()=>{
 const p=page();await settle();
 fill(p,'mini.example.ts.net','123456');
 await submit(p);
 assert.deepEqual(JSON.parse(JSON.stringify(p.asked)),[{origins:['https://mini.example.ts.net/*']}],'https:// assumed');
 const connect=p.calls.find(c=>c.type==='agents.connect');
 assert.equal(connect.server,'https://mini.example.ts.net');
 assert.ok(p.$('hero').classList.contains('celebrate'));
 assert.equal(p.$('headline').textContent,'Connected to mini');
 assert.ok(!shown(p,'connect'),'the form goes away');
 p.dom.window.close();
});
test('errors are plain and sit next to the field they concern',async()=>{
 let p=page({connect:()=>({ok:false,error:'this code is wrong, already used or expired; Supermux shows a new one'})});await settle();
 fill(p,'https://mini.example.ts.net','000000');await submit(p);
 assert.ok(shown(p,'code-error'));assert.match(p.$('code-error').textContent,/did not work/);
 assert.equal(p.$('code').getAttribute('aria-invalid'),'true');
 p.dom.window.close();
 p=page({granted:false});await settle();
 fill(p,'https://mini.example.ts.net','123456');await submit(p);
 assert.match(p.$('status').textContent,/Allow/);assert.equal(p.calls.some(c=>c.type==='agents.connect'),false);
 p.dom.window.close();
 p=page();await settle();
 fill(p,'https://mini.example.ts.net','12');await submit(p);
 assert.match(p.$('code-error').textContent,/6-digit/);assert.equal(p.asked.length,0);
 p.dom.window.close();
});
test('Disconnect asks first, then disconnects',async()=>{
 const p=page({servers:[{server:'https://mini.example.ts.net',connected:true},{server:'https://strato.example.ts.net',connected:false,since:Date.now()-5*60000}]});await settle();
 const strato=[...p.$('servers').children][1];
 assert.match(strato.textContent,/Offline/);
 strato.querySelector('.actions button').click();await settle();
 assert.equal(p.calls.some(c=>c.type==='agents.off'),false,'no disconnect without confirming');
 const confirm=[...p.$('servers').children][1].querySelector('.confirm .danger');
 confirm.click();await settle();
 assert.deepEqual(p.calls.filter(c=>c.type==='agents.off').map(c=>c.server),['https://strato.example.ts.net']);
 p.dom.window.close();
});
