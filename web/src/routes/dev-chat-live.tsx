// /dev/chat-live — the bench for the LIVE chat surface (fase A3).
//
// DEV-only + lazy + mounted outside <Layout> (mirrors /dev/chat-ui, /dev/marks,
// /dev/tiles), so neither the route nor its fixture can reach a production
// chunk.
//
// WHAT THIS IS FOR, and how it differs from `/dev/chat-ui`:
//   · `/dev/chat-ui` is the PRIMITIVE bench — every B0 object, drawn by hand,
//     with the variants a board has no room for.
//   · this is the RENDERER bench — the real `<ChatConversation>` (the component
//     the app mounts), fed the wire shapes the server actually sends, in every
//     state the surface can be in. If the renderer stops matching the boards,
//     this page stops matching them; nothing else in the repo can catch that.
//
// The chrome around the surface is deliberately thin and deliberately REAL: the
// roster is the shipped `RosterRow`, so the elevation step between the paper and
// the conversation pane — half of what the approved boards approve — can be read
// off this page. The phone frame is the same idea: `mobile-light.png` has a
// status bar above the surface, so the bench draws one.
//
// URL:
//   ?mock            seed the shared sessions cache from the mocks (the app's
//                    existing DEV switch; this page needs no backend either way)
//   &conn=<state>    reconnecting · stale · offline — the A6 honesty chip
//   &gone=<reason>   no-session · chat-unavailable — the two TERMINAL closes
//   &state=<id>      idle · working · provisional · permission · delegation ·
//                    error · offline · patch
//   &surface=phone   the phone composition at any window width
//   &theme=dark      force the app theme (persists — it is the real switch)
//   &bare=1          hide the picker, for screenshots
import * as React from 'react'
import DevChatScroll from './dev-chat-scroll'
import DevChatRetry from './dev-chat-retry'
import DevChatReload from './dev-chat-reload'
import DevBrowserPairing from './dev-browser-pairing'
import { useSearchParams } from 'react-router-dom'

import { PAPER } from '@/brand/tokens'
import { ChatComposer } from '@/components/chat/composer'
import { followsFooterGrowth } from '@/components/chat/backlog'
import { ChatConversation, PHONE_QUERY } from '@/components/chat/conversation'
import { useQuestionAnswer } from '@/components/chat/use-question-answer'
import type { ChatGone } from '@/components/chat/chat-socket'
import { CHAT_GONE, CHAT_OFFLINE_BLOCKED } from '@/components/chat/connection'
import { ConnectionNote } from '@/components/chat/connection-note'
import { toDisplayList } from '@/components/chat/entries'
import { EntityPickerView } from '@/components/chat/entity-picker'
import { handoffLabel, readDelegateIntent } from '@/components/chat/delegate-intent'
import { atRows, slashRows } from '@/components/chat/slash'
import type { ComposerHandle } from '@/components/chat/use-composer'
import type { UseStagedAttachmentsResult } from '@/components/focus-mode/use-staged-attachments'
import { entryLabels } from '@/components/chat/grouping'
import { ProvisionalTailView } from '@/components/chat/provisional-tail'
import { RendererSwitch } from '@/components/chat/renderer-switch'
import { sessionAccentVarsFor } from '@/components/chat/session-accent'
import { BackIcon, PHONE, RosterRow } from '@/components/chat/ui'
import { useTheme } from '@/components/theme-provider'
import { useMediaQuery } from '@/hooks/use-media-query'

import {
  BENCH_COMMANDS,
  BENCH_ROSTER,
  liveStates,
  MENTIONABLE,
  pinFor,
  MENTIONS,
  NAMES,
  STATE_IDS,
  TRACKED_FILES,
  type LiveState,
} from './dev-chat-live.fixture'

export default function DevChatLive() {
  const [params] = useSearchParams()
  return params.has('reload') ? <DevChatReload /> : params.has('pairing') ? <DevBrowserPairing /> : params.has('retry') ? <DevChatRetry /> : params.has('scroll') ? <DevChatScroll /> : <DevChatStates />
}

