import * as React from 'react'
import { Check, Copy, Download, Loader2, MonitorUp, RefreshCw, Unplug } from 'lucide-react'
import { apiUrl, settingsRequest } from '../../lib/api/client'
import { csrfCookie } from '../../lib/api/auth'
import { useViewerIdentity } from '../../stores/viewer-store'
import { ResponsiveSheet } from '../ui/responsive-sheet'

/** A Chrome connected for all agents ("URL + code"). */
export interface BrowserConnection {
  id: string
  session: string
  created_at: number
  connected: boolean
  /** Unix seconds; set when this Chrome was connected before and is offline now. */
  offline_since?: number | null
}
interface ConnectCode { code: string; expires_at: number }

export const supportsBrowserFeedback = (provider: string | undefined) => provider === 'claude' || provider === 'codex'

export const BROWSER_EXTENSION_DOWNLOAD = '/downloads/supermux-browser-extension.zip'
const write = { method: 'POST', credentials: 'same-origin' as const }
export const browserFeedbackApi = {
  code: (session: string) => settingsRequest<ConnectCode>('/api/browser/connect-code', {
    ...write, headers: { 'x-supermux-csrf': csrfCookie() }, body: JSON.stringify({ session }),
  }),
  connections: () => settingsRequest<BrowserConnection[]>('/api/browser/connections', { credentials: 'same-origin' }),
  disconnect: (id: string) => settingsRequest<void>(`/api/browser/connections/${encodeURIComponent(id)}`, {
    method: 'DELETE', credentials: 'same-origin', headers: { 'x-supermux-csrf': csrfCookie() },
  }),
}

/** Translate the known workspace-policy refusal without exposing its internal
 * isolation diagnostic. Other server failures retain their useful detail. */
export function browserFeedbackError(error: unknown, fallback: string): string {
  const message = error instanceof Error ? error.message : ''
  if (/workspace is outside (?:its )?company isolation root/i.test(message)) {
    return 'This agent’s workspace isn’t available for browser feedback. Ask an administrator to check its workspace access. You don’t need a separate extension.'
  }
  return message || fallback
}

function serverOrigin() {
  if (typeof window === 'undefined') return ''
  try { return new URL(window._SUPERMUX_BASE_URL || window.location.origin, window.location.href).origin }
  catch { return window.location.origin }
}
const since = (seconds?: number | null) => seconds
  ? new Date(seconds * 1000).toLocaleString([], { weekday: 'short', hour: '2-digit', minute: '2-digit' })
  : ''

/** "URL + code": the one place to connect Chrome for all agents. The owner sees
 * this server's address and a code; the extension asks for exactly those two.
 * Every agent on this server can then use that Chrome (blocked sites aside). */
