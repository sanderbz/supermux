#!/usr/bin/env node
/**
 * Performance budget gate.
 *
 * Runs after `vite build`. Measures gzipped sizes of the production bundle and
 * fails (exit 1) if any budget is exceeded. No new runtime deps — uses the
 * Node built-in `zlib`.
 *
 * Budgets:
 *   - main app JS  ≤ 200 KB gzipped  (the entry chunk + non-vendor app code;
 *                                     vendor chunks are cached independently)
 *   - CSS          ≤  30 KB gzipped
 *
 * Usage:  bun run perf:size   (or  node scripts/size-budget.mjs)
 */
import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs'
import { join } from 'node:path'
import { brotliCompressSync, constants, gzipSync } from 'node:zlib'

const KB = 1024
const DIST_ROOT = join(import.meta.dirname, '..', 'dist')
const DIST = join(DIST_ROOT, 'assets')

// Budgets in bytes (gzipped).
// HERO-PATH gate (strict): the ENTRY chunk is what every cold load pays before
// anything renders — hold it tight.
//
// 160 → 161 at the connector-store Installed tab (feat/companies-grok, slice 2).
// This is the FIRST time this gate has moved, and it is a RE-BASELINE, not a
// hero-path spend — documented in full because the entry gate is the one this
// ledger guards hardest:
//   • The branch parent was parked at EXACTLY 160.00/160.00 (100%, ~1 byte of
//     headroom): the entry chunk drifted up from the companies-wizard fase's
//     156.40 across the intervening chat/companies commits WITHOUT a ledger
//     update, so it had silently become a tripwire the next web change of ANY
//     kind would trip.
//   • This slice's hero-path CODE cost is ZERO. Every symbol it adds — the
//     Installed tab, the per-account rows, the detail, the consumers /
//     disconnect / reconnect endpoints — lands in the LAZY `store-view` chunk or
//     the separate `connectors` / `grant-control` chunks; `grep` finds NONE of it
//     in `index-*.js`.
//   • The +0.09 KB is chunk-hash gzip churn: editing `store-view` (the tab lives
//     there) and `connectors` (the client) re-rolls their content-hash filenames,
//     which the entry chunk embeds in its import/preload map — the exact ±tens-
//     of-bytes perturbation the "297" entry below documents for a CSS hash
//     re-roll. Rearranging the code (a second lazy chunk; the endpoints in the
//     store vs the client) moved it between 160.09 and 160.18; 160.09 is the floor.
// Per this file's OWN policy (the "220" entry: "a gate nobody can pass without
// first raising it is not enforcing anything ... tracking it with the measurement
// attached is the point"), the honest fix is ceil(measured)=161 with the
// measurement here — not clawing 92 unrelated bytes off the hero path. It is still
// the tightest gate in this file and still guards first paint (now 160.09/161).
//
// v0.6.1 pjbakker INTEGRATION: 161 -> 163. Measured 162.01 on the integration
// branch (nine fork branches folded onto 004ccbfe); origin/main built the same
// way measures 160.62, so the wave costs +1.39 KB gz on the hero path. Where it
// goes, largest first:
//   • the Archived-sessions FILTER (`components/archived/archived-filter.ts` +
//     the field, its debounce, its Escape arbitration and imperative handle, and
//     `NoArchivedMatches`). The archived sheet is SHELL-MOUNTED, so this lands
//     on the entry chunk rather than on a lazy route — that placement, not the
//     feature's size, is why the hero gate moved at all.
//   • the session-tile Claude-account tag (`config_dir`'s last path segment).
//   • the workflow composer's archive-on-stop row. Net of swapping its
//     hand-rolled switch for the shared `Switch` primitive, which gave some of
//     it back.
// Per this file's own "measured × 1.02" policy that would allow 165; ceil
// (measured) = 163 is taken instead, so the gate stays tight enough to notice
// the next regression. Set from the FINAL integration measurement on purpose:
// budgeting against any single branch of the wave would have been under water
// again as soon as the others landed.
// RATCHETED 163 -> 164 by the ledger fix after the v0.6.6 double-merge. Measured
// on main (bbf5fcf1): 163.09 KB — the two PRs merged that evening each passed
// under 163 alone and crossed it only combined:
//   • "reopen where you left off" put `lib/cold-start.ts` on the hero path ON
//     PURPOSE — the boot-path capture must run in the entry chunk or a lazy
//     route chunk loads too late to tell a cold start from a walk back to `/`.
//   • the badge fix reshaped `push-bridge.ts` (needsAttention), already entry.
// Per this file's own policy (the "161" entry above: honest fix = ceil(measured)
// with the measurement attached, not clawing unrelated bytes off the hero path):
// ceil(163.09) = 164. Still the tightest gate in this file.
// RATCHETED 164 -> 165 for #204 (answering asks from chat). Measured in CI, where
// the gate runs (bun 1.3.10; a local 1.3.14 build reads ~0.2 KB smaller): main
// after #203 163.97, #204 alone 164.04 (+0.07 — the shared choice-card's pressed
// state rides the hero path), #205 alone 163.98 (+0.01). Combined ≈ 164.05: no
// single PR is the regression, the gate was at 99.98% before either. Same policy
// as the two entries above: ceil(measured) = 165, measurement attached.
// RATCHETED 165 -> 166 after Jan's #296-#299 landed together (owner point
// 01a21dbb-3933). Measured in CI on main: after #295 (7397f41e) 164.81 KB; after
// #296-#299 (4998a1a2) 165.04 KB, so main itself crossed 165 although each of the
// four passed alone (the same combined-wave pattern as the 164 and 165 entries).
// #292 (code-block copy) measured 165.04 with main merged in (its own hero cost is
// ~0.01, the copy UI is lazy) and #258 (agent skills) about 165.24. Same policy as
// the entries above: ceil(measured) with the measurement attached, not clawing
// unrelated bytes off the hero path. Still the tightest gate in this file.
const BUDGET_ENTRY_JS = 166 * KB
// TOTAL app JS (entry + lazy app chunks; vendor cached separately).
//
// RATCHETED 232 → 210 by fase B2, the PR that deletes the Board page. #70 set
// the 232 ceiling as explicitly TEMPORARY and required B2 to ratchet it back in
// the same PR as the removal. It did not come back to 200, and the audit trail
// for that is here rather than in a commit message:
//
//   with the Board page, all of B2 landed   entry 156.13 KB · app JS 216.88 KB
//   without it (this build)                 entry 144.73 KB · app JS 205.46 KB
//                                           ────────────────────────────────
//   the removal itself                      −11.40 KB entry · −11.42 KB total
//
// The removal is worth 11.4 KB gz on the HERO path — and it is what keeps the
// entry gate green: with the page still in, the entry chunk sat at 98% of its
// 160 KB budget. The 200 KB target in the plan predated #71 (the fabric spine)
// and #72 (fase A5) landing under this branch, plus B2's own roster, attention,
// issue and display surfaces. 205.46 KB is the honest floor today, so the
// ceiling is that plus ~2% headroom. Raising a ceiling silently is still not
// allowed; lowering it with the measurement attached is the point.
// 211 as of B3 (#75): measured 210.23 + margin. Policy (orchestrator,
// 2026-08-17): the ENTRY gate above is the designed hard limit protecting the
// hero path; this total is a floating awareness ceiling at measured+2%, and
// every PR that moves it must justify its bytes in the PR body. B3's +0.44 KB
// is §14 capability (EntityPicker/palette); its consolidation itself measured
// byte-neutral.
// 212 as of A6 (#TBD): measured 211.95 on the merge of `feat/a6-polish` with
// B3, against 210.23 for `origin/main` alone — a +1.72 KB fase, justified
// per-stream because A6 is three independent passes and an aggregate would
// hide which one to argue with:
//   +0.82 KB  T2, the chat data plane's honesty layer. The server has computed
//             staleness since A2 (`tailer.rs::TailState`) and the client threw
//             it away — `reconnecting` and `no_hooks` rendered pixel-identically
//             to `live`. This buys the vocabulary, the 90 s staleness ceiling,
//             the foreground redial, and the fix that stops the delivery
//             watchdog manufacturing false "undelivered" out of a silence the
//             dead socket caused itself.
//   +0.49 KB  T7/T8, accessibility. `live-layer.tsx` had ZERO aria/role, so a
//             screen-reader user was never told a message arrived. Most of this
//             is attributes and labels; `eslint-plugin-jsx-a11y` is a
//             devDependency and ships nothing.
//   +0.45 KB  T6 motion + T4 the A7-blockers, net of the deletions the motion
//             pass paid with (25 inline reduce literals collapsed into one
//             shared branch; `tweens.popoverOut` retired).
// The ENTRY gate is the one that guards the hero path and it MOVED DOWN
// relative to its budget: 146.72 / 160 KB (92%), because the new code lands in
// the lazy `chat-panel` chunk and `A0_LATENCIES` tree-shakes out entirely.
// Ceiling set to ceil(measured), which is the same rule B3 used (210.23 → 211).
// 216 as of B5 (#TBD): measured 215.91 against 211.95 for A6 — a +3.96 KB fase.
// The ENTRY gate, the one that actually guards the hero path, MOVED DOWN
// relative to its budget: 150.40 / 160 KB (94%), and none of B5's weight lands
// on it. The `/dev/*` benches T13 adds are `import.meta.env.DEV`-gated and
// tree-shake out entirely — verified absent from `dist/`, so they cost nothing
// here. Apportioned per stream (by module contribution, not by isolated
// builds), because an aggregate would hide which one to argue with:
//   ~1.5 KB  T3, the notification client. `push-bridge` + its mount point +
//            the per-bot policy control. This is the half of §15.4 that had NO
//            client at all: the service worker had been posting payloads into
//            a void since the PUSH milestone because nothing was listening, and
//            the home-screen badge did not exist (`setAppBadge` had zero
//            occurrences in `web/`). The SW itself is a public asset and is not
//            in this bundle.
//   ~1.3 KB  T8, the recovery ladder. `use-recovery` + the inline/canonical
//            renderings. Buys the first manual recovery a user has ever had —
//            and the first UI for `recovery.auto_heal`, a real pref that was
//            reachable only by hand-crafting a `PUT /api/prefs`.
//   ~1.0 KB  T9, the confirm idiom. This one is a NET ADD that pays for a
//            larger deletion later: it replaces three inline mechanisms across
//            six sites plus four `window.confirm` calls, and the six sites'
//            hand-rolled timers came out. It reads as growth now because the
//            shared machine and the dialog are new files while the deletions
//            are scattered lines.
//   ~0.2 KB  T4, the seen-cursor merge in `attention-tiers`/`use-attention`.
// Ceiling set to ceil(measured), the same rule B3 and A6 used.
// 217 as of the palette/pickers fix wave: measured 216.16 against 215.39 for
// B5 — a +0.77 KB wave, and it is the ceiling itself that made these bytes
// worth writing down. The verification pass found five palette/picker defects
// whose fixes are each 1–2 hundred bytes, and B3's ledger records that five of
// its deliverables were DROPPED rather than shipped because the gate had ~21
// bytes of headroom at the time. A gate that turns a 0.2 KB accessibility fix
// into a deferred task is measuring the wrong thing; the ENTRY gate is the one
// that guards the hero path, and it MOVED DOWN relative to its budget again:
// 150.59 / 160 KB (94%). Per stream, by module contribution:
//   ~0.25 KB  the "Go to" group — the app's four routes, the two Settings
//             anchors and the theme flip. The palette could reach NONE of the
//             app's destinations: `settings` returned zero rows.
//   ~0.20 KB  the phone surface — one shared ⌘K trigger (extracted from the
//             desktop dock, so the dock's copy came OUT), a bottom-nav search
//             cell, a focus-dock icon, and the coarse-pointer fork. ⌘K had no
//             visible trigger at all below 768px.
//   ~0.15 KB  the ranker's relevance floor + the `{label, extra}` rank shape,
//             and the toast that names the session a slash row writes into.
//             This one BUYS SAFETY: `dark` used to offer /supermux-schedule as
//             its only row, and Enter on it POSTed into a live agent.
//   ~0.10 KB  the combobox attributes (role/aria-controls/aria-expanded/
//             aria-activedescendant + two ids), which is what makes arrowing
//             through results audible at all.
//   ~0.07 KB  recall reachability + the Esc/✕ and group-heading polish.
// Ceiling set to ceil(measured), the same rule B3, A6 and B5 used.
// Raised again in the same wave by the roster-attention fixes: measured 216.74 against 215.39 for
// origin/main at efb911b — +1.35 KB, all of it on the entry chunk because the
// overview IS the entry chunk. The ENTRY gate, the one that guards the hero
// path, stays at 151.17 / 160 KB (94%) — unchanged in percentage from B5's
// 150.40. Apportioned per finding, because an aggregate would hide which one to
// argue with:
//   ~0.55 KB  the roving tabindex (`hooks/use-roving.tsx` + its three consumer
//             seams). A6 T8.3 was CHECKED and unshipped: the roster measured 38
//             tab stops with inert arrow keys. This is the whole of the composite
//             widget — one tab stop per list, arrows, Home/End, focus adoption.
//   ~0.45 KB  the per-session action menu rendered in the DEFAULT overview.
//             Almost all of this is the two extra mount points and the
//             `MoveTarget` projection: the menu itself MOVED out of
//             `group-grid.tsx` rather than being copied, so the ~4 KB of menu
//             body is not new. Pin / Rename / Info / Mark unread had zero entry
//             points in the shipping sort mode.
//   ~0.25 KB  the unread tier's affordance — the second dot kind, the count
//             badge, and the `unread` cursor sentinel. This is the tier the
//             whole T5 server change (entry_count / epoch / last_entry_ts) was
//             computed for and no pixel consumed.
//   ~0.10 KB  the roster/overview polish batch: the list preview's
//             `preview_lines` fallback, the `Row detail` density label, the
//             group-by disabled state and its reason line. Net of the copy
//             changes, which are byte-neutral.
// 219 at fix-wave-1 integration: the palette (+0.77 KB) and roster (+1.35 KB)
// streams above were measured independently against B5's 215.39; combined on
// one tree with the focus-toggle and chat-content fixes they measure 218.34.
// Same ceil(measured) rule; entry gate 152.30/160 (95%) remains the guard.
//
// 220 as of fix/perf-a11y-net: THE POLICY IN THIS FILE, APPLIED.
//
// The comment at the top of this block has said "measured + ~2% headroom" since
// B2. Every fase since has instead shipped `ceil(measured)` — 210 → 211 → 212 →
// 216 — which is not a budget, it is a tripwire that happens to be one byte
// above the floor. The consequences were real and are documented elsewhere in
// the repo: B3 recorded "0.01 KB headroom left — no additive task may run until
// T3/T4 delete" and dropped five deliverables for size, two of which are now
// open majors; A6's own ledger told B5 and A7 they had ~4.5 KB when the true
// figure was 0.21 KB; B5 then landed on 215.91 against a 216.00 ceiling — 92
// bytes. A gate nobody can pass without first raising it is not enforcing
// anything; it is just a step in everyone's PR.
//
// So the number is now what the stated policy produces, and both halves are
// written down so the next fase can argue with the arithmetic rather than
// rediscover it:
//
//   measured on this branch        215.61 KB     (B5's 215.91 + 0.22, see below)
//   measured at wave-1 integration 218.54 KB     (all seven fix streams on one tree)
//   documented policy              measured × 1.02
//   ceiling                        218.54 × 1.02 = 222.91 -> 223 KB
//
// THIS IS NOT SHELTER FOR THIS PR'S BYTES. fix/perf-a11y-net measures 215.61,
// i.e. it fits under the OLD 216 ceiling with room to spare; the ratchet is the
// fix for the "21 bytes of headroom" finding, not a lift for its own code. Its
// +0.22 KB over B5 is:
//   +0.15 KB  `lib/live-region-owner.ts` and its four call sites — the
//             ownership seam that stops a turn being announced three times and
//             "Reconnecting…" twice, and that lets the app-root outage curtain
//             stand down for the chat surface (the documented "what is on
//             screen stays" promise).
//   +0.07 KB  the `enabled` guard in `use-board.ts` and the comments around it,
//             which delete a guaranteed 404 per team card per page load.
//
// AND NOTE WHERE THE REAL GATE IS. `BUDGET_ENTRY_JS` above is the hard limit
// that protects the hero path — every cold load parses the entry chunk before
// first paint — and it is unchanged at 160 KB, currently 150.00 (94%). That one
// is a gate. This one is an awareness ceiling: every PR that moves it must still
// justify its bytes in the PR body, which is the rule that has actually been
// doing the work all along.
//
// 223 held at chore/remove-kimi: measured 219.26 against 219.49 for origin/main
// at 2809001 — the Kimi provider's removal returns 0.23 KB (the tools sheet's
// KIMI_ACTIONS + KimiToolsBody and nine now-unused lucide icons, the New Session
// third option, the provider branches in the two focus headers and the two
// external-editor gates, the dev mock tile; the new `lib/retired-providers`
// module and its note are ~0.15 KB of that back). The entry chunk moved down
// too: 153.11 / 160 (96%) from 153.39.
//
// The ceiling does NOT move. Applied literally, measured × 1.02 = 223.65 would
// RAISE it — a removal buying future headroom is the one thing this ledger has
// never been for, and the whole point of the fix-wave-1 ratchet was that a
// ceiling should track real cost rather than drift upward. So the rule for a
// subtractive PR is: the ceiling ratchets DOWN or stands still, never up. 223
// stands, and it is now 3.74 KB of genuine headroom instead of 3.51.
// 230 at states-wave integration (the ONE ratchet for #87+#89+#88, per the
// measured×1.02 policy above): the wire plane (+~3.9 KB: agent_error classifier,
// BlockedRow, system rows) and the pty lens (+~3.3 KB: notice/question families,
// usage gauge) measure 225.40 together; 225.40 × 1.02 = 229.9 -> 230. The login
// card (#88, ~+0.5 KB) is expected to land inside this same ceiling.
// Entry gate unchanged at 160 — still the guard.
// 232 at the hook-forms wave (mcp.elicitation_form + mcp.task_input_required +
// limit.grace_window): measured 231.75 against 229.05 for origin/main at
// 7690249 — a +2.70 KB fase, and the same ceil(measured) rule every fase since
// B3 has used (measured × 1.02 = 236.28 would be the policy's ceiling; the
// ledger has always taken the tighter of the two). 0.25 KB of headroom is
// thin on purpose: the next thing through here should measure first.
//
// Where the bytes went, because this ledger is a justification and not a
// tally: ~2.1 KB is `ui/form-card.tsx` — a JSON Schema rendered as real typed
// controls (string/number/integer/boolean/enum/date), per-field validation
// messages, required enforcement and the third-party attribution chrome. The
// rest is `chat/elicitation.ts` (the pure validator + answer builder, shared
// with the server through a parity corpus) and three system rows in
// `wire-entries.ts`. Nothing was added to the roster or the shell.
//
// The card is what an MCP-using session gets INSTEAD of hanging silently
// forever with a green dot, so the bytes buy a state the app previously could
// not represent at all. The entry chunk moved 154.76 → 157.09 / 160 (98%): the
// live layer is on the hero path and imports the card statically. That is 2.91
// KB of headroom left on the gate, and the next thing to touch this file
// should either code-split the card or spend elsewhere.
//
// 232 at the PTY-07 dialog families (`feat/states-dialog-families`): measured
// 231.15 against 229.06 for origin/main at dc64cf6, so +2.09 KB, effectively all
// of it in `chat-panel` (38.28 -> 40.37; the entry chunk moved 154.77 -> 154.84).
// What it bought, and why each part is bytes rather than nothing:
//   +~0.8 KB  the two `Session paused` registry entries and the card copy for
//             them. Most of it is the DISABLED-REASON prose — the sentence that
//             says a row would spend usage credits on the reader's account and
//             that chat has never seen this dialog on a live screen. That
//             sentence IS the feature: without it the card is a greyed-out
//             control with no explanation, which is the state the audit found.
//   +~0.6 KB  `registry/armed.ts` + the lens' armed reader, which is what stops
//             the composer's Stop from sending an Escape the screen has armed
//             (catalog `generic.armed_keys` — it clears the user's terminal
//             draft, or exits Claude Code outright).
//   +~0.4 KB  the retraction fold and its tombstone row: marking withdrawn
//             replies instead of drawing them as live, without deleting
//             anything from the append-only ring.
//   +~0.3 KB  the refusal class and the stalled row — two states that used to
//             render as an ordinary retryable API error, or as nothing at all.
// The ×1.02 policy above would allow 236 (231.15 × 1.02 = 235.77). It is NOT
// taken: this is one PR of a wave, and if every PR in a wave applies the 2 %
// to its own measurement the ceiling drifts up by compounding. 232 is the
// measured cost rounded up, which is what the ledger is for; the wave's own
// integration commit is where a single ×1.02 belongs, if it needs one at all.
// 239 at wave-3b integration (#93 + #94 on one tree): the two streams above
// were measured against different parents; together they measure 233.91.
// measured×1.02 policy: 233.91 × 1.02 = 238.59 -> 239. Entry gate unchanged.
//
// 239 HELD at fix/w4-infra-a11y: measured 237.10 on this branch rebased onto
// `main` at 084b522 (the chat-theme lane), against 236.5x for that parent
// alone — this lane's own cost is +0.51 KB and it fits inside the standing
// ceiling, so the ceiling does not move. (The rule this ledger has followed
// since the fix-wave-1 ratchet: a ceiling tracks real cost, and a PR that fits
// under the current one does not get to raise it "while it is here".) The
// ENTRY gate is the one worth watching — 159.06 / 160 KB, 99%, i.e. 0.94 KB of
// headroom left across ALL lanes. The next additive change to the hero path
// should code-split rather than spend. This lane's share of it:
//   ~0.35 KB  `components/a11y/turn-announcer.tsx` + its mount in the focus
//             route + the third claim in `live-region-owner.ts`. This is the
//             turn announcement for the DEFAULT (terminal) renderer, which had
//             none: instrumented over a real 75 s turn, the announcement
//             timeline was empty. It sits on the hero path because the focus
//             route is where a turn happens, and the chat chunk is lazy.
//   ~0.16 KB  `teammate-chip.tsx`'s stretched activation button (the fix for a
//             serious `nested-interactive`) and one `data-testid`.
// The turn announcer is on the hero path because the focus route is where a
// turn happens and the chat chunk is lazy; the chip fix is unavoidable markup.
// 242 at the mobile-polish batch: the attention-rollup picker sheet, the
// composer's folded actions sheet + real dictation wiring, and the calmer
// header measure 241.65 total. The ENTRY (hero-path) chunk actually DROPPED to
// 147.13 / 160 (92%) because the picker sheet is now lazy — the growth is all
// in on-demand chunks, which is exactly where new surface belongs. ceil(measured).
// 243 as of WS4 (grok-mode identity marks): measured 242.06 against 241.65, a
// +0.41 KB wave, all of it `lib/grok-agent-hue.ts` — the per-agent hue write WS1
// SHIPPED AS A STUB and its own comment deferred to WS4 ("that runtime write is
// WS4/WS5"). It is the one variable write that re-skins the ~6 non-semantic Grok
// surfaces on a session switch (side-pane wash, mention chips, composer ring,
// thinking coat), and it MUST live on the shell root in layout.tsx — the entry
// chunk — because that is the element that owns `data-grok` and knows the focused
// slug; it cannot be lazy without lazy-loading the shell. The whole of the wave
// is the derivation (bodyColor/accentInk over the immutable slug) + the empty-on-
// unfocused guard that keeps the identity/status firewall honest. The mark
// EXPRESSION half (needs-you halo, working-only breathe, idle dim) is pure CSS,
// so it lands in the CSS budget (23.35/30, 78%), not here. The ENTRY (hero-path)
// gate is UNMOVED at 147.34 / 160 (92%): none of this touches the hero path — the
// hue write is inert until a focus route mounts under grok. ceil(measured).
// 247 as of WS5+WS6 (grok-mode overview / roster — the radical inbox): measured
// 246.18 against 243 for WS4 — a +3.53 KB wave, ALL of it the new
// `grok-roster-*.js` chunk (3.95 KB gz: `GrokRoster` + its Row A/B/C anatomy,
// the four hairline sections, the facepile team row, and the cost/context detail
// pane). It is a LAZY chunk fetched only when the default-OFF `grok-mode` flag is
// on — `routes/overview.tsx` picks it with `React.lazy`, precisely so this whole
// surface stays OFF the cold hero path. The proof is the ENTRY gate, the one that
// actually guards first paint: it moved only +0.16 KB (147.34 → 147.50 / 160,
// still 92%) — that sliver is the flag read + the lazy-import wiring in the
// overview module itself (which IS the entry chunk); the roster's body is not on
// it. This is exactly where new surface belongs (the same argument the mobile-
// polish batch and B5's `/dev` benches made): weight on an on-demand chunk, the
// hero path untouched. ceil(measured), the rule every fase since B3 has used; the
// grok-mode.css half of WS5+WS6 lands in the CSS budget (25.94/30, 86%), not here.
// 249 as of iOS bug #2 (the phone composer stops being a form control): measured
// 248.82 against 246.92 for the branch parent (150df7d, bug #1 + mobile bubbles)
// — a +1.90 KB fase. iOS Safari draws its prev/next/Done accessory bar above the
// keyboard for `<input>`/`<textarea>` and for nothing else, so the phone's
// message box becomes a `contenteditable` host (`plain-editable.tsx`) and the
// bar's only native dismiss — the Done button — comes back as a tap-the-
// transcript gesture (`use-tap-to-dismiss.ts`). Where the bytes went:
//   ~1.6 KB  `plain-editable.tsx` — NOT chrome: it is the DOM↔plain-text map
//            that lets the rest of the composer keep reading `value`,
//            `selectionStart/End` and `setSelectionRange` off the field exactly
//            as it read them off the textarea (the `@`/`/` picker, the insert
//            seam and auto-grow all depend on those four being exact), plus the
//            plain-text paste guard and the trailing-scaffolding reader that
//            keeps a contenteditable's bookkeeping `<br>`/`\n` out of the draft.
//   ~0.3 KB  `use-tap-to-dismiss.ts` — the coarse-pointer tap gate (one finger,
//            no drag, no selection, not on a control, something focused) and its
//            pointerdown/up plumbing on the scroll track.
// UNUSUALLY, ~1.44 KB of this lands on the ENTRY chunk (147.58 → 149.02 / 160,
// 93%), not on a lazy one — because `ui/composer.tsx`'s `Composer` is statically
// reachable from the entry chunk, so its mobile branch's import rides there too.
// It is NOT code-split: the composer field is the always-present core input, and
// hiding it behind `React.lazy`/Suspense to shave hero bytes would pop the field
// in a frame late on every mobile chat mount — the ledger's lazy examples are
// on-demand SHEETS and benches, never the field itself. The entry gate keeps
// 11 KB of headroom, so the spend is honest here rather than hidden. ceil(measured);
// the `.sm-plain-editable` CSS lands in the CSS budget (27.34/30, 91%), not here.
// 250 as of the feat/bot-concept merge (bot concept server+web landing on the same
// branch as iOS bug #2): measured 249.09 against the 249 iOS ceiling — a +0.07 KB
// sliver, all of it the ASK-1 roster create-verb (the "+ New bot" pill + palette
// action + botMode flag read) that folds onto the lazy grok-roster chunk plus a
// rounding crumb on entry (entry still 149.15/160, 93%). Both fases' weight is now
// remeasured together on one branch; ceil(measured) = 250. No new hero-path cost.
//
// 255 as of the feat/grok-mode BOT PANEL (ASK 3): the roster's detail pane stopped
// GLANCING and became a real per-bot settings page — a tabbed BotPanel (Overview ·
// Instructions · Tools · Activity) that reuses session-info-panel's section bodies
// (name/desc/tags/git/schedules/issues/notif) and adds the editable model picker,
// role presets, notes editor and a [...] actions menu. Measured 254.31; +5.22 KB
// over the 249.09 baseline, ALL of it on the lazy chunks — `bot-panel` is
// `React.lazy`, mounted only when a bot is selected (desktop pane) or the mobile
// focus title opens its sheet — so the ENTRY/hero path is untouched (149.48/160,
// 93%, a rounding crumb off the prior 149.15). A genuine additive feature, not a
// regression to trim: ceil(measured) = 255. The .gr-botpane CSS (~0.15 KB) lands
// in the CSS budget (27.76/30, 93%), not here.
// 257 as of the feat/grok-mode EXPRESSIVE FACES wave: the mark engine gained a
// Grok-skin blob silhouette (adapted blobatar recipe, `grok-blob.ts`), three new
// face states (thinking/streaming/connecting) + their eye geometries, the
// decoupled `attentionFor` layer and `markStateForSession` in `mark-status.ts`.
// Measured 255.28; +0.97 KB over the 254.31 bot-panel baseline, effectively ALL
// of it on the LAZY `marks` chunk (5.04 -> 5.12) and the roster/chat panels that
// read the new status mapping — the hero ENTRY path is untouched (149.68/160,
// 94%, a rounding crumb): the blob math is only reached through `geometry.ts` ->
// `session-mark.tsx` (the marks chunk), never through the entry-reachable
// `grok-agent-hue.ts`. A genuine additive feature (the faces now encode status
// pre-attentively like Grok Bot), not a regression to trim: ceil(measured) + a
// thin margin = 257. Every byte of expression/motion is CSS under `[data-grok]`
// (28.47/30 CSS, 95%) and byte-inert off the skin. The next thing through here
// should measure first — 1.7 KB of headroom is intentional.
// 258 as of the composer-attachments + selection-fix + shell-viewport merge batch:
// measured 257.13 against 257 — a +0.13 KB batch (attachment chips + paste/drag,
// the selection ticker-gate, the visualViewport keyboard-avoidance hardening + the
// overscroll scroll-chaining fix). All on lazy/chat chunks; entry hero path unmoved
// at 149.80/160. ceil(measured).
// 268 as of the feat/connectors-memory CONNECTOR STORE (the owner's flagship Bot-
// mode surface): the whole store landed — the `/store` catalog grid + card +
// detail + grant control (lazy `store-view` chunk, 4.69 KB), the per-bot Tools-tab
// `GrantedConnectors` list, the inline chat `connect-card` (secure paste / sign-in
// → straight to the vault, on the chat chunk), the Memory-tab learned-notes panel,
// and the `connectors.ts` foundation client + `connectors-store` query cache.
// Measured 267.77; +12.49 KB over the 255.28 faces baseline. Where the bytes went:
//   +4.69 KB  `store-view` — the flagship grid: header+search, Featured rail,
//             category chips, responsive card grid, the detail sheet + the connect
//             flow. A LAZY chunk (the `/store` route AND the bot-scoped sheet both
//             `React.lazy` it), so none of it is on the cold hero path.
//   +~3.5 KB  the always-reachable store atoms the bot-panel/chat pull statically:
//             `connector-card`, `connector-icon`, `grant-control`, `granted-
//             connectors` (the Tools-tab list), `learned-notes` + `memory.ts`.
//   +~2.0 KB  `chat/ui/connect-card.tsx` — the Grok moment, on the chat chunk: the
//             six-state secure connect card (proposed/oauth/key/saving/added/error)
//             that POSTs the credential to the vault and NEVER through the MCP
//             stream. Its dispatch branch in `live-layer` is a few bytes.
//   +~2.3 KB  `connectors.ts` (9-endpoint client) + `connectors-store` (the query
//             cache + optimistic grant/revoke verbs) + the settings/palette
//             doorways. The client rides the `@/lib/api` barrel, which is why the
//             ENTRY gate moved 149.68 -> 151.40 / 160 (95%) — the one hero-path
//             cost, still 8.6 KB inside the gate that actually guards first paint.
// A genuine additive feature — the owner's top-priority surface, not a regression
// to trim: ceil(measured) = 268. The `.cs-*` store skin (base + the scoped
// `[data-grok]` glass) lands in the CSS budget (29.47/30, 98%), not here.
// 271 as of the ROUND-1 JURY FIXES (connector store polish + connect wiring):
// measured 270.69; +2.92 KB over the 267.77 store baseline. The whole of it is the
// design-blocker close-out on the always-reachable store atoms (the store-view
// chunk is lazy; these atoms are pulled statically by the bot-panel/chat, which is
// why the weight lands here and not on a lazy chunk):
//   +~2.0 KB  `store/brand-marks.tsx` — REAL brand marks (GitHub/Notion/Slack/
//             Linear/Sentry/Playwright/iCloud canonical single-path SVGs + a
//             brand-hued Postgres/browser glyph) replacing the initials-on-
//             gradient monogram, which the jury called the single loudest
//             placeholder tell (B1). The catalog ships NO icon bytes, so without
//             this every card fell back to a monogram; the marks are bundled
//             (never hotlinked) and drawn on App-Store-style tiles.
//   +~0.9 KB  the connect/verb/featured polish across `connector-card`,
//             `connector-detail` (the OAuth "Sign in with {service}" lead, B4;
//             the unified Connect verb, B3; the neutral-disabled CTA, H2) and
//             `store-view` (Featured given an actionable brand-washed treatment
//             + de-duplicated from the grid, H1) + the inline connect-card's
//             derived OAuth lead. `chat/ui/connect-card` gained the has_oauth
//             derivation; its dispatch is unchanged.
// The ENTRY (hero-path) gate moved only 151.40 -> 151.45 / 160 (95%, a rounding
// crumb — the connectors client barrel already carried the store types): none of
// this is on the cold hero path. A design-quality close-out the owner required,
// not a regression to trim: ceil(measured) = 271. The store skin stays in the CSS
// budget (29.53/30, 98% — net FLAT: the orphaned `.cs-rail`/`.cs-featured-glow`
// rules were removed as the Featured rail became a grid), not here.
// 273 as of the feat/connectors-memory -> feat/grok-mode MERGE: measured 272.76 —
// the connector store (271 branch) now stacked on top of the composer-attachments +
// selection-fix + shell-viewport batch (258) on one branch. +1.76 over the 271
// connector ceiling = the two lines of divergence measured together for the first
// time; entry hero path unmoved at 151.61/160. ceil(measured).
// 277 as of the PER-MESSAGE ACTION BAR (Bot-mode Copy · Share · More on assistant
// messages): measured 276.93 against 272.76 for feat/grok-mode — a +4.17 KB fase,
// ALL of it on a new LAZY chunk. `ui/message-actions.tsx` is `React.lazy`'d by
// `transcript-item.tsx` (the same discipline `ChatMarkdown` uses), so the ENTRY
// (hero-path) gate — the one that actually guards first paint — MOVED DOWN to
// 151.07/160 (94%, from 151.61): the bar's weight, the dropdown-menu it reuses and
// the Vaul overflow sheet are all fetched only when an assistant bubble with
// actions first renders under Bot mode, never on cold load. Where the bytes went:
//   +~1.7 KB  `ui/message-actions.tsx` — the bar itself: the CSS-only hover-reveal
//             (no React state on the reveal path, so it never re-renders the
//             memoised prose subtree or fights text selection), the Copy→check
//             flash, the feature-detected Share, and the desktop dropdown / phone
//             sheet fork over the three exports.
//   +~1.5 KB  `chat/message-export.ts` — the pure export plane: copy/share/
//             download idioms + the standalone `.html` document wrapper. The
//             markdown→HTML render (`react-dom/server` + the markdown chunk) is
//             `await import()`ed on demand, so neither weighs here or anywhere
//             until "Export as HTML" is actually picked.
//   +~0.6 KB  `chat/message-actions-sheet.tsx` — the touch overflow on the shared
//             Vaul `MobileActionSheet` (already bundled), three 44pt export rows.
//   +~0.4 KB  the mount seam in `transcript-item.tsx` (the gated sibling column +
//             its lazy boundary) and the `showActions` thread through
//             `conversation.tsx`/`chat-panel.tsx`.
// A genuine additive feature, gated so the base app (Bot mode off) is byte-
// identical: ceil(measured) = 277, the rule every fase since B3 has used. The
// `[data-msg-actions]` grok skin (~0.1 KB) lands in the CSS budget (29.50/30,
// 98%), not here.
// 278 at the DESKTOP CHROME PORT (WS13 — grok-skin Files/Settings, retire the
// redundant `/focus` chrome under chat, drop the rail Focus item): measured
// 277.11 against 276.89 for feat/grok-mode at fcc2cbd — a +0.22 KB fase, and the
// same ceil(measured) rule every fase since B3 has used. The bulk of the port is
// CSS (the Files/Settings token re-skin is a `[data-grok]` repoint that lands in
// the CSS budget, 29.83/30, not here); the JS is small and all Bot-mode-gated:
//   +~0.11 KB  `focus-mode/desktop-split.tsx` — Phase B. Three `{!chatActive &&}`
//              gates that retire the redundant desktop focus chrome (the
//              `DesktopFocusHeader`, the Auto|Chat|Terminal switch bar, the
//              `DesktopDock`) once the thread owns the pane, plus the pill's two
//              trailing Detach/Stop buttons (re-homing the retired header's verbs;
//              their styling is in grok-mode.css, not class strings here). Every
//              gate keys on `chatActive`, which implies Bot mode, so the base app
//              renders the full header + dock exactly as today — byte-identical.
//   +~0.11 KB  the `[data-grok]` class hooks + rail `grokHidden` filter across
//              `layout.tsx` / `routes/files.tsx` / `routes/settings.tsx` (a
//              compression-context nudge more than raw bytes — the hooks are a
//              handful of characters each; the skin they unlock is the CSS above).
// The ENTRY (hero-path) gate — the one that actually guards first paint — is
// UNMOVED and green at 151.25/160 (95%): none of this lands on the cold path (the
// focus split is lazy; Files/Settings are their own routes). Base app off grok is
// byte-identical, so this ceiling only ever describes the Bot-mode surface.
// 279 at the AGENT-MARK EMOTION upgrade (mouth + attention decouple + streaming/
// error/done motion, Bot mode): measured 278.09 against 278.00, a +0.09 KB fase,
// ceil(measured) = 279 — the same rule every fase since B3 has used. The upgrade
// adds ONE feature to the character engine (a mouth) plus the three derived
// moments (thinking/streaming/connecting) and the decoupled attention read; the
// JS that lands here is the engine delta (`mouthFor`/`mouthPath`/`mouthInk`, the
// eye branches, the `markStateForSession` hints, the `attention` consume) — the
// motion itself is all CSS in grok-mode.css (lands in the CSS budget, 30.57/31),
// and the whole /dev/marks review board is dev-only/lazy (off this gate entirely).
// The ENTRY (hero-path) gate is UNMOVED and green at 151.15/160 (94%): the mouth
// geometry rides the SAME projection pipeline as the eyes (no new maths on the
// cold path). Base app off grok is byte-identical — the mouth element is
// `display:none` until `[data-grok]` reveals it — so this ceiling only ever
// describes the Bot-mode surface.
// 283 at the SHARED BROWSER connector (phase 3 — the store card, the per-agent
// grant, the in-chat takeover): measured 282.89 against 279.00, ceil(measured) =
// 283 — the same rule every fase since B3 has used. Where the 4.80 KB is, exactly
// (measured on this tree against baseline 278.09):
//   +3.78 KB  `components/browser/takeover-panel` and its `lib/browser/*` pair
//             (frame decoder + coordinate map + the takeover socket client),
//             which SHIPPED IN DEV ONLY until now: the panel's only entry point
//             was the `import.meta.env.DEV`-gated `/dev/browser-takeover` route,
//             so production never carried a byte of it. Phase 3 gives it a real
//             door (the in-chat "take the wheel" card), which is what moves it
//             onto this gate. It stays behind `React.lazy`, so it is a chunk
//             nobody downloads until a human actually takes the wheel.
//   +1.02 KB  `chat/ui/takeover-card.tsx` + its wiring (the `live-layer` branch,
//             the `BrowserTakeoverInfo` wire type on both session shapes, the
//             `ui/index` export) and the store's curated `shared-browser` card
//             reconciled with the server's real one (id, five tools, icon) — the
//             card itself is `DialogShell` plus two pills and an overlay.
// It lands at 282.89/283 — 0.11 KB. That is the knife-edge this ledger complains
// about above, and it is stated rather than papered over with a round-up: the
// NEXT additive fase on this surface must either delete or ratchet, and the
// honest place to argue that is a PR body, not a pre-emptive lift here.
// The ENTRY (hero-path) gate — the one that guards first paint — is UNMOVED and
// green at 151.78/160 (95%): the +0.62 KB there is the card branch alone; the
// panel is not on the cold path at all. And the whole surface is Bot-mode: a
// session with no `shared-browser` grant never receives a `browser_takeover` ask,
// so the base app renders exactly as before.
// 284 at the SHARED BROWSER DESIGN PASS (the design jury's six blocking findings
// on the store card, the take-the-wheel card and the live takeover panel):
// measured 283.05 against 283.00, ceil(measured) = 284 — the same rule every fase
// since B3 has used, and the ratchet the paragraph above said the next additive
// fase on this surface would be forced into (0.11 KB of headroom does not hold a
// design pass). It is +0.16 KB, and every byte is a jury finding:
//   ~+70 B   the LIVE overlay's trust boundary — a designed driving PILL (dot +
//            tinted container) where a plain eyebrow caption was, plus the
//            persistent "{bot} can't see this page while you drive." line. The
//            reassurance existed only on the offer card; the jury's HONESTY axis
//            docked it for being absent from the one screen where a human is
//            actually typing a password.
//   ~+50 B   `TakeoverPanel`'s `embedded` prop and the host's pass-through: while
//            the human drives, the panel no longer draws its own mode badge and
//            its own "Take over" beside the overlay's "Hand back" — one state,
//            one control (jury TAKEOVER_PANEL #2, the ambiguity this surface may
//            not have).
//   ~+40 B   the store card's `built-in` + "N tools" chip pair and the shared
//            App-Store icon tile, MINUS the `count` prop and the `Added · N`
//            branch they replace (the built-in card now answers "how many tools"
//            exactly like the catalog card beside it).
// The double-clear-✕ fix and the dark-grey contrast lifts are pure CSS/class
// changes and land in the CSS budget (30.72/31, 99%), not here.
// The ENTRY (hero-path) gate — the one that guards first paint — stays GREEN and
// effectively unmoved at 151.99/160 (95%): the takeover panel and the store are
// both lazy, so none of this is on the cold path. And the whole surface is
// Bot-mode + the store route: a session with no `shared-browser` grant never
// receives a `browser_takeover` ask, so the base app renders exactly as before.
// 294 at TEAMS-in-Bot-mode PHASE 2 (the team detail pane): measured 288.00
// against 283.83 for Phase 1 — a +4.17 KB phase. It is a genuinely FORCED
// ratchet, not a pre-emptive lift: Phase 1 left 0.17 KB of headroom, so any new
// surface at all was going to move this number, and this phase's whole
// deliverable IS a new surface.
//
// THE CEILING IS THE STATED POLICY, NOT ceil(measured). The "220 as of
// fix/perf-a11y-net" entry above wrote down why: `ceil(measured)` is not a
// budget, it is a tripwire one byte above the floor, and it has repeatedly
// turned 0.2 KB fixes into deferred work. ceil(measured) here would be 288 —
// which this phase already sits ON (288.00/288.00, 100%), i.e. a zero-byte
// ceiling for Phase 3 (MemberPane), Phase 4 (the board tab), Phase 5 and Phase
// 6 (the /team/* route), every one of which is a planned, specified follow-up
// on this same surface. So the arithmetic is the documented one:
//
//   measured on this branch   288.00 KB
//   documented policy         measured × 1.02
//   ceiling                   288.00 × 1.02 = 293.76 -> 294 KB
//
// The bytes, by module contribution:
//   ~3.89 KB  `roster/team-panel.tsx` — the entire per-TEAM page (its own lazy
//             chunk, measured directly as `team-panel-*.js`). It is the crew
//             half of "talk to the lead": the facepile header, the crew list
//             with per-member status + task counts, the task ledger, the
//             lead's cost/context/dir glance, and the tab frame. It is already
//             the CHEAP construction — `Field`, `WorkingDirRow` and two whole
//             tabs (`InstructionsTab`, `ToolsTab`) are IMPORTED from
//             `bot-panel.tsx` rather than copied, which is what keeps a second
//             850-line panel down to under 4 KB.
//   ~0.27 KB  `grok-roster.tsx` — the discriminated selection type (`bot` /
//             `team` / `member`), the team branch of the right pane, and the
//             team row's `data-active` highlight, NET of what 2a deleted.
//   −0.04 KB  `chat/flag.ts` + its five call sites: the `isTeamLead` parameter
//             and the two `useTeams()`-backed memos it forced on the focus
//             seams are GONE (a lead is a first-class bot now). This is the one
//             line of the phase that gives bytes back, and it lands on the
//             ENTRY chunk.
// The ENTRY (hero-path) gate — the one that actually guards first paint, and the
// one this ratchet does NOT touch — MOVED DOWN: 151.96/160 (95%) against Phase
// 1's 152.00. TeamPanel is lazy, mounted
// only once a team is opened in the grok roster, so it is not on the cold path;
// and with Bot mode OFF the roster never loads at all, so the base app is
// unchanged.
//
// 295 at TEAMS-in-Bot-mode PHASE 5+6: measured 294.01 against 292.00 for Phase
// 3+4 — a +2.01 KB phase that lands ~10 bytes past the 2 KB of headroom Phase 2
// deliberately banked (288 × 1.02 → 294) to cover Phases 3-6. Phases 3+4 fit
// (292.00); 5+6 is genuinely +2 KB and ceil(measured)=295, the same rule B3/A6
// used. Every byte is a specified, FULLY-LAZY increment — the entry gate did NOT
// move (153.36/160, 96%), and with Bot mode OFF nothing here loads:
//   ~1.6 KB   `routes/team-detail.tsx` — the phone `/team/:teamName[/:agentId]`
//             surface (6a, its own lazy chunk). It is the SAME composition as the
//             desktop pane (ChatPanel surface="phone" + TeamPanel sheet +
//             MemberPane), reusing all three lazy surfaces verbatim; the route
//             redirects to /focus/<lead> when bot mode is off.
//   ~0.4 KB   `grok-roster.tsx` + `lib/team-attention.ts` — the fold (OD-2): the
//             `teamTier` truth table, the four-section team bucketing, and the
//             honest `totalBotCount` / `needCount = Σ rendered rows` formulas
//             that replace the leading Teams divider.
//   ~0.05 KB  `pwa/push-bridge` — the badge's `Σ needsYouCount(t)` team term
//             (5c). The one bit on the ALWAYS-loaded path; it makes the app badge
//             honest about a crew that needs you.
// 296 at the team-botmode↔mobile-fixes MERGE: merging feat/team-botmode (295)
// into feat/grok-mode (which had gained the mobile header/nav/menu fixes) lands
// the combined app JS at 295.13 — +0.13 over the Phase-5+6 ceiling, purely the
// two independent branches summing. ceil(measured)=296, same rule as every merge
// (keep higher + ratchet). Entry gate unmoved (153.46/160); Bot mode off unaffected.
// 297 for the iOS keyboard-flush composer fix (ios-keyboard/CANONICAL.md §1b). The
// fix itself adds ZERO app JS — it is one grok-scoped, touch-only CSS rule in
// grok-mode.css (`:has(:focus)` drops the composer's resting home-indicator pad so
// the pill sits flush on the soft keyboard, the canonical §"pure-CSS" form). But
// the branch sat at 295.99/296.00 (~10 bytes), and vite embeds the CSS bundle's
// content-hash filename in the JS chunk that imports it, so ANY change to the
// hashed CSS re-rolls that filename and perturbs the JS gzip by ±~20 bytes with no
// change to app logic — here +18 bytes → 296.01, tripping a ceiling that was one
// byte above the floor. ceil(measured)=297 (the same ratchet rule every fase and
// merge above used); the ~1 KB of headroom is also what lets the concurrent
// grok-mode.css polish rebasing onto this branch re-roll the hash without re-
// breaking the gate. The ENTRY gate — the one that guards the hero path — is
// unmoved (no JS lands on it); base app off grok downloads the rule but matches
// none of it.
// 298 for the full curated connector store (feat/store). The `/store` catalog
// grew from 8 hardcoded featured cards to the 31-connector curated catalog (7
// first-party Anthropic MCP reference servers + 24 official-directory vendors),
// and the store UI gained the fields that render them well. All of it lands in
// the FULLY-LAZY store chunks (`store-view`, `marks`, `connector-detail`) — the
// entry/hero gate did NOT move (154.56/160, 97%), and the store is only reachable
// under bot mode. Measured 297.19 against 296.xx; ceil(measured)=298 (the same
// ratchet rule every fase/merge above used), +~0.8 KB apportioned:
//   ~0.5 KB  the icon-fallback layer (`brand-marks.tsx` `lucideMark`) — every
//            curated card now resolves a real lucide glyph on its own tinted
//            tile instead of an initials monogram, the "no broken/empty icons"
//            bar. A compact name→[component,hue] map over the generic (non-brand)
//            servers; brand cards still win their canonical mark.
//   ~0.2 KB  the "Official" trust badge (`OfficialBadge`) on the 7 first-party
//            reference servers, rendered on the card face and the detail header.
//   ~0.1 KB  the detail sheet's Install block (the exact one-line connect command)
//            + the primary-category tag. The 31 cards themselves are SERVER data
//            (`connectors/catalog.rs`) and cost this bundle nothing.
// 299 for the store-Connect "choose who gets it" scope picker (feat/store). The
// TOP-LEVEL `/store` detail (`connector-detail.tsx`) opened with `grantTarget=null`,
// so its only grant affordance was the lone "All agents" toggle — pressing Connect
// there read as "install = everyone", the exact fear the scoping engine was built
// to disprove. The fix adds a "Grant to" step: a checkbox multi-select of known
// bots (`GET /api/sessions`) + an explicit "All agents" toggle, DEFAULTING TO
// NOTHING so Connect is disabled until a scope is chosen, and resolving the pick
// to N `grant` calls (one vault seal, `secret_ref` reused for the extra bots).
// Reuses the existing grant API/table — no server, migration, or endpoint change.
// It lands in the fully-lazy `connector-detail` store chunk; the entry/hero gate
// did NOT move (154.36/160, 96%). Measured 298.48 against 297.70 for the base;
// ceil(measured)=299 (the same ratchet rule every fase/merge above used), +~0.8 KB:
//   ~0.8 KB  the `GrantPicker`/`GrantOption` multi-select, the `useQuery` over the
//            session list, and the connect() target-resolution + seal-once-reuse
//            loop. The bot-scope (Tools-tab) flow is byte-identical — the picker
//            renders in the library scope only.
// RATCHETED 299 → 301 by the task-first create-a-bot sheet (Plan 1, Workflow A).
// `new-session-sheet.tsx` went from a flat ~10-control launch form to a two-step
// hire: a goal hero + example chips + a drafted name + a Role field on Step 1
// with EVERY infra control (model, folder, host, worktree, instructions, tags,
// permissions) tucked behind an animated Advanced disclosure, then a skippable
// Step 2 that reuses the already-lazy bot-scoped `StoreView grantTarget={slug}`
// for connector onboarding. It also finally wires the per-bot MODEL into the
// create payload (extracted to `lib/model-options.ts`, shared with the bot
// panel's live picker so the allowlist can't drift). Measured 300.86 against
// 298.99 for the base at this branch head — +1.87 KB, ALL of it the new sheet:
//   ~1.6 KB  the Step-1 describe surface (goal hero + chips + drafted-name
//            derivation + Role field), the two-step state machine (create at the
//            Step1→Step2 transition, deferred start()), the goal→prompt /
//            role→desc launch split, and the animated Advanced disclosure.
//   ~0.3 KB  the create-time `CreateModelPicker` + the Step-2 connector body
//            (empty-vault teaching tile; `StoreView` itself stays in the lazy
//            /store chunk it already occupied — no bytes added there).
// The base was already at 298.99/299 (100%), so this feature COULD NOT land
// without a ratchet. The ENTRY gate — the hard limit protecting first paint —
// stays green and unmoved in headroom at 157.17/160 (98%). ceil(measured)=301,
// the same rule every fase/merge above used.
// RATCHETED 301 → 302 by the click-the-name per-bot connector panel (Plan 2,
// Workflow B). Clicking the bot NAME now opens its settings panel (split row hit
// target — name-as-button vs the thread-opening body), the Tools tab leads with
// connectors as its hero (Skills/MCP folded behind Advanced), the "+ Add
// connector" outline became the accent PRIMARY, own-grant rows gained an
// at-a-glance enable switch (lifted out of the ⋯ menu) plus an actionable
// "Needs sign-in" chip that deep-links into the connector's sign-in, and the
// restart HINT gained a one-tap "Restart to apply" (reusing the `restart`
// recovery rung, arm-confirmed mid-turn). Measured 301.93 against 300.95 for the
// base at this branch head — +0.98 KB, all of it in the already-lazy bot-panel /
// connectors chunks (grok-roster is lazy too; nothing lands on the hero path):
//   ~0.6 KB  the `RestartToApply` action (recovery rung + arm-confirm), the
//            per-row enable `RowToggle`, and the actionable sign-in chip +
//            `initialOpenId` deep-link plumbing through `StoreView`.
//   ~0.4 KB  the name-as-click open handler (+ deep-link `paneTab`), the mobile
//            focus-route panel-tab hint, and the `setEnabled` store action.
// The base was again at 300.95/301 (100%), so this feature could not land
// without a ratchet. The ENTRY gate stays green and unmoved at 157.42/160 (98%).
// ceil(measured)=302, the same rule every fase/merge above used.
// RATCHETED 302 → 303 by the layout foundation (Steps 1+2). Two additions land
// on the shell/hooks path: (1) the SINGLE keyboard/safe-area coordinator
// `useViewportShellVars` — it REUSES the existing `useKeyboardViewport` observer
// and, on each change, mirrors four numbers to CSS custom properties on <html>
// (--vvh / --vv-offset-top / --kb / --kb-safe-bottom) so every bottom-anchored
// surface reads one contract; mounted once in `layout.tsx`. (2) the global iOS
// input-zoom floor is pure CSS (one `@media (pointer: coarse)` rule + the :root
// var fallbacks) — CSS-side, not app JS. Measured 302.06 against 301.95 for the
// base at this branch head — +0.11 KB, all of it the coordinator hook + its
// mount (no consumer wiring yet: this step only publishes the vars, a visual
// no-op). The ENTRY gate stays green and unmoved at 157.58/160 (98%).
// ceil(measured)=303, the same rule every fase/merge above used.
// RATCHETED 303 → 305 by the overview press-and-hold restore (feat/grok-mode).
// The grok overview row shed its session lifecycle actions in the WS5/WS6
// rewrite — the inbox `GrokRow` had NO context menu at all, so restart / stop /
// archive were unreachable from a tile (only the classic tile still carried
// them, via the hover kebab + the mobile quick-peek drawer). This fase restores
// them on the grok row: a ~480 ms press-and-hold (and desktop right-click, and
// Shift+F10) opens the SHARED <SessionActionsMenu> anchored to the tile, with an
// iOS-context-menu dim (the opt-in `backdrop`) and the menu's own scale+fade,
// both with a reduced-motion fallback. Measured 304.90 against 302.08 for the
// base at this branch head — +2.82 KB, apportioned:
//   ~1.6 KB  the grok row wiring: <SessionActionsMenu> mounted per row (its body
//            already existed, but the grok chunk had never referenced it, so its
//            projection lands in that lazy chunk now), the long-press gesture,
//            the right-click / Shift+F10 seams, and the row-menu-bus import.
//   ~0.7 KB  `restart` in `use-session-actions` — the stop→start resume the
//            mobile quick-peek always had, lifted into the shared hook so the
//            kebab and the drawer run one code path (the drawer keeps its own
//            live-pane nonce; the kebab has no terminal to remount).
//   ~0.5 KB  the menu's Restart item + the opt-in backdrop portal + the
//            reduced-motion classes.
// The ENTRY gate — the one that guards the hero path — is UNMOVED as a gate and
// actually fell in absolute terms to 152.27/160 (95%) from the base's 157.57,
// because the grok chunk is lazy and the rebalance pushed weight off the entry
// path. ceil(measured)=305, the same rule every fase/merge above used.
// RATCHETED 305 → 308 by the flag-gated ?kbdebug composer probe (feat/grok-mode).
// The offline screenshot rig cannot render the real iOS soft keyboard, so the
// keyboard black-bar / composer-pinning bug is only observable on a real device.
// This adds a READ-ONLY, flag-gated overlay (`?kbdebug=1` / localStorage) that
// dumps the live visualViewport + the --vvh/--vv-offset-top/--kb/--kb-safe-bottom
// vars + the composer's ancestor chain (labelling the containing block it pins
// to) so ONE on-device screenshot is self-explanatory. Measured 307.88 against
// 305.00 for the base at this branch head — +2.88 KB, ALL of it a lazy chunk
// (`kbdebug-overlay-*.js`) that a normal cold load never fetches: the shell reads
// the flag ONCE at mount and only then triggers the dynamic import, so for users
// without the flag there is zero code fetched and zero work done. The ENTRY gate
// — the real hero-path guard — is UNMOVED as a gate and green at 152.49/160
// (95%): the overlay's weight is entirely off the entry path by construction.
// ceil(measured)=308, the same rule every fase/merge above used.
// RATCHETED 308 → 309 by the PWA served-version update guard (fix/grok-mode PWA
// reload bar). A PWA wedged on an OLD service worker can never fire the plugin's
// `onNeedRefresh`, so the SW path alone can never break that deadlock. This adds
// `lib/version-guard.ts` — a SW-lifecycle-INDEPENDENT heartbeat that polls
// `/api/version` and compares the server's live `current.sha` to the sha THIS
// bundle was built from (`__APP_BUILD_SHA__`, a vite `define`), surfacing the
// same one-tap reload bar via the shared `markWaiting` store on a mismatch.
// Measured 308.34 against 308.00 for the base at this branch head — +~0.5 KB, and
// UNUSUALLY it lands on the ENTRY chunk (152.95/160, 96%) because the guard is
// reached from `main.tsx → lib/pwa.ts` (the boot path), not a lazy route — but
// the ENTRY gate, the real hero-path guard, stays green with headroom. It reuses
// the existing adoption store (no second reload mechanism) so no data-loss path
// changes. ceil(measured)=309, the same rule every fase/merge above used.
// RATCHETED 309 → 310 by Settings → Advanced (feat/grok-mode). The Settings
// route (a lazy chunk, off the hero path) gains a collapsed "Advanced"
// disclosure that regroups the power-user / set-once / diagnostic sections, plus
// a Diagnostics section: a "Build" row that reuses `version-guard`'s
// `fetchServedSha`/`isNewerServedSha`/`adoptNewBuild` to show the running bundle
// sha + a one-tap reload when the server is newer, and a keyboard-debug toggle
// that flips `localStorage.kbdebug`. Measured 309.46 against 309.00 at this
// branch head — +0.46 KB, entirely on the lazy `settings` chunk (the ENTRY
// hero-path gate is UNMOVED and green). ceil(measured)=310, the same rule every
// fase/merge above used.
// RATCHETED 310 → 311 by the kbdebug rework (feat/grok-mode). The on-device
// composer probe (`components/dev/kbdebug-overlay.tsx`) was a full-screen fixed
// panel that COVERED ~2/3 of the phone and blocked the composer + navigation, so
// the owner could not open a real chat, raise the keyboard and read the numbers.
// It is now a small, draggable, NON-BLOCKING floating chip (pointer-events:none
// wrapper; only the chip/expanded-card opt back in) showing the live band px,
// tap-to-expand to the full LIVE+SETTLED dump, with a robust multi-selector
// composer probe. All of the +0.69 KB lands on the lazy, flag-gated
// `kbdebug-overlay` chunk (2.87 → 4.04 KB gz) — a chunk a NORMAL user never
// fetches (it is behind `?kbdebug=1` / `localStorage.kbdebug`), and the ENTRY
// hero-path gate is UNMOVED and green. Measured 310.76 against 310.00 at this
// branch head. ceil(measured)=311, the same rule every fase/merge above used.
// RATCHETED 311 → 312 by the chat text-selection fix (feat/grok-mode). A
// subagent-count/activity SSE delta handed the shared sessions query a new array
// reference every ~3s, minting new `mentions`/`names` Map identities that broke
// `TranscriptItem`'s React.memo → re-ran the un-memoised `ChatMarkdown` → WebKit
// collapsed any live text selection. The fix keys those two memos on a name
// signature (not the array ref) and adds a content-aware `arePropsEqual`
// comparator to `TranscriptItem` so a `buildTranscript` rebuild no longer
// re-renders unchanged bubbles. All of the +0.36 KB lands on the lazy
// `chat-panel` chunk (a Bot/Grok-mode surface off the hero path); the base app
// never fetches it and the ENTRY hero-path gate is UNMOVED and green at
// 153.26/160 (96%). Measured 311.31 against 310.95 at this branch head.
// ceil(measured)=312, the same rule every fase/merge above used.
// RATCHETED 312 → 313 by the kbdebug FULL ancestor-chain dump (feat/grok-mode).
// The on-device probe POSTed a snapshot keyed on a hard-coded
// `[data-testid=chat-composer]`, which returns EMPTY on the owner's real view —
// the visible composer is a DIFFERENT element and the residual keyboard band is
// created by some WRAPPER the testid never measured. `buildPostSnap` now also
// hit-tests the ACTUAL element just above the keyboard (`elementFromPoint` at
// bottom-center of the visual viewport, plus a second probe 30px higher) and
// walks it UP to <body>, capturing each node's computed box (padding/margin/
// height/transform/overflow) + rect — so the band-creating wrapper is visible
// server-side. All of the +0.31 KB lands on the lazy, flag-gated
// `kbdebug-overlay` chunk (4.83 → 5.14 KB gz) — a chunk a NORMAL user never
// fetches (behind `?kbdebug=1` / `localStorage.kbdebug`), and the ENTRY
// hero-path gate is UNMOVED and green at 153.36/160 (96%). Measured 312.22
// against 311.91 at this branch head. ceil(measured)=313, the same rule every
// fase/merge above used.
// RATCHETED 313 → 316 by the keyboard-layout MODE system (feat/grok-mode). The
// owner's real iPhone floats a ~68px black band above the soft keyboard on the
// mobile CHAT composer, and the simulator cannot reproduce it — so instead of
// guessing one fix the app ships ELEVEN independently-selectable keyboard-
// avoidance implementations (a Settings > Experimental dropdown, a `kbMode`
// setting, the `KbLayout` contract, a lazy registry, and eleven mode files) that
// the owner A/B-tests on-device and keeps whichever gives zero band. The weight:
//   ~1.5 KB  the registry (eleven {label, description} rows + lazy loaders) plus
//            the Settings dropdown that renders it — both on the LAZY settings /
//            mobile-focus route chunks, never the hero path.
//   ~1.5 KB  the eleven per-mode lazy chunks (`mode-0`..`mode-10`) — each its own
//            `import()` split so only the ACTIVE mode's code loads, and the
//            parallel implement agents can each fill one without touching a
//            shared file. Today all eleven are baseline passthroughs (they fill
//            out as the owner picks a winner on-device).
// The `KbLayout` seam through ChatSurface is a passthrough when no layout prop is
// passed, so desktop / benches / unit tests are byte-identical. All of the weight
// lands OFF the hero path: the ENTRY gate — the one that actually guards cold
// load — stays green at 154.57/160 (97%). Measured 315.35 against 313 at this
// branch head. ceil(measured)=316, the same rule every fase/merge above used.
// RE-RATCHETED 316 → 320: the eleven fully-implemented mode files (each a real
// keyboard-avoidance layout, no longer baseline passthroughs) push the measured
// main-app JS to 318.36; ceil(measured)+margin=320. Still all off the hero path;
// ENTRY gate unchanged at 154.73/160.
// RATCHETED 320 → 321 by the Companies onboarding wizard (feat/companies-grok):
// the guided invite flow — `<InviteWizardSheet>` (Cloudflare tunnel + Google
// login + colleague invite, resumable via `GET …/status`), its five tiny new
// primitives (`wizard-primitives.tsx`), the `use-external-access` hooks and the
// `external-access` client. Measured 320.54 against 320. ALL of it lands OFF the
// hero path: the sheet is `React.lazy`-loaded (its only entry-graph edge is the
// switcher's "Invite to <company>" trigger) and the DEV mock is dynamic-imported
// behind the `?mock` guard — so the ENTRY gate, the one that guards cold load,
// stays green at 156.40/160 (98%), unmoved by this fase.
// 321 → 324 at the connector-store Installed tab (feat/companies-grok, slice 2):
// the Browse|Installed tablist on `/store`, one row PER CONNECTED ACCOUNT (multi-
// account — a connector with 2 accounts shows 2 rows), and the per-account detail
// (grants via the shared GrantControl, the consumers blast-radius, reconnect /
// replace-account / disconnect / uninstall, add-account). Measured 323.95 against
// 320.04 for the branch parent — +3.91 KB, ALL of it OFF the hero path (the entry
// gate's +0.09 is hash churn, see BUDGET_ENTRY_JS above):
//   +~3.4 KB  `store/installed-panel` — the whole Installed surface, IMPORTED INTO
//             the already-lazy `store-view` chunk (not a second chunk: folding it
//             in avoids adding a chunk's preload wiring to the entry map). The
//             list, the per-account row (status + grant-level chips), and the
//             detail sheet (account block + the lifecycle verbs + the account-aware
//             GrantControl + the consumers list + the add/replace credential form).
//   +~0.5 KB  the `connectors` client + `connectors-store` additions (the consumers
//             read, the disconnect/reconnect verbs, `useConnectorGrants`, the
//             account-aware grant routing threaded through `grant-control`) — on
//             the store / grant-control chunks, reached only under the store route.
// A genuine additive feature — the owner's flagship multi-account surface, not a
// regression to trim: ceil(measured)=324, the same rule every fase since B3 used.
// The `/?mock` seed is DEV-gated + dynamic-imported (tree-shaken from prod).
// 324 → 326 at the connection-health / Test-connection layer (feat/companies-grok,
// slice 3): per-account "Test connection" (a per-kind probe — IMAP login for iCloud,
// a reachability GET for a URL MCP, else honestly "can't test"), the honest health
// dot (Active/Expired/Error — an expired/errored account NEVER reads Active),
// "last used Nd ago" freshness (stamped at launch), and the "Checked Nm ago —
// verified/expired/failed" line. Measured 325.50 against 323.95 for slice 2 —
// +1.55 KB, ALL of it OFF the hero path (the ENTRY gate stays green at 157.82/161,
// 98%, unmoved — installed-panel is in the already-lazy `store-view` chunk):
//   +~1.3 KB  `store/installed-panel` — the Test-connection verb + its busy/note
//             state, the last_error surfacing, the row/detail freshness + checked
//             labels, and the Expired relabel. In the lazy `store-view` chunk.
//   +~0.25 KB the `connectors` client + `connectors-store` additions (the
//             `testConnection` endpoint + its cache-invalidating mutation) — on the
//             store chunk, reached only under the store route.
// A genuine additive feature (Slice 3's freshness+validity layer), not a
// regression to trim: ceil(measured)=326, the same rule every fase since B3 used.
// 326 → 328 at the Claude-driven connect flow P0+P1 (feat/companies-grok, slice 4):
// the per-connector AUTH DESCRIPTOR carried end-to-end (server `manifest::AuthKind`
// + the curated Lane taxonomy in `catalog::auth_and_creds_for` + `api::derive_auth`;
// web `ConnectorAuth`/`connectorAuthKind`), which DELETES the `OAUTH_BRANDS` brand
// regex and stops the card guessing — Slack no longer shows a fake "API key" field,
// an api_key card shows a "Get your key →" link, "No sign-in needed" shows ONLY for
// kind=none — and the ONE shared `<ConnectFlow>` renderer that both the in-chat
// ConnectCard and the store detail mount (the store's duplicate lane/seal/AddedPanel
// render is deleted). Measured 327.78 against 325.50 for slice 3 — +2.28 KB, and the
// ENTRY gate — the hard one guarding cold load — MOVED DOWN 159.77 → 157.02/161 (98%)
// because the on-demand connect renderer is now `React.lazy`-split out of the chat
// chunk into its own `connect-flow` chunk (the same treatment StoreView /
// InviteWizardSheet get — the connect card only ever shows when a bot's connect()
// stalls):
//   +~2.0 KB  the shared `store/connect-flow` chunk — the 5 auth lanes (OAuth / key
//             / form / the honest mcp_oauth terminal note / none), the fields, the
//             seal, and the agent-as-probe + Test-connection leg. A NET ADD that
//             pays for TWO deletions folded elsewhere: ConnectCard's bespoke lane
//             (chat chunk) and connector-detail's duplicate lane + AddedPanel
//             (store-view) both came OUT; the shared file is richer than either copy
//             it replaces, plus a lazy chunk's own preload wiring.
//   +~0.3 KB  the `connectors` client + descriptor types (`ConnectorAuth`/`AuthKind`,
//             `connectorAuthKind`/`connectorNeedsCredential` replacing the deleted
//             `OAUTH_BRANDS` regex, `putCredentialFull`, `account_ref`/`account_label`
//             on the credential response) + the auth-kind status fixes in
//             `granted-connectors` (the false-green `needsSignIn`) and `installed-panel`.
// A genuine additive feature (the connect-flow correctness layer), not a regression
// to trim: ceil(measured)=328, the same rule every fase since B3 used.
// 328 → 329 at the store→chat CONNECT handoff (feat/companies-grok, slice 5): the
// store can now PUSH the connect card into a specific bot's chat by setting the
// SAME per-session live-state a bot's own `connect()` tool raises, so the existing
// ConnectCard renders the pushed card untouched (no new renderer). Web add is a
// "Connect in a bot →" affordance on ConnectorDetail (primary CTA for mcp_oauth,
// which has no key to paste; secondary for keyed lanes), a one-bot fast path, a
// `ResponsiveSheet` bot picker (`connect-in-bot-picker`, reusing HqMark/CompanyMark
// + the roster row grammar) for the many-bots case, and one `sessionsApi.connectInBot`
// method. Measured 328.44 against 327.84 for slice 4 — +0.60 KB, ALL of it OFF the
// hero path: it lands in the already-lazy `store-view` chunk, so the ENTRY gate — the
// hard one guarding cold load — is UNMOVED and green at 157.06/161 (98%).
//   +~0.5 KB  `store/connect-in-bot-picker` + the ConnectorDetail affordance/fast-path/
//             picker wiring (eligible-bot scoping by `activeCompany`, the handoff POST
//             + navigate into `/focus/:name`) — store-route-only code.
//   +~0.1 KB  the `sessionsApi.connectInBot` client method.
// A genuine additive feature (the store→chat handoff), not a regression to trim:
// ceil(measured)=329, the same rule every fase since B3 used.
// 329 → 334 at P2b guided-connect (feat/companies-grok, slice 6): the device-code
// engine (P2a) gets its two web surfaces + ease-badging. Measured 333.36 against
// 329.00 — +4.36 KB, ALL of it OFF the hero path (it lands in the already-lazy
// `store-view`/connect chunks; the ENTRY gate — the hard one guarding cold load —
// is UNMOVED at 157.10/161 (98%), +0.01 KB). Where the bytes went:
//   +~2.4 KB  `store/enable-signin-sheet` — the guided do-once OAuth-app
//             registration wizard (4 steps on the shared `ResponsiveSheet` +
//             `wizard-primitives`: why / create-app deep-link + pre-filled
//             CopyFields + scopes / paste client_id+secret / done). Owner-only,
//             store-route code.
//   +~1.2 KB  the Lane A device sub-flow inside the shared `<ConnectFlow>` (the
//             `device` phase: the big copyable user_code panel, "Open {provider} →",
//             the RFC-8628 poll loop honouring interval/slow_down/expiry) — shared
//             by the store detail AND the in-chat ConnectCard via ONE component.
//   +~0.5 KB  `lib/api/oauth` + `hooks/use-oauth-apps` (the owner-probe query +
//             register mutation) and the `lib/api/connectors` device types/calls.
//   +~0.3 KB  ease-badging: the `EaseBadge` pill (mcp_oauth "Easiest" / oauth_device
//             "1-tap") + the `connectorEaseRank` tiebreak in the store grid sort.
// A genuine additive feature (the "Claude-guided connect" payoff), not a regression
// to trim: ceil(measured)=334, the same rule every fase since B3 used.
// 334 → 335 at P2c BYO-domain (feat/companies-grok, slice 7): the wizard's Domain
// step gains a "Choose your domain" sub-step so the operator picks their OWN base
// domain (a Cloudflare zone their token controls) instead of the de-hardcoded
// `s.iwd.nl`. Measured 334.20 against 334.00 — +0.86 KB over the P2b floor
// (333.34), ALL of it OFF the hero path: it lands in the already-lazy
// `invite-wizard` chunk + the eagerly-cached api barrel, and the ENTRY gate — the
// hard one guarding cold load — is UNMOVED at 157.09/161 (98%), +0.00 KB (grep
// finds none of `external-access/zones` / `base-domain` in `index-*.js`). Where
// the bytes went:
//   +~0.55 KB  `ChooseDomainStep` in `invite-wizard-sheet` — the CF zone
//              auto-discovery UI: the pick-one radio list (multi-zone), the
//              auto-select+confirm (single zone), the no-domains / error empty
//              states, and the live `{slug}.{zone}` preview. Wizard-route-only,
//              lazy code.
//   +~0.20 KB  `useZones` + `useSetBaseDomain` (+ `externalZonesKey`) in
//              `use-external-access` — the query/mutation pair that reads the
//              token's zones and persists the choice; both route through the DEV
//              mock, both lazy with the wizard.
//   +~0.10 KB  `externalAccessApi.zones` / `.setBaseDomain` in the api barrel
//              (the only eagerly-reachable bytes; the new wire types erase).
// A genuine additive feature (BYO-domain — an open-source box can no longer be
// pinned to the maintainer's infra), not a regression to trim: ceil(measured)=335,
// the same rule every fase since B3 used.
// 335 → 337 at the quick-tunnel "try without a domain" branch (feat/companies-grok,
// slice 8): the Domain step gains a two-card chooser (quick tunnel vs BYO-domain),
// an ephemeral temporary-link panel, and a Google-less 2-step order with per-person
// magic-link invites. Measured 336.13 against 335.00 — +1.77 KB over the P2c floor
// (334.36), ALL of it OFF the hero path: it lands in the already-lazy `invite-wizard`
// chunk + the eagerly-cached api barrel, and the ENTRY gate — the hard one guarding
// cold load — is UNMOVED at 157.10/161 (98%), +0.01 KB (grep finds no
// `external-access/quick-tunnel` in `index-*.js`). Where the bytes went:
//   +~1.4 KB   `QuickTunnelChoice` + `QuickTunnelPanel` in `invite-wizard-sheet`
//              (the flagship chooser cards, the ephemeral link panel + honesty
//              notes) and the quick-branch forks in Domain/Person/Success. Lazy.
//   +~0.25 KB  `useStartQuickTunnel` / `useStopQuickTunnel` in `use-external-access`
//              + `startQuickTunnel` / `stopQuickTunnel` in the api barrel (the only
//              eagerly-reachable bytes; the new wire types erase).
// A genuine additive feature (no-domain onboarding), not a regression to trim:
// ceil(measured)=337, the same rule every fase since B3 used.
// 337 → 338 at the Cloudflare agent-inbox step (feat/companies-grok, slice 3): the
// wizard gains an optional "give this company's bots their own email" step
// (`AgentInboxStep`) that mints `agent@<domain>` via CF Email Routing forwarding to
// a connected mailbox, with the honest one-click destination-verification state.
// Measured 337.39 against 337.00 — +0.39 KB, ALL of it OFF the hero path: it lands
// in the already-lazy `invite-wizard` chunk + the eagerly-cached api barrel, and the
// ENTRY gate — the hard one guarding cold load — is UNMOVED at 157.11/161 (98%),
// +0.00 KB (grep finds no `external-access/agent-inbox` in `index-*.js`). Where the
// bytes went:
//   +~0.30 KB  `AgentInboxStep` in `invite-wizard-sheet` (the form, the
//              verification-pending panel, the live/remove states) + the `inbox`
//              step in the permanent order. Wizard-route-only, lazy code.
//   +~0.09 KB  `useAgentInbox` / `useDeleteAgentInbox` in `use-external-access` +
//              `agentInbox` / `deleteAgentInbox` in the api barrel (the only
//              eagerly-reachable bytes; the new wire types erase).
// A genuine additive feature (the agent-inbox), not a regression to trim:
// ceil(measured)=338, the same rule every fase since B3 used.
// 338 → 339 at the ANSWERABLE ASKUSERQUESTION CARD (feat/companies-grok): a bot's
// AskUserQuestion reached chat as a generic ``Run `AskUserQuestion`?`` permission
// card with three inert buttons and "chat can't answer this one yet" — because the
// answerable path depended on a pty SIGHTING the current Claude Code does not
// reliably produce. The fix drives the card from the STRUCTURED
// `session.question_request` the server parses off the tool call, so the real
// question + its real options are on the card regardless of what the terminal
// draws, and clicking an option answers it in the pty (`Down` × index, then Enter).
// Measured 338.19 against 338.00 — +0.19 KB, ALL of it on the LAZY chat chunk (the
// live layer is chat-only; the ENTRY hero-path gate is unmoved). Where the bytes
// went:
//   +~0.15 KB  `QuestionCard` in `live-layer.tsx` (the card, its multi-select
//              deferral chrome, the chain branch + `askKind` question rank) and the
//              tiny `question-answer.ts` transport (`Down`×i + Enter via `keyPlan`).
//   +~0.04 KB  the `onAnswerQuestion` prop threaded through `conversation.tsx`. The
//              new wire types (`QuestionRequestInfo`, the two session fields) erase.
// A genuine additive feature (the question is now clickable from chat instead of a
// dead prompt), not a regression to trim: ceil(measured)=339, the same rule every
// fase since B3 used.
// 339 → 342 at the DESKTOP SIDE-PANEL CHAT⇄TERMINAL TOGGLE (feat/companies-grok):
// the grok overview's right pane mounted the chat renderer ONLY, with the terminal
// as an escape that LEFT the roster for /focus ("Phase 1 does not reproduce the
// terminal in the pane"). Phase 2 mounts the SAME live terminal in the pane behind
// the SAME `RendererSwitch` the mobile seam uses — one toggle, one persisted mode
// pref, one `RendererShell` retention shell — so a desktop user switches chat↔term
// in place instead of losing the roster. Measured 341.17 against 339.00 — +2.17 KB,
// and NONE of it on the hero path: the ENTRY gate MOVED DOWN (154.25 / 161, from
// 157.10) because the new lazy `thread-pane` boundary pulled `use-chat-renderer` /
// `use-keyboard-viewport` / `status-dot` OUT of the entry chunk into their own
// shared chunks. Where the +2.17 KB of app-total went:
//   +~1.3 KB   the `thread-pane` chunk itself (the RendererShell composition, the
//              switch's two homes, the terminal wiring — all reused, lazy).
//   +~0.9 KB   gzip overhead of the three tiny shared chunks Vite split out once a
//              second import edge (the pane) reached them — raw bytes barely moved
//              (entry raw 587→577 KB); the app-total delta is small-chunk gzip loss.
// A genuine additive feature (the desktop pane now has the terminal in place), not a
// regression to trim, and the guarded hero gate improved: ceil(measured)=342, the
// same rule every fase since B3 used.
//
// 342 → 345 at "CREATE YOUR OWN CONNECTOR" (feat/companies-grok): the store gains a
// first-class "build a connector" flow — a permanent dashed grid tile + a
// zero-results CTA both open the `CreateYourOwnSheet` (request + notes + a
// company-scoped bot picker with a "＋ Launch a new bot" row), which composes a
// `<supermux-connector-task>` message (request + a client-built catalog digest + a
// pointer to the new `/supermux-connector` guide) and hands it to the chosen bot via
// `POST /api/sessions/{name}/send`; plus a `RegisterConnectorSheet` for the owner's
// one-tap admin install (`POST /api/connectors`) + `@company` grant. Measured 344.68
// against 342.00 — +3.29 KB, and EVERY byte lands in the LAZY `store-view` chunk (the
// `/store` route + the bot sheet both `React.lazy` it) plus the tiny pure
// `connector-task` helper: the ENTRY/hero gate is UNCHANGED at 154.25 / 161 KB (the
// feature's hero-path cost is ZERO). A genuine additive store surface, not a
// regression to trim; ceil(measured)=345, the same rule every fase since B3 used.
//
// 345 → 355 at FILES v1, THE BOT COMPANY DRIVE (feat/files): `/files` stops being a
// `$HOME` browser with a session dropdown and becomes the shared drive — a Spaces
// landing (HQ + one card per company, with a live activity line), a space crumb
// replacing `SessionPicker`, a row menu (Rename/Move/Copy/Duplicate/Send-to-bot),
// `+ New`, a dir-only destination sheet, multi-select with a safe-area bulk bar and
// a concurrency-4 client fan-out, `?select=` deep links, and SSE liveness.
// Measured 354.36 against 345.00 — +9.79 KB against the parent's own 344.57, which
// is the honest price of six new surfaces plus the gzip loss of splitting them out.
//
// THE HERO PATH GOT CHEAPER, not more expensive. `/files` was EAGERLY imported into
// `App.tsx` — the only non-hero route that still was — so every byte of this feature
// would have landed on first paint for users who never open Files. It is now
// `React.lazy` alongside Settings / Store / TeamDetail, and the ENTRY gate MOVED
// DOWN: 148.60 / 161 KB, from the parent's 154.24. That is −5.64 KB gz off cold load
// for every visitor, while the feature's own ~9.8 KB is paid only by someone who
// actually opens the drive.
//
// Where the app-total delta went (all in the new lazy `files` chunk + its shared
// leaves): the Spaces grid + its pure card builder, four `ResponsiveSheet` surfaces
// (rename / new / destination picker / send-to-bot), the select bar, the space
// crumb, the HQ projects list, and the data layer (`mapWithLimit`, the bulk summary,
// `companyForPath`, `useFilesLive`). ceil(measured)=355, the same rule every fase
// since B3 used.
//
// 355 → 384 at the BOT-MODE SUITE INTEGRATION: the six-feature branch (image
// lightbox, bot-panel polish, composer delay-send, Workflows, Files, the shared-
// browser workspace) lands together. Measured app-JS total 383.20 → ceil 384. The
// whole delta is in LAZY chunks — the Workflow composer (step tree + cadence
// grammar), the Files drive, the shared-browser workspace (takeover canvas +
// socket), and their data layers — each paid for only by a visitor who opens that
// surface. THE HERO PATH DID NOT MOVE: entry JS is 153.12 / 161 KB (95%), so none
// of these six features lands on cold load. ceil(measured)=384, same rule as B3.
//
// RATCHETED 384 → 412 by the shared-browser mobile wave: the smart field-aware
// sign-in (detection algorithm + state machine + sheet), the browser toolbar +
// keyboard/viewport fixes, and the mobile-UA path. All of it lands in the LAZY
// /browser + roster chunks (takeover-panel-*.js is its own 15.68 KB chunk), not
// on cold load — the ENTRY gate held at 153.46 / 161 KB (95%). ceil(measured 405.25)
// + a little headroom = 412, same argue-in-the-PR rule as every bump above.
//
// RATCHETED 412 → 416 by company-scoping the full-page surfaces: the shared
// `<ScopedPageHeader>` mounts the `<CompanySwitcher>` (a ~3 KB shared chunk) on
// /workflows, /store and /browser as well as the roster, so the switcher moved
// from one lazy chunk into the shared app graph (+2.4 KB). The HERO PATH still did
// not move (entry JS 158 / 161 KB); this is pages a bot-mode user navigates to,
// not cold load. ceil(measured 414.43) + headroom = 416.
//
// RATCHETED 416 → 418 by the COMPANY GROUP CHAT hero (`components/chat/group-chat/`):
// the Slack-style `<ChatChannel>` — channel header + member facepile, the three
// differentiated message kinds, the router's routing row, `@mention` chips and the
// composer — mounted at the top of the company overview. Measured app-JS total
// 414.39 → 417.41 (+3.02 KB gz), and +2.02 KB of that is inside the LAZY
// `grok-roster` chunk (7.39 → 9.41 KB), i.e. paid only by a bot-mode user who
// lands on the overview. THE HERO PATH BARELY MOVED: entry JS 158.22 → 158.71 /
// 161 KB (98.6%) — the +0.49 is shared leaves (`ui/composer`, `human-mark`,
// `mark-status`) hoisting into the shared graph, not new cold-load code. The
// feature reuses B0's shipped primitives (`MessageRow`, `SessionMark`,
// `MentionChip`, `Facepile`, `Composer`) rather than shipping a second chat
// surface, which is what keeps the delta at 3 KB instead of 15.
// ceil(measured 417.41) + headroom = 418, same rule as every bump above.
//
// RATCHETED 418 → 423 by WIRING that hero to the live channel: the shared
// `ChatSocket` pointed at `/ws/companies/{id}/groupchat` (a `path` seam, not a
// second socket), the history-paging hook, the `for_company` badge tick, and a
// real composer — the `@`-member popover (`<EntityPickerView>`, the same listbox
// chat / ⌘K / the workflow prompt field use) plus the waking send into the Main
// Assistant. MEASURED IN ISOLATION by unmounting the hero and rebuilding:
// 415.12 without it, 421.33 with it — 6.21 KB gz for the whole feature, of which
// 4.65 lands in the LAZY `grok-roster` chunk (7.39 → 12.04) and the remainder is
// the picker + `use-sse` hoisting into the shared graph. THE HERO PATH DID NOT
// MOVE: entry JS 158.23 → 158.73 / 161 KB (99%), so none of it is on cold load.
// The number is small because the socket, the picker, the composer pill and the
// input plane are all REUSED — a second data plane here would have cost 20 KB.
// ceil(measured 421.33) + headroom = 423, same rule as every bump above.
// RATCHETED 423 → 427 by the group-chat DELIGHT pass (jump-to-latest pill, day
// dividers, unread separator, URL/PR-ref linkifier, animation wiring — reuses the
// existing [data-grok] motion bank, no new deps): ceil(measured 425.10) + headroom.
//
// RATCHETED 427 → 440 by the rest of the BOT-MODE SUITE (the company identity +
// onboarding tail of PR #123). Measured 438.33 against 425.14 for the tree that
// set the 427 ceiling (f32296f2, the delight pass) — a +13.19 KB wave, measured
// by rebuilding that exact tree rather than trusting the last number written
// down. Where every KB of it went, by CHUNK (the diff of the two reports, so
// this is attribution, not a story):
//   +6.87 KB  `use-company-channel` — the group chat's data plane, now its OWN
//             chunk because the full-screen `/company/:id/chat` route shares it
//             with the overview hero. It did not appear from nowhere: the same
//             pass took `grok-roster` DOWN 13.12 → 8.12, so the extraction is
//             about +1.9 KB net and the rest is code that already existed moving
//             to where both surfaces reach it without a second copy.
//   +3.35 KB  `botmode-intro` — the five-screen "Run a company of bots" intro.
//             It landed on the ENTRY chunk when it was written; this PR makes it
//             `React.lazy` (`onboarding-host.tsx`), which is what took the hero
//             path from 163.02 back to 160.35. A first-run-only story does not
//             belong on every cold load, and now nobody but a first-runner
//             fetches it.
//   +2.41 KB  `company-settings-sheet` (lazy) — the logo upload / favicon fetch
//             / accent picker sheet, plus `dominant-color.ts` sampling the
//             uploaded logo. Reached only from a company's ⋯ menu.
//   +1.83 KB  `delete-company-sheet` (lazy) — the type-to-confirm cascade
//             teardown. Same door, same reader.
//   +1.48 KB  `ui-store` — the zustand store hoisted into its own shared chunk
//             now that the sheets above and the intro all read it. Shared code
//             leaving the chunks it was inlined in, not new code.
//   +1.11 KB  `company-chat` — the phone-sized full-screen channel route.
//   +0.56 KB  the ENTRY chunk (159.79 → 160.35), and the sign is what matters:
//             the intro's ~3 KB came OFF it in this PR, so the residue is the
//             company logo/accent reads (`companyLogoUrl` + `apiToken` in
//             `company-mark`) plus the nav/roster leaves the scope ring pulls in.
//             The gate that actually guards first paint stays GREEN at
//             160.35 / 161 KB, and it did NOT move up to make room for anything.
//   ~+0.9 KB  the remainder, spread over `browser` (+0.45 — the grant verb
//             replacing the toolbar camera, reusing `SessionPicker`),
//             `human-mark`, `company-switcher`, `company-mark`, `companies`.
// ceil(measured 438.33) + headroom = 440, the same rule every bump above used.
//
// RATCHETED 440 → 441 by the round-3 honesty fixes on the bot panel (same PR).
// The 440 above was ceil(438.33), but the branch has since drifted to 439.84 —
// 0.16 KB of headroom, i.e. the same tripwire state the ENTRY ledger above
// documents ("parked at EXACTLY 160.00/160.00 ... it had silently become a
// tripwire the next web change of ANY kind would trip"). Measured 440.32, and
// the +0.48 KB is attributable to ONE chunking move, not new surface:
//   +0.60 KB  a new shared `team-attention` chunk. The bot panel now renders the
//             ROSTER's state word (`stateWordFor`) instead of `session.status`
//             capitalised — `mena` read `done` in the roster and `Idle` in the
//             panel beside it — so the roster's lazy chunk and the panel's lazy
//             chunk share the module, and rolldown split it out.
//   -0.37 KB  `grok-roster`, the same module leaving it. Net for the extraction
//             is ~+0.23 KB of chunk boilerplate; the rest is real code.
//   +0.18 KB  `bot-panel` — the recall-page turn bound (`lastExchange` no longer
//             files an older turn's receipts under the prompt above them) and
//             the memory panel's empty-state decision.
//   +0.05 KB  the ENTRY chunk, all of it hash churn in the import map. The gate
//             that guards first paint stays GREEN at 160.69 / 161 KB and did NOT
//             move; the alternative placement (folding the word into
//             `lib/mark-status`, which IS on the hero path) measured 161.02 and
//             was rejected for exactly that reason.
// ceil(measured 440.32) + headroom = 441, the same rule every bump above used.
//
// RATCHETED 441 → 442 by the invite wizard's honesty + instruction fixes
// (fix/invite-quick-tunnel). The 441 above was ceil(440.32), and the branch
// parent measures 440.90 — 0.10 KB of headroom, the tripwire state this ledger
// keeps documenting. Measured 441.35, and the +0.45 KB is COPY, not surface:
//   +~0.3 KB  the rewritten "Connect your own domain" step. The old version was
//             four lines that sent a person into a zone's menu hunting for a
//             "Cloudflare Tunnel" item that lives at ACCOUNT level; it is now
//             seven numbered taps naming the real 2026 pages (My Profile → API
//             Tokens / Manage Account → API Tokens) and the four permission rows
//             with what each one buys. The owner could not complete the step
//             without it, so the bytes ARE the feature.
//   +~0.15 KB the temporary link's honest STOPPED state — the panel that says
//             "the tunnel stopped" instead of silently re-rendering the chooser,
//             plus `lib/quick-tunnel`'s three-state view.
// ALL of it lands OFF the hero path: `<InviteWizardSheet>` is `React.lazy` behind
// the switcher's "Invite a teammate" row (its chunk grew 9.03 → 9.31 KB). The
// gate that guards first paint is UNMOVED and green at 160.69 / 161 KB.
// ceil(measured 441.35) + headroom = 442, the same rule every bump above used.
// v0.6.1 pjbakker INTEGRATION: 441 -> 443. Measured 442.67 against 440.30 on
// origin/main built the same way, i.e. +2.37 KB gz for the whole nine-branch
// wave. The entry-chunk share of that is itemised at `BUDGET_ENTRY_JS` above;
// the remainder is the archived filter's own rules module and the two small
// lazy-route additions (the tile's account tag, the composer's archive-on-stop
// row). Set from the FINAL integration measurement rather than from any one
// branch, since four of the nine add web bytes to these same two counters.
//
// CORRECTED to 451 before merge. 443 was ceil(measured) — the ENTRY gate's rule,
// applied to the wrong gate. The 2026-08-17 policy recorded above draws the
// distinction explicitly: "the ENTRY gate above is the designed hard limit
// protecting the hero path; this total is a floating awareness ceiling at
// measured+2%". ceil() left 0.31 KB of headroom on a shared, per-PR gate, so the
// next ~300 bytes added to ANY lazy route would have red-lighted an unrelated
// v0.6.1 PR with a failure that says nothing about that PR. Final measurement
// 442.69 (which includes the archive-on-stop copy fix disclosing that the marker
// is a per-BOT property and fires on a manual stop); 442.69 x 1.02 = 451.5, so
// 451. Still an awareness ceiling: every PR that moves it justifies its bytes.
// RATCHETED 451 -> 462 by the connector-supervision fix
// (`fix/connector-supervision`). Read the measurement honestly, because the
// interesting half is not this branch:
//
//   origin/main (8b10a8d1), built the same way   452.44 KB  ← ALREADY over 451
//   this branch                                  452.85 KB  ← +0.41 KB
//
// i.e. this gate was RED on main before a line of this branch existed; some
// earlier PR spent the 1.44 KB and did not ratchet. Fixing that here rather than
// leaving the next author to trip over it. This branch's own +0.41 KB is:
//   ~+0.25 KB  `lib/connector-view.ts` + the Domain step's third branch — the
//              wizard can no longer render a spinner captioned "This runs the
//              connector on your box" while the box has reported that NOTHING is
//              running. The stalled branch carries the box's own reason and a
//              "Try again", which is the whole point of the fix.
//   ~+0.16 KB  the `ConnectorStatus` wire type + the connected-state chip
//              (which connector is carrying the tunnel: supervised, or one that
//              was already running).
// It lands in the LAZY `invite-wizard-sheet-*` chunk (10.95 KB), not the entry
// chunk: the ENTRY (hero-path) gate is UNMOVED at 162.88/163 — byte-identical to
// main, because nothing here is on the cold path.
// The ceiling follows this counter's documented policy (measured x 1.02, NOT
// ceil(measured) — see the 2026-08-17 note above): 452.85 x 1.02 = 461.9 -> 462.
//
// RATCHETED 462 -> 471 by the brokered-OAuth return fix (`fix/oauth-return-ux`).
// Same shape as the ratchet above, and the interesting half is again not this
// branch:
//
//   origin/main (e9870fd5), built the same way   461.67 KB  ← 99.93% of 462
//   this branch                                  461.88 KB  ← +0.21 KB
//   this branch, on CI's zlib                    462.03 KB  ← RED by 30 bytes
//
// 0.33 KB of headroom on a shared per-PR gate is not a budget, it is the
// tripwire this file warns about twice: gzip output differs by ~0.16 KB between
// this box and the runner, so on main the gate was already inside its own
// measurement noise. The next author to add ANY feature was going to get a red
// that says nothing about their change. Ratcheting here rather than leaving it.
//
// This branch's own +0.21 KB, all of it in LAZY route chunks (the ENTRY gate
// MOVED DOWN, 161.05 -> 160.29, because nothing here is on the cold path):
//   ~+0.10 KB  `oauthConnection` / `consumerTargets` in `lib/api/connectors.ts`
//              — the pure derivation of "is this connector connected, as whom,
//              with how many tools" from the card's accounts. It replaces a
//              local-state guess that a full-page OAuth redirect destroyed, which
//              is why a completed sign-in kept rendering its initial state.
//   ~+0.11 KB  `<McpOauthLane>` + its status line: one status header, one picker,
//              one action — net of DELETING the old lane, the duplicate "Sign in
//              again" button and the second grant control it replaces.
// Policy: 461.88 x 1.02 = 471.1 -> 471.
//
// Rebased onto that ratchet: the base now carries the oauth-return +0.21 KB, so
// 466.07 measured here becomes ~466.3 on the merged main — x 1.02 = 475.6 -> 476
// still holds; re-measured after the rebase (see the release gate).
// RATCHETED 462 -> 476 by chunked, resumable uploads (`feat/large-resumable-uploads`).
// The measurement, both halves built the same way in the same worktree:
//
//   origin/main (e9870fd5)   entry 161.05   app 461.62   files chunk 14.18
//   this branch              entry 161.05   app 466.07   files chunk 18.61
//                            ─────────────  ───────────  ────────────────
//                                    0.00        +4.45            +4.43
//
// Read the three columns together: the app total moved +4.45 KB and the LAZY
// `files-*` chunk moved +4.43 KB. Within rounding, ALL of it is the files
// route's own chunk — the upload manager (`lib/upload/manager`), the pure
// protocol module (`lib/upload/protocol`: chunk ranges, the sliding rate
// window, backoff, the reload manifest, the tray's copy) and the tray
// component. `grep` finds none of those symbols in `index-*.js`.
//
// The ENTRY gate — the one that guards first paint — did NOT move to make room
// for anything: 161.05 -> 161.05, byte-identical, and green at 98% of 164 —
// `grep` finds zero upload symbols in `index-*.js`. A first-time visitor who never opens
// Files downloads not one byte of this feature.
//
// The bytes bought: uploads up to 10 GB that survive a dropped connection, a
// closed laptop lid and a server restart, with a real progress bar, a live
// speed, an ETA, per-file cancel/retry and the server's own sentence on
// failure. The replaced path was one buffered multipart POST capped at 200 MB
// with no progress at all. Cheaper placements were considered and rejected: the
// pure module cannot fold into the component without losing the unit tests that
// pin the range/resume arithmetic (the part where an off-by-one costs someone a
// 9 GB file), and it cannot live in `lib/api/files` because that module IS on
// the hero path.
// This counter's documented policy is measured x 1.02, NOT ceil(measured) — see
// the 2026-08-17 note above: 466.07 x 1.02 = 475.4 -> 476.
//
// RATCHETED 476 -> 478 by the agent deep link (rebased onto the uploads ratchet) (`feat/agent-deep-link`). The
// envelope is the real story again — 462 was itself a x1.02 bump, and the
// branch parent had spent nearly all of it:
//
//   parent 8caae253, built the same way   461.52 KB  <- 0.48 KB of headroom
//   this branch                           462.49 KB  <- +0.97 KB
//
// What the +1.01 KB buys: a bot's home thread had NO URL, so nothing could link
// to it and every "open this agent" link — including every push notification —
// landed in the full-screen terminal, in whatever company scope you happened to
// be browsing. `lib/agent-href.ts` is that address (`/agent/<name>`), its
// resolver, and the roster effect that consumes it once and switches the scope.
// It is its own 0.21 KB chunk, imported by ten LAZY chunks; `grok-roster`
// carries the consume-once effect and its unknown-name toast (9.46 KB), and the
// rest is content-hash churn spread over the chunks those two touch.
//
// The gate that actually guards first paint is UNMOVED in substance and green:
// 161.19 / 164 KB, +0.19 KB of import-map churn from re-rolling those hashes —
// nothing here lands on the cold path.
//
// 462.49 x 1.02 = 471.7 -> 471. Deliberately NOT ceil(measured) = 463: the
// v0.6.1 note above records that exact mistake and its correction, because a
// sub-KB ceiling on a gate every web PR shares red-lights the NEXT author with
// a failure that says nothing about their branch — which is precisely what
// happened to this one.
// Re-measured after the rebase onto the uploads ratchet (oauth return + uploads
// + this branch, one build on this box): 468.78 KB. Policy: 468.78 x 1.02 =
// 478.2 -> 478.
//
// RATCHETED 478 -> 488 by chat answering through the asks API
// (`feat/chat-answers-no-terminal`, stacked on the asks API). Measured the same
// way on the same box:
//
//   parent origin/maxmax/asks-api       474.87 KB  <- 3.13 KB of headroom
//   this branch                         478.94 KB  <- +4.07 KB
//
// ALL of it is the lazy `chat-panel` chunk (48.97 -> 53.02); every other chunk
// moved by hash churn only, and the entry gate is green and unmoved in
// substance (163.72 -> 163.78 / 164, import-map churn). What the 4 KB buys:
// the permission / question / form cards answer through Claude Code's own
// decision hook instead of keys pressed into the pty — every option on every
// build, multi-select, several questions, the free-text row, Claude's own
// "Yes, and always allow …" offers by name — plus the live asks list it reads
// (`hooks/use-asks`, `lib/api/asks`) and the composer routing a typed sentence
// into the open ask. The key-pressing paths stay as the fallback for sessions
// whose hooks predate the decision hook, so nothing was removable yet.
//
// Policy: 478.94 x 1.02 = 488.5 -> 488.
//
// RATCHETED 488 -> 499 by the chat file quick look (`feat/chat-file-quicklook`).
// Measured the same way on the same box, both halves built in one worktree:
//
//   origin/main (b09d0bff)   entry 164.27   app 483.51   files 18.75
//   this branch              entry 164.33   app 489.23   files 14.50
//                            ─────────────  ───────────  ───────────
//                                   +0.06        +5.72        -4.25
//
// (Re-measured after review fixes: nested-control guard, bare-name denylists.)
//
// Where the +5.72 KB lands, every piece of it LAZY:
//   +2.39 KB  `file-quicklook` — the new chunk: dialog / phone-sheet fork, the
//             dirty-close guard, the "file not found" / refused states, the
//             company-lens check on "Go to file". Loaded on the first click.
//   +1.30 KB  `file-viewer` split out of `files` (5.55 new, files -4.25): the
//             viewer is now shared by two lazy chunks, so it is its own chunk
//             and pays its own gzip dictionary and import preamble. Moving it
//             into the files route chunk would make the chat load the whole
//             Files route on a click; this is the cheaper honest cost.
//   +1.53 KB  `chat-markdown` (2.25 -> 3.78): `file-path.ts` (what counts as a
//             file — the extension allowlist and the receiver / product /
//             lockfile lists are most of it) and the link rendering. Already a lazy chunk, off the hero path.
//   +0.44 KB  `chat-panel` (54.39 -> 54.83): the quick-look state, "Go to
//             file" navigation and the `React.lazy` edge.
// The entry gate moved +0.06 KB — import-map/hash churn; grep finds no
// quick-look or file-path symbol in `index-*.js`.
//
// What it buys: a path Claude writes in chat opens the file over the chat —
// preview, edit, save — and closing it leaves the reader exactly where they
// were, instead of a walk through the Files tree and back via Home.
//
// Policy: 489.23 x 1.02 = 499.0 -> 499.
// RATCHETED 499 -> 500 after the 2026-12-09 PR wave (#307 #311 #312 #316 #332
// #333 #334 #335 #206 and dependency bumps) landed together. Each passed this
// gate alone; main measured 499.92 KB in CI on 43beba74 (entry 163.57 KB, under
// its own gate). Same policy as the combined-wave entries above: ceil(measured)
// with the measurement attached.
// RATCHETED 500 -> 501 after #320 (@uiw/react-codemirror 4.25.10 -> 4.25.13)
// landed on top of that wave: main measured 500.03 KB in CI on 4d5640c7 (the
// PR passed alone before #206 and the wave merged). Same policy as above:
// ceil(measured) with the measurement attached.
const BUDGET_APP_JS = 501 * KB
// RATCHETED 441 → 442 by "Keep me signed in" (the shared browser's per-tab// keep-alive). The branch parent measured 440.40 — 0.60 KB of headroom — and
// this feature measures 441.41, so the +1.01 KB is attributed here rather than
// guessed at. It lands in ONE lazy chunk and the hero path did not move:
//   +0.91 KB  `browser` (15.25 → 16.16), the lazily-imported workspace route.
//             All of it: the pure copy module (`lib/browser/keep-signed-in`, the
//             seven detail lines and their precedence), the ⋯ row's second-line
//             branch in `browser-menu`, the sheet row in `tab-grant-sheet`, and
//             the four wire fields. Nothing was added to a shared or entry
//             module — `grep` finds none of these symbols in `index-*.js`.
//   +0.03 KB  the ENTRY chunk (160.70 → 160.73), hash churn in the import map
//             from re-rolling the `browser` chunk's content hash. The gate that
//             actually guards first paint stays GREEN at 160.73 / 161 KB and did
//             NOT move to make room for anything.
//   ~+0.07 KB the remainder, ±0.01-0.03 rounding spread over eight untouched
//             lazy chunks.
// Cheaper placements were considered and rejected for reasons this file already
// records elsewhere: the copy cannot live in `lib/api/browser` (that module IS
// on the hero path), and inlining it into the component would cost the same
// bytes while losing the pure-function test that pins all seven lines.
// ceil(measured 441.41) + headroom = 442, the same rule every bump above used.
// RATCHETED 30 → 31 by the Grok-2026 mobile nav (bot mode). The bot-mode phone
// tab bar was a Material `BottomNavigationView` — a full-bleed slab welded to the
// screen edge with a `h-1 w-8` top-underline active mark. It is now a floating
// glass capsule with a soft accent tint-chip, entirely in grok-mode.css (no JSX
// changed), and the measurement for the bytes is:
//
//   without the block (this branch, same tree)   CSS 29.83 KB
//   with it                                      CSS 30.02 KB
//                                                ─────────────
//   the floating nav itself                      +0.19 KB gz
//
// 0.19 KB is ~5 rules (a fixed/rounded/glass capsule, the chip, an icon+label
// step, the content clearance) plus two accessibility fallbacks — the reduced-
// transparency and `@supports not (backdrop-filter)` opaque paths the substrate
// already ships. The branch was ALREADY at 29.83/30.00 (99%) before this change,
// so the honest ceiling is ceil(30.02) rather than a shave that the next rule
// re-breaks. It is grok-scoped and mobile-only: the base app off grok downloads
// the same bytes but matches none of them, and the ENTRY gate — the one that
// guards first paint — is unmoved and green at 151.27/160 (95%).
// 32 at the team-botmode↔mobile-fixes MERGE: the merged grok-mode.css (team
// TeamPanel/MemberPane skin + the mobile header/nav float + menu-bg fixes) lands
// at 31.11 — +0.11 over the mobile-nav ceiling. ceil(measured)=32; grok-scoped,
// base app off grok downloads but matches none of it.
// RATCHETED 32 → 33 by the click-the-name per-bot connector panel (Plan 2,
// Workflow B). The split row hit target adds the base-button/name-button z-layer
// rules + the pointer-transparent content fall-through (grok-scoped, in
// grok-mode.css), and the promoted connector surface adds a handful of Tailwind
// utilities (the accent primary Add, the row enable switch, the actionable
// sign-in chip, the one-tap restart button). Measured 32.07 against 31.96 for the
// base at this branch head — +0.11 KB. The base was already at 31.96/32 (100%),
// so it could not land without a ratchet; ceil(measured)=33, the same rule the
// ratchets above use. Grok-scoped + the store utilities: the ENTRY gate is
// unmoved and green, and the base app off grok matches none of the grok rules.
// RATCHETED 33 → 34 by the scroll-away overview header (phone). The header now
// overlays the list and slides out on a downward read / back on an upward nudge
// (`useScrollAway` → `[data-head-hidden]`): the phone `.gr-head` gains the overlay
// (absolute/inset/z-index/opaque bg) + a GPU `transform` transition + `will-change`,
// and `.gr-list` gains the scroll-content clearance (`--gr-head-h` padding-top) so
// hiding never reflows. Measured 33.03 against 32.98 for the base at this branch
// head — +0.05 KB. The base was already at 32.98/33 (100%), so it could not land
// without a ratchet; ceil(measured)=34, the same rule the ratchets above use.
// Phone-scoped + grok-scoped: the ENTRY gate is unmoved and green (157.10/161),
// desktop keeps its static header, and the base app off grok matches none of it.
//
// RATCHETED 34 → 36 by the shared-browser mobile wave (the takeover chrome,
// safe-area rules on the remaining full-screen panels, and the sign-in sheet).
// Measured 34.83; ceil + headroom = 36, same rule as above. ENTRY gate unmoved.
//
// RATCHETED 36 -> 37 by the v0.6.1 pjbakker integration. This gate was the one
// the nine-branch wave moved WITHOUT a ledger entry: it arrived at 35.97 / 36.00,
// i.e. 0.03 KB of headroom, so the gate was passing by 30 bytes and the next
// stylesheet rule in the release would have broken an unrelated PR. The bytes are
// the archived-sessions filter field and the workflow composer's archive-on-stop
// row (both new markup carrying existing utility classes, plus the index.css hash
// re-roll). ceil + headroom = 37, the same rule the ratchets above use, and the
// measurement is recorded here so the crawl is visible rather than silent.
//
// RATCHETED 37 -> 38 by the resizable roster rail (#262): the divider's grip and
// the narrow-rail fold (two `@container gr-rail` blocks in grok-mode.css) plus
// the header pill's `@container pill` variants. Measured 37.07 in CI (37.03
// local) against 37.00; all of it under `[data-grok]` or a named container, so
// nothing off the skin matches it. ceil + headroom = 38, same rule as above.
// ENTRY gate unmoved.
const BUDGET_CSS = 38 * KB

