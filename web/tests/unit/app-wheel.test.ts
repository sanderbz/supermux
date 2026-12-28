import { expect, test } from 'bun:test'
import type { Terminal } from '@xterm/xterm'
import { disableXtermMouseTracking } from '../../src/lib/disable-xterm-mouse'

function setup(type: 'normal' | 'alternate') {
  const handlers: Record<string, (p: number[]) => boolean> = {}
  const term = {
    cols: 80,
    rows: 24,
    buffer: { active: { type } },
    parser: {
      registerCsiHandler: ({ final }: { final: string }, fn: (p: number[]) => boolean) => {
        handlers[final] = fn
      },
    },
  } as unknown as Terminal
  const sent: string[] = []
  const wheel = disableXtermMouseTracking(term)
  return { handlers, sent, wheel: (rows: number) => wheel(rows, (d) => sent.push(d)) }
}

test('a full-screen app that asked for mouse reports is scrolled by wheel reports', () => {
  const { handlers, sent, wheel } = setup('alternate')
  expect(wheel(-1)).toBe(false)
  expect(handlers.h([1000])).toBe(true)
  expect(handlers.h([1006])).toBe(true)
  expect(wheel(-2)).toBe(true)
  expect(wheel(1)).toBe(true)
  expect(sent).toEqual(['\x1b[<64;40;12M\x1b[<64;40;12M', '\x1b[<65;40;12M'])
  handlers.l([1000])
  expect(wheel(1)).toBe(false)
})

test('the normal buffer keeps its own scrollback', () => {
  const { handlers, sent, wheel } = setup('normal')
  handlers.h([1002])
  handlers.h([1006])
  expect(wheel(3)).toBe(false)
  expect(sent).toEqual([])
})