function DevChatStates() {
  const [params, setParams] = useSearchParams()
  const { resolvedTheme, setTheme } = useTheme()

  // `?theme=` drives the REAL theme switch rather than a `[data-theme]` subtree:
  // this page renders the app's own components, and the app reads the theme off
  // <html>. A subtree override here would review a theme the app cannot be in.
  const wanted = params.get('theme')
  React.useEffect(() => {
    if (wanted === 'light' || wanted === 'dark') setTheme(wanted)
  }, [wanted, setTheme])

  // One clock for the whole page: the divider labels and the working row's
  // elapsed clause are both derived from it, so a screenshot is one moment.
  const [nowMs] = React.useState(() => Date.now())
  const states = React.useMemo(() => liveStates(nowMs), [nowMs])

  const wantedState = params.get('state') ?? 'idle'
  const state = states.find((s) => s.id === wantedState) ?? states[0]

  // `?conn=reconnecting|stale|offline` — the data plane's honesty chip (A6 T2).
  //
  // It exists because the VR matrix could not see this work at all: the chip
  // renders NOTHING while `live`, which is the whole design, so a bench with no
  // knob for the other three states produces 148/148 SAME and proves only that
  // nothing regressed. A capture rig that cannot reach a state is not evidence
  // about it.
  const conn = params.get('conn')
  const connState =
    conn === 'reconnecting' || conn === 'stale' || conn === 'offline' ? conn : null

  // `?gone=no-session|chat-unavailable` — the server's own reason for a
  // terminal 4404. Same argument as `conn`: the state is unreachable from a
  // fixture without a knob, which is how a deleted session shipped rendering
  // "Offline" next to a global "Reconnecting…" spinner. Implies `offline`,
  // because that is the only state it can occur in.
  const goneParam = params.get('gone')
  const gone = goneParam === 'no-session' || goneParam === 'chat-unavailable' ? goneParam : null
  const chipState = gone ? 'offline' : connState

  // `?grok=1` (DEV-only) stamps `data-grok` on this bench's wrapper so the
  // grok-scoped chat CSS (`[data-grok] …` — header pill, surface, composer,
  // status tokens) actually applies here. The app stamps `data-grok` in
  // <Layout> (layout.tsx), which this out-of-Layout bench never mounts — so
  // without this knob the bench renders the BASE (non-grok) chat surface and a
  // reviewer/jury measures the wrong skin. Mirrors /dev/store · /dev/roster ·
  // /dev/pickers: BARE `data-grok`, NOT `data-grok-root` — the shell-root
  // substrate + 100dvh frame is not a bench's ground (its z:0 glass would paint
  // over the non-lifted phone frame), and every chat-scoped rule keys off bare
  // `[data-grok]`. Byte-inert when off: production + the base app are untouched.
  const grok = import.meta.env.DEV && params.get('grok') === '1'

  const viewportPhone = useMediaQuery(PHONE_QUERY)
  const phone = params.get('surface') === 'phone' || viewportPhone
  const bare = params.has('bare')
  // `&actions` turns on the per-message action bar (Bot-mode UI) so the offline
  // rig can screenshot Copy · Share · More on a seeded transcript. Off by
  // default → the existing shots are unchanged.
  const showActions = params.has('actions')

  return (
    <div
      {...(grok ? { 'data-grok': '' } : {})}
      className="h-dvh w-full overflow-hidden bg-paper text-ink"
    >
      {phone ? (
        <PhoneFrame state={state} nowMs={nowMs} conn={chipState} gone={gone} showActions={showActions} />
      ) : (
        <BoardFrame state={state} nowMs={nowMs} conn={chipState} gone={gone} showActions={showActions} />
      )}
      {!bare && (
        <Picker
          current={state.id}
          phone={phone}
          theme={resolvedTheme}
          onPick={(next) =>
            setParams(
              (p) => {
                p.set('state', next)
                return p
              },
              { replace: true },
            )
          }
          onTheme={(next) =>
            setParams(
              (p) => {
                p.set('theme', next)
                return p
              },
              { replace: true },
            )
          }
          title={state.title}
          board={state.board}
        />
      )}
    </div>
  )
}

