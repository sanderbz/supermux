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
 * Returns `wheel(rows, send)`: scrolls a full-screen app that asked for mouse
 * reports. The alternate buffer has no scrollback, so `scrollLines` does nothing
 * there and the app (OpenCode) scrolls its own transcript on wheel reports. It
 * returns false when this is not such an app, and the caller scrolls as usual.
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
  return (rows: number, send: (data: string) => void): boolean => {
    const tracking = on.has(1000) || on.has(1002) || on.has(1003)
    if (term.buffer.active.type !== 'alternate' || !tracking || !on.has(1006)) return false
    const at = `${Math.ceil(term.cols / 2)};${Math.ceil(term.rows / 2)}M`
    if (rows) send(`\x1b[<${rows < 0 ? 64 : 65};${at}`.repeat(Math.min(Math.abs(rows), 10)))
    return true
  }
}
