// Switching the main agent's model from the chat header's model chip.
//
// The chip is a small menu of the four `/model` aliases. A pick sends exactly
// `/model <alias>` through the composer's gated plane — no picker is opened and
// nothing is read off the screen — and the chip moves only when Claude Code's
// own answer (`Set model to …`) lands in the transcript.
//
// The stand-in agent is a bash with a `❯ ` prompt (see `chat-fixture.ts`), so
// what the pick typed is visible verbatim in the pane.
//
// Needs server/target/debug/supermux-server — `cd server && cargo build` first.

import { appendFileSync, realpathSync } from 'node:fs'
import { join } from 'node:path'

import { expect, test } from '@playwright/test'

import { CHAT_BACKEND_ENV, chatSession, expectTokenOnce, primePage, type ChatFixture } from './chat-fixture'
import { api, startBackend, type Backend } from './harness'

function appendRecord(fx: ChatFixture, conv: string, record: Record<string, unknown>): void {
  const encoded = realpathSync(fx.workDir).replace(/[/.]/g, '-')
  const file = join(process.env.CLAUDE_CONFIG_DIR as string, 'projects', encoded, `${conv}.jsonl`)
  appendFileSync(file, JSON.stringify(record) + '\n')
}

test.describe('model chip', () => {
  let backend: Backend
  test.beforeEach(async () => {
    backend = await startBackend({ env: CHAT_BACKEND_ENV })
  })
  test.afterEach(async () => {
    await backend?.dispose()
  })

  test('a pick sends /model <alias>, keeps the draft, and the chip follows the answer', async ({ page }) => {
    test.setTimeout(120_000)
    const name = 'model-switch'
    const fx = await chatSession(backend, name)
    fx.write('model-conv', ['MODEL-SWITCH-SEED'])
    appendRecord(fx, 'model-conv', {
      type: 'assistant',
      uuid: 'model-conv-assistant-1',
      timestamp: new Date().toISOString(),
      sessionId: 'model-conv',
      message: { role: 'assistant', model: 'claude-fable-5-2', content: [{ type: 'text', text: 'MODEL-SWITCH-REPLY' }] },
    })
    await fx.hook('model-conv')
    await primePage(page, backend)
    await page.goto(`${backend.baseUrl}/focus/${name}`)
    await expectTokenOnce(page, 'MODEL-SWITCH-REPLY')

    const chip = page.getByTestId('chat-header-model')
    await expect(chip).toHaveText('Fable 5.2')
    await expect(chip).toHaveAttribute('aria-haspopup', 'menu')

    // A half-written message must survive the pick untouched.
    const field = page.getByTestId('chat-composer-field')
    await field.fill('half a thought')

    await chip.click()
    const menu = page.getByTestId('chat-header-model-menu')
    await expect(menu).toBeVisible()
    await expect(menu.getByRole('menuitemradio', { name: 'Fable' })).toBeDisabled()
    // Keyboard: focus lands on the first pickable row, arrows skip the current
    // one, Escape closes and hands focus back to the chip.
    await expect(menu.getByRole('menuitemradio', { name: 'Opus' })).toBeFocused()
    await page.keyboard.press('ArrowDown')
    await expect(menu.getByRole('menuitemradio', { name: 'Sonnet' })).toBeFocused()
    await page.keyboard.press('Escape')
    await expect(menu).toBeHidden()
    await expect(chip).toBeFocused()
    await chip.click()
    await menu.getByRole('menuitemradio', { name: 'Sonnet' }).click()
    await expect(menu).toBeHidden()

    // Exactly the command, typed at the prompt — no picker keys.
    await expect.poll(() => api(backend).peek(name), { timeout: 10_000 }).toContain('/model sonnet')
    await expect(field).toHaveValue('half a thought')

    // The chip moves only on Claude Code's own answer.
    await expect(chip).toHaveText('Fable 5.2')
    // The record shape Claude Code 2.1.326 writes for `/model sonnet`.
    appendRecord(fx, 'model-conv', {
      type: 'user',
      uuid: 'model-conv-set-1',
      timestamp: new Date().toISOString(),
      sessionId: 'model-conv',
      message: {
        role: 'user',
        content: '<local-command-stdout>Set model to `Sonnet 5.5` and saved as your default for new sessions</local-command-stdout>',
      },
    })
    await expect(chip).toHaveText('Sonnet 5.5', { timeout: 15_000 })
  })
})