export function BrowserFeedbackCard({ session, remote = false }: { session: string; label?: string; remote?: boolean }) {
  const viewer = useViewerIdentity()
  const owner = viewer.kind === 'owner'
  const [code, setCode] = React.useState<ConnectCode | null>(null)
  const [connections, setConnections] = React.useState<BrowserConnection[] | null>(null)
  const [busy, setBusy] = React.useState(false)
  const [error, setError] = React.useState('')
  const [copied, setCopied] = React.useState<'address' | 'code' | ''>('')
  const [now, setNow] = React.useState(() => Date.now())
  const mounted = React.useRef(true)
  const endpoint = serverOrigin()
  const known = React.useRef<Set<string> | null>(null)

  const loadConnections = React.useCallback(async () => {
    try {
      const list = await browserFeedbackApi.connections()
      if (!mounted.current) return
      setConnections(list)
      // A code that just turned into a connection is done.
      if (known.current && list.some(c => !known.current!.has(c.id))) setCode(null)
      known.current = new Set(list.map(c => c.id))
    } catch (e) { if (mounted.current) setError(browserFeedbackError(e, 'Could not load connected Chrome browsers.')) }
  }, [])

  const newCode = React.useCallback(async () => {
    setBusy(true); setError('')
    try { const c = await browserFeedbackApi.code(session); if (mounted.current) setCode(c) }
    catch (e) { if (mounted.current) setError(browserFeedbackError(e, 'Could not create a code.')) }
    finally { if (mounted.current) setBusy(false) }
  }, [session])

  React.useEffect(() => {
    mounted.current = true
    if (!owner || remote) return
    void loadConnections()
    const timer = window.setInterval(() => {
      setNow(Date.now())
      if (document.visibilityState !== 'hidden') void loadConnections()
    }, 3000)
    return () => { mounted.current = false; window.clearInterval(timer) }
  }, [owner, remote, loadConnections])

  // Show a code right away when no Chrome is connected yet.
  React.useEffect(() => {
    if (owner && !remote && connections && connections.length === 0 && !code && !busy && !error) void newCode()
  }, [owner, remote, connections, code, busy, error, newCode])

  async function copy(value: string, what: 'address' | 'code') {
    try {
      await navigator.clipboard.writeText(value)
      if (!mounted.current) return
      setCopied(what); setTimeout(() => { if (mounted.current) setCopied('') }, 1500)
    } catch { setError('Could not copy. Select the text and copy it.') }
  }
  async function disconnect(id: string) {
    setError('')
    try { await browserFeedbackApi.disconnect(id); await loadConnections() }
    catch (e) { setError(browserFeedbackError(e, 'Could not disconnect.')) }
  }

  const expired = code ? code.expires_at * 1000 <= now : false
  const download = <a href={apiUrl(BROWSER_EXTENSION_DOWNLOAD)} download data-testid="browser-extension-download" className="inline-flex min-h-11 items-center gap-1.5 text-[12px] font-medium text-primary underline-offset-2 hover:underline"><Download aria-hidden className="size-3.5" />Download the Chrome extension</a>

  return <section aria-label="Chrome for all agents" data-testid="browser-feedback-card" className="overflow-hidden rounded-2xl border border-border bg-card">
    <div className="space-y-3 p-4">
      <div className="flex items-start gap-3">
        <div className="grid size-10 shrink-0 place-items-center rounded-xl border border-border bg-fill-soft text-ink-2"><MonitorUp aria-hidden className="size-[18px]" /></div>
        <div className="min-w-0 flex-1"><h3 className="text-[14px] font-medium leading-5 tracking-tight text-foreground">Chrome for all your agents</h3><p className="mt-1 text-[12px] leading-relaxed text-muted-foreground">In the Supermux Chrome extension, enter this address and code. Then every agent can use your Chrome.</p></div>
      </div>
      {remote ? <p className="rounded-lg bg-fill-soft px-3 py-2.5 text-[11px] leading-relaxed text-muted-foreground">This agent runs on another host. Connect Chrome from that host’s Supermux.</p>
        : !owner ? <p className="text-[11px] leading-relaxed text-muted-foreground">{viewer.kind === 'pending' ? 'Checking your access…' : 'The owner connects Chrome once for all agents.'}</p>
        : <>
          <div className="space-y-2 rounded-xl border border-border bg-fill-soft/30 p-3">
            <div>
              <p className="mb-1 text-[9px] uppercase tracking-[.12em] text-muted-foreground">Address</p>
              <div className="flex items-center gap-2 rounded-lg border border-border bg-background pl-2.5"><code data-testid="browser-connect-address" className="min-w-0 flex-1 select-all truncate text-[12px] text-foreground" title={endpoint}>{endpoint}</code><button type="button" onClick={() => void copy(endpoint, 'address')} aria-label={copied === 'address' ? 'Address copied' : 'Copy address'} className="grid size-11 shrink-0 place-items-center rounded-lg text-muted-foreground hover:bg-fill-soft focus-visible:ring-2 focus-visible:ring-ring">{copied === 'address' ? <Check aria-hidden className="size-3.5" /> : <Copy aria-hidden className="size-3.5" />}</button></div>
            </div>
            <div>
              <p className="mb-1 text-[9px] uppercase tracking-[.12em] text-muted-foreground">Code</p>
              {code && !expired ? <div className="flex items-center gap-2 rounded-lg border border-border bg-background pl-2.5"><code data-testid="browser-connect-code" className="min-w-0 flex-1 select-all font-mono text-[22px] tracking-[.3em] text-foreground">{code.code}</code><button type="button" onClick={() => void copy(code.code, 'code')} aria-label={copied === 'code' ? 'Code copied' : 'Copy code'} className="grid size-11 shrink-0 place-items-center rounded-lg text-muted-foreground hover:bg-fill-soft focus-visible:ring-2 focus-visible:ring-ring">{copied === 'code' ? <Check aria-hidden className="size-3.5" /> : <Copy aria-hidden className="size-3.5" />}</button></div>
                : <button type="button" data-testid="browser-connect-new-code" disabled={busy} onClick={() => void newCode()} className="flex min-h-11 w-full items-center justify-center gap-1.5 rounded-xl bg-primary px-4 text-[12px] font-medium text-primary-foreground disabled:opacity-40">{busy ? <Loader2 aria-hidden className="size-3.5 animate-spin motion-reduce:animate-none" /> : <RefreshCw aria-hidden className="size-3.5" />}{expired ? 'Code expired · show a new one' : 'Show a code'}</button>}
            </div>
          </div>
          {download}
          {connections && connections.length > 0 && <ul aria-label="Connected Chrome browsers" className="divide-y divide-border rounded-xl border border-border">
            {connections.map(c => <li key={c.id} className="flex min-h-11 items-center gap-2 px-3 py-1">
              <span className={`size-2 shrink-0 rounded-full ${c.connected ? 'bg-status-ready' : 'bg-muted-foreground/40'}`} aria-hidden />
              <span data-testid="browser-connection-state" className="min-w-0 flex-1 text-[12px] text-foreground">{c.connected ? 'Chrome connected' : `Chrome offline${c.offline_since ? ` since ${since(c.offline_since)}` : ''}`}</span>
              <button type="button" onClick={() => void disconnect(c.id)} aria-label="Disconnect this Chrome" title="Disconnect this Chrome" className="grid size-11 shrink-0 place-items-center rounded-xl text-muted-foreground hover:bg-fill-soft hover:text-status-error focus-visible:ring-2 focus-visible:ring-ring"><Unplug aria-hidden className="size-3.5" /></button>
            </li>)}
          </ul>}
        </>}
      {error && <p role="alert" className="rounded-lg border border-status-error/20 bg-status-error/5 p-3 text-[11px] leading-relaxed text-status-error">{error}</p>}
    </div>
  </section>
}

