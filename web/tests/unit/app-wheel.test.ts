import { expect, test } from 'bun:test'
import type { Terminal } from '@xterm/xterm'
import { disableXtermMouseTracking } from '../../src/lib/disable-xterm-mouse'

function setup(type: 'normal' | 'alternate', lines: string[] = []) {
  const handlers: Record<string, (p: number[]) => boolean> = {}
  const term = {
    cols: 80,
    rows: 24,
    buffer: {
      active: { type, viewportY: 0, getLine: (i: number) => ({ translateToString: () => lines[i] ?? '' }) },
    },
    element: {
      querySelector: () => ({ getBoundingClientRect: () => ({ left: 10, top: 20, width: 800, height: 480 }) }),
    },
    parser: {
      registerCsiHandler: ({ final }: { final: string }, fn: (p: number[]) => boolean) => {
        handlers[final] = fn
      },
    },
  } as unknown as Terminal
  const sent: string[] = []
  const app = disableXtermMouseTracking(term)
  const send = (d: string) => void sent.push(d)
  return {
    handlers,
    sent,
    wheel: (rows: number) => app.wheel(rows, send),
    click: (x: number, y: number) => app.click(x, y, send),
  }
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

test('the wheel goes below a notification that covers the middle', () => {
  const lines = Array.from({ length: 24 }, (_, i) => (i < 15 ? '    ┃  Session failed   x  ┃' : '  text'))
  const { handlers, sent, wheel } = setup('alternate', lines)
  handlers.h([1000])
  handlers.h([1006])
  wheel(-1)
  expect(sent).toEqual(['\x1b[<64;40;16M'])
})

test('a click reaches the app on the cell under the pointer', () => {
  const { handlers, sent, click } = setup('alternate')
  expect(click(15, 25)).toBe(false)
  handlers.h([1000])
  handlers.h([1006])
  expect(click(15, 25)).toBe(true)
  expect(click(805, 495)).toBe(true)
  expect(click(5, 25)).toBe(false)
  expect(sent).toEqual(['\x1b[<0;1;1M\x1b[<0;1;1m', '\x1b[<0;80;24M\x1b[<0;80;24m'])
})
