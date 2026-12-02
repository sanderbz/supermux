import test from 'node:test';
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {JSDOM} from '../../web/node_modules/jsdom/lib/api.js';
import {endpointOrigin,permissionFor} from '../src/shared.js';

// Settings are "URL + code" and nothing else.
const html=await readFile(new URL('../src/options.html',import.meta.url),'utf8');
const script=(await readFile(new URL('../src/options.js',import.meta.url),'utf8')).replace(/^import[^\n]*\n/m,'');
const settle=()=>new Promise(resolve=>setTimeout(resolve,20));
function page({granted=true,servers=[],connect}={}){
 const dom=new JSDOM(html,{url:'https://extension.test/options.html',runScripts:'outside-only'});
 const w=dom.window,calls=[],asked=[];
 w.endpointOrigin=endpointOrigin;w.permissionFor=permissionFor;
 w.chrome={permissions:{request:async p=>{asked.push(p);return granted;}},runtime:{sendMessage:async m=>{
  calls.push(m);
  if(m.type==='agents.status')return {ok:true,data:{default_server:'',servers,pending:[]}};
  if(m.type==='agents.connect')return connect?connect(m):{ok:true,data:{connected:true}};
  if(m.type==='agents.off')return {ok:true,data:true};
  return {ok:false,error:'unexpected '+m.type};
 }}};
 w.eval(script);
 return {dom,w,calls,asked,$:id=>w.document.getElementById(id)};
}
const submit=async p=>{p.$('connect').dispatchEvent(new p.w.Event('submit',{bubbles:true,cancelable:true}));await settle();};

test('the page asks only for the address and the code',async()=>{
 const p=page();await settle();
 const fields=[...p.w.document.querySelectorAll('input')].map(i=>i.id);
 assert.deepEqual(fields,['server','code']);
 assert.equal(p.w.document.querySelectorAll('button').length,1,'one button: Connect');
 assert.doesNotMatch(p.w.document.body.textContent,/All websites|This website|24 h|Change agent/);
 p.dom.window.close();
});
test('address + code connects all agents on that server',async()=>{
 const p=page();await settle();
 p.$('server').value='https://mini.example.ts.net/';p.$('code').value='123 456';
 await submit(p);
 assert.deepEqual(JSON.parse(JSON.stringify(p.asked)),[{origins:['https://mini.example.ts.net/*']}]);
 const connect=p.calls.find(c=>c.type==='agents.connect');
 assert.equal(connect.server,'https://mini.example.ts.net');assert.equal(connect.code,'123 456');
 assert.match(p.$('status').textContent,/Connected/);
 assert.equal(p.$('code').value,'');
 p.dom.window.close();
});
test('connected servers are listed with Disconnect',async()=>{
 const p=page({servers:[{server:'https://mini.example.ts.net',connected:true},{server:'https://strato.example.ts.net',connected:false}]});await settle();
 const items=[...p.$('servers').children].map(li=>li.textContent);
 assert.deepEqual(items,['mini.example.ts.netConnectedDisconnect','strato.example.ts.netReconnecting…Disconnect']);
 p.$('servers').children[1].querySelector('button').click();await settle();
 assert.deepEqual(p.calls.filter(c=>c.type==='agents.off').map(c=>c.server),['https://strato.example.ts.net']);
 p.dom.window.close();
});
test('a refused permission or a bad address says so and sends nothing',async()=>{
 let p=page({granted:false});await settle();
 p.$('server').value='https://mini.example.ts.net';p.$('code').value='123456';await submit(p);
 assert.match(p.$('status').textContent,/did not grant/);assert.equal(p.calls.some(c=>c.type==='agents.connect'),false);
 p.dom.window.close();
 p=page();await settle();
 p.$('server').value='ftp://nope';p.$('code').value='123456';await submit(p);
 assert.notEqual(p.$('status').textContent,'');assert.equal(p.asked.length,0);
 p.dom.window.close();
 p=page({connect:()=>({ok:false,error:'this code is wrong, already used or expired; Supermux shows a new one'})});await settle();
 p.$('server').value='https://mini.example.ts.net';p.$('code').value='000000';await submit(p);
 assert.match(p.$('status').textContent,/wrong, already used or expired/);
 p.dom.window.close();
});
