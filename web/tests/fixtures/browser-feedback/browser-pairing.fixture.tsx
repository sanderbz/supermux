// Run in a fresh Bun process: React/Radix detect DOM availability when first imported.
import assert from 'node:assert/strict'
import { JSDOM } from 'jsdom'
const dom = new JSDOM('<!doctype html><div id="root"></div>', { url: 'https://supermux.example' })
const w = dom.window
const globalNames = ['window', 'document', 'navigator', 'HTMLElement', 'Element', 'Node', 'NodeFilter', 'DocumentFragment', 'MutationObserver', 'CustomEvent', 'Event', 'MouseEvent', 'KeyboardEvent', 'HTMLInputElement', 'HTMLButtonElement', 'getComputedStyle', 'localStorage', 'IS_REACT_ACT_ENVIRONMENT', 'requestAnimationFrame', 'cancelAnimationFrame', 'ResizeObserver']
const previousGlobals = new Map(globalNames.map(name => [name, Object.getOwnPropertyDescriptor(globalThis, name)]))
for (const key of ['window', 'document', 'navigator', 'HTMLElement', 'Element', 'Node', 'NodeFilter', 'DocumentFragment', 'MutationObserver', 'CustomEvent', 'Event', 'MouseEvent', 'KeyboardEvent', 'HTMLInputElement', 'HTMLButtonElement', 'getComputedStyle', 'localStorage']) {
  Object.defineProperty(globalThis, key, { value: key === 'getComputedStyle' ? w.getComputedStyle.bind(w) : (w as unknown as Record<string, unknown>)[key], configurable: true, writable: true })
}
Object.assign(w, { _SUPERMUX_AUTH_TOKEN: 'owner-secret', _SUPERMUX_BASE_URL: '', matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {}, addListener() {}, removeListener() {} }) })
Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true, requestAnimationFrame: (fn: () => void) => setTimeout(fn, 0), cancelAnimationFrame: clearTimeout, ResizeObserver: class { observe() {} unobserve() {} disconnect() {} } })
const React = await import('react')
const { createRoot } = await import('react-dom/client')
const { BrowserPairingButton, BrowserFeedbackCard, supportsBrowserFeedback, browserFeedbackError } = await import('../../../src/components/browser-feedback/browser-pairing')
const { useViewer } = await import('../../../src/stores/viewer-store')

