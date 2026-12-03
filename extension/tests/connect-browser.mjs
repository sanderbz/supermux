// The Connect screen (options.html) in real Chromium against a fixture
// server: a wrong code is explained next to the code field, the right code
// connects (hub WebSocket ready), connected becomes the main state after a
// reload, and Disconnect asks first and then revokes.
import {chromium} from '../../web/node_modules/playwright/index.mjs';
import {createRequire} from 'node:module';
import {mkdtemp,rm,cp,readFile,writeFile} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {fileURLToPath} from 'node:url';
import {createServer} from 'node:http';
import assert from 'node:assert/strict';
const {wsServer:WebSocketServer}=createRequire(import.meta.url)('../../web/node_modules/playwright-core/lib/utilsBundle.js');
const stage=name=>console.log('connect fixture:',name);
const profile=await mkdtemp(join(tmpdir(),'supermux-connect-'));
let context,server,wss,hubs=0,revoked=0;
async function until(check,label){const end=Date.now()+15000;let error;while(Date.now()<end){try{const v=await check();if(v!==false)return v;}catch(e){error=e;}await new Promise(r=>setTimeout(r,50));}throw new Error(`${label}: ${error?.message||'timed out'}`);}
try{
  server=createServer((req,res)=>{
    let body='';req.on('data',c=>body+=c);req.on('end',()=>{
      res.setHeader('Content-Type','application/json');res.setHeader('Access-Control-Allow-Origin','*');
      if(req.method==='POST'&&req.url==='/api/browser/connect'){
        if(JSON.parse(body).code!=='123456'){res.statusCode=409;res.end(JSON.stringify({ok:false,error:'this code is wrong, already used or expired; Supermux shows a new one'}));return;}
        res.end(JSON.stringify({ok:true,data:{id:'bb_fixture',agents:'all',scope:'all',origin:site,token:'t'.repeat(43),session:'demo-bot',session_label:'demo-bot',expires_at:null}}));return;
      }
      if(req.method==='POST'&&req.url==='/api/browser/bindings/bb_fixture/revoke'){revoked++;res.end('{"ok":true,"data":true}');return;}
      res.statusCode=404;res.end('{"ok":false,"error":"not found"}');
    });
  });
  wss=new WebSocketServer({server,path:'/api/browser/control/hub'});
  wss.on('connection',ws=>ws.on('message',data=>{const m=JSON.parse(data.toString());
    if(m.type==='hub'){assert.equal(m.binding_id,'bb_fixture');hubs++;ws.send('{"type":"ready"}');}
    if(m.type==='ping')ws.send('{"type":"pong"}');}));
  await new Promise(r=>server.listen(0,'127.0.0.1',r));var site=`http://127.0.0.1:${server.address().port}`;
  const extension=join(profile,'extension');await cp(fileURLToPath(new URL('../dist/',import.meta.url)),extension,{recursive:true});
  const manifest=JSON.parse(await readFile(join(extension,'manifest.json'),'utf8'));manifest.host_permissions=['http://127.0.0.1/*'];await writeFile(join(extension,'manifest.json'),JSON.stringify(manifest));
  stage('launch');context=await chromium.launchPersistentContext(profile,{...(process.env.SUPERMUX_TEST_CHROME?{executablePath:process.env.SUPERMUX_TEST_CHROME,ignoreDefaultArgs:['--disable-extensions']}:{channel:'chromium'}),headless:process.env.HEADED!=='1',args:[`--disable-extensions-except=${extension}`,`--load-extension=${extension}`],viewport:{width:1280,height:900}});
  const worker=context.serviceWorkers()[0]||await context.waitForEvent('serviceworker');
  const page=await context.newPage();await page.goto(`chrome-extension://${new URL(worker.url()).host}/options.html`);
  stage('nothing connected');await until(async()=>await page.locator('#steps').isVisible(),'first-run steps');
  assert.equal(await page.locator('#connect').isVisible(),true);assert.equal(await page.locator('#servers').isVisible(),false);
  stage('wrong code');await page.fill('#server',site);await page.fill('#code','000000');await page.click('#connect-button');
  await until(async()=>/did not work/.test(await page.locator('#code-error').innerText()),'wrong-code message under the code field');
  stage('connect');await page.fill('#code','123 456');await page.click('#connect-button');
  await until(async()=>/Connected to/.test(await page.locator('#headline').innerText()),'celebration headline');
  assert.equal(await page.locator('#connect').isVisible(),false,'the form goes away once connected');
  await until(async()=>(await page.locator('.machine .pill.on').count())===1,'live hub: Connected pill');assert.ok(hubs>=1);
  stage('connected is the main state');await page.reload();
  await until(async()=>/Your agents can use this Chrome/.test(await page.locator('#headline').innerText()),'connected hero after reload');
  assert.equal(await page.locator('#add').isVisible(),true);assert.equal(await page.locator('#connect').isVisible(),false);
  stage('disconnect asks first');await page.locator('.machine .actions button',{hasText:'Disconnect'}).click();
  assert.equal(revoked,0,'no revoke before confirming');await page.locator('.machine .confirm .danger').click();
  await until(async()=>revoked===1&&await page.locator('#steps').isVisible(),'revoked and back to first run');
  console.log(JSON.stringify({passed:'Connect screen: first run, wrong code, connect + live hub, connected main state, disconnect with confirm'}));
}finally{stage('cleanup');await context?.close();for(const c of wss?.clients||[])c.terminate();wss?.close();server?.closeAllConnections?.();await new Promise(r=>server?.close(r)||r());await rm(profile,{recursive:true,force:true});}