/* ── the surface, wired ──────────────────────────────────────────────────── */

/**
 * The one thing on this page that is not bench chrome.
 *
 * Every prop below is the panel's own: the items come out of `toDisplayList`,
 * the labels out of `entryLabels`, the turn anchor is a server-clock ms stamp,
 * and the P13 slot holds the same block the poller renders — just without the
 * poll. No `rawUrl` on purpose: there is no server behind this page, so the
 * captured frame renders B0's honest warm placeholder instead of a broken image.
 */
/** A destination that exists but goes nowhere — see the `onOpen*` props below.
 *  Module-level so it is referentially stable and cannot break the transcript's
 *  memo boundary (`transcript-item.tsx`'s doc). */
const NOOP = () => {}

/** A STATIC empty staged-attachment plane for the bench (see `BenchComposer`).
 *  Every method is inert and the chip list is permanently empty — the bench has
 *  no upload server — so its sole effect is to make the composer draw its leading
 *  paperclip disc, i.e. render the real 📎·@·clock trio the desktop composition
 *  ships. Module-level for referential stability. */
const BENCH_ATTACHMENTS: UseStagedAttachmentsResult = {
  attachments: [],
  uploading: false,
  handleFiles: NOOP,
  dismiss: NOOP,
  readyPaths: () => [],
  reset: NOOP,
}

