/**
 * Where the web app's bearer comes from, now that the server never splices the
 * owner token into the page.
 *
 * The owner's way in is the access key pasted into the login gate and kept in
 * localStorage. Several call sites used to read `window._SUPERMUX_AUTH_TOKEN`
 * directly, so with no splice they sent NO bearer even after a successful
 * sign-in (a dead API and an SSE "Reconnecting" loop). Every reader now goes
 * through `authToken()`; this file pins that, both behaviourally and with a
 * source scan so a new direct read cannot slip back in.
 */
import { afterEach, beforeEach, describe, expect, test } from 'bun:test'
import { readdirSync, readFileSync, statSync } from 'node:fs'
import { join } from 'node:path'

const storageMap: Record<string, string> = {}
const storage = {
  getItem: (k: string) => (k in storageMap ? storageMap[k] : null),
  setItem: (k: string, v: string) => {
    storageMap[k] = v
  },
  removeItem: (k: string) => {
    delete storageMap[k]
  },
}
const prevWindow = (globalThis as { window?: unknown }).window
const prevStorage = (globalThis as { localStorage?: unknown }).localStorage

function install(token: string | undefined, stored: string | undefined) {
  for (const k of Object.keys(storageMap)) delete storageMap[k]
  if (stored !== undefined) storageMap['supermux:access-key'] = stored
  ;(globalThis as { localStorage?: unknown }).localStorage = storage
  ;(globalThis as { window?: unknown }).window = {
    _SUPERMUX_AUTH_TOKEN: token,
    _SUPERMUX_BASE_URL: '',
    location: { protocol: 'http:', host: 'owner.example' },
  }
}

beforeEach(() => install(undefined, undefined))
afterEach(() => {
  if (prevWindow === undefined) delete (globalThis as { window?: unknown }).window
  else (globalThis as { window?: unknown }).window = prevWindow
  if (prevStorage === undefined) delete (globalThis as { localStorage?: unknown }).localStorage
  else (globalThis as { localStorage?: unknown }).localStorage = prevStorage
})

const { authToken } = await import('../../src/env')
const { apiToken } = await import('../../src/lib/api/client')
const { updatesApi } = await import('../../src/lib/api/updates')

describe('the bearer source with no token in the page', () => {
  test('a stored access key is the bearer for every API client', () => {
    install(undefined, 'made-up-pasted-key')
    expect(authToken()).toBe('made-up-pasted-key')
    expect(apiToken()).toBe('made-up-pasted-key')
  })

  test('the update progress stream (EventSource, ?_token=) carries the stored key', () => {
    install(undefined, 'made-up-pasted-key')
    expect(updatesApi.progressUrl('job1')).toContain('_token=made-up-pasted-key')
  })

  test('nothing stored and nothing on window: no bearer at all (the gate shows)', () => {
    expect(authToken()).toBe('')
    expect(apiToken()).toBe('')
  })

  test('a token set on window (harness, native wrap, rotation) still wins', () => {
    install('made-up-window-token', 'made-up-pasted-key')
    expect(apiToken()).toBe('made-up-window-token')
  })
})

describe('no module reads the window global directly for a bearer', () => {
  // The only places allowed to name it: env.ts (the accessor itself), the
  // viewer store (owner short-circuit) and Settings (writes it on rotation).
  const allowed = new Set([
    'src/env.ts',
    'src/stores/viewer-store.ts',
    'src/routes/settings.tsx',
  ])
  const root = join(import.meta.dir, '../..')
  function walk(dir: string, out: string[]) {
    for (const name of readdirSync(dir)) {
      const p = join(dir, name)
      if (statSync(p).isDirectory()) walk(p, out)
      else if (/\.(ts|tsx)$/.test(name)) out.push(p)
    }
    return out
  }
  test('every bearer read goes through authToken()', () => {
    const offenders: string[] = []
    for (const file of walk(join(root, 'src'), [])) {
      const rel = file.slice(root.length + 1)
      if (allowed.has(rel)) continue
      const code = readFileSync(file, 'utf8')
        .split('\n')
        .filter((l) => !/^\s*(\/\/|\*|\/\*)/.test(l))
        .join('\n')
      if (code.includes('_SUPERMUX_AUTH_TOKEN')) offenders.push(rel)
    }
    expect(offenders).toEqual([])
  })
})