let checks = 0
const json = (data: unknown, status = 200) => new Response(JSON.stringify(status < 400 ? { ok: true, data } : { ok: false, error: data }), { status, headers: { 'Content-Type': 'application/json' } })
const settle = () => new Promise(resolve => setTimeout(resolve, 30))
async function run() {
  const calls: { url: string; init?: RequestInit }[] = []
  const oldFetch = globalThis.fetch
  const oldViewer = useViewer.getState().viewer
  let connections: unknown[] = []
  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = String(input)
    calls.push({ url, init })
    if (url.endsWith('/api/browser/connect-code')) return json({ code: '482913', expires_at: Math.floor(Date.now() / 1000) + 600 })
    if (url.endsWith('/api/browser/connections') && !init?.method) return json(connections)
    if (url.includes('/api/browser/connections/') && init?.method === 'DELETE') { connections = []; return json({ disconnected: true }) }
    return json('unexpected ' + url, 500)
  }) as typeof fetch
  const container = w.document.getElementById('root')!
  const root = createRoot(container)
  const text = () => String(container.ownerDocument.body.textContent)
  try {
    // The owner: one place, address + code, nothing else to choose.
    useViewer.setState({ viewer: { kind: 'owner' } })
    await React.act(async () => { root.render(<BrowserPairingButton session="claude-demo" />) })
    await React.act(async () => { container.querySelector<HTMLButtonElement>('[data-testid="chat-pair-browser"]')!.click() })
    await React.act(settle)
    checks++; assert.equal(calls[0].url, '/api/browser/connections')
    checks++; assert.ok(calls.some(c => c.url === '/api/browser/connect-code' && c.init?.method === 'POST' && JSON.parse(String(c.init.body)).session === 'claude-demo'), 'a code is shown right away')
    checks++; assert.equal(w.document.querySelector('[data-testid="browser-connect-code"]')?.textContent, '482913')
    checks++; assert.equal(w.document.querySelector('[data-testid="browser-connect-address"]')?.textContent, 'https://supermux.example')
    checks++; assert.equal(w.document.querySelector('[data-testid="browser-extension-download"]')?.getAttribute('href'), '/downloads/supermux-browser-extension.zip')
    checks++; assert.ok(text().includes('Chrome for all your agents'))
    checks++; assert.equal(w.document.querySelectorAll('input').length, 0, 'nothing to type in Supermux')
    checks++; assert.ok(!/All websites|This website|24 h|Pair a website/.test(text()), 'no scope choices')
    const copied: string[] = []
    Object.defineProperty(w.navigator, 'clipboard', { configurable: true, value: { writeText: async (value: string) => { copied.push(value) } } })
    await React.act(async () => { w.document.querySelector<HTMLButtonElement>('[aria-label="Copy address"]')!.click() })
    await React.act(async () => { w.document.querySelector<HTMLButtonElement>('[aria-label="Copy code"]')!.click() })
    checks++; assert.deepEqual(copied, ['https://supermux.example', '482913'])
    // The extension claims the code: the card shows the Chrome and drops the code.
    connections = [{ id: 'bb_1', session: 'claude-demo', created_at: 1, connected: true }]
    await React.act(async () => { await new Promise(resolve => setTimeout(resolve, 3200)) })
    checks++; assert.equal(w.document.querySelector('[data-testid="browser-connection-state"]')?.textContent, 'Chrome connected')
    checks++; assert.equal(w.document.querySelector('[data-testid="browser-connect-code"]'), null, 'the used code is gone')
    await React.act(async () => { w.document.querySelector<HTMLButtonElement>('[aria-label="Disconnect this Chrome"]')!.click() })
    await React.act(settle)
    checks++; assert.equal(calls.filter(c => c.init?.method === 'DELETE').at(-1)?.url, '/api/browser/connections/bb_1')
    checks++; assert.equal(w.document.querySelector('[data-testid="browser-connection-state"]'), null)
    // A member: nothing to set up; the owner connects Chrome once.
    const before = calls.length
    await React.act(async () => { useViewer.setState({ viewer: { kind: 'member', companyId: 1, userId: 1, role: 'member', displayName: 'Member', email: 'member@example.com' } }) })
    await React.act(async () => { root.render(<BrowserFeedbackCard key="member" session="codex-demo" label="Codex" />) })
    await React.act(settle)
    checks++; assert.ok(String(container.textContent).includes('The owner connects Chrome once for all agents.'))
    checks++; assert.equal(container.querySelector('[data-testid="browser-connect-code"]'), null)
    checks++; assert.equal(calls.length, before, 'a member makes no requests')
    // A remote agent and a pending viewer.
    await React.act(async () => { useViewer.setState({ viewer: { kind: 'owner' } }) })
    await React.act(async () => { root.render(<BrowserFeedbackCard key="remote" session="codex-demo" remote />) })
    checks++; assert.ok(String(container.textContent).includes('runs on another host'))
    await React.act(async () => { useViewer.setState({ viewer: { kind: 'pending' } }) })
    await React.act(async () => { root.render(<BrowserFeedbackCard key="pending" session="codex-demo" />) })
    checks++; assert.ok(String(container.textContent).includes('Checking your access'))
    checks++; assert.equal(browserFeedbackError(new Error('The code expired.'), 'fallback'), 'The code expired.')
    checks++; assert.equal(browserFeedbackError(null, 'Could not connect.'), 'Could not connect.')
    checks++; assert.equal(supportsBrowserFeedback('claude'), true)
    checks++; assert.equal(supportsBrowserFeedback('shell'), false)
  } finally {
    await React.act(async () => { root.unmount(); await new Promise(resolve => setTimeout(resolve, 20)) })
    globalThis.fetch = oldFetch
    useViewer.setState({ viewer: oldViewer })
    dom.window.close()
    for (const [name, descriptor] of previousGlobals) { if (descriptor) Object.defineProperty(globalThis, name, descriptor); else Reflect.deleteProperty(globalThis, name) }
  }
}

await run()
console.log(`Browser feedback DOM fixture passed (${checks} assertions).`)
