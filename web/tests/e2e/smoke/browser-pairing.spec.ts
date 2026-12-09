import { test, expect } from '@playwright/test'
import { spawn, type ChildProcess } from 'node:child_process'
import { createServer } from 'node:net'
import { join } from 'node:path'

let vite: ChildProcess, url: string
// No live server or agent involved. The fixture uses the shipped conversation
// and scroll hook; network arrival/height changes are controlled by the test.
test.beforeAll(async () => {
  const socket = createServer()
  await new Promise<void>((resolve) => socket.listen(0, '127.0.0.1', resolve))
  const port = (socket.address() as { port: number }).port
  await new Promise<void>((resolve) => socket.close(() => resolve()))
  url = `http://127.0.0.1:${port}`
  vite = spawn(
    process.execPath,
    [
      join(process.cwd(), 'node_modules/vite/bin/vite.js'),
      '--host',
      '127.0.0.1',
      '--port',
      String(port),
      '--strictPort',
    ],
    { cwd: process.cwd(), stdio: 'ignore' },
  )
  const until = Date.now() + 15_000
  while (Date.now() < until) {
    try {
      if ((await fetch(url)).ok) return
    } catch {
      /* starting */
    }
    await new Promise((resolve) => setTimeout(resolve, 50))
  }
  throw new Error('Isolated pairing fixture did not start')
})
test.afterAll(() => {
  vite?.kill('SIGTERM')
})

for (const phone of [false, true]) {
  test.describe(phone ? 'phone browser connect' : 'desktop browser connect', () => {
    test.use({
      viewport: phone ? { width: 390, height: 844 } : { width: 1280, height: 900 },
      hasTouch: phone,
      isMobile: phone,
    })
    test('the Chrome card is address + code, then shows the connected Chrome', async ({ page }) => {
      let connected = false
      const codes: unknown[] = []
      await page.route('**/api/browser/connections**', async (route) => {
        if (route.request().method() === 'DELETE') {
          connected = false
          return route.fulfill({ contentType: 'application/json', body: JSON.stringify({ ok: true, data: { disconnected: true } }) })
        }
        await route.fulfill({
          contentType: 'application/json',
          body: JSON.stringify({ ok: true, data: connected ? [{ id: 'bb_1', session: 'first-agent', created_at: 1, connected: true }] : [] }),
        })
      })
      await page.route('**/api/browser/connect-code', async (route) => {
        codes.push(route.request().postDataJSON())
        await route.fulfill({ contentType: 'application/json', body: JSON.stringify({ ok: true, data: { code: '482913', expires_at: Math.floor(Date.now() / 1000) + 600 } }) })
      })
      await page.goto(url + '/dev/chat-live?mock&grok=1&pairing')
      const card = page.getByTestId('browser-feedback-card')
      await expect(card.getByTestId('browser-connect-code')).toHaveText('482913')
      await expect(card.getByTestId('browser-connect-address')).toHaveText(new URL(url).origin)
      await expect(card.getByTestId('browser-extension-download')).toHaveAttribute('href', '/downloads/supermux-browser-extension.zip')
      await expect(card.locator('input')).toHaveCount(0)
      await expect(card).not.toContainText('All websites')
      expect(codes).toEqual([{ session: 'first-agent' }])
      // No horizontal scroll on a phone.
      const overflow = await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)
      expect(overflow).toBeLessThanOrEqual(0)
      connected = true
      await expect(card.getByTestId('browser-connection-state')).toHaveText('Chrome connected', { timeout: 8000 })
      await expect(card.getByTestId('browser-connect-code')).toHaveCount(0)
      await card.getByRole('button', { name: 'Disconnect this Chrome' }).click()
      await expect(card.getByTestId('browser-connection-state')).toHaveCount(0)
    })
  })
}