function gzipSize(path) {
  return gzipSync(readFileSync(path), { level: 9 }).length
}

function fmt(bytes) {
  return `${(bytes / KB).toFixed(2)} KB`
}

let files
try {
  files = readdirSync(DIST)
} catch {
  console.error(`✗ ${DIST} not found — run \`bun run build\` first.`)
  process.exit(1)
}

const js = []
const css = []
for (const name of files) {
  const path = join(DIST, name)
  if (!statSync(path).isFile()) continue
  if (name.endsWith('.js')) js.push({ name, gz: gzipSize(path) })
  else if (name.endsWith('.css')) css.push({ name, gz: gzipSize(path) })
}

js.sort((a, b) => b.gz - a.gz)
css.sort((a, b) => b.gz - a.gz)

// "main app JS" = all JS chunks that are NOT split-out vendor chunks.
// Vendor chunks are named `vendor-*` / `vendor` by vite.config.ts manualChunks.
const isVendor = (n) => /vendor/i.test(n)
const appJs = js.filter((c) => !isVendor(c.name))
const vendorJs = js.filter((c) => isVendor(c.name))

const appJsTotal = appJs.reduce((s, c) => s + c.gz, 0)
const vendorJsTotal = vendorJs.reduce((s, c) => s + c.gz, 0)
const cssTotal = css.reduce((s, c) => s + c.gz, 0)