// Exported for `tests/unit/chat-gone-composer.test.tsx`: the gone→gated-composer
// wiring is the honesty contract the `st-gone-*` shots exist to prove, so a test
// drives THIS component (the composer expression + `BenchComposer`) rather than
// re-deriving it, the same way the fixture test drives `liveStates` directly.
export function Surface({
  state,
  nowMs,
  surface,
  gone = null,
  offline = false,
  showActions = false,
  headerLeading,
  headerTrailing,
  headerStatus,
}: {
  state: LiveState
  nowMs: number
  surface: 'desktop' | 'phone'
  /** Show the per-message action bar (Bot-mode UI) — the `&actions` bench flag. */
  showActions?: boolean
  /** The terminal 4404, threaded through EXACTLY as `chat-panel.tsx` threads
   *  `tail.gone` — into the conversation body AND the composer's gate. */
  gone?: ChatGone | null
  /** The data plane is `offline` (A6): greys the header dot AND gates the
   *  composer, so the showcase shows the true shipped offline state. */
  offline?: boolean
  headerLeading?: React.ReactNode
  headerTrailing?: React.ReactNode
  /** The data-plane chip ("Not up to date"), in the header's own STATUS slot —
   *  the SAME seam `chat-panel.tsx` uses (`headerStatus`), so the bench groups
   *  it with the mode chip and presence dot exactly as the app does, not bundled
   *  onto the renderer toggle. */
  headerStatus?: React.ReactNode
}) {
  const items = React.useMemo(() => toDisplayList(state.entries), [state.entries])
  const labels = React.useMemo(() => entryLabels(state.entries), [state.entries])
  const scrollRef = React.useRef<HTMLDivElement | null>(null)

  // Bottom-anchored on arrival, exactly as the panel's follow-bottom pin leaves
  // it — otherwise every screenshot would open on the top of the transcript.
  React.useEffect(() => {
    const el = scrollRef.current
    if (el) el.scrollTop = el.scrollHeight
  }, [state.id, surface])

  // …and the panel's OTHER pin, for the growth this component does not re-render
  // for: the composer's measured floor (r2 finding 34). Without it a bench state
  // that carries a refusal banner opens with the banner sitting on top of the
  // card it points at — which is exactly the bug `question-refused` exists to
  // keep fixed, so the bench has to reproduce the panel's behaviour here.
  const onReserveGrew = React.useCallback((grewBy: number) => {
    const el = scrollRef.current
    if (el && followsFooterGrowth(el, grewBy)) el.scrollTop = el.scrollHeight
  }, [])

  // The question card, driven by the SAME hook the app uses (bench↔app parity):
  // the answers are live (clickable) and picking one lights it + goes inert, just
  // as in the app — only the keys go nowhere here, since the bench has no pty.
  const benchInput = React.useMemo(() => ({ sendKey: async () => {} }), [])
  const question = useQuestionAnswer({ ask: state.session.question_request, input: benchInput })

  return (
    <ChatConversation
      name={state.session.name}
      session={state.session}
      items={items}
      labels={labels}
      mentions={MENTIONS}
      names={NAMES}
      events={state.events}
      showActions={showActions}
      // The chips are LIVE on the bench (fase B4 T3.6): a screenshot of an
      // inert chip proves nothing about the interactive variant, and the two
      // render different elements. The handlers go nowhere — this page has no
      // router — but the affordance is the thing under review.
      onOpenSession={NOOP}
      onOpenSchedule={NOOP}
      nowMs={nowMs}
      turnStart={state.turnAgo != null ? nowMs - state.turnAgo * 1000 : null}
      overlay={state.overlay}
      // The page's ONE clock (`nowMs`), not `Date.now()`: a screenshot is a
      // single moment, and the pill has a give-up window that a per-render
      // clock would make time-dependent.
      handoff={state.handoffTo ? { to: state.handoffTo, atMs: nowMs } : null}
      pinFor={pinFor}
      surface={surface}
      gone={gone}
      isError={state.isError}
      pending={state.pending}
      dialog={state.dialog ?? null}
      dialogBusy={state.dialogBusy ?? null}
      onChooseDialog={() => {}}
      // The bench has no pty behind it — the question card's answers are live
      // (clickable) and picking one lights the pill + inerts the card via the
      // shared hook, but the keys go nowhere here (like `onChooseDialog`).
      onAnswerQuestion={question.onAnswer}
      questionChosen={question.chosen}
      dialogResolved={state.dialogResolved}
      // The stall's own sentence takes the working row's label (catalog
      // `err.stream_stalled`): `session.activity` still names the last tool
      // that RAN, which is the misreading this state exists to show fixed.
      stalled={state.stalled ?? null}
      // The live compaction hint — its presence makes the working row read
      // `Compacting context…` (same peek machinery as `stalled`).
      compacting={state.compacting ?? null}
      attention={state.attention ?? null}
      attentionCapture={state.attentionCapture}
      attentionExpanded={state.attentionExpanded}
      // The raiser's own evidence, which for the blocked card is the terminal's
      // banner verbatim — reset time included. Without it the card still reads
      // as a sentence (`attention.ts` drops what it does not have), and a bench
      // that only ever showed the sentence-without-evidence would be reviewing
      // the wrong half.
      attentionCtx={state.attentionDetail ? { detail: state.attentionDetail } : undefined}
      onOpenTerminal={() => {}}
      onRetryPending={() => {}}
      onDismissPending={() => {}}
      onDismissAttention={() => {}}
      scrollRef={scrollRef}
      onReserveGrew={onReserveGrew}
      headerLeading={headerLeading}
      headerTrailing={headerTrailing}
      headerStatus={headerStatus}
      offline={offline}
      // A GONE POINTER or an OFFLINE PLANE gates the composer even where the
      // fixture supplies no composer spec: the shipped panel always mounts a
      // real `<ChatComposer>` marked `blocked`, so the bench must too.
      composer={
        state.composer || gone || offline ? (
          <BenchComposer state={state} surface={surface} gone={gone} offline={offline} />
        ) : undefined
      }
      provisional={
        state.provisional ? (
          <ProvisionalTailView
            lines={state.provisional}
            seed={state.session.name}
            pin={pinFor(state.session.name)}
            surface={surface}
          />
        ) : null
      }
    />
  )
}

/* ── the live composer, frozen (fase A4 T9) ──────────────────────────────── */