export function BrowserPairingButton({ session, label, compact = false, provider, remote = false }: { session: string; label?: string; compact?: boolean; provider?: string; remote?: boolean }) {
  const viewer = useViewerIdentity()
  const allowed = viewer.kind === 'owner' || viewer.kind === 'member'
  const [open, setOpen] = React.useState(false)
  if (!allowed || (provider !== undefined && !supportsBrowserFeedback(provider))) return null
  return <>
    <button type="button" onClick={() => setOpen(true)} title="Connect Chrome for all agents" aria-label="Chrome" aria-haspopup="dialog" data-testid="chat-pair-browser" className="flex min-h-11 min-w-11 shrink-0 items-center justify-center gap-1.5 rounded-xl px-2 text-ink-2 transition-colors hover:bg-fill-soft focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring active:opacity-70">
      <MonitorUp aria-hidden className="size-4" />{!compact && <span className="text-[11px] font-medium @max-[36rem]/pill:hidden">Chrome</span>}
    </button>
    {open && <ResponsiveSheet open hideHeader onOpenChange={value => { if (!value) setOpen(false) }} title="Chrome for all agents" description={`Connect Chrome for all agents (${label || session})`} className="sm:max-w-[430px]">
      <div className="p-5"><BrowserFeedbackCard key={session} session={session} label={label} remote={remote} /></div>
    </ResponsiveSheet>}
  </>
}
