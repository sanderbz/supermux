import assert from 'node:assert/strict';
// Browser control lives in the toolbar popup (control.html). Playwright cannot
// click a real action popup, so the tests open the same page in a tab and name
// the controlled tab with ?tab=<id>.
export async function openPopup(context,worker,tabId){
  const popup=await context.newPage();
  await popup.goto(`chrome-extension://${new URL(worker.url()).host}/control.html?tab=${tabId}`);
  await popup.locator('#state:not(:empty)').waitFor();
  return popup;
}
// Clicks Allow control / Stop in the popup, then returns to the website tab.
export async function press(popup,page,action){
  await popup.bringToFront();
  await popup.locator(`#control[data-action="${action}"]:not([disabled])`).click();
  await page.bringToFront();
}
export const control=popup=>popup.locator('#control').evaluate(b=>b.hidden?null:b.textContent);
export async function icon(worker,tabId){
  return worker.evaluate(async tabId=>({text:await chrome.action.getBadgeText({tabId}),popup:(await chrome.action.getPopup({tabId})).replace(/^chrome-extension:\/\/[^/]+\//,''),color:(await chrome.action.getBadgeBackgroundColor({tabId})).slice(0,3).join(','),title:await chrome.action.getTitle({tabId})}),tabId);
}
// While control runs nothing of the extension may cover the page: a page button
// fixed at top:14px;right:14px must take a real (trusted) mouse click.
export async function cornerIsFree(page){
  await page.bringToFront();
  await page.evaluate(()=>{
    if(document.querySelector('#supermux-corner-probe'))return;
    const b=document.createElement('button');b.id='supermux-corner-probe';b.textContent='Corner';
    b.style.cssText='position:fixed;top:14px;right:14px;width:120px;height:36px;margin:0;z-index:1';
    b.addEventListener('click',e=>{window.__cornerClicks=(window.__cornerClicks||0)+1;window.__cornerTrusted=e.isTrusted;});
    document.body.append(b);
  });
  const state=await page.evaluate(()=>{
    const b=document.querySelector('#supermux-corner-probe'),r=b.getBoundingClientRect(),x=r.x+r.width/2,y=r.y+r.height/2;
    // Every element the extension could add to a page; only the (paused,
    // click-through) annotation overlay may exist.
    const own=[...document.querySelectorAll('[data-supermux-control],[data-supermux-overlay]')].map(el=>({control:el.hasAttribute('data-supermux-control'),visibility:getComputedStyle(el).visibility,pointer:getComputedStyle(el).pointerEvents}));
    return {x,y,right:innerWidth-r.right,top:r.top,hit:document.elementFromPoint(x,y)?.id,own,clicks:window.__cornerClicks||0};
  });
  assert.equal(state.top,14);assert.equal(state.right,14);
  assert.equal(state.own.some(o=>o.control),false,'no [data-supermux-control] element on the page');
  for(const o of state.own)assert.deepEqual([o.visibility,o.pointer],['hidden','none'],'an open annotation overlay is paused and click-through');
  assert.equal(state.hit,'supermux-corner-probe','the top-right corner belongs to the page');
  await page.mouse.click(state.x,state.y);
  const after=await page.evaluate(()=>({clicks:window.__cornerClicks||0,trusted:window.__cornerTrusted}));
  assert.equal(after.clicks,state.clicks+1,'the page button received the click');assert.equal(after.trusted,true);
}