console.log('\nPerformance budget report (gzipped)\n')

console.log('App JS chunks:')
for (const c of appJs) console.log(`  ${c.name.padEnd(36)} ${fmt(c.gz)}`)
console.log(`  ${'—'.repeat(36)} ${'—'.repeat(9)}`)
console.log(`  ${'app JS total'.padEnd(36)} ${fmt(appJsTotal)}\n`)

console.log('Vendor JS chunks (cached independently, not budget-gated):')
for (const c of vendorJs) console.log(`  ${c.name.padEnd(36)} ${fmt(c.gz)}`)
console.log(`  ${'—'.repeat(36)} ${'—'.repeat(9)}`)
console.log(`  ${'vendor JS total'.padEnd(36)} ${fmt(vendorJsTotal)}\n`)

console.log('CSS:')
for (const c of css) console.log(`  ${c.name.padEnd(36)} ${fmt(c.gz)}`)
console.log(`  ${'—'.repeat(36)} ${'—'.repeat(9)}`)
console.log(`  ${'CSS total'.padEnd(36)} ${fmt(cssTotal)}\n`)

// The ENTRY chunk is the hero path: every cold load parses it before first
// paint. Gate it separately and tighter than the total.
const entry = appJs.find((c) => /^index-/.test(c.name))
const entryGz = entry ? entry.gz : 0