/**
 * The real `<ChatComposer>` with a STATIC handle.
 *
 * The bench's rule is one moment, no network — so instead of `useComposer` (a
 * draft store, a peek poller and two queries) the fixture hands over a
 * `ComposerHandle` literal. Everything a screenshot can catch is still the
 * shipped component: the pill, the Send/Stop swap, the refusal banner and the
 * popover, all rendered by the code the app mounts.
 *
 * The popover arrives through `renderPicker` — the same slot contract the rest
 * of this surface uses — fed by the picker's OWN row builders over the fixture
 * lists, so what is screenshotted here is what `tracked-files` and
 * `/api/slash-commands` will produce in the app.
 */
function BenchComposer({
  state,
  surface,
  gone = null,
  offline = false,
}: {
  state: LiveState
  surface: 'desktop' | 'phone'
  gone?: ChatGone | null
  /** The data plane is offline — render the real gated composer (read-only,
   *  refusal strip) even when the state carries no composer of its own. */
  offline?: boolean
}) {
  const ref = React.useRef<HTMLTextAreaElement | null>(null)
  // An offline plane gates the composer regardless of the state's own spec, so
  // an offline state that carries no draft still screenshots the real refusal
  // instead of the live-looking read-only shell.
  const spec = state.composer ?? (offline ? { draft: '' } : null)
  const noop = React.useCallback(() => {}, [])
  // A gone pointer is reason enough to mount the composer even with no spec —
  // the `st-gone-*` boards ride `idle`, which supplies none, and the whole
  // point is to render the SHIPPED gated control rather than the read-only
  // shell the conversation falls back to.
  if (!spec && !gone) return null

  const name = state.session.name
  const draft = spec?.draft ?? ''
  const handle: ComposerHandle = {
    draft,
    setDraft: noop,
    fieldRef: ref,
    sending: false,
    notice: spec?.notice ?? null,
    dismissNotice: noop,
    submit: noop,
    runCommand: async () => false,
    stop: noop,
    insert: noop,
    // The send control's hand-off relabel (fase B4 T4.4) — derived from the
    // fixture's own draft through the SHIPPED rule, so a bench that says
    // "Hand to ●Patch" is one the composer would also say it on.
    handoff: (() => {
      const intent = readDelegateIntent(draft, MENTIONS, name)
      return intent ? { to: intent.to, label: handoffLabel(intent.to, NAMES) } : null
    })(),
    handoffPending: null,
    picker: {
      open: spec?.picker != null,
      kind: spec?.picker?.kind ?? '@',
      query: spec?.picker?.query ?? '',
      pick: noop,
      close: noop,
      bind: noop,
    },
    onChange: noop,
    onKeyDown: noop,
    onSelect: noop,
  }

  return (
    <ChatComposer
      name={name}
      label={state.session.display_name?.trim() ? state.session.display_name : name}
      handle={handle}
      surface={surface}
      active={state.session.status === 'active'}
      // A terminal close outranks offline, verbatim the shipped rule in
      // `chat-panel.tsx`: a gone pointer says "This session no longer exists.",
      // else an offline plane shows the "You're offline" refusal.
      blocked={gone ? CHAT_GONE[gone].detail : offline ? CHAT_OFFLINE_BLOCKED : undefined}
      onOpenTerminal={noop}
      // The staged-attachment plane, as a STATIC empty fixture — no chips, no
      // upload, just enough to draw the leading paperclip disc so the bench
      // renders the REAL 📎·@·clock leading trio the desktop composition ships
      // (the app's `chat-panel.tsx` always wires attachments; without this the
      // bench showed only `@`·clock and the paperclip's optical size could not
      // be reviewed).
      attachments={BENCH_ATTACHMENTS}
      onSchedule={spec?.schedulable ? noop : undefined}
      pickerData={{
        files: TRACKED_FILES,
        commands: BENCH_COMMANDS,
        sessions: MENTIONABLE,
      }}
      renderPicker={(p) => (
        <EntityPickerView
          rows={
            p.kind === '@'
              ? atRows(p.files, p.sessions ?? [], name, p.query)
              : slashRows(p.commands, p.query)
          }
          activeIndex={0}
          surface={surface}
          onHover={noop}
          onPick={noop}
        />
      )}
    />
  )
}

/* ── desktop: the surface, in the boards' window ─────────────────────────── */

