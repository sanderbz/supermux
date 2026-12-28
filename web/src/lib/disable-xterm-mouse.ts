import type { Terminal } from '@xterm/xterm'

/** xterm DECSET/DECRST private modes that turn on mouse tracking. Enabling ANY of
 *  these flips `coreMouseService.areMouseEventsActive = true`, which (a) gates
 *  xterm's OWN one-finger touch-scroll — its touchstart/touchmove listeners
 *  early-return while mouse events are active — and (b) turns a desktop drag into
 *  a mouse report sent to the pty instead of a browser text selection. */
const MOUSE_TRACKING_MODES = new Set([1000, 1001, 1002, 1003, 1005, 1006, 1015, 1016])

/**
 * Stop an xterm Terminal from EVER entering mouse-tracking mode, regardless of
 * what the attached program emits.
 *
 * supermux is driven entirely through the web terminal — taps and drags ARE how
 * you scroll and select — so an app holding the mouse is worthless here and
 * actively breaks the two primary interactions. We tried disabling it at the
 * source (`CLAUDE_CODE_DISABLE_MOUSE=1` in sessions/lifecycle.rs), but Claude Code
 * 2.1.156 IGNORES that env var and still emits ?1000h/?1002h/?1003h/?1006h
 * continuously (verified in the live pty stream) — so that server-side no-op was
 * removed. We neutralize it on
 * the CLIENT: a parser CSI handler swallows the mouse-tracking set/reset
 * sequences before xterm's coreMouseService can act on them. Returning `true`
 * marks the sequence handled so xterm's built-in mode handler never runs; every
 * OTHER private mode (focus reporting ?1004, bracketed paste ?2004, alt-screen,
 * synchronized output ?2026, …) falls through untouched (`false`).
 *
 * Must be called once, right after `new Terminal()`, before any pty bytes are
 * written — registering after a `?1000h` has already been parsed would be too
 * late for that sequence.
 *
 * Returns `wheel(rows, send)` and `click(x, y, send)` for a full-screen app that
 * asked for mouse reports (OpenCode). The alternate buffer has no scrollback, so
 * `scrollLines` does nothing there and the app scrolls its own transcript on wheel
 * reports; its buttons, like the × on a notification, only react to a click. Both
 * return false when this is not such an app, and the caller acts as usual.
 */
export function disableXtermMouseTracking(term: Terminal) {
  const on = new Set<number>()
  const swallowIfMouseMode = (set: boolean) => (params: (number | number[])[]): boolean => {
    // Claude — and every TUI we've observed — emits these ONE mode per CSI, so a
    // single numeric param is the only shape we swallow. A batched DECSET that
    // mixes a mouse mode with anything else falls through to xterm untouched, so
    // we can never eat a non-mouse mode by accident.
    if (params.length !== 1) return false
    const mode = params[0]
    if (typeof mode !== 'number' || !MOUSE_TRACKING_MODES.has(mode)) return false
    if (set) on.add(mode)
    else on.delete(mode)
    return true
  }
  term.parser.registerCsiHandler({ prefix: '?', final: 'h' }, swallowIfMouseMode(true))
  term.parser.registerCsiHandler({ prefix: '?', final: 'l' }, swallowIfMouseMode(false))
  const wants = () =>
    term.buffer.active.type === 'alternate' &&
    (on.has(1000) || on.has(1002) || on.has(1003)) &&
    on.has(1006)
  // The middle of the screen, or the first row below a notification that covers
  // it: OpenCode draws one as a box closed by `┃`, and it swallows the wheel.
  const wheelRow = () => {
    const buf = term.buffer.active
    const middle = Math.ceil(term.rows / 2)
    for (let row = middle; row <= term.rows; row++) {
      const line = buf.getLine(buf.viewportY + row - 1)?.translateToString(true) ?? ''
      if (!/\S.*┃\s*$/.test(line)) return row
    }
    return middle
  }
  return {
    wheel(rows: number, send: (data: string) => void): boolean {
      if (!wants()) return false
      const at = `${Math.ceil(term.cols / 2)};${wheelRow()}M`
      if (rows) send(`\x1b[<${rows < 0 ? 64 : 65};${at}`.repeat(Math.min(Math.abs(rows), 10)))
      return true
    },
    click(clientX: number, clientY: number, send: (data: string) => void): boolean {
      const box = term.element?.querySelector('.xterm-screen')?.getBoundingClientRect()
      if (!wants() || !box?.width || !box.height) return false
      const col = Math.floor(((clientX - box.left) / box.width) * term.cols) + 1
      const row = Math.floor(((clientY - box.top) / box.height) * term.rows) + 1
      if (col < 1 || col > term.cols || row < 1 || row > term.rows) return false
      send(`\x1b[<0;${col};${row}M\x1b[<0;${col};${row}m`)
      return true
    },
  }
}