const checks = [
  { label: 'entry JS (hero path)', actual: entryGz, budget: BUDGET_ENTRY_JS },
  { label: 'main app JS', actual: appJsTotal, budget: BUDGET_APP_JS },
  { label: 'CSS', actual: cssTotal, budget: BUDGET_CSS },
]

let failed = false
for (const { label, actual, budget } of checks) {
  const ok = actual <= budget
  const pct = ((actual / budget) * 100).toFixed(0)
  console.log(
    `${ok ? '✓' : '✗'} ${label.padEnd(14)} ${fmt(actual)} / ${fmt(budget)} budget (${pct}%)`,
  )
  if (!ok) failed = true
}

// ── COLD-LOAD HERO PATH (reported, NOT gated) ────────────────────────────────
//
// The gates above police the ENTRY CHUNK. That is the right thing to hold
// tight, but it is not what a first-time visitor pays. Before the browser can
// paint anything it also pulls index.html, every `modulepreload`ed vendor
// chunk, both stylesheets, and the two `-core` font faces — and "vendor chunks
// are cached independently" is true of the SECOND visit and false of the one
// that FCP measures.
//
// Measured on a CDP Fast-3G preset (1.6 Mbps, 562.5 ms RTT), cache cleared,
// DPR 1: FCP 3.82 s (unthrottled control 0.38 s), and the first tile carrying a
// real session name at 4.78 s. The number below is what that 3.8 s is made of.
// Brotli, because that is what the binary negotiates (`static_assets.rs`) —
// except woff2, which is a Brotli container already and ships as-is.
//
// Reported rather than gated, deliberately: a gate needs a defensible number
// and this one has never had an argued budget. Put it in the PR body, argue
// reductions against it. The obvious candidates are the vendor chunks that the
// OVERVIEW does not need — `vendor-framer` and most of `vendor-xterm` are
// terminal-route weight sitting on the roster's critical path.
function brSize(path) {
  return brotliCompressSync(readFileSync(path), {
    params: { [constants.BROTLI_PARAM_QUALITY]: 11 },
  }).length
}