function BoardFrame({ state, nowMs, conn, gone, showActions = false }: {
  state: LiveState
  nowMs: number
  conn: 'reconnecting' | 'stale' | 'offline' | null
  gone: ChatGone | null
  showActions?: boolean
}) {
  const { resolvedTheme } = useTheme()
  const ring = PAPER[resolvedTheme].paper
  return (
    <div className="flex h-full w-full">
      {/* Bench chrome — the roster the pane is read against (Track B owns the
          real one). Shipped primitive, boards' rows, so the elevation step and
          the selected row's accent wash are the real ones. */}
      <aside
        // The shell carries the FOCUSED session's tint too (master plan §11.3 —
        // `--sm-session-tint`), which is what paints the selected row's wash.
        // Track B owns the real sidebar; the bench models the write so the C7
        // contract can be reviewed end to end: one property, two panes.
        style={sessionAccentVarsFor(state.session, pinFor(state.session.name))}
        className="relative z-[2] flex w-[280px] flex-none flex-col bg-paper pt-3"
      >
        <div className="flex flex-col gap-0.5 overflow-hidden px-2">
          {BENCH_ROSTER.map((row) => (
            <RosterRow
              key={row.seed}
              seed={row.seed}
              pin={pinFor(row.seed)}
              name={row.label}
              timestamp={row.timestamp}
              preview={row.preview}
              state={row.state}
              attention={row.attention}
              selected={row.seed === state.session.name}
              ring={ring}
            />
          ))}
        </div>
        <div className="pointer-events-none absolute inset-y-0 right-0 w-px bg-hairline" />
      </aside>

      <main className="relative min-w-0 flex-1">
        <Surface
          state={state}
          nowMs={nowMs}
          surface="desktop"
          gone={gone}
          offline={conn === 'offline'}
          showActions={showActions}
          headerTrailing={
            conn ? <ConnectionNote state={conn} onRetry={NOOP} gone={gone} /> : undefined
          }
        />
      </main>
    </div>
  )
}

/* ── phone: the surface, under the status bar ────────────────────────────── */

