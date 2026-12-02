# Supermux · Point & tell

A Chrome Manifest V3 extension for website feedback. Pick DOM elements, draw a circle, or select an area; add notes; send directly to the Supermux chat paired with that website.

## Try it

```sh
cd extension
npm run build
```

Download the ZIP from your Claude or Codex agent’s **Settings → Feedback Chrome Extension** card and unzip it, or build locally as above. Installation requires desktop Chrome; pairing and connection management are also available from the phone.

Open `chrome://extensions`, enable **Developer mode**, choose **Load unpacked**, and select `extension/dist`. Pin Supermux to the toolbar. Open a regular HTTP/HTTPS website and click its icon. Local annotation and screenshot review work before connecting a server.

**⌘ P / Ctrl P** picks an element, **⌘ D / Ctrl D** draws, **⌘ R / Ctrl R** selects an area (⌘ on Mac, Ctrl on Windows/Linux). Shortcuts leave text fields and their native undo untouched. Click a numbered pin to edit; **⌘/Ctrl Enter** finishes a note; **⌘/Ctrl Z** undoes; **Escape** closes a note, review, or the overlay. Drafts recover on the same page. Notes follow page scrolling. Finish a note while visible to save its crop. The round **Send** button captures the current viewport and sends the notes directly to the paired chat. Sending requires at least one written note and a website connection. A failed send keeps its frozen screenshot and retry identity. The optional screenshot icon opens the saved overview and crops; click either to inspect the full image or actual pixels. Escape closes the viewer and returns focus to its preview.

For a standalone design preview, open `extension/preview/index.html` in a browser. It runs the production overlay with a simulated worker and page capture.

## Connect a chat

Use the overlay’s connection control. On first use, enter your Supermux endpoint (prefer your Tailscale HTTPS address; localhost and private Tailscale HTTP are supported) and grant access to that exact server. For another website, the saved server starts pairing automatically. In the intended Supermux chat choose **Pair browser**, then enter the extension’s four-digit code. Return to extension settings, check the displayed website and agent, and click **Connect and allow control**. That one click confirms the connection and starts control on the tab you paired from, if it is still on that website. **Connect without control** connects for feedback only. If Connect reports an HTML page or a missing browser feedback API, verify the server address and update the Supermux server with browser feedback support; an older dashboard alone cannot accept pairing codes. Install the same extension once for all accessible agents and companies. Each website origin remembers its own chat. **Change agent** pairs a new destination without removing connections for other websites. Disconnect individual bindings from the chat sheet; **Reset server** in extension settings removes all local bindings and server permission.

## Capture and delivery

Server credentials stay in the background worker and trusted extension storage; public connection details never include them. Screenshots preserve the visible page as Chrome renders it, including inputs, editable content, private elements, and embedded frames. Query and hash context are preserved. Native password fields retain Chrome’s own display. The extension does not read hidden form values or executable markup.

The agent receives a clean overview, a matching numbered overview, and one crop per note. Crops read from the original capture before overview downsampling, preserve native text detail up to 1400 × 1000 pixels, and shrink adaptively to stay inside image and request budgets. Explicit note numbers match the numbered overview and the delivered crop filenames. Each new crop records its capture time, viewport, original note geometry, drawing points, and the exact padded/clipped crop bounds.

Screenshots and crops freeze their capture coordinates. A viewport or active-tab change cancels capture. Offscreen notes use their previously saved image and capture context; deleting an earlier note updates its displayed number without changing the crop’s provenance. Older saved drafts remain readable; their original capture context and matching numbered overview may be unavailable. Offscreen notes are labeled outside the current full screenshot. Failed sends preserve the draft and client id for idempotent retry. Each submission keeps its original agent for retries and status checks, even if the website is subsequently connected to a different agent. Resetting the server invalidates old submission credentials instead of redirecting retries. “Queued” means received by Supermux; “Delivered” appears only after server status becomes `sent`.

Drafts deduplicate repeated image pixels and adapt saved crop sizes to a combined 10 MiB image budget while retaining every note and its capture context. The extension requests `unlimitedStorage` to support detailed screenshots, then enforces its own limits: 48 MiB per packed draft, 80 MiB across retained drafts, and seven days of retention. Older drafts are pruned after a new draft saves successfully. Sending waits for that save; a storage failure keeps the previous saved draft and displays a retry message.

Submission recovery stores only small destination and receipt records, never extra screenshot copies. It retains at most 2,048 records or 4 MiB and does not evict old attempts, so a forgotten retry cannot silently target a different agent. At capacity, new sends stop with the draft preserved.

## Verify

```sh
npm run build
npm test
npm run test:e2e
npm run test:control
npm run test:robust
npm run showcase
```

Brand assets use the canonical blue chevrons from `brand/logo-supermux.svg`, `web/src/brand/logo.svg`, and `web/public/icon.svg`. Toolbar PNGs are checked in at 16, 32, 48, and 128 pixels; normal builds copy these assets without a rasterizer dependency.