const indexHtml = join(DIST_ROOT, 'index.html')
if (existsSync(indexHtml)) {
  const html = readFileSync(indexHtml, 'utf8')
  const hero = [{ what: 'index.html', bytes: brSize(indexHtml) }]

  // Everything index.html tells the browser to fetch before first paint:
  // the entry module, every modulepreload, and every stylesheet.
  const refs = new Set()
  for (const m of html.matchAll(/(?:href|src)="(\/assets\/[^"]+)"/g)) refs.add(m[1])
  for (const ref of [...refs].sort()) {
    const path = join(DIST_ROOT, ref.replace(/^\//, ''))
    if (existsSync(path)) hero.push({ what: ref.replace('/assets/', ''), bytes: brSize(path) })
  }

  // The two unrestricted `-core` faces. The full patched faces are
  // `unicode-range`-scoped to PUA glyphs and are NOT on this path (see
  // `tests/unit/first-load-weight.test.ts`), so they are correctly absent.
  const fontsDir = join(DIST_ROOT, 'fonts')
  if (existsSync(fontsDir)) {
    for (const name of readdirSync(fontsDir).sort()) {
      if (!name.endsWith('-core.woff2')) continue
      // woff2 IS a brotli container — the server never re-compresses it, so
      // neither does this.
      hero.push({ what: `fonts/${name}`, bytes: statSync(join(fontsDir, name)).size })
    }
  }

  const heroTotal = hero.reduce((s, h) => s + h.bytes, 0)
  console.log('\nCold-load hero path (brotli on the wire, first visit, empty cache):')
  for (const h of hero) console.log(`  ${h.what.padEnd(36)} ${fmt(h.bytes)}`)
  console.log(`  ${'—'.repeat(36)} ${'—'.repeat(9)}`)
  console.log(`  ${'cold-load total (not gated)'.padEnd(36)} ${fmt(heroTotal)}`)
  console.log(
    '  ↑ what a first-time phone visitor downloads before the first tile.\n' +
      '    Not a gate — a number to argue reductions against in the PR body.\n',
  )
}

if (failed) {
  console.error('\n✗ Performance budget exceeded — failing build.\n')
  process.exit(1)
}
console.log('\n✓ All performance budgets met.\n')