function PhoneFrame({ state, nowMs, conn, gone, showActions = false }: {
  state: LiveState
  nowMs: number
  conn: 'reconnecting' | 'stale' | 'offline' | null
  gone: ChatGone | null
  showActions?: boolean
}) {
  const [params] = useSearchParams()
  // `&device=1` reproduces the REAL iOS geometry the shipped app renders in,
  // which the fake 54px topbar below deliberately does NOT: in the app the
  // chat surface is a `position:fixed` full-bleed sheet from y=0 and the
  // status-bar region is reserved by `env(safe-area-inset-top)` (—-safe-top),
  // not by a chrome band that pushes the surface down. So `device` (a) forces
  // `--safe-top` to a real notched value the headless `env()`=0 hides, and (b)
  // makes the status bar an ABSOLUTE overlay so the surface — and its floating
  // header card at `--safe-top + 12` — sit exactly where the phone puts them.
  // `&safe=NN` overrides the inset (default 59, an iPhone Dynamic-Island top).
  const device = params.has('device')
  const safe = params.get('safe')
  const safeTop = safe != null ? Number(safe) : 59
  return (
    <div
      className="relative mx-auto flex h-full w-full max-w-[390px] flex-col bg-paper-raised"
      style={device ? ({ ['--safe-top' as string]: `${safeTop}px` } as React.CSSProperties) : undefined}
    >
      {/* Device chrome, not ours: the status bar and the notch `mobile-*.png`
          draws above the surface. Held at the phone's own 54px so the floating
          header card lands exactly where the board puts it. In `device` mode it
          is an ABSOLUTE overlay (it must not push the surface down — the real
          app reserves the notch with `--safe-top`, not a flow band). */}
      <div
        style={device ? undefined : { height: PHONE.topbar }}
        className={
          device
            ? 'pointer-events-none absolute inset-x-0 top-0 z-[6] h-[54px]'
            : 'relative z-[5] flex-none bg-paper-raised'
        }
      >
        <div className="absolute left-1/2 top-3 h-[30px] w-[110px] -translate-x-1/2 rounded-full bg-[#0d0c0b] shadow-[0_0_0_0.5px_var(--sm-hairline)]" />
        <div className="absolute inset-x-[26px] top-5 flex h-4 items-center justify-between text-[13px] font-semibold tracking-[-0.1px] text-ink">
          <span className="tabular-nums">2:06</span>
          <span aria-hidden className="flex h-[9px] items-end gap-[2.5px]">
            {[4, 6, 8, 9].map((h) => (
              <i key={h} style={{ height: h }} className="block w-[3px] rounded-sm bg-ink" />
            ))}
          </span>
        </div>
      </div>

      <div className="relative min-h-0 flex-1">
        <Surface
          state={state}
          nowMs={nowMs}
          surface="phone"
          gone={gone}
          offline={conn === 'offline'}
          showActions={showActions}
          // What A5's mobile shell ACTUALLY puts in these two slots
          // (`routes/focus/mobile.tsx`), so the card's geometry is reviewable
          // as shipped rather than as sketched: the back button, and the
          // renderer switch at its compact size. The board's account avatar is
          // Track B's affordance and has no shell to come from yet — drawing it
          // here would approve a 28px trailing slot the app fills with a 124px
          // segmented control, which is the one measurement on this card that
          // decides how much of the session's name survives.
          headerLeading={
            <span
              aria-hidden
              className="grid size-[34px] flex-none place-items-center rounded-full bg-fill-soft text-ink-2"
            >
              <BackIcon />
            </span>
          }
          // The data-plane chip rides the header's STATUS slot (grouped with the
          // mode chip + presence dot), and the renderer toggle rides TRAILING on
          // its own — exactly how `chat-panel.tsx` splits them, so the bench
          // reproduces the real 390px overflow instead of hiding it by bundling
          // both onto the toggle.
          headerStatus={conn ? <ConnectionNote state={conn} onRetry={NOOP} gone={gone} compact /> : undefined}
          headerTrailing={
            <RendererSwitch size="sm" labels="selected" value="chat" onChange={() => {}} />
          }
        />
      </div>
    </div>
  )
}

/* ── the picker (hidden with ?bare=1) ────────────────────────────────────── */

function Picker({
  current,
  phone,
  theme,
  title,
  board,
  onPick,
  onTheme,
}: {
  current: string
  phone: boolean
  theme: 'light' | 'dark'
  title: string
  board: string
  onPick: (id: string) => void
  onTheme: (theme: 'light' | 'dark') => void
}) {
  return (
    <div
      className={`fixed z-50 flex max-w-[calc(100vw-24px)] flex-col gap-2 rounded-2xl border-[0.5px] border-hairline bg-surface p-3 shadow-[var(--sm-card-shadow)] backdrop-blur-[30px] ${
        phone ? 'inset-x-3 bottom-3' : 'right-4 top-4 w-[280px]'
      }`}
    >
      <div className="flex flex-col gap-0.5">
        <span className="text-[12.5px] font-semibold text-ink">{title}</span>
        <span className="text-[11.5px] text-ink-3">held against {board}</span>
      </div>
      <div className="flex flex-wrap gap-1.5">
        {STATE_IDS.map((id) => (
          <button
            key={id}
            type="button"
            onClick={() => onPick(id)}
            data-testid={`bench-state-${id}`}
            className={`rounded-full border-[0.5px] border-hairline px-2.5 py-1 text-[11.5px] font-medium transition-colors ${
              id === current ? 'bg-fill-soft-2 text-ink' : 'text-ink-2 hover:bg-fill-soft'
            }`}
          >
            {id}
          </button>
        ))}
      </div>
      <button
        type="button"
        onClick={() => onTheme(theme === 'dark' ? 'light' : 'dark')}
        className="self-start rounded-full border-[0.5px] border-hairline px-2.5 py-1 text-[11.5px] font-medium text-ink-2 transition-colors hover:bg-fill-soft"
      >
        {theme === 'dark' ? 'to light' : 'to dark'}
      </button>
    </div>
  )
}