Node tests use the workspace’s `web/node_modules/jsdom`. The browser suite uses a persistent Chromium extension context and CDP to inspect the production closed shadow root. It checks actual document and overflow-container scrolling against SVG outlines, drawing points, pins, and the selected editor; fixed/sticky elements and restored DOM anchors after reload are included. Run `npm run build && npm run test:e2e` on a host that permits Chromium to launch; Node geometry tests alone do not verify browser layout. No production dependencies or bundler are required.

The showcase command opens a local example website, annotates it with the built extension, and captures the production annotation UI to `docs/screenshots/browser-feedback.png`. It requires Chromium with extension support and is also available in the browser feedback showcase GitHub Actions workflow.

## Browser control

Chrome 125 or newer is required. Right after pairing, **Connect and allow control** does this for the tab you paired from. Later, on a paired website, click the Supermux toolbar icon: its popup shows the connected agent, the scope (**This website** or **All websites · until …**), the state and the last reason control ended, and offers **Allow control** to attach Chrome’s debugger to that tab, **Annotate this page** and **Change agent / settings**. The connected agent can inspect the page and run trusted clicks, typing, keys, scrolling, same-site navigation and page JavaScript. Screenshots are taken only when requested. **Stop** in the same popup detaches control, and so does **Cancel** in Chrome’s own “is being debugged” bar; changing the website, connected agent or server also ends the grant.

Since 0.5.0 the extension draws nothing on the page for browser control. Chrome’s debugging bar is the on-page signal; the toolbar icon shows an **ON** badge while control runs (red for All websites, dark green for one website) and its tooltip names the agent and scope. On a tab of a paired (or controlled) website a click on the icon opens that popup instead of the annotation overlay; on every other tab it still opens the overlay, and **Alt Shift A** always annotates. The owner can instead pair **All websites** in one click (24-hour hard expiry, blocklist of account, payment, bank, government and password-manager sites plus the Supermux server itself): choosing it requests the code at once and control starts as soon as the owner claims it. On a tab with a pairing the owner made, the popup's **All websites · 24 h** turns it into All websites for 24 hours without a code; see `docs/BROWSER_FEEDBACK.md`. An interrupted batch is not replayed automatically.

Since 0.5.1 control heals itself. A debugger detach other than Chrome's **Cancel** re-attaches (at most three times a minute), a replaced tab keeps control, and a dropped WebSocket reconnects with backoff for about a minute under the same lease, so a current server keeps the agent's target. Popups and new tabs the controlled tab opens are controlled too, as their own targets naming their opener (any allowed website for All websites, the same website otherwise); closing one ends only that one. Against an older server the extension still works: a reconnect gets a new target, and popups are not controlled.

The existing website/company/agent binding supplies authority. Each activation gets a new target, so a previous tab grant cannot silently move to another tab. Control includes page JavaScript; it is not a network sandbox. Pairing and bearer tokens remain in the extension worker.

`npm run test:control` runs a disposable local React page through the production extension in real Chromium. It verifies Allow/Stop through the toolbar popup page, the badge, that nothing covers a page button in the top-right corner, a debugger detach healing three times and the fourth within a minute ending control, trusted input, nested frames, stale references, navigation, screenshot scroll offsets and cancellation, then reports 20 alternating local batch-versus-separate trials. The benchmark reports request/result counts and UTF-8 command, progress and result bytes; it does not simulate remote latency. The script captures `docs/screenshots/browser-control.png`.

`npm run test:robust` runs local fixture websites in real Chromium (host names mapped to 127.0.0.1): a one-website pairing that does not follow a popup to another website, one-click **All websites · 24 h** in the popup, a 302 chain across three hosts in the controlled tab, a login popup that redirects across three hosts, posts back to its opener and closes itself, a popup landing on a blocked site (never attached) and one redirecting there later (ends only itself), and a WebSocket dropped by the server, also while it refuses connections for a few seconds, reconnecting to the same target.

## All my agents

One switch per Supermux server lets every agent on that server use this Chrome, with no click per tab or per agent.

- **Turn it on:** extension settings → **All my agents** → enter the server address → **Turn on**. As the owner, enter the four-digit code once in any chat on that server (**Pair browser**). Do this for each server, for example the mini and Strato.
- **What agents can do:**
  - `browser_connected_tabs` lists the owner's open tabs under `tabs`.
  - `browser_tab` starts control on a tab by `tab_id`, by `match` (a host or part of a URL), or opens a new background tab with `url`. On the command line this is `supermux-browser use <tab_id|host>` or `supermux-browser open <url>`.
  - The target a tab returns stays the same while the tab is open.
- **When control drops:** if Chrome detaches the debugger, discards the tab, or Supermux restarts, the next batch on that target picks the tab up again. A tab under control is never discarded by Chrome's Memory Saver.
- **If Chrome is not connected:** the agent gets a clear error, and the owner gets one push for each outage.
- **One tab, two servers:** if an agent on another server asks for a tab that is already controlled, the tab moves to that agent between batches.
- **What stays the same:**
  - the blocklist: accounts, payments, banks, government, password managers and Supermux itself;
  - Chrome's debugging bar on a controlled tab;
  - **Stop** on a tab;
  - **Turn off**, which revokes the pairing on the server.
